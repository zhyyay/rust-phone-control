using System.Text.Json;
using System.Reflection;
using IPhoneMirror.App.Services;

const string TargetId = "rust-phone-control-session";
using var stop = new CancellationTokenSource();
Console.CancelKeyPress += (_, e) => { e.Cancel = true; stop.Cancel(); };
await using var hid = new BluetoothHidMouseService();
hid.StatusChanged += (_, _) => Console.Error.WriteLine(
    $"[iPhoneMirror BLE] advertising={hid.IsAdvertising} connected={hid.IsConnected} mouseReady={hid.IsMouseReady} pending={hid.HasPendingInput} transportFailed={hid.HasTransportFailure} status={hid.Status} error={hid.Error ?? "none"}");
Write(new { ok = true, eventName = "bridge_started", upstream = "iPhoneMirror", protocol = 1 });

try
{
    while (!stop.IsCancellationRequested)
    {
        string? line;
        try { line = await Console.In.ReadLineAsync(stop.Token); }
        catch (OperationCanceledException) { break; }
        if (line is null) break;
        try
        {
            using var json = JsonDocument.Parse(line);
            var root = json.RootElement;
            switch (root.GetProperty("command").GetString() ?? "")
            {
                case "start":
                {
                    var name = root.TryGetProperty("device_name", out var n) ? n.GetString() : null;
                    var ok = await hid.StartAsync(TargetId, name, cancellationToken: stop.Token);
                    Write(new { ok, advertising = hid.IsAdvertising, connected = hid.IsConnected,
                        mouseReady = hid.IsMouseReady, status = hid.Status, error = hid.Error });
                    break;
                }
                case "status":
                    Write(new { ok = true, advertising = hid.IsAdvertising, connected = hid.IsConnected,
                        mouseReady = hid.IsMouseReady, mousePending = hid.HasPendingInput,
                        transportFailed = hid.HasTransportFailure, keyboardReady = hid.IsKeyboardReady,
                        status = hid.Status, error = hid.Error });
                    break;
                case "wait":
                {
                    var ms = root.TryGetProperty("timeout_ms", out var t) ? Math.Clamp(t.GetInt32(), 0, 120000) : 30000;
                    var connected = await hid.WaitForConnectionAsync(TimeSpan.FromMilliseconds(ms), stop.Token);
                    Write(new { ok = true, connected, advertising = hid.IsAdvertising,
                        mouseReady = hid.IsMouseReady, status = hid.Status, error = hid.Error });
                    break;
                }
                case "mouse":
                {
                    var dx = root.GetProperty("dx").GetInt32();
                    var dy = root.GetProperty("dy").GetInt32();
                    var buttons = root.TryGetProperty("buttons", out var b) ? b.GetByte() : (byte)0;
                    var wheel = root.TryGetProperty("wheel", out var w) ? w.GetInt32() : 0;
                    await hid.SendMouseAsync(dx, dy, buttons, wheel, TargetId, null, preserveButtonTransitions: true);
                    Write(new { ok = true, connected = hid.IsConnected, mouseReady = hid.IsMouseReady,
                        mousePending = hid.HasPendingInput, transportFailed = hid.HasTransportFailure });
                    break;
                }
                case "mouse-click":
                {
                    if (!hid.IsMouseReady)
                    {
                        Write(new { ok = false, error = "Mouse HID report is not subscribed by the connected iPhone.",
                            connected = hid.IsConnected, mouseReady = hid.IsMouseReady, status = hid.Status });
                        break;
                    }

                    var buttons = root.TryGetProperty("buttons", out var b) ? b.GetByte() : (byte)1;
                    if (buttons == 0) throw new ArgumentOutOfRangeException("buttons", "Click buttons must be non-zero.");
                    var holdMs = root.TryGetProperty("hold_ms", out var h) ? Math.Clamp(h.GetInt32(), 80, 500) : 160;

                    // Keep the pointer at its current position. Preserve both button edges
                    // and leave enough time for iOS to observe the down report.
                    await hid.SendMouseAsync(0, 0, buttons, 0, TargetId, null, preserveButtonTransitions: true);
                    await Task.Delay(holdMs, stop.Token);
                    await hid.SendMouseAsync(0, 0, 0, 0, TargetId, null, preserveButtonTransitions: true);

                    // SendMouseAsync enqueues reports; wait for the upstream report pump
                    // to drain before claiming that the click attempt has completed.
                    var deadline = DateTime.UtcNow + TimeSpan.FromSeconds(3);
                    while (hid.HasPendingInput && DateTime.UtcNow < deadline)
                        await Task.Delay(10, stop.Token);
                    var pending = hid.HasPendingInput;
                    var failed = hid.HasTransportFailure;
                    Write(new { ok = !pending && !failed, clickAttempted = true, buttons, holdMs,
                        connected = hid.IsConnected, mouseReady = hid.IsMouseReady,
                        mousePending = pending, transportFailed = failed, status = hid.Status, error = hid.Error });
                    break;
                }
                case "mouse-click-ack":
                {
                    if (!hid.IsMouseReady)
                    {
                        Write(new { ok = false, error = "Mouse HID report is not subscribed by the connected iPhone.",
                            connected = hid.IsConnected, mouseReady = hid.IsMouseReady, status = hid.Status });
                        break;
                    }
                    if (hid.HasPendingInput)
                    {
                        Write(new { ok = false, error = "Mouse report pump is busy; retry after it becomes idle.",
                            mousePending = true, transportFailed = hid.HasTransportFailure });
                        break;
                    }

                    var buttons = root.TryGetProperty("buttons", out var b) ? b.GetByte() : (byte)1;
                    if (buttons == 0) throw new ArgumentOutOfRangeException("buttons", "Click buttons must be non-zero.");
                    var holdMs = root.TryGetProperty("hold_ms", out var h) ? Math.Clamp(h.GetInt32(), 80, 500) : 160;
                    var senderField = typeof(BluetoothHidMouseService).GetField("_sendInputReport",
                        BindingFlags.Instance | BindingFlags.NonPublic);
                    var sender = senderField?.GetValue(hid) as Func<byte, byte[], Func<bool>?, Task<bool>>;
                    if (sender is null)
                        throw new InvalidOperationException("Pinned iPhoneMirror HID sender delegate was not found.");

                    // Diagnostic path: invoke the same upstream GATT sender directly and await
                    // its bool result. This bypasses only the queue, not the HID/GATT transport.
                    var press = false;
                    var release = false;
                    try
                    {
                        press = await sender(2, [buttons, 0, 0, 0, 0, 0], null);
                        if (press) await Task.Delay(holdMs, stop.Token);
                    }
                    finally
                    {
                        release = await sender(2, [0, 0, 0, 0, 0, 0], null);
                    }
                    Write(new { ok = press && release, clickAttempted = true, acknowledgedByGatt = press && release,
                        reportId = 2, pressNotified = press, releaseNotified = release, buttons, holdMs,
                        connected = hid.IsConnected, mouseReady = hid.IsMouseReady,
                        transportFailed = hid.HasTransportFailure, status = hid.Status, error = hid.Error });
                    break;
                }
                case "keyboard":
                {
                    var modifiers = root.TryGetProperty("modifiers", out var m) ? m.GetByte() : (byte)0;
                    var usages = root.TryGetProperty("usages", out var u)
                        ? u.EnumerateArray().Select(x => x.GetByte()).Take(6).ToArray() : Array.Empty<byte>();
                    await hid.SendKeyboardAsync(modifiers, usages, TargetId);
                    Write(new { ok = true, connected = hid.IsKeyboardReady });
                    break;
                }
                case "release":
                    await hid.SendMouseAsync(0, 0, 0, 0, TargetId, null, preserveButtonTransitions: true);
                    await hid.SendKeyboardAsync(0, Array.Empty<byte>(), TargetId);
                    await hid.ReleaseAllAsync();
                    Write(new { ok = true, connected = hid.IsConnected, mouseReady = hid.IsMouseReady,
                        mousePending = hid.HasPendingInput, transportFailed = hid.HasTransportFailure });
                    break;
                case "stop":
                    await hid.StopAsync();
                    Write(new { ok = true, advertising = hid.IsAdvertising });
                    break;
                case "quit":
                    await hid.ReleaseAllAsync();
                    await hid.StopAsync();
                    Write(new { ok = true });
                    stop.Cancel();
                    break;
                default: throw new ArgumentException("Unknown bridge command.");
            }
        }
        catch (Exception ex)
        {
            Write(new { ok = false, error = ex.Message, errorType = ex.GetType().Name });
        }
    }
}
catch (OperationCanceledException) { }

static void Write<T>(T value)
{
    Console.Out.WriteLine(JsonSerializer.Serialize(value));
    Console.Out.Flush();
}

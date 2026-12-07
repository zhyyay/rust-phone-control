using System.Text.Json;
using IPhoneMirror.App.Services;

const string TargetId = "rust-phone-control-session";
using var stop = new CancellationTokenSource();
Console.CancelKeyPress += (_, e) => { e.Cancel = true; stop.Cancel(); };
await using var hid = new BluetoothHidMouseService();
hid.StatusChanged += (_, _) => Console.Error.WriteLine(
    $"[iPhoneMirror BLE] advertising={hid.IsAdvertising} connected={hid.IsConnected} status={hid.Status} error={hid.Error ?? "none"}");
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
                    Write(new { ok, advertising = hid.IsAdvertising, connected = hid.IsConnected, status = hid.Status, error = hid.Error });
                    break;
                }
                case "status":
                    Write(new { ok = true, advertising = hid.IsAdvertising, connected = hid.IsConnected,
                        keyboardReady = hid.IsKeyboardReady, status = hid.Status, error = hid.Error });
                    break;
                case "wait":
                {
                    var ms = root.TryGetProperty("timeout_ms", out var t) ? Math.Clamp(t.GetInt32(), 0, 120000) : 30000;
                    var connected = await hid.WaitForConnectionAsync(TimeSpan.FromMilliseconds(ms), stop.Token);
                    Write(new { ok = true, connected, advertising = hid.IsAdvertising, status = hid.Status, error = hid.Error });
                    break;
                }
                case "mouse":
                {
                    var dx = root.GetProperty("dx").GetInt32();
                    var dy = root.GetProperty("dy").GetInt32();
                    var buttons = root.TryGetProperty("buttons", out var b) ? b.GetByte() : (byte)0;
                    var wheel = root.TryGetProperty("wheel", out var w) ? w.GetInt32() : 0;
                    await hid.SendMouseAsync(dx, dy, buttons, wheel, TargetId, null, preserveButtonTransitions: true);
                    Write(new { ok = true, connected = hid.IsConnected });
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
                    Write(new { ok = true, connected = hid.IsConnected });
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
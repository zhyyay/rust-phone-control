// Copyright (c) OpenAI. Bridge protocol integration for rust-phone-control.
// IceScreenTouch dependencies are MIT-licensed; see vendor/IceScreenTouch/LICENSE.

using System.Text.Json;
using IceScreenTouch.Ble;
using IceScreenTouch.Core;

using var stop = new CancellationTokenSource();
Console.CancelKeyPress += (_, e) => { e.Cancel = true; stop.Cancel(); };

HidPeripheral? hid = null;
TouchGestureEngine? gestures = null;

try
{
    hid = await HidPeripheral.CreateAsync(
        consumerControl: false,
        keyboard: false,
        log: message => Console.Error.WriteLine($"[IceScreenTouch] {message}"),
        cancellationToken: stop.Token);
    hid.StartAdvertising();
    await Task.Delay(TimeSpan.FromSeconds(1), stop.Token);

    var states = hid.GetServiceStates();
    if (!states.Any(state => state.IsAdvertising))
    {
        throw new InvalidOperationException(
            "IceScreenTouch HID service did not start advertising: " +
            string.Join(", ", states.Select(state => $"{state.Name}={state.Status}")));
    }

    gestures = new TouchGestureEngine(hid);
    WriteResponse(new { ok = true, eventName = "ready", subscribed = hid.IsSubscribed });
    Console.Error.WriteLine("[bridge] Ready. Read JSON commands from stdin; responses are JSON lines on stdout.");

    while (!stop.IsCancellationRequested)
    {
        string? line;
        try
        {
            line = await Console.In.ReadLineAsync(stop.Token);
        }
        catch (OperationCanceledException)
        {
            break;
        }

        if (line is null)
        {
            break;
        }

        try
        {
            using var document = JsonDocument.Parse(line);
            var root = document.RootElement;
            var command = root.GetProperty("command").GetString() ?? "";
            var point = ReadPoint(root);
            var picture = new RectD(0, 0, 1, 1);

            switch (command)
            {
                case "status":
                    WriteResponse(new
                    {
                        ok = true,
                        subscribed = hid.IsSubscribed,
                        subscribers = hid.SubscribedCount(HidConstants.TouchReportId),
                        clients = hid.Clients().Select(client => new { client.Name, client.Model })
                    });
                    break;

                case "down":
                    var pinch = root.TryGetProperty("pinch", out var pinchValue) && pinchValue.GetBoolean();
                    var result = await gestures.PressAsync(point, picture, pinch, stop.Token);
                    WriteResponse(new { ok = true, result = result.ToString(), subscribed = hid.IsSubscribed });
                    break;

                case "move":
                    await gestures.MoveAsync(point, picture, stop.Token);
                    WriteResponse(new { ok = true, subscribed = hid.IsSubscribed });
                    break;

                case "up":
                    await gestures.ReleaseAsync(point, picture, stop.Token);
                    WriteResponse(new { ok = true, subscribed = hid.IsSubscribed });
                    break;

                case "release":
                    await gestures.AbortAsync(stop.Token);
                    WriteResponse(new { ok = true, subscribed = hid.IsSubscribed });
                    break;

                case "rotation":
                    var degrees = root.GetProperty("degrees").GetInt32();
                    gestures.LandscapeRotation = degrees switch
                    {
                        90 => Rotation.R90,
                        270 => Rotation.R270,
                        _ => throw new ArgumentOutOfRangeException(nameof(degrees), "Landscape rotation must be 90 or 270.")
                    };
                    WriteResponse(new { ok = true, degrees });
                    break;

                case "quit":
                    await gestures.AbortAsync(stop.Token);
                    WriteResponse(new { ok = true });
                    stop.Cancel();
                    break;

                default:
                    throw new ArgumentException($"Unknown command: {command}");
            }
        }
        catch (Exception exception) when (exception is JsonException or InvalidOperationException or ArgumentException or KeyNotFoundException)
        {
            WriteResponse(new { ok = false, error = exception.Message });
        }
        catch (Exception exception)
        {
            Console.Error.WriteLine($"[bridge] Command failed: {exception}");
            WriteResponse(new { ok = false, error = exception.Message });
        }
    }
}
catch (OperationCanceledException)
{
}
catch (Exception exception)
{
    Console.Error.WriteLine($"[bridge] Fatal: {exception}");
    return 1;
}
finally
{
    if (gestures is not null)
    {
        try { await gestures.AbortAsync(CancellationToken.None); }
        catch (Exception exception) { Console.Error.WriteLine($"[bridge] Touch release failed: {exception.Message}"); }
    }

    if (hid is not null)
    {
        await hid.DisposeAsync();
    }
}

return 0;

static PointD ReadPoint(JsonElement root)
{
    var x = root.GetProperty("x").GetDouble();
    var y = root.GetProperty("y").GetDouble();
    if (!double.IsFinite(x) || !double.IsFinite(y))
    {
        throw new ArgumentException("Touch coordinates must be finite.");
    }

    // The bridge receives coordinates normalized to the actual video picture, not the whole window.
    return new PointD(Math.Clamp(x, 0, 0.999999), Math.Clamp(y, 0, 0.999999));
}

static void WriteResponse<T>(T value)
{
    Console.Out.WriteLine(JsonSerializer.Serialize(value));
    Console.Out.Flush();
}

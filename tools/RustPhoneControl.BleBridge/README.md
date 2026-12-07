# Rust Phone Control BLE Bridge

This small Windows process reuses the upstream IceScreenTouch BLE HID peripheral and
touch gesture engine. It deliberately does not publish a second HID implementation.

## Build

From the repository root, with the .NET 10 SDK installed:

```powershell
dotnet build .\tools\RustPhoneControl.BleBridge\RustPhoneControl.BleBridge.csproj -c Release
```

## Line protocol

The process reads one JSON object per line from stdin and writes one JSON response per
line to stdout. Diagnostic logs go to stderr.

Commands:

- `{"command":"status"}`
- `{"command":"down","x":0.5,"y":0.5,"pinch":false}`
- `{"command":"move","x":0.6,"y":0.5}`
- `{"command":"up","x":0.6,"y":0.5}`
- `{"command":"release"}`
- `{"command":"rotation","degrees":90}` (or 270)
- `{"command":"quit"}`

Coordinates are normalized to the displayed video picture (0..1), excluding letterbox
bars. The upstream gesture engine applies the verified portrait/landscape rotation,
minimum tap duration, move throttling, and safe finger release.

The BLE peripheral must be the only process publishing the HID service. Stop the
existing Rust BLE HID advertiser before starting this bridge.

IceScreenTouch is included as a pinned Git submodule under `vendor/IceScreenTouch`.
Its MIT license and copyright notices remain in that source tree.

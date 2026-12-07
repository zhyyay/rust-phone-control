# iPhoneMirror BLE HID bridge

Windows x64 .NET 10 process that compiles the pinned iPhoneMirror BLE HID service
into an isolated process and exposes JSON-lines commands to Rust.

Upstream: https://github.com/RayrenSX/iPhoneMirror  
Pinned revision: `6ad13174f6929eee828040ce3d5825bde5976780`  
License: GPL-3.0-only. Preserve upstream copyright and license notices.

The upstream service is internal to its WPF application, not a standalone
library. This project links the service and required support files, with small
localization/diagnostic adapters to avoid a WPF dependency.

Build on Windows with .NET 10:

```powershell
dotnet build tools/RustPhoneControl.BleBridge/RustPhoneControl.BleBridge.csproj -c Release
```

JSON-lines commands: `start`, `status`, `wait`, `mouse`, `keyboard`,
`release`, `stop`, `quit`. See Program.cs for the exact request fields.
Diagnostics are written to stderr; one JSON response is written per command.

The bridge owns the BLE HID advertiser. Stop the Rust BLE advertiser before
starting it. This stage is not yet connected to GPUI and has not been built or
validated with a physical iPhone.
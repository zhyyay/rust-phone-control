# iPhoneMirror AirPlay migration

Status: approved migration plan; direct Core API integration is the selected path.
ZenLink removal remains gated on real-device parity.

## Decision

Use the pinned iPhoneMirror wireless receiver as the sole primary AirPlay
implementation. Keep the existing GPUI application and BLE HID bridge. Use
iPhoneMirror's native D3D11 preview renderer for mirrored video, hosted in a
child HWND positioned by the GPUI preview layout. Do not run two AirPlay
receivers at the same time.

The project pins iPhoneMirror at `vendor/iPhoneMirror` revision
`6ad13174f6929eee828040ce3d5825bde5976780`.

## Verified upstream integration API

The pinned upstream revision exports a versioned C ABI from
`src/Core/include/iPhoneMirror/CoreApi.h`. The wireless path is exposed
directly; a custom Rust implementation of WirelessHost IPC v8 is not required.

The intended call sequence is:

1. Load `iPhoneMirror.Core.dll` and verify `im_api_version()` before calling
   any other API. Keep the library loaded for the full receiver/session life.
2. Call `im_initialize()`.
3. Call `im_wireless_receiver_start_with_port(receiver_name, host_path,
   width, height, frame_rate, raop_port)`. The Core API owns the WirelessHost
   process, its authenticated named-pipe connection, and its shutdown.
4. Poll `im_wireless_receiver_get_status` until the receiver is ready or a
   bounded startup deadline expires.
5. Enumerate connected AirPlay clients with `im_refresh_wireless_devices`.
6. For the selected client, call `im_wireless_session_create(device_id,
   CaptureOptions, SessionHandle*)`. This routes that client's decoded
   wireless video/audio into the normal iPhoneMirror session pipeline.
7. Create a dedicated native child HWND under the GPUI window and call
   `im_session_attach_preview(handle, hwnd)`. iPhoneMirror renders NV12
   directly through its native D3D11 renderer; GPUI owns layout and window
   placement, not a second video renderer for the same HWND.
8. On stop, detach the preview, stop/destroy the session, stop the wireless
   receiver, then call `im_shutdown()` only when no iPhoneMirror API object
   remains active. Unload the DLL last.

The C ABI also exposes session status, video/audio controls, latest-frame
copying, and explicit stop/destroy functions. Prefer native preview attachment
over copying full frames through Rust: it avoids an extra CPU copy and avoids
adding latency. The existing ZenLink VideoView HWND must not be reused while
its renderer is alive; introduce a backend-neutral child-window owner or
explicitly destroy the ZenLink view before attaching iPhoneMirror.

## Native runtime build

On Windows x64, initialize the pinned submodule and stage the native runtime
beside the debug executable:

```powershell
git submodule update --init vendor/iPhoneMirror
.\tools\build-iphonemirror-runtime.ps1
cargo check --all-targets
```

The staging script verifies the exact pinned revision, builds the Core DLL and
WirelessHost from source, and copies their runtime DLLs and license notices to
`target/debug`. It does not switch the application backend or claim a working
preview until the Rust/UI integration is complete.

## Rust integration boundary

Implementation progress (commits `261cd796`, `adbee49`, `57bb60e`, `15ba45b`, and the current preview-window commit): `src/airplay/iphonemirror.rs`
now contains the Windows-only dynamic C ABI wrapper. It checks API version 18,
loads the receiver/device/session/preview lifecycle exports, preserves the
`airplay://` wireless device identity, and has compile-time-independent ABI
size unit tests for `DeviceInfo`, `CaptureOptions`, and `CaptureStatus`.
The wrapper includes receiver readiness polling and session frame/status
queries. The native build/staging script is also present. Neither has yet been
compiled on the user's Windows machine or exercised against the native DLL.


The Windows-only dynamic C ABI wrapper uses the already-present
`libloading` dependency. It mirrors only the public ABI structs and function
signatures needed for receiver start/status, wireless device enumeration,
session create/status/attach/detach/stop/destroy, and shutdown. Unsafe FFI is
isolated in that module. The application still needs a serialized lifecycle
owner around this object. `src/video_renderer.rs` now also provides a separate
child-HWND owner with BLE input forwarding for the iPhoneMirror renderer; it
must be detached from the Core session before destruction.

The wrapper must:
- validate API version and every return code;
- use exact UTF-16 strings and ABI-compatible `repr(C)` structures;
- serialize process-global receiver/session lifecycle transitions;
- enforce one receiver and one selected wireless session;
- retain the DLL handle until every session and receiver has stopped;
- use bounded readiness polling and deterministic cleanup on partial startup;
- avoid calling `im_shutdown` while any API session remains alive;
- report upstream diagnostics without claiming that a device is paired or
  FairPlay-authorized unless upstream status actually establishes that fact.

The PowerShell staging script builds and packages `iPhoneMirror.Core.dll`,
`WirelessHost`, runtime dependencies, and available upstream license notices
from the pinned submodule. It still needs a successful Windows build run.
Preserve upstream notices and every third-party license/source obligation. Do
not hand-launch WirelessHost or reimplement its named-pipe protocol when the
Core API is available.

## Rendering and input

The native iPhoneMirror preview renderer owns the swap chain for its child
HWND. GPUI continues to size and position that child window. Keep the existing
BLE HID transport and pointer-coordinate mapping; verify mouse and keyboard
input after the preview HWND changes. Do not leave ZenLink and iPhoneMirror
renderers attached to the same HWND.

## ZenLink removal gate

Do not delete ZenLink in the initial integration. Keep its current runtime
only as a temporary selectable fallback until iPhoneMirror passes:

- clean Windows x64 build and packaging of Core DLL, WirelessHost, and runtime
  dependencies;
- iPhone 12 and iPhone 17 discover, connect, and mirror over Wi-Fi;
- FairPlay-protected mirroring succeeds where supported;
- stable video presentation without growing queues or unbounded latency;
- audio playback and mute/volume behavior work;
- stop, restart, disconnect, and application exit leave no receiver process;
- GPUI layout, mouse mapping, and BLE HID remain functional;
- only one AirPlay backend is active at a time.

After the gate passes, remove ZenLink Cargo dependencies, runtime startup,
ZenLink-specific video/audio adapters, submodule and vendored package copies,
resource-copy rules, and stale documentation in one reviewed change. Retain
independently authored protocol code only if it still has a tested consumer.

## Licensing

The repository and pinned iPhoneMirror source are GPL-3.0-only. The iPhoneMirror
runtime includes components with their own licenses. Keep the pinned revision,
copyright headers, GPL text, `THIRD_PARTY_NOTICES`, and all required source
manifests. Do not relabel third-party components as GPL or Apache when their
individual license differs.

## Current implementation status

This document records the selected integration design. The Rust C ABI wrapper is present but not yet Windows-compiled or wired into
the application lifecycle. Runtime packaging, preview child-window ownership,
application backend switch, and real-device validation are not yet implemented. ZenLink must not be removed until the parity gate passes.

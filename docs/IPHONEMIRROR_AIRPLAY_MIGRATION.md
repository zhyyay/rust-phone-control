# iPhoneMirror AirPlay migration

Status: approved migration plan; ZenLink removal is gated on real-device parity.

## Decision

Use the pinned iPhoneMirror wireless receiver as the primary AirPlay implementation.
Keep the existing GPUI application, native D3D11 preview surface, and the existing
Media Foundation renderer path where the frame contract allows it. Keep the
iPhoneMirror BLE HID bridge. Do not run two AirPlay receivers at the same time.

The project already pins iPhoneMirror at
`vendor/iPhoneMirror` revision
`6ad13174f6929eee828040ce3d5825bde5976780`. The upstream wireless path is
implemented by `iPhoneMirror.WirelessHost.exe`, which hosts the AirPlayServer
runtime and sends decoded I420 video and PCM audio over a versioned named-pipe
IPC protocol. The protocol currently declares IPC version 8 and a 392-byte
message header in `src/WirelessHost/IpcProtocol.h`.

## Integration boundary

1. Build and package the pinned `WirelessHost` and its runtime DLLs from the
   iPhoneMirror submodule; preserve upstream notices and all third-party
   license files.
2. Launch one WirelessHost child process from the Rust AirPlay lifecycle owner.
   Enforce a single receiver instance, bounded startup/shutdown, child-process
   cleanup, and authenticated named-pipe client identity.
3. Implement the IPC v8 framing contract in a dedicated Rust module. Validate
   magic, version, message type, dimensions, strides, plane sizes, payload
   limits, and arithmetic before allocating or copying.
4. Route I420 frames through a bounded low-latency handoff into the existing
   preview pipeline. Convert to NV12 only where required; do not add an
   unnecessary full-frame CPU conversion if the current D3D11 path can consume
   the source format efficiently.
5. Route PCM through a bounded audio queue to the existing WASAPI output.
6. Preserve GPUI preview interaction, BLE HID control, device status, logging,
   and reconnect/stop behavior.
7. Validate AirPlay pairing/FairPlay behavior, video, audio, reconnect, and
   shutdown on both iPhone 12 and iPhone 17.

## ZenLink removal gate

Do not delete ZenLink in the initial integration commit. Keep the current
ZenLink runtime as a temporary selectable fallback until the iPhoneMirror
receiver has passed all of the following:

- clean Windows x64 build and packaging of WirelessHost and runtime assets;
- iPhone 12 and iPhone 17 can discover, connect, and mirror over Wi-Fi;
- FairPlay-protected mirroring negotiation succeeds where supported;
- stable video presentation with no growing queue or unbounded latency;
- audio playback and mute/volume behavior work;
- stop, restart, device disconnect, and application exit leave no child process;
- GPUI input mapping and BLE HID remain functional;
- the application can run only one selected AirPlay backend at a time.

After the gate passes, remove ZenLink Cargo dependencies, its runtime startup,
the ZenLink-specific video/audio adapters, submodule and vendored package
copies, resource-copy rules, and stale documentation in one reviewed change.
Retain any independently authored protocol code only if it still has a tested,
explicit consumer.

## Licensing

The repository and the pinned iPhoneMirror source are GPL-3.0-only. The
WirelessHost runtime includes additional components with their own licenses.
Keep the pinned upstream revision, copyright headers, GPL text, and
THIRD_PARTY_NOTICES/source manifests. Do not relabel bundled third-party
components as GPL or Apache when their individual license differs. Release
packaging must include the corresponding source and notices required by the
applicable licenses.

## Current implementation status

This document records the approved architecture and migration gate only. It
does not claim that the Rust IPC client, process supervisor, or runtime
packaging has already been implemented or that ZenLink can yet be removed.

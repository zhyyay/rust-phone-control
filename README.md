# Rust Phone Control

A Windows-first Rust desktop application for wireless iPhone screen mirroring and BLE HID control. The desktop UI remains GPUI Kit; the default AirPlay/video runtime is based on the pinned ZenLink project.

## Current functionality

- GPUI Kit desktop application with an iPhone-style preview surface.
- Windows BLE GATT HID peripheral with mouse and keyboard report handling.
- BLE mouse/keyboard input forwarded from the embedded video preview to the iPhone.
- ZenLink legacy AirPlay receiver and bundled PlayFair runtime.
- ZenLink Media Foundation video decoding and D3D11 GPU presentation through `VideoView`.
- H.264 support; HEVC is advertised only when a compatible Media Foundation decoder is detected.
- Optional read-only iCTRL discovery client.

BLE HID input and AirPlay mirroring are independent wireless connections. AssistiveTouch pointer control is not native touchscreen injection, and relative mouse movement is not precise absolute-coordinate control.

## Default AirPlay and video architecture

The normal AirPlay Start action uses the ZenLink Git submodule pinned at
`b41ecb04bce27e784c180ca2ad725c948b9b8926`:

1. `zenlink-airplay` handles receiver discovery, RTSP, pairing, and mirror transport.
2. ZenLink's bundled `playfair.dll` provides the legacy FairPlay runtime.
3. Compressed H.264/HEVC access units enter a ZenLink `VideoSource`.
4. `zenlink-video` owns Media Foundation decoding, its GPU texture queue, D3D11 Video Processor, and frame presentation.
5. ZenLink `VideoView` is embedded as a native child window positioned by the existing GPUI preview layout.
6. The existing BLE HID input forwarding remains attached to that preview window.

The default path no longer initializes the project's previous Media Foundation decoder, decoded-frame mailbox, or D3D11 frame uploader. Those older modules remain in the repository during migration cleanup but are not the active ZenLink video path.

## AirPlay limitations and validation

- This is ZenLink's legacy AirPlay screen-mirroring implementation. It is not an Apple-authorized AirPlay 2 SAP SDK and must not be described as universal AirPlay 2 support.
- HEVC is enabled only when ZenLink detects a compatible Media Foundation decoder on the host.
- AAC-ELD AirPlay audio playback is not integrated in this build.
- Wireless iPhone validation is still pending. A successful discovery, pairing, RTSP exchange, or video stream negotiation does not prove that decoded frames are visible or that BLE control works end to end.
- The project remains GPL-3.0-only. ZenLink's GPL-3.0-only code and PlayFair runtime retain their upstream copyright and license notices; this integration does not relicense upstream files.

See [Third-party Notices](THIRD_PARTY_NOTICES.md), [FairPlay SAP Provider Integration](docs/FAIRPLAY_SAP_PROVIDER.md), and [Licensing Audit](docs/LICENSING_AUDIT.md) for provenance and remaining review requirements.

## Optional external receiver bridge

The Windows app retains an optional external receiver bridge that can ingest H.264 RTP output through a loopback-only endpoint. It is not the default AirPlay Start path. An external program must independently provide legal AirPlay receiver support and its own pairing/FairPlay authorization; this app does not bypass or replace those requirements. See [External Receiver Integration](docs/EXTERNAL_RECEIVER_INTEGRATION.md) for the process, RTP, configuration, and qualification contract.

## Project layout

- `src/input/`: platform-independent input events and BLE HID implementation.
- `src/platform/windows/`: Windows-specific APIs, including DPAPI.
- `src/airplay/`: receiver integration, discovery, pairing, persistence, and video-source bridge.
- `src/ictrl/`: optional read-only iCTRL discovery client.
- `src/app.rs`: GPUI desktop interface and ZenLink VideoView host.
- `vendor/zenlink`: pinned ZenLink submodule.

## Build and test

Run from Windows PowerShell with the MSVC toolchain installed:

```powershell
git submodule update --init --recursive
cargo fmt --all -- --check
cargo check --all-targets
cargo test --all-targets
cargo run --bin phone-desktop
```

The BLE diagnostic utility can be run separately:

```powershell
cargo run --bin ble-probe
```

The optional iCTRL discovery utility is read-only:

```powershell
cargo run --bin ictrl-probe -- http://PHONE-IP:8200
```

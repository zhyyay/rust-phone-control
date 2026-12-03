# Rust Phone Control

A Windows-first Rust desktop application for iPhone control experiments, BLE HID input, and AirPlay receiver development.

## Current functionality

- GPUI Kit desktop application and structured logging.
- Windows BLE GATT HID peripheral with mouse and keyboard report handling.
- Desktop controls for starting/stopping BLE advertising and sending relative mouse movement, clicks, scrolling, and sample ASCII text.
- Built-in AirPlay control-plane prototype with mDNS discovery, RTSP/HTTP parsing, plist responses, Pair-Setup (SRP and encrypted identity exchange), and Pair-Verify.
- DPAPI-protected Windows storage for the AirPlay accessory identity and paired-controller registry.
- Optional read-only iCTRL discovery client.

BLE HID input and AirPlay video are independent connections. AssistiveTouch pointer control is not native touchscreen injection, and relative mouse movement is not precise absolute-coordinate control.

## Optional external receiver bridge

The Windows app can launch a separately installed AirPlay receiver and ingest its H.264 RTP output through a loopback-only endpoint for decoding and preview. The external program must independently provide legal AirPlay screen-mirroring receiver support and its own pairing/FairPlay authorization; this app does not bypass or replace those requirements. No external backend is currently bundled or certified. See [External Receiver Integration](docs/EXTERNAL_RECEIVER_INTEGRATION.md) for the process, RTP, configuration, and qualification contract.

## Media recovery behavior

- Decoder/MFT failures trigger a bounded Media Foundation rebuild using the accepted SPS/PPS.
- Recoverable AVC framing and decoder failures do not discard a still-synchronized stream cipher.
- Cryptographic failures remain fail-closed because CTR state may be unusable.

## AirPlay status and limitations

The built-in receiver now has mDNS discovery, RTSP request framing, Pair-Setup / Pair-Verify handling, controller approval, FairPlay message framing and a provider integration boundary, stream SETUP validation, bounded screen-mirroring TCP reception, H.264 access-unit parsing, a Windows Media Foundation decoder path, and a D3D11/GPUI frame presentation path.

**End-to-end wireless mirroring is not yet verified.** The legacy GPL/LGPL PlayFair provider and its native build path have been removed from this branch. No production FairPlay SAP provider is currently configured; the built-in receiver must fail closed at the FairPlay stage. A bound media port, RTSP RECORD response, or initialized decoder is not evidence of a visible mirror; acceptance requires real decoded frames reaching the preview.

The built-in FairPlay provider interface and its security, lifecycle, and real-device acceptance requirements are documented in [FairPlay SAP Provider Integration](docs/FAIRPLAY_SAP_PROVIDER.md). A fake/test provider is not production support; an independently authorized provider is still required.

The receiver status distinguishes the actual pipeline milestones: discovery/listening → RTSP client → Pair-Verify → FairPlay provider availability/authentication → stream SETUP/key resolution/listener → RECORD → media TCP peer connected → first ordered media packet → first decoded frame → first desktop-presented frame. RECORD and stream-level SETUP may arrive in either order; the state machine preserves that ordering. A disconnected media TCP peer returns the status to listener-ready so a reconnect is visible.

The SRP implementation currently uses num-bigint modular exponentiation, which is variable-time. It is a development implementation and must not be treated as production-grade cryptography until secret-exponent operations are replaced with a reviewed constant-time implementation and the protocol is independently audited.

The legacy GPL/LGPL FairPlay sources are no longer built or linked. The repository still declares GPL-3.0-only in its root license metadata and has not yet been relicensed as Apache-2.0. New dependencies and all retained source provenance must be audited before any Apache-2.0 claim.

## Project layout

- src/input/: platform-independent input events and BLE HID implementation.
- src/platform/windows/: Windows-specific APIs, including DPAPI.
- src/airplay/: discovery, RTSP, plist, TLV8, pairing, persistence, and SRP modules.
- src/ictrl/: optional read-only iCTRL discovery client.
- src/app.rs: GPUI desktop interface.

## Build and test

Run from Windows PowerShell with the MSVC toolchain installed:

```powershell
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

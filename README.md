# 投屏 MirrorDesk

![MirrorDesk logo](assets/mirrordesk-logo-v4.png)

Windows-first Rust desktop application for iPhone screen mirroring and control. The desktop interface is built with GPUI Kit.

## Active application path

- **Desktop UI:** GPUI Kit in `src/app.rs`.
- **Wireless mirroring:** pinned iPhoneMirror Core, loaded through its version-checked C ABI in `src/airplay/iphonemirror.rs`.
- **Native preview:** iPhoneMirror-owned D3D11 preview surface hosted by the GPUI window.
- **Input:** Windows BLE HID mouse and keyboard, with device binding and input forwarding.
- **Screenshots:** native Windows capture of the iPhoneMirror preview.
- **OCR:** RapidOCR PP-OCRv6 Tiny with DirectML preferred and CPU fallback.

The normal desktop Start action calls `airplay::start()`, which starts iPhoneMirror. It does not start the legacy in-tree AirPlay receiver or the old ZenLink video pipeline.

## Source layout

- `src/main.rs`, `src/app.rs`: application startup and GPUI interface.
- `src/airplay/iphonemirror.rs`: iPhoneMirror Core runtime and wireless-session bindings.
- `src/airplay.rs`: AirPlay orchestration plus legacy protocol/provider and external-receiver compatibility code. This file still contains historical paths under cleanup review; do not assume every module declared here is part of the active mirroring path.
- `src/input/`: BLE HID, input reports, pairing and trust handling.
- `src/ocr.rs`: resident RapidOCR engine and inference timing.
- `src/video_renderer.rs`: Windows preview-window ownership, input forwarding, screenshot and OCR capture helpers; legacy renderer code is still under review.
- `src/platform/windows/`: Windows platform services.
- `tools/build-iphonemirror-runtime.ps1`: builds/stages the pinned iPhoneMirror runtime.
- `tools/RustPhoneControl.BleBridge/`: Windows BLE HID bridge support.
- `vendor/iPhoneMirror/`: pinned iPhoneMirror upstream source.

## Build and run

Run in Windows PowerShell with the MSVC toolchain and required Windows SDK installed:

```powershell
git submodule update --init --recursive
cargo fmt --all -- --check
cargo check --bin phone-desktop
cargo run
```

Build the optimized application:

```powershell
cargo run --release
```

Build the pinned iPhoneMirror native runtime when its staged binaries are missing:

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\build-iphonemirror-runtime.ps1
```

Optional diagnostic programs:

```powershell
cargo run --bin ble-probe
cargo run --bin ictrl-probe -- http://PHONE-IP:8200
```

## Cleanup policy

The desktop connection path is intentionally limited to AirPlay mirroring through iPhoneMirror Core and BLE HID input. USB device discovery, USB setup UI and Wi-Fi RemotePairing touchscreen control have been removed. Screenshot, OCR and BLE device binding remain part of the active application.

## Licensing

The project is GPL-3.0-only. Preserve the license and notices for all bundled third-party code. See `THIRD_PARTY_NOTICES.md` and the licensing audit documents.

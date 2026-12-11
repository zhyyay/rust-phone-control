# Third-party notices

## Removed legacy FairPlay components

The repository previously contained UxPlay PlayFair source licensed under
GPL-3.0-only and a ShairPlay FairPlay wrapper / fixed M2 response records
licensed under LGPL-2.1-or-later. Their provenance and upstream references
were recorded in earlier revisions of this file.

Those implementation sources, the Rust wrapper, and the native build script
were removed from `feature/phase1-foundation` in commit
`a77ba8125641be2a3fcaf5fc205737c2aea8c5bd`. The Rust module and `cc`
build dependency were detached in the preceding commits. They are no longer
compiled or linked by this branch. The license texts remain in `LICENSES/`
as historical attribution records; their presence is not a claim that the
removed implementation remains part of the application.

## Existing license metadata

The root `LICENSE` and `Cargo.toml` still declare GPL-3.0-only at this point.
The repository has **not** yet been relicensed as Apache-2.0. The Apache-2.0
text in `LICENSES/Apache-2.0.txt` applies only where the relevant files were
originally offered under that license; it does not automatically relicense
the whole repository.

## UI framework dependency: GPUI Kit 0.10.0

The locked `gpui-kit 0.10.0` dependency (crates.io checksum
`228cc61c0a71c4908af2e903807a81d2deabc03ec0be7f22189d43cf552af098`)
comes from [longbridge/gpui-kit](https://github.com/longbridge/gpui-kit),
upstream tag `v0.10.0`. The `gpui-kit`, `gpui-base`,
`gpui-component`, `gpui-kit-assets`, and
`gpui-component-macros` manifests at that tag declare Apache-2.0, and the
upstream `LICENSE-APACHE` is retained in that repository. This notice is
limited to those GPUI Kit packages; pinned `gpui-pre-*` snapshots and
bundled asset provenance remain subject to the transitive dependency and
asset review. This dependency license does not change the root project's
GPL-3.0-only status.

## GPUI / Zed snapshot crates

The locked `gpui-pre-*` packages are snapshots of Zed source revision
`d2a4fb6`. The upstream Zed tree carries `LICENSE-APACHE`, and inspected
GPUI core/platform/backend manifests declare Apache-2.0. Zed's snapshot
publishing process documents preserving the upstream Apache license and
copyright notices. The exact snapshot revision and package versions are
recorded in `Cargo.lock`; this notice does not replace review of the
remaining transitive dependencies or bundled assets.

The separately published `gpui-pre-reqwest 0.12.15` is derived from
`zed-industries/request` revision `c156624` and declares dual
`MIT OR Apache-2.0` licensing. It is not part of the Zed GPUI snapshot
family.

## Vendored mDNS dependency: mdns-sd 0.21.7

The project vendors `mdns-sd` from [keepsimple1/mdns-sd](https://github.com/keepsimple1/mdns-sd), upstream tag `v0.21.7` (commit `75eee06533dc0b4b4251cff4de222564595c4009`). The upstream package declares `Apache-2.0 OR MIT`; both upstream license texts are retained in `vendor/mdns-sd/LICENSE-APACHE` and `vendor/mdns-sd/LICENSE-MIT`.

A byte-level comparison against that upstream tag found 7 of 10 vendored files unchanged. Local changes are limited to the package description in `vendor/mdns-sd/Cargo.toml` and QU-bit unicast handling in `vendor/mdns-sd/src/dns_parser.rs` and `vendor/mdns-sd/src/service_daemon.rs`. The QU patch history is recorded in project commits `95f9148`, `2773350`, `4041fe4`, and `4dac7b6`. These local changes must remain distinguishable from upstream code in future updates.

This notice covers the vendored crate only; it is not a complete inventory of the root project's dependency graph or a relicensing statement.

## ZenLink AirPlay receiver integration

The project pins [zenvyzenshiro/zenlink](https://github.com/zenvyzenshiro/zenlink)
as a Git submodule at commit `b41ecb04bce27e784c180ca2ad725c948b9b8926`.
The reused `zenlink-airplay`, `zenlink-core`, `zenlink-video`, and
`zenlink-audio` crates, together with the bundled
`resources/windows/native/playfair` implementation, are GPL-3.0-only at the
pinned revision. Their original license and copyright notices remain in the
submodule. The root project is GPL-3.0-only; this integration does not
relicense upstream files.

The bundled `resources/windows/native/zlaac/zlaac.dll` provides AAC-ELD
decoding. It contains statically linked FFmpeg 9.0.2 AAC decoding,
`libswresample`, and `libavutil`, under LGPL-2.1-or-later according to
`ZenshiroDev/docs/THIRD_PARTY.md`. The Windows draft package includes the
DLL and `LICENSES/LGPL-2.1-or-later.txt`; preserve the upstream FFmpeg source
reference and build details from the ZenLink notice when redistributing.

The ZenLink receiver implements legacy AirPlay 1-style pair-verify/FairPlay
and screen-mirroring streams. It is not an Apple-authorized AirPlay 2 SAP SDK
and must not be described as universal AirPlay 2 support. The desktop's normal
AirPlay Start action runs the pinned ZenLink receiver; compressed H.264/HEVC
access units feed ZenLink's Media Foundation decoder and D3D11 `VideoView`.
HEVC is advertised only when a compatible Media Foundation decoder is detected.
AAC-ELD access units now feed ZenLink's zlaac FFmpeg decoder and WASAPI jitter-buffered output. Physical iPhone audio validation is still
pending; a successful pairing or RTSP exchange is not proof of decoded video
output.

See `docs/FAIRPLAY_PROVIDER_INTEGRATION.md` and
`docs/LICENSING_AUDIT.md` for the existing provider boundary and remaining work.


## GPUI Kit bundled Lucide icons

The application registers `gpui_kit::assets::Assets` in `src/main.rs`, so the default icon bundle from the locked `gpui-kit-assets 0.10.0` package is part of the application asset path. The crate's Rust package manifest declares Apache-2.0, but its bundled SVG icon artwork has separate upstream terms: Lucide icons are under ISC, and the Feather-derived subset identified in `LICENSES/GPUI-KIT-LUCIDE.txt` is under MIT. The upstream license notice is reproduced in that file from GPUI Kit tag `v0.10.0` (`crates/assets/LICENSE-LUCIDE`). Preserve it in distributions that include the bundled icons. This notice does not claim that every icon in the full catalog is embedded; GPUI Kit's default `Assets` source uses its default icon list.


## OCR engine: RapidOCR-rs

The OCR implementation uses [White-NX/rapidocr-rs](https://github.com/White-NX/rapidocr-rs),
pinned to commit `5c734148f4d3521ef8cfcf6d67c2a05bdd82e6cd`. The
`rapidocr-core` crate declares Apache-2.0, which is included in the repository's
Cargo license allow-list. The application uses PP-OCRv6 Tiny with ONNX Runtime,
preferring DirectML on Windows and falling back to CPU if DirectML initialization
or inference fails.

The ONNX model weights and recognition dictionary are downloaded on first use
to `%LOCALAPPDATA%\\RustPhoneControl\\models` and verified against the
upstream checksums registered by RapidOCR-rs. Model assets are separate from
the Rust crate; retain their upstream notices and verify their redistribution
terms before bundling or redistributing them.

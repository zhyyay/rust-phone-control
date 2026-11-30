# Licensing and provenance audit

**Audit scope:** current `feature/phase1-foundation` tree and Windows receiver build path.

## Completed removal

The legacy FairPlay copyleft implementation has been detached from the application build and removed from this branch:

- Removed `build.rs`, which compiled the vendored UxPlay PlayFair C sources into `playfair_compat`.
- Removed the `cc` build dependency from `Cargo.toml`.
- Removed `mod playfair` and the public `PlayFairProvider` export from `src/airplay.rs`.
- Deleted `src/airplay/playfair.rs`, including the LGPL-derived fixed M2 response records and wrapper.
- Deleted the vendored `vendor/uxplay/lib/**` GPL/LGPL implementation files.
- Kept historical license texts and provenance notes for attribution; these are not linked implementation code.

The removal commit is `a77ba8125641be2a3fcaf5fc205737c2aea8c5bd`; preceding commits removed the native build entry point and Rust wrapper.

## Remaining license blockers

The application is **not Apache-2.0-only** yet:

| Location | Current state | Required action |
|---|---|---|
| `Cargo.toml` | Still declares `GPL-3.0-only` | Do not change until ownership, dependencies, and all retained source provenance are audited |
| Root `LICENSE` | Still contains GPL-3.0 text | Replace only after the project-wide relicensing decision is supported |
| `vendor/mdns-sd` | Based on upstream `keepsimple1/mdns-sd` v0.21.7 (tag commit `75eee06533dc0b4b4251cff4de222564595c4009`), declared `Apache-2.0 OR MIT`. A tree comparison found 7 of 10 vendored files byte-identical; the other 3 are local changes: manifest description plus QU-bit handling in `src/dns_parser.rs` and `src/service_daemon.rs`. | Preserve upstream notices and document local patches. The local QU changes were introduced in commits `95f9148`, `2773350`, `4041fe4`, and `4dac7b6`; review them as project changes, not upstream code. |
| Other retained source and assets | Not yet exhaustively provenance-reviewed | Complete file-by-file ownership and third-party license inventory |
| `THIRD_PARTY_NOTICES.md` | Updated to record removed components and current metadata | Keep synchronized with actual tree and dependency graph |

## Verified direct UI framework dependency

The locked direct dependency `gpui-kit 0.10.0` resolves from crates.io with checksum `228cc61c0a71c4908af2e903807a81d2deabc03ec0be7f22189d43cf552af098`. Its upstream source is `longbridge/gpui-kit`, tag `v0.10.0`. At that exact tag, the `gpui-kit`, `gpui-base`, `gpui-component`, `gpui-kit-assets`, and `gpui-component-macros` package manifests declare `Apache-2.0`; the upstream repository retains `LICENSE-APACHE`. The dependency is therefore compatible with the intended permissive dependency direction at the package level.

This finding applies only to GPUI Kit's identified packages. GPUI Kit pins the underlying `gpui-pre-*` snapshot crates separately; their upstream source and notices, as well as bundled icon/font and other asset provenance, remain part of the broader transitive-source and asset audit. It does not alter the root package's GPL-3.0-only metadata or establish that the whole application can be relicensed.

## GPUI / Zed snapshot dependency family

The locked `gpui-pre-*` family is a published snapshot of Zed source revision
`d2a4fb6` (the release description on docs.rs identifies this revision).
The corresponding upstream Zed tree contains `LICENSE-APACHE`; inspected
manifests for the core GPUI, platform, Windows, WGPU, Apple, iOS, Linux, Web,
utility, and macro crates declare `Apache-2.0`. The Zed snapshot publishing
process documents that it preserves Zed's license, copyright notices, and
`LICENSE-APACHE`, and rejects a selected crate that is not Apache-2.0.
This establishes the provenance and declared license for the GPUI snapshot
family used here; it is not a substitute for reviewing every transitive
crate and embedded asset independently.

The separate `gpui-pre-reqwest 0.12.15` lock entry is a snapshot of
`zed-industries/request` revision `c156624`, not a member of the Zed GPUI
snapshot family. Its published license declaration is `MIT OR Apache-2.0`.
Its transitive dependencies remain governed by the lockfile and the
`cargo-deny` policy.

## Vendored mDNS provenance

The vendored `vendor/mdns-sd` crate identifies itself as version `0.21.7`, upstream repository `https://github.com/keepsimple1/mdns-sd`, and license `Apache-2.0 OR MIT`. Its `LICENSE-APACHE` and `LICENSE-MIT` files are retained. A byte-level comparison against upstream tag `v0.21.7` (commit `75eee06533dc0b4b4251cff4de222564595c4009`) found 7 of 10 vendored files identical. The local differences are:

- `Cargo.toml`: description changed to mention QU unicast response support; package identity, version, dependencies, and license expression remain aligned with upstream.
- `src/dns_parser.rs`: adds a question-specific accessor for the DNS QU bit.
- `src/service_daemon.rs`: sends QU-requested responses by unicast while preserving the distinct legacy-unicast behavior and avoids multicast-interface setup for unicast replies.

The QU-related source changes are recorded in project commits `95f9148`, `2773350`, `4041fe4`, and `4dac7b6`. This establishes the visible source baseline and patch history, but does not complete the audit of all direct/transitive dependencies, application files, or assets.

## Current FairPlay behavior

The old PlayFair provider is no longer available or compiled. The built-in receiver has no production FairPlay SAP provider configured and must fail closed. It must not accept M3, send a fabricated M4, or derive stream keys without an authorized provider that authenticates the exchange.

The receiver's FPLY parser and `FairPlaySapProvider` interface are protocol framing / integration code, not a FairPlay cryptographic implementation. A successful Pair-Verify exchange, RTSP response, stream SETUP, or media listener does not prove secure mirroring.

## Clean-room / authorized provider requirements

1. Obtain an authorized protocol specification, vendor SDK, or test-vector source whose terms permit implementation and distribution.
2. Keep implementation notes limited to independently derived protocol requirements; do not translate, port, or mechanically rewrite GPL/LGPL source or fixed data.
3. Implement M1/M2/M3/M4 and stream-key resolution with per-RTSP-session state and explicit M3 authentication.
4. Add positive and negative tests from authorized vectors, including tampered M3, replay, cross-session replay, unsupported modes, and teardown cleanup.
5. Verify no copyleft implementation source or build linkage remains in the shipped tree.
6. Complete the repository-wide provenance and dependency audit before changing package metadata or claiming Apache-2.0 distribution.

## Current decision

The specific vendored GPL/LGPL FairPlay implementation has been removed from this branch's build and source tree. This is meaningful progress, but it does **not** by itself make the whole project Apache-2.0. No root license metadata has been changed.

## Automated dependency checks

The repository now includes a Windows-targeted `cargo-deny` policy in `deny.toml` and a dedicated GitHub Actions workflow at `.github/workflows/license-audit.yml`. The graph is evaluated for `x86_64-pc-windows-msvc` with all features. Unknown/unlicensed dependency expressions and unapproved source registries are denied. The policy includes narrow package-specific exceptions for the root workspace's existing `GPL-3.0-only` declaration and `webpki-roots`' `CDLA-Permissive-2.0` CA-root data; it also explicitly allows `0BSD`. These exceptions do not relicense the root project or classify the data license as an ordinary software license. This is intentional while the root package remains GPL-3.0-only.

The automated check is an inventory and policy gate, not a legal opinion or a substitute for reviewing source files, embedded assets, vendored patches, build scripts, and license-text/metadata consistency. In particular, cargo-deny relies primarily on crate metadata and recognized license files and cannot prove that a package's declared metadata fully describes all code it contains. Review every warning and exception before any relicensing decision.


## Bundled UI icon artwork

The application entry point explicitly registers `gpui_kit::assets::Assets` via `application().with_assets(assets::Assets)`. The locked GPUI Kit asset package is `gpui-kit-assets 0.10.0` (upstream tag `v0.10.0`). Although its Rust package manifest declares Apache-2.0, the bundled Lucide SVG artwork has separate asset terms: ISC for Lucide icons and MIT for the listed Feather-derived subset. The exact upstream attribution and license text from `crates/assets/LICENSE-LUCIDE` is retained as `LICENSES/GPUI-KIT-LUCIDE.txt`. GPUI Kit documents that the default `Assets` source contains the original default component icon set, rather than the complete catalog. This asset-specific notice supplements the crate-level cargo-deny metadata check.

The repository tree contains no application-owned raster/vector image, font, audio, or video files at the audited revision. This finding is limited to files tracked in this repository; dependency-provided resources must be audited separately, as done here for the registered GPUI Kit icon bundle. It does not establish project-wide Apache-2.0 eligibility or change the root GPL-3.0-only declaration.


## Dependency gate coverage

The license workflow runs `cargo-deny` with `--all-features` on every push to `main` / `feature/**` and every pull request targeting `main`; it no longer filters out source, asset, documentation, or workflow-only changes. The command is the full `cargo deny check`, so the configured advisory, bans, license, and source checks all execute rather than only the license and source subsets.

A lockfile inventory at the audited revision contained 841 package entries: 839 crates.io registry packages and two path packages (`rust-phone-control` and vendored `mdns-sd`), with no Git-sourced packages. The lockfile contains multiple versions of 84 crate names. The current policy reports duplicate versions as warnings, not errors; this is a maintenance signal, not a license violation. Avoid mass-upgrading or deduplicating transitive crates without checking the Windows build and GPUI snapshot compatibility.

The cargo-deny graph is intentionally scoped to `x86_64-pc-windows-msvc`, matching the current Windows-first release target. It is not a complete cross-platform audit. The tool checks dependency metadata and advisory/source databases; it does not replace source-level provenance review, embedded-asset review, or legal advice.


## Security advisory review: curve25519-dalek AVX-512 backend

The full `cargo deny check` exposed `RUSTSEC-2026-0620` for the locked `curve25519-dalek 4.1.3`. The dependency is introduced by both direct cryptographic dependencies, `ed25519-dalek 2.2.0` and `x25519-dalek 2.0.1`. The advisory is specifically about incorrect scalar-multiplication results in the AVX-512 backend; it states that the serial, fiat, and AVX2 backends are unaffected, and that the vulnerable backend for 4.0.0–4.1.3 requires nightly compilation plus an AVX-512-capable CPU. The advisory also identifies x-only multiplication used by `x25519-dalek` as unaffected.

The current dependency constraints (`ed25519-dalek 2.x` and `x25519-dalek 2.x`) both require `curve25519-dalek ^4`, so the fixed `curve25519-dalek 5.1.0` is not a compatible drop-in update. The repository now pins the Rust toolchain to the stable channel in `rust-toolchain.toml`, matching CI's stable toolchain and preventing the nightly-only AVX-512 backend for this locked 4.1.3 release. The advisory is narrowly ignored in `deny.toml` with an explicit rationale and expiry of 2026-12-31; it is not treated as permanently resolved. Reassess as soon as compatible upstream Dalek releases become available, and do not add nightly builds, AVX-512 backend cfg flags, or `-C target-cpu=native` to this project while this mitigation is in place.

This is a scoped build-configuration mitigation, not a claim that the affected crate version is patched. Production cryptographic use still requires an independent review of the Pair-Setup / Pair-Verify implementation and its variable-time SRP path.

## Duplicate-version review notes

The lockfile currently contains 84 crate names with more than one version. The versions are pulled in by distinct framework and application dependency lines, including the separately versioned GPUI Kit / Zed snapshot stack. Examples include `rand 0.8` from application dependencies versus `rand 0.9` in the Zed snapshot family, and the `sha2 0.10` family used by the current Dalek 2.x cryptographic stack versus newer digest-family versions used elsewhere. These duplicates are not by themselves security defects. Avoid blanket unification; review each graph path and update only when the owning upstream dependency supports a compatible version. The duplicate warnings remain visible to cargo-deny.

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

## Current FairPlay status

The built-in receiver has no production FairPlay SAP provider configured and
fails closed when the FairPlay exchange is attempted. Do not add copied
FairPlay code, fixed M2 records, replayed M4 responses, or unlicensed
dependencies. A successful Pair-Verify exchange, RTSP response, or media
listener is not proof of secure mirroring.

See `docs/FAIRPLAY_PROVIDER_INTEGRATION.md` and
`docs/LICENSING_AUDIT.md` for the provider boundary and remaining work.

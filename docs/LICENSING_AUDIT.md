# Licensing and provenance audit

**Audit scope:** current `feature/phase1-foundation` tree, especially the build path for the Windows desktop receiver.

## Current blockers

The application is **not Apache-2.0-only** in its current form. Do not change the package license metadata or describe distributable binaries as Apache-2.0 until the blockers below have been removed or replaced with independently licensed, provenance-verified implementations.

| Location | Observed role | Provenance / license recorded in repository | Required action |
|---|---|---|---|
| `build.rs` | Compiles the native `playfair_compat` static library into the Rust package | Pulls source from `vendor/uxplay/lib/playfair` | Remove this compile/link path only when a legitimate replacement or disabled-provider build is in place |
| `vendor/uxplay/lib/playfair/**` | PlayFair transform and C bridge | Adjacent `LICENSE.md` and `THIRD_PARTY_NOTICES.md` identify GPL-3.0-only | Exclude from any Apache-only distribution; do not port/copy implementation into Rust |
| `src/airplay/playfair.rs` | Rust provider wrapper calls `rust_phone_playfair_unwrap`; embeds four fixed M2 response records | File comments and notices identify M2 records as reproduced from UxPlay's LGPL-2.1-or-later `fairplay_playfair.c` | Replace with an authorized provider or a genuinely clean-room implementation based on authorized specifications; remove copied records |
| `vendor/uxplay/lib/fairplay_playfair.c` | Legacy FairPlay wrapper and M2 response records | Source header states LGPL-2.1-or-later | Do not compile or reproduce this source in an Apache-only build |
| `Cargo.toml` | Declares package license | Currently `GPL-3.0-only` | Keep truthful until all shipped components and dependencies are audited and the distribution model is decided |
| `THIRD_PARTY_NOTICES.md` | Records copyleft material and combined-app status | Explicitly states combined application is GPL-3.0-only | Update only after actual removal/replacement, not as a cosmetic license change |

## Important implementation limitation

The current legacy provider's `finish` method copies the final 20 bytes of M3 into its M4 acknowledgement; it does not independently authenticate the SAP response. Its stream-key unwrap calls the GPL C bridge. This behavior is explicitly documented in source and notices. A successful RTSP response or SETUP is not proof of authenticated FairPlay or successful secure mirroring.

The separate provider integration document describes a fail-closed provider boundary and acceptance gates. Preserve that boundary: do not invent M2/M4 values, replay fixed challenges, or treat unauthenticated M3 as valid.

## Clean-room replacement requirements

1. Identify an authorized protocol specification, vendor SDK, or test-vector source whose terms permit this implementation and distribution.
2. Keep implementation notes limited to independently derived protocol requirements; do not translate, port, or mechanically rewrite GPL/LGPL source or its fixed data.
3. Implement M1/M2/M3/M4 and stream-key resolution with per-RTSP-session state and explicit M3 authentication.
4. Add positive and negative tests from authorized vectors, including tampered M3, replay, cross-session replay, unsupported modes, and teardown cleanup.
5. Remove the C compilation path, copied data, and vendor source from the shipped tree; verify the dependency/build graph and notices.
6. Only then reassess `Cargo.toml`, the root license file, README claims, and binary distribution obligations.

## Current decision

No GPL/LGPL source has been copied into a new implementation in this audit. No license metadata was changed. Until the FairPlay dependency is legitimately replaced, the application remains blocked from the user's Apache-2.0-only distribution goal.

# FairPlay SAP Provider Integration Gate

Status: blocked on an independently authorized Windows SDK and its vendor ABI documentation.

## Verified repository state

The current `feature/phase1-foundation` branch contains the protocol boundary and lifecycle scaffolding:

- `src/airplay/fairplay.rs` defines `FairPlaySapProvider`, `FairPlayKeyUnwrapper`, `FairPlayProviderBackend`, and `FairPlayProviderRuntime`.
- A provider must process M1/M2 in `begin()`, authenticate the complete M3 in `finish()`, and provide the actual stream-key path. The default resolver requires a `FairPlayKeyUnwrapper`; a provider-specific `resolve_stream_keys()` implementation is also possible if it authenticates the ekey and returns the negotiated AES material.
- `FairPlayProviderRuntime` validates provider readiness before the server starts and owns backend lifetime.
- `src/airplay/fairplay_sdk.rs` currently provides safe DLL loading, export-presence checks, module lifetime guards, output-buffer validation, status mapping, and SDK descriptor/capability validation. It deliberately does not guess or call undocumented native function signatures.
- `src/airplay.rs` currently starts the built-in receiver with `ControlServer::start()` when no provider is supplied. This is the fail-closed path observed in the local log.

## Why the iPhone test stops

The local trace shows successful TCP acceptance and Pair-Verify, followed by `POST /fp-setup` and a 503 response because no provider is configured. Video mailbox counters remain zero because the sender never advances into media setup and video delivery.

This is not evidence of a D3D11 or H.264 decoder failure. Those components initialized successfully in the supplied trace.

## Required inputs before implementing a production adapter

Obtain all of the following from the SDK vendor or an explicitly authorized provider:

1. Written authorization and license terms covering use as an AirPlay receiver on Windows.
2. The exact Windows x64 SDK binary/package and its version.
3. Official ABI documentation for initialization, shutdown, authorization/license status, M1/M2 challenge, M3 authentication, ekey authentication/unwrapping, and stream-key resolution.
4. Exact exported symbol names, calling conventions, parameter/return types, buffer ownership rules, thread-safety requirements, and error/status definitions.
5. Vendor test vectors or a supported conformance test procedure that does not expose production secrets.

Do not infer ABI signatures from export names, reverse engineer undocumented entry points, fabricate challenge/key material, skip M3 or ekey authentication, or use a test provider in the production path.

## Implementation sequence once the authorized SDK is available

1. Add a vendor-specific adapter behind `FairPlayProviderBackend`; keep all unsafe FFI in a narrow module.
2. Verify SDK identity, architecture, license authorization, and all required capabilities at startup. Fail closed if any state is unknown or rejected.
3. Implement M1/M2 and M3 using documented SDK calls, retaining opaque per-RTSP-session state.
4. Implement authenticated ekey unwrap or the vendor's complete stream-key resolver. Never return masked ekey bytes as a content key.
5. Keep SDK handles alive until all RTSP sessions have stopped; zeroize temporary key material and validate all native output lengths.
6. Add adapter tests using vendor-provided vectors, then run Windows CI and repeat the iPhone 12 / iPhone 17 test.
7. Confirm that `/fp-setup` succeeds, SETUP is accepted, media packets arrive, frames decode, and frames are presented. A successful handshake alone is not proof of a working video path.

## Current acceptance criteria

- No provider configured: receiver remains fail-closed and reports the missing provider clearly.
- Provider configured but unauthorized/incomplete: startup is rejected before advertising secure mirroring as ready.
- Authorized provider: M1/M2, M3 authentication, ekey verification/unwrapping, and stream-key resolution all succeed through documented SDK APIs.
- Real-device validation: media packets, decoded frames, and presented frames are all observed; no test-provider shortcut is accepted.

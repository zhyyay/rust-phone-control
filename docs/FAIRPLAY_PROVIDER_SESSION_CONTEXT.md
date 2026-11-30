# FairPlay provider session-context design

**Status:** design requirement; production provider remains unimplemented.

## Why this boundary matters

The receiver has two distinct cryptographic responsibilities:

1. **FairPlay SAP authentication:** process M1, create M2, authenticate the sender's M3, and produce the M4 acknowledgement.
2. **Mirror stream-key resolution:** after the session SETUP is parsed, resolve the AES-128-CTR key and IV for the negotiated video stream using the authenticated FairPlay exchange and the SETUP/Pair-Verify inputs.

These stages must not be conflated. An M3 authentication success is not proof that the video content key has been recovered, and an RTSP SETUP success is not proof that media can be decrypted.

## Session-context requirement

The current `FairPlaySapProvider` interface passes M1/M2/M3 to `finish`, but `FairPlayKeys` currently returns only the M4 acknowledgement. Later, `resolve_stream_keys` receives M3, optional `ekey/eiv`, the Pair-Verify shared secret, and the stream connection ID.

That interface does not explicitly carry provider-owned ephemeral state created during `begin` or `finish`. A real provider may need per-exchange ephemeral material that cannot safely be reconstructed from the RTSP transcript. A provider must not solve this by keeping one mutable "current session" on a globally shared provider instance: concurrent iPhone sessions could then cross-contaminate key state.

Before implementing a production provider, introduce an opaque, per-RTSP-session context:

- `begin` creates context bound to one RTSP exchange.
- `finish` authenticates M3 against that same context and returns M4 plus the updated context.
- The RTSP session retains the context only for that connection and passes it to stream-key resolution.
- A new M1, new Pair-Verify context, failed M3, malformed FPLY record, TEARDOWN, or disconnect destroys the context.
- The context is not `Debug`-formatted, logged, serialized to disk, or shared between RTSP sessions.
- Stream-key resolution must reject a context that is absent, already consumed, or associated with a different M3/stream connection ID.

## Required conformance tests

1. Two simultaneous RTSP sessions receive distinct provider contexts.
2. M3 from session A cannot be resolved with session B's context.
3. Replaying M3 after successful authentication is rejected.
4. Failed M3 authentication clears the context and never emits M4.
5. Starting a new M1 invalidates the prior context and any active media worker.
6. SETUP without an authenticated context fails closed and does not bind a video media listener.
7. Successful stream-key resolution is tested with authorized vectors; fixture keys remain test-only.

## Licensing and evidence boundary

The public Apple Platform Security description says AirPlay uses MFi-SAP mechanisms including AES-128-CTR and ephemeral Curve25519 key exchange with signatures backed by an authentication IC. It is useful background, but it is not a complete AirPlay screen-mirroring FairPlay SAP receiver specification or a license to reproduce proprietary key schedules.

The public `fairplay-sap-core-airplay2-sender-authentication-handshake` project describes an M1-M4 sender-authentication exchange and explicitly says it does not extract content keys. Its Go package is LGPL-3.0-or-later; its other language ports also include LGPL-licensed core files. It is therefore not a dependency or code source for this repository's independent Apache-2.0 goal.

Do not implement guessed key derivation, transplant GPL/LGPL code or tables, or claim real-device mirroring until the provider has authorized algorithmic provenance and independent hardware validation.

## Acceptance gate

A production provider is not complete until it passes authorized positive/negative SAP vectors, session-isolation and replay tests, SETUP key-resolution vectors, and end-to-end validation on supported iPhones. Until then, the built-in receiver must continue to fail closed when no provider is configured.

# FairPlay SAP Provider Integration Contract

## Status and purpose

The built-in receiver has a provider boundary, but this repository does **not** currently contain a production FairPlay SAP implementation. This document defines what an independently authorized provider must supply before the built-in receiver can claim end-to-end iPhone screen mirroring.

This is an integration contract, not a FairPlay implementation guide. It intentionally does not describe or reproduce proprietary SAP algorithms, keys, challenge-generation recipes, or undocumented cryptographic transformations. Do not substitute captured handshakes, hard-coded responses, masked ekeys, or test vectors for an authorized implementation.

## Integration surface

The public Rust boundary is in `src/airplay/fairplay.rs`:

- `FairPlaySapProvider` handles M1/M2/M3 and stream-key resolution.
- `FairPlayKeyUnwrapper` is the optional authorized ekey-unwrapping component used by the default stream resolver.
- `FairPlayChallenge` carries the M2 challenge and provider-owned opaque session context.
- `FairPlayKeys` carries opaque state returned only after M3 authentication.
- `FairPlayStreamKeys` carries the per-stream AES-128 key and IV in zeroizing buffers.
- `FairPlayProviderError` reports unavailable, unsupported, malformed, authentication, and internal failures.

The RTSP layer owns FPLY framing and message ordering. The provider owns the proprietary cryptographic operations and must not trust a caller merely because a message parsed successfully.

## Required provider behavior

### 1. Startup validation

Implement `validate_configuration()` so it fails unless every operation required by the provider's supported negotiation modes is available. The default implementation requires `key_unwrapper()` because the default `resolve_stream_keys()` uses it.

A provider that implements `resolve_stream_keys()` directly may override validation, but it must still authenticate the SETUP ekey and return the real stream key/IV. Do not report ready merely because a library loaded or an SDK handle was allocated.

The application calls validation before starting the control listener. An unavailable or incomplete provider must fail closed; it must not advertise a receiver that cannot finish stream-key negotiation.

### 2. M1 to M2: `begin()`

- Accept only the parsed initial message supplied by the RTSP layer.
- Ask the authorized implementation to create the receiver challenge.
- Return the negotiated challenge mode, 128-byte challenge, and opaque provider state in `FairPlayChallenge`.
- Bind that state to this exact RTSP session and exchange. Never share it between clients.
- Do not log the challenge, raw message body, SDK secrets, or derived material.

### 3. M3 authentication: `finish()`

- Authenticate the complete sender M3 against the matching initial message and challenge.
- Reject modified, replayed, wrong-session, unsupported-mode, or otherwise unauthenticated messages.
- Return `FairPlayKeys` only after authentication succeeds.
- The RTSP layer echoes the exact authenticated M3 bytes in M4; the provider must not silently normalize or replace those bytes.
- The returned opaque state must remain bound to the same RTSP session and be safe to use only for that exchange.

Parsing and phase validation are not cryptographic authentication. Returning success without authenticating M3 is a release-blocking defect.

### 4. SETUP stream-key resolution

Choose one supported integration path:

**Unwrapper + repository KDF**

- Implement `FairPlayKeyUnwrapper::unwrap_key()`.
- Verify the ekey authenticator/MAC before returning any key material.
- Return only the correctly unwrapped 16-byte key in a zeroizing buffer.
- Keep the authenticated M3/session binding checks in place.
- Let the default `resolve_stream_keys()` compose the unwrap operation with the repository's type-110 stream KDF.

**Provider-owned resolver**

- Override `resolve_stream_keys()` when the authorized SDK owns the complete stream-key operation.
- Validate the required ekey and eiv inputs and all negotiated mode requirements.
- Authenticate the ekey in the context of the exact successful M3 exchange.
- Return the actual AES-128 key and IV for the supplied stream connection ID.
- Override `validate_configuration()` to verify this complete path is available.

Do not return the raw/masked ekey payload, reuse a key/IV across streams, or treat SETUP's eiv as optional when the negotiated request requires it. The current default type-110 KDF derives its CTR IV from its documented inputs; the SETUP eiv is still checked as part of the request contract.

### 5. Pair-Verify interaction

The RTSP layer passes the Pair-Verify shared secret only when the negotiated mode says it is required. A mixed mode must fail if that secret is absent. A legacy mode must not opportunistically consume it.

Do not persist Pair-Verify shared secrets or copy them into logs, diagnostics, crash reports, or long-lived global state. Keep them scoped to the session and zeroize owned copies.

## Security and lifecycle requirements

- Use only an authorized SDK/provider and comply with its license, platform, redistribution, device, and commercial-use terms.
- Never implement a fake production provider, bypass authentication, or fall back to plaintext/unauthenticated media.
- Keep M1/M2/M3 context per RTSP connection. Clear it on disconnect, failed media worker, authentication failure, timeout, or session replacement.
- Zeroize owned secrets and key material on drop; avoid unnecessary copies.
- Redact debug output and telemetry. Never log M3 bodies, ekey/eiv bytes, challenges, shared secrets, unwrapped keys, stream keys, or IVs.
- Treat provider errors as fail-closed. Do not retry an authentication failure with weaker validation.
- Ensure provider calls have bounded execution time or are isolated so a stalled native SDK cannot indefinitely block RTSP session cleanup.
- Document thread-safety and SDK initialization/shutdown requirements. The trait is `Send + Sync`; implementations must uphold that contract.

## Error mapping

Use the narrowest applicable `FairPlayProviderError`:

| Condition | Error |
|---|---|
| Provider or required SDK function unavailable | `Unavailable` |
| Default ekey unwrapper not configured | `KeyUnwrapUnavailable` |
| Unsupported negotiated provider mode | `UnsupportedMode(mode)` |
| Malformed or incomplete protocol input | `InvalidMessage` |
| M3 or ekey authentication/MAC verification failed | `AuthenticationFailed` |
| Unexpected SDK/runtime failure | `Internal(redacted-safe summary)` |

Do not include secret bytes or vendor error dumps in `Internal` messages. The Debug implementation redacts its string payload, but the Display text may be surfaced in logs.

## Provider acceptance tests

A provider is not ready for real-device qualification until all applicable tests pass:

1. Startup validation fails when the SDK, authorization material, M3 authentication, or stream-key path is unavailable.
2. A valid M1 produces a correctly sized challenge and a fresh, session-bound opaque context.
3. Unsupported M1/M3 modes are rejected explicitly.
4. Valid M3 authenticates only against its matching M1/M2 exchange.
5. Altered M3, replayed M3, and cross-session M3 are rejected.
6. Ekey MAC/authentication failure returns an error and never yields stream keys.
7. A missing required Pair-Verify secret fails mixed-mode negotiation.
8. Legacy mode does not consume a Pair-Verify secret.
9. Different stream connection IDs resolve to the correct independent stream material.
10. Debug and error output contains no challenge, M3, ekey, shared-secret, key, or IV bytes.
11. Session teardown releases provider state and zeroizes owned secret material.
12. A real iPhone 12 and iPhone 17 test reaches first decrypted media packet, first decoded H.264 frame, and first frame presented by the desktop preview.

Unit tests using fake providers can validate lifecycle and error handling, but they do not prove FairPlay interoperability. Real-device acceptance must use an authorized provider and real negotiated sessions.

## Qualification record

Before enabling a provider by default, record:

- Provider/SDK name and exact version.
- Authorization basis and written confirmation of permitted receiver-side use.
- License and redistribution constraints.
- Supported Windows architectures and supported iOS/device matrix.
- Supported FairPlay modes and Pair-Verify interaction.
- Whether stream keys use the default unwrapper/KDF path or a provider-owned resolver.
- Results for the acceptance tests above, including a real decoded-and-presented frame.
- How SDK updates, revocation, and security advisories will be handled.

Until this record exists and real-device acceptance succeeds, the built-in receiver must continue to report that a production authorized FairPlay SAP provider is unavailable.


## Windows SDK loader boundary

The src/airplay/fairplay_sdk.rs module provides a narrow Windows DLL loader. It accepts an explicit absolute DLL path and a caller-supplied list of vendor-documented export names, verifies that each export exists, and retains the library handle for the lifetime of the loader object.

This loader does not guess vendor function signatures, call undocumented exports, establish license validity, implement M1/M2/M3, unwrap ekeys, or implement FairPlaySapProvider. A real integration must add a vendor-documented ABI adapter that safely owns the loaded library, invokes documented functions with exact signatures, maps SDK authorization state, and implements the complete provider contract. A successfully loaded DLL means only that the file and requested symbols were found; it does not mean FairPlay is ready.


## SDK identity, authorization, and capability contract

The Windows loader is intentionally separate from SDK readiness. A vendor-specific adapter should populate `FairPlaySdkDescriptor` only from documented SDK identity, authorization, and capability APIs. `Unknown` authorization is a hard failure; DLL presence or export presence is not authorization. The `Authorized` value is an adapter-reported vendor state, not an independent proof, so qualification must retain the vendor's licensing evidence. Baseline secure mirroring requires M1/M2 challenge support, M3 authentication, and either authorized ekey unwrapping or provider-owned stream-key resolution. The SDK descriptor exposes `validate_for_secure_mirroring()` for this baseline and `validate_for_mode(true)` for a negotiated mixed Pair-Verify session. The latter rejects an SDK that does not explicitly report `pair_verify_mixed_mode`; legacy mode does not require that capability. Do not infer capabilities from symbol names alone.


## Typed vendor adapter bridge

`FairPlaySdkProviderAdapter` is the ABI-independent contract for a vendor-specific implementation. It exposes only the receiver operations needed for M1/M2 challenge creation, M3 authentication, and per-connection stream-key resolution. `FairPlaySdkProviderBridge` implements `FairPlaySapProvider` by delegating to that adapter and checking the SDK descriptor before startup and before resolving each stream.

A concrete adapter must still be written against the vendor's exact documented ABI and own all SDK handles and per-session opaque state. The adapter can use `FairPlaySdkSessionLease` to wrap each exchange's vendor state in an RAII owner and return an `Arc` to it as the challenge context. M3 completion should retain that same lease in `FairPlayKeys::session_context`. The RTSP connection owns the remaining references; disconnect, failed exchange, or session replacement then drops the lease and its contained vendor state. Put native handle release and secret zeroization in the contained state's `Drop` implementation. Never share a lease between clients or use it for process-global SDK state. The bridge does not implement SAP cryptography, does not make an unverified SDK authorized, and does not supply a default adapter. The bridge checks that SETUP ekey/eiv are present and that mixed Pair-Verify has its required secret; the vendor adapter remains responsible for authenticating ekey and producing the actual stream key/IV. Descriptor authorization rejection maps to an authentication failure; missing mixed-mode support maps to unsupported mode.


The bridge serializes calls into the vendor adapter with a mutex because vendor SDK threading guarantees are not assumed. This conservative gate covers descriptor checks and each protocol operation, including the descriptor check plus stream-key resolution as one critical section. A vendor adapter may internally manage per-session state, but callers cannot obtain the raw adapter from the bridge and bypass this gate. A future adapter may relax serialization only after the vendor documents thread safety and concurrency tests cover independent sessions. If the gate is poisoned by a panic, subsequent calls fail closed with an internal provider error.


## Per-exchange SDK resource ownership and protocol state

The SDK bridge exposes `FairPlaySdkSessionLease`, a RAII owner and one-way state machine for vendor-owned per-exchange state. A concrete adapter must create one fresh lease in `begin()`, place an `Arc` clone in `FairPlayChallenge::session_context`, and retain that exact same `Arc` in the `FairPlayKeys` returned by successful `finish()`. The bridge rejects non-lease contexts and rejects a keys context that is not pointer-identical to the challenge context.

The permitted lifecycle is `ChallengeIssued → Authenticating → Authenticated`. M3 authentication can begin only once. A failed M3, mismatched context, out-of-order SETUP attempt, or failed stream-key resolution moves the lease to terminal `Failed`; that lease cannot authenticate another M3 or resolve any further stream keys. SETUP key resolution is accepted only in `Authenticated`, and a premature SETUP attempt also prevents a later M3 attempt from reusing the exchange. Multiple successful stream-key resolutions may use the same authenticated exchange for distinct stream connection IDs. Each new RTSP exchange must receive a new lease.

The RTSP layer scopes contexts to one connection and releases its references when the exchange is invalidated or the connection ends. The vendor state object's `Drop` implementation is the cleanup boundary for native session handles and any owned secret buffers. This avoids a global session registry and makes cleanup independent across simultaneous phones. The lease does not make an unsafe SDK handle safe by itself: the adapter must still enforce the vendor ABI's ownership and thread-safety rules. The unit suite exercises both concurrent leases with distinct client state and the one-way M3 lifecycle. Bridge-level mock-adapter tests cover a complete M1→M2→M3→SETUP path, repeated M3 rejection, foreign-session context rejection, and SETUP rejection after M3 failure. They also verify that a successfully authenticated exchange can resolve separate stream IDs. Additional bridge tests verify that missing ekey or eiv and a missing mixed-mode Pair-Verify secret are rejected before the SDK resolver is called, that mixed mode is accepted only with the advertised capability and supplied secret, and that legacy mode remains valid without a Pair-Verify secret. A concurrent two-client mock test also sends distinct ekey, eiv, Pair-Verify secret, and stream connection ID values through one bridge and verifies that each resolver call retains the correct session lease and exact input tuple. This proves bridge-level routing isolation only; the serialized bridge gate means it does not demonstrate parallel SDK execution. Failure-path lifetime tests additionally assert that an M3 authentication failure and a SETUP key-resolution failure poison the exchange, retain native-session state only while a challenge/keys context still owns the lease, and release the mock vendor state exactly once after the final context is dropped. Adapter entry points are also wrapped in panic containment: descriptor, M1/M2 begin, M3 finish, and SETUP resolution panics become internal provider errors; finish/resolution panic invalidates the exchange, and tests verify the same bridge mutex remains usable rather than becoming poisoned. This only applies to unwind-enabled builds; `panic=abort` cannot be recovered. These tests validate bridge orchestration and lifecycle only; the mock adapter does not perform FairPlay cryptography and cannot establish device interoperability, vendor SDK authorization, or that a particular vendor SDK supports concurrent calls. The bridge continues to serialize SDK entry points until the vendor documents otherwise.


### Backend rollback and teardown ordering

If backend initialization returns an error after partial native setup, the runtime also calls `shutdown` as rollback; backend implementations must therefore make shutdown safe and idempotent for partially initialized state. On normal teardown the runtime drops its own provider reference before invoking backend shutdown. The receiver must still stop all worker/session clones before dropping the runtime.


### DLL export verification

The Windows loader probes only the exact vendor-documented export names supplied by the adapter. Missing exports fail closed before a provider can be constructed. The loader never calls an export or invents an ABI from its symbol name; the vendor adapter remains responsible for the documented function signatures, authorization query, and capability mapping. Windows tests also cover successful symbol discovery and a deliberately missing export using the system DLL, without treating that DLL as a FairPlay provider.

### Windows adapter shell

`FairPlayWindowsSdkAdapter` now provides the Windows ownership/wiring boundary between a verified `FairPlaySdkLibrary` and `FairPlaySdkProviderBridge`. Its constructor validates the supplied non-secret descriptor, retains the DLL for the adapter lifetime, and exposes no raw function pointers. M1/M2, M3, and stream-key operations intentionally remain unavailable until a vendor-specific adapter supplies documented ABI calls, authorization results, and real key material. The shell therefore cannot be mistaken for a working FairPlay implementation.


### Typed ABI contract

`FairPlaySdkAbiContract` now records the four vendor-documented operation roles: authorization, M1/M2 challenge, M3 authentication, and stream-key resolution. The contract validates names and verifies that the loaded DLL exposes exactly those required symbols before the Windows adapter can be constructed. It remains name-level only: no Rust ABI or function signature is inferred from export names, and no symbol is called until a vendor-specific adapter supplies documented bindings.


### Typed SDK function table

`FairPlaySdkFunctionTable` is now the final dependency-injection seam between the Windows adapter and a vendor implementation. It accepts typed callbacks for descriptor, M1/M2, M3, and stream-key resolution. The receiver never receives raw function pointers. A real vendor adapter can bind documented ABI calls behind these callbacks; until those callbacks are supplied, operations remain unavailable and secure mirroring stays fail-closed.

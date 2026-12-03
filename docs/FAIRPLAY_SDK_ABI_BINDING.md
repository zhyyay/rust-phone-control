# FairPlay SDK ABI binding boundary

The receiver deliberately does not define or guess proprietary FairPlay function
signatures. A production integration must use the exact ABI declarations supplied
by an authorized SDK vendor.

## Typed symbol lookup

`FairPlaySdkLibrary::symbol<T>()` is the narrow, unsafe lookup primitive for
vendor integrations. The caller supplies the exact function-pointer type,
including the calling convention (for example, `extern "system"` only when
the vendor documents that convention). The returned `libloading::Symbol`
borrows the library owner, preventing safe Rust from outliving the DLL handle.

The lookup only succeeds for an export already verified by the library's
explicit required-export list. It rejects empty, NUL-containing, and
unverified names.

## Required integration rules

- Never infer ABI from an export name or reverse-engineer a private signature.
- Keep the `Symbol` borrow alive for every call; do not copy a raw function
  pointer into state that can outlive the library.
- Keep every FFI call inside a small vendor adapter and catch Rust panics before
  they can cross an FFI boundary. A panic boundary cannot recover from access
  violations or other native faults.
- Validate vendor status codes, output lengths, nullability, ownership, and
  allocator pairing according to the vendor header/documentation.
- Copy secrets into zeroizing buffers where appropriate and release native
  session handles exactly once.
- Do not enable real mirroring until authorization, M1/M2, M3, and stream-key
  resolution have all been positively established by the authorized SDK.

This layer provides typed symbol lifetime management; it is not itself a
FairPlay implementation or evidence that a particular SDK is compatible.

## Native resource ownership

Use `FairPlaySdkOwnedResource<T>` to attach a single release callback to an
opaque vendor resource. The callback must use the vendor-documented release
function and the matching allocator. The wrapper is non-cloneable, invokes
release once on drop, and contains Rust panics from the release callback.

The wrapper does not make an unsafe native destructor safe: the adapter must
still ensure the handle is valid, the correct SDK instance owns it, and release
occurs on any required SDK thread. Do not pass a Rust closure across the C ABI;
the closure stays in receiver-side Rust and calls the documented function
pointer internally.

Vendor status codes must likewise be mapped using the vendor's documented
constants and semantics. This layer intentionally defines no guessed numeric
error codes or ownership rules.

## Status and output validation

Use `map_sdk_status` with the success constant and error mapping taken from
the vendor's official header/documentation. The helper does not assume that
zero, a negative value, or any other integer has a universal meaning.

Before consuming a native output buffer, use `validate_sdk_output` with the
vendor-reported initialized length and documented minimum/maximum bounds.
Pass only the initialized slice, not the allocation capacity. Reject lengths
that exceed the initialized slice or the adapter's documented limit before
copying, parsing, or exposing the bytes to protocol code.

The adapter remains responsible for initializing the buffer, validating any
separate required-size query, and checking native pointers before constructing
a Rust slice. Never create a Rust slice from a null, dangling, or untrusted
pointer, and never assume a buffer is initialized merely because it was
allocated.

## Zeroizing output buffers

For SDK calls that write key material or other sensitive output, wrap a fully
initialized Rust buffer in `FairPlaySdkOutputBuffer`. Pass
`as_mut_slice()` only according to the vendor-documented ABI, then call
`finish(reported_len, minimum, maximum)`. The helper validates the reported
length, truncates the buffer to that length, and returns a zeroizing owner.
On any validation error, the temporary buffer is dropped and zeroized.

This wrapper does not make an unsafe FFI call safe by itself: the adapter must
still validate pointers, calling conventions, integer conversions, and vendor
ownership rules. Never let native code write beyond the supplied slice.

## Session cleanup and module lifetime

A vendor adapter can construct each exchange with
`FairPlaySdkSessionLease::with_cleanup(state, cleanup)`. The callback is
taken before invocation, so explicit `close()`, repeated close calls, and
the eventual `Drop` execute it at most once. Cleanup panics are contained.
Use this hook for the vendor-documented session destructor or release routine.

If cleanup calls code in the SDK DLL, the cleanup closure must capture a cloned `FairPlaySdkModuleGuard` obtained
from `FairPlaySdkLibrary::module_guard()` until after the destructor returns.
Do not capture a bare function pointer whose DLL may already have been unloaded. The lease
owns its opaque state for the entire callback lifetime; keep native handles
inside that state and release them in the documented order. Adapter teardown
must not unload a module while any session cleanup callback can still execute.

`FairPlaySdkSessionLease` runs its explicit cleanup callback first. Its opaque
state is then dropped while the retained runtime lease and module guard are
still alive, so `FairPlaySdkOwnedResource<T>` values stored inside that state
can call their documented native destructors before process-wide SDK shutdown.
The runtime lease is released next; the module guard is released last. Keep
native resources in the session state when their destructors require an active
SDK runtime. The regression test
`session_teardown_orders_cleanup_resources_before_runtime_shutdown` asserts
this order.

## Automatic module retention in the Windows adapter

The Windows adapter's `begin()` now requires the vendor callback to return
a `FairPlaySdkSessionLease` and automatically attaches a module guard from
its own `FairPlaySdkLibrary`. A callback cannot accidentally expose a session
without retaining the DLL. The lease runs its cleanup callback in its
`Drop` body while the module guard is still held; only afterward are its
fields dropped and the final module reference eligible for unload.

The vendor callback should therefore put the native session handle in the
lease state and provide the documented session destructor as its cleanup
callback. It should not independently unload the DLL or destroy the same
handle a second time.


## Shared SDK initialization lifetime

`FairPlaySdkRuntime` accepts vendor-specific initialization and shutdown callbacks taken from the authorized SDK's official documentation. The runtime initializes once for the first active session and creates a reference-counted `FairPlaySdkRuntimeLease` for each session. Initialization failure creates no lease and does not call shutdown. Only dropping the final lease invokes shutdown; a surviving lease also keeps the runtime callback state alive if the manager object itself is dropped.

Attach the runtime lease to `FairPlaySdkSessionLease` with `retain_runtime()`. Session cleanup runs first, then the runtime lease is released, and only then is the module guard released. This ordering allows native session destruction and final SDK shutdown to execute while the DLL is still loaded.

Initialization and shutdown callbacks are serialized under the runtime lifecycle lock. They must not re-enter the same runtime or call `acquire()` from within those callbacks. Shutdown panics are contained; native faults cannot be recovered by a Rust panic boundary. The runtime can also retain a `FairPlaySdkModuleGuard` for the module containing those callbacks. Binding the same module more than once is idempotent; attempting to bind a different module to the same runtime fails. The guard remains held through the final shutdown callback, even if the adapter and library owner have already been dropped. The receiver still does not supply vendor-specific init/deinit symbols or assume any proprietary ABI.


## Automatic runtime binding in the Windows adapter

Use `FairPlayWindowsSdkAdapter::new_with_runtime()` when the vendor SDK exposes process-wide initialization and shutdown operations. Supply a `FairPlaySdkRuntime` whose callbacks invoke only the SDK's documented lifecycle APIs. The adapter binds its DLL module guard to the runtime before invoking lifecycle callbacks, validates the supplied descriptor/ABI contract, then acquires a fresh lease before each `begin()` callback and attaches it to the returned `FairPlaySdkSessionLease` alongside the session's DLL module guard. If begin fails or returns an invalid context, the temporary lease is released automatically.

The existing `new()` constructor remains available for SDKs that require no explicit process-wide initialization. Production integrations that do require initialization should use `new_with_runtime()`; do not initialize the vendor SDK independently in each callback. A session's native cleanup runs before its runtime lease is released, and the module guard is released last.


## Native resource release execution context

`FairPlaySdkOwnedResource<T>` defaults to inline destruction on the thread
that drops the wrapper. The optional `FairPlaySdkReleaseExecutor` is an
integration seam for SDKs whose official documentation explicitly requires
destruction on a particular execution context. This repository does not assume
that FairPlay SDKs universally require a dedicated thread and does not create
one automatically.

An executor receives a mutable optional task slot. It may take the task
only after it has irrevocably accepted responsibility for executing it exactly
once. On rejection it must leave the task in the slot. It must never take a
task and then report rejection. If dispatch rejects, returns without taking the
task, or panics before taking it, the wrapper executes the still-owned task
inline. The wrapper catches Rust panics at both the dispatch and release
callback boundaries. An executor that takes a task and then panics violates
the contract; after ownership transfer, the wrapper cannot safely recover a
task that may already be queued or executing.

This makes queue shutdown/rejection recoverable without dropping the only
native destructor callback. A vendor integration must select a non-inline
executor only when its authorized SDK documentation specifies the required
thread or context, and must ensure that executor remains operational through
all owned-resource drops.

The regression tests `owned_resource_executor_runs_release_once`,
`owned_resource_rejection_falls_back_inline_once`,
`owned_resource_executor_panic_before_acceptance_falls_back_inline`, and
`owned_resource_default_executor_releases_once` cover dispatch, rejection,
pre-acceptance panic fallback, and default inline behavior. They do not establish any vendor SDK
thread-affinity requirement.


## Session-owned native resource registry

Vendor adapters should register each per-session opaque allocation through
`FairPlaySdkSessionLease::retain_resource` instead of keeping independent
cleanup paths. The lease owns these resources until `close()` or final drop.
Closing runs the session cleanup callback once, marks the registry closed under
the registration lock, and drains registered resources before the runtime
lease and DLL module guard are released. Repeated close calls are idempotent.

Registration and close are serialized by the same registry mutex: a resource
registered before close is included in the drain; registration after close is
rejected and the passed RAII wrapper is dropped immediately. Resource release
still follows its configured `FairPlaySdkReleaseExecutor` contract. The
registry does not infer vendor destruction order; if the vendor requires a
specific order among resources, the adapter must register an aggregate owner
whose documented destructor performs that order, or use separate documented
cleanup sequencing. The regression tests
`session_close_releases_registered_resources_after_cleanup` and
`session_rejects_resources_after_close_and_drops_them_immediately` cover
close ordering, idempotence, and post-close registration.


### Vendor-defined release dependencies

Adapters may call `retain_resource_with_order(resource, release_order)`
when the vendor documentation defines a required destruction dependency.
Lower integer values are released first; equal values are released in reverse
registration order for deterministic teardown. The convenience
`retain_resource` method assigns order zero. These values are scheduling
metadata only: they do not encode or imply any FairPlay ABI, destructor, or
ownership rule. Do not invent an order from observed behavior. If the vendor
does not document independent resource destruction order, retain one aggregate
owner and let its documented cleanup routine perform the required sequence.
The regression test `session_releases_resources_in_explicit_dependency_order`
checks ordering and deterministic tie handling.


### Release panic isolation

Session teardown catches panics independently around each registered resource
drop. A failing vendor destructor therefore cannot unwind through the receiver
or prevent later resources in the documented release order from being dropped.
The session cleanup callback has its own panic boundary as well. This contains
Rust unwinding panics; it cannot recover from process aborts, access violations,
or other native faults that terminate the process. The regression test
`session_resource_panic_does_not_skip_later_releases` verifies that a later
resource is still released after an earlier release callback panics.


### Session teardown diagnostics

After `FairPlaySdkSessionLease::close()` completes, callers can inspect
`close_stats()`. The snapshot reports whether the session cleanup callback
panicked, the number of resources released successfully, the number whose
release callback panicked, and total teardown elapsed time in microseconds.
The snapshot is absent until the first close completes and remains stable for
subsequent idempotent close calls. Resource panic accounting is recorded inside
the owned-resource wrapper because its destructor contains callback panics;
the session therefore distinguishes a contained vendor callback panic from a
successful release. These counters describe Rust-level teardown outcomes and
cannot detect native faults that abort the process. Regression tests
`session_close_stats_count_successful_and_panicking_resources` and
`session_close_stats_record_cleanup_panic_without_skipping_resources`
cover the reported counts and continued cleanup.


The regression test `session_close_stats_report_deferred_executor_work_as_pending`
verifies that a task accepted by an asynchronous executor but not yet run is
reported as pending rather than incorrectly counted as released.


### Labeled resource inventory

SDK adapters may construct resources with `FairPlaySdkOwnedResource::with_label`
or `with_label_and_executor`. Labels are diagnostic-only, limited to 64
characters, and must be short non-sensitive categories such as
`client-context`, `sap-state`, or `session-buffer`. Never use handles,
pointers, client identifiers, key material, challenge bytes, or other
per-session secrets as labels.

A live session can inspect `retained_resource_count()` and
`retained_resource_counts_by_label()`. The completed close snapshot also
contains `resources_registered` and `resources_by_label`, alongside release
outcomes. Comparing the live inventory before close with the final snapshot
helps identify resources that were not registered with the session; a zero
live count after close confirms the registry was drained, not that the vendor
SDK has no internal allocations. Counts are diagnostic and do not replace
vendor-specific leak instrumentation.


### Structured session audit events

The audit stream also emits `SessionPhaseChanged` when the exchange enters
`Authenticating`, `Authenticated`, or `Failed`. These transitions are
recorded after the corresponding atomic state transition succeeds; repeated
failure marking does not emit duplicate failure events. The tracing sink maps
these to `info` for authentication progress/success and `warn` for failure.
No protocol payload, challenge, key, or device identifier is included. The stream-key path also emits
`StreamKeyResolutionStarted` and `StreamKeyResolutionFinished`; failures
carry only the stable `FairPlayProviderFailureClass` (for example, invalid
peer message, unsupported mode, or authentication failure). This separates
SETUP input/configuration failures from SDK resolver failures without logging
the ekey/eiv, M3 bytes, shared secret, stream connection ID, or returned keys.


Use `TracingFairPlaySdkSessionAuditSink` to route these events to the
application's configured `tracing` subscriber. It emits session creation and
clean teardown at `info`, routine resource registration/release at
`debug`, and panicking releases or close snapshots with panicked/pending
resources at `warn`. The standard `FairPlaySdkSessionLease::new` and
`with_cleanup` constructors attach this tracing sink automatically, so
vendor `begin` callbacks using these constructors are covered without extra
wiring. Callers that need a custom sink can use
`with_cleanup_and_audit`; passing `None` explicitly disables session audit
events. The application must still configure its `tracing` subscriber and
filter to make events visible.

The tracing adapter logs only the non-sensitive resource label and aggregate
counts. Do not put handles, pointers, device identifiers, challenge bytes,
license data, or key material into audit labels or event payloads.


Adapters may provide a `FairPlaySdkSessionAuditSink` through
`FairPlaySdkSessionLease::with_cleanup_and_audit`. The sink receives
`SessionCreated`, `ResourceRegistered`, `ResourceReleased`, and
`SessionClosed` events. Resource release events are emitted by the actual
release task, so asynchronous executors report completion on the thread that
performs the release; the close event remains a snapshot of work pending when
close returned.

Audit callbacks are best-effort and isolated from Rust panics: a faulty sink
must not interrupt resource release or session teardown. Callbacks are invoked
without the resource registry mutex held. Implementations should nevertheless
avoid re-entering the same session from a callback. Event payloads contain only
the caller-supplied non-sensitive resource label, counts, and panic outcome;
never add pointers, opaque handles, device identifiers, challenge data, or
key material. The tests
`session_audit_sink_receives_ordered_lifecycle_events` and
`panicking_session_audit_sink_does_not_interrupt_cleanup` cover event order
and panic isolation.


### RTSP SETUP correlation

The RTSP handler creates an `airplay_rtsp_setup` tracing span keyed by the
request CSeq. FairPlay stream-key resolution and media-listener negotiation
run inside that span, so subscribers that record span context can correlate
the SDK's start/result events with the corresponding RTSP SETUP. The RTSP
handler records request prerequisites (whether FairPlay and Pair-Verify are
complete), the final HTTP-style RTSP status on rejection, and whether the
video listener is active after successful negotiation. These diagnostics
omit request bodies and all cryptographic material. CSeq is a per-connection
protocol sequence value, not a cryptographic or device identifier.


### Media receive and decoder trace correlation

Each negotiated media listener receives a process-local monotonic
`media_session_id`. The TCP accept worker and media-processing worker each
run inside an `airplay_media_accept` or `airplay_media_processing` tracing
span carrying that ID. An accepted TCP peer is represented by a child
`airplay_mirror_tcp_peer` span, so subscriber implementations that retain
span context can correlate connection acceptance, packet receive, codec
configuration, and decoder events without relying on thread-local context to
cross worker boundaries.

The TCP reader reports the first framed packet and first video packet with
packet type and payload length. Existing processing diagnostics report AVC
configuration metadata, SPS-derived dimensions, decoder initialization,
IDR submission, and first published frame. Invalid packet/configuration logs
must contain lengths and parser error classifications only; they must not dump
header or media payload bytes. In particular, do not log raw SPS/PPS, NAL
units, encrypted access units, keys, IVs, or FairPlay messages.

The session ID is a receiver-local diagnostic correlation value, not an
AirPlay device identity or a cryptographic value. It is independent of the
RTSP CSeq span: the current implementation does not claim that a later TCP
accept automatically inherits the SETUP span across spawned threads.


### Decode failure classification and first-frame timing

The media worker classifies failures into stable, non-sensitive stages:
`media_decryption_crypto`, `h264_access_unit_parse`,
`media_decryption_configuration`, `decoder_input`, `decoder_output`,
`decoded_frame_buffer`, `decoded_frame_conversion`, and
`frame_mailbox_publish`. The classification is diagnostic metadata only; the
original typed error remains available for local troubleshooting. A crypto
failure is still treated separately because it may invalidate the continuous
stream-cipher position, while an AVC parse or decoder failure occurs after the
packet has been decrypted.

When a session publishes its first decoded frame, the worker now reports the
elapsed milliseconds from the first received video packet to mailbox
publication. This measures the receiver-side path through queued media,
configuration/decryption, decode, and frame handoff; it is not a network
round-trip measurement and does not imply that the UI has presented the frame.
No media payload, plaintext access unit, key, IV, or FairPlay message is logged.


### Preview mailbox residence latency

The latest-frame mailbox now measures how long a decoded frame remains queued
between producer publication and consumer retrieval. Its statistics expose the
cumulative consumed-frame count, cumulative residence-time total, and maximum
observed residence time. The one-second media throughput event and final
worker summary report cumulative average and maximum residence in milliseconds.

This is a producer-to-mailbox-consumer handoff metric, not GPU presentation
latency or display scan-out latency. Replaced frames are not counted as
consumed; their effect remains visible in the existing replacement counter.
The metric contains timing metadata only and never inspects or logs frame
pixels.


### Combined preview output frame rate

The desktop preview health check counts successful native D3D11 Presents and
successful GPUI bitmap-fallback publications as preview output. The reported
preview FPS and decoded-versus-preview gap therefore remain meaningful when the
native renderer is unavailable and the fallback path is active. The diagnostic
label keeps the D3D11 Present and GPUI fallback cumulative counters separate,
so the combined rate does not hide which presentation path is doing the work.


### Preview teardown signal across receiver shutdown

The desktop preview observes a process-wide monotonic teardown counter rather
than relying only on the active receiver mailbox statistics. Receiver shutdown
detaches the runtime before worker joins, so the UI may no longer be able to
query that mailbox when it next polls. The global signal is incremented before
detachment, allowing the UI to hide the native child surface, cancel pending
fallback conversion, discard completed fallback images, and clear the old frame
without depending on the lifetime of the detached runtime. The counter carries
no device identifiers or media content.

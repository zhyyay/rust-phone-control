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

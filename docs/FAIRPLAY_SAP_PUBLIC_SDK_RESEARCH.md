# FairPlay SAP Public SDK Research

Date: 2026-12-04

## Decision

Do not wire Apple's FairPlay Streaming Server SDK into the AirPlay receiver's
`FairPlaySapProvider` interface without a vendor-confirmed statement that it
implements the required AirPlay FairPlay SAP receiver protocol. The public
Apple documentation describes the FairPlay Streaming (FPS) Server SDK as
materials for HLS content-key / Key Security Module (KSM) implementors. That
is a different integration surface from the receiver-side AirPlay SAP
handshake and stream-key path required by this repository.

Apple's FPS development credentials are for validating a KSM implementation
with test vectors; Apple explicitly says they are not valid for playback of
protected content. Production FPS deployment credentials have a separate
approval process. These facts do not establish that the FPS Server SDK is an
AirPlay SAP SDK.

## Public project screening

- `air-display/apsdk-public`: its README identifies the project as GPL-2.0
  and says its FairPlay implementation is a private submodule. Do not copy or
  link this implementation into this repository under the current licensing
  constraints.
- `Circle1688/AirPlay-Windows`: its README describes itself as ported from
  UxPlay (GPL-3.0). It is useful only as a high-level feature/status reference;
  do not copy, port, or link its GPL-derived implementation into this project.

A public README is not a substitute for source-license review or a legal
compatibility determination. No third-party implementation is approved by
this note.

## Required path

1. Continue to require an independently authorized provider that explicitly
   supports the AirPlay receiver-side SAP exchange and stream-key resolution.
2. Obtain its Windows x64 binary, license/authorization terms, official ABI
   documentation, and vendor test vectors.
3. Implement only the documented ABI behind the existing
   `FairPlayProviderBackend` boundary. Keep the receiver fail-closed until
   authorization, M1/M2, M3 authentication, and key resolution are verified.
4. If no qualifying provider is available, continue work only on separable
   non-FairPlay media-path components and tests; do not fabricate handshake
   responses or use captured/replayed key material.

## References checked

- Apple FairPlay Streaming: https://developer.apple.com/streaming/fps/
- Apple Technical Q&A QA1967: https://developer.apple.com/library/archive/qa/qa1967/_index.html
- APSDK public repository: https://github.com/air-display/apsdk-public
- AirPlay-Windows public repository: https://github.com/Circle1688/AirPlay-Windows

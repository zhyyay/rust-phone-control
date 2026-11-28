# Companion Text Channel Security Design

## Status

This document is an implementation contract, not a claim that companion pairing or network text injection is currently available. The current code provides bounded message framing, a guarded channel API, explicit pairing policy, and a Windows Credential Manager-backed trust-store adapter. There is no production companion TLS adapter, wired pairing UI/network listener, or iOS companion application yet.

## Security goals

A future companion text channel must provide all of the following before it can be enabled on a LAN:

- Mutual authentication: both the desktop and companion prove possession of long-term device identities.
- Confidentiality and integrity: all application data travels inside a maintained, authenticated-encryption transport (prefer TLS 1.3 via rustls).
- Explicit first-pair approval: the desktop user approves a new device and sees a stable fingerprint; no silent trust-on-first-use.
- Persistent trust: store the approved peer public key/fingerprint using the platform credential store where available. Never store private keys in logs, plaintext configuration, or source control.
- Rotation and revocation: users can replace or revoke a paired device identity.
- Replay resistance: use fresh transport handshakes and request IDs scoped to a live session; reject stale or duplicate requests.
- Resource limits: retain the existing bounded frame and text payload sizes, bounded in-flight requests, and request deadlines.
- Least privilege: the companion may insert text only into its own foreground app's explicitly focused text field. It cannot inject text into arbitrary iOS applications or system UI.

## Proposed pairing and connection flow

1. The desktop creates or loads its long-term device identity from the OS credential store.
2. A new companion connects over the local network using TLS 1.3.
3. The companion presents its device identity in a protocol message protected by the TLS session. The desktop displays the device name and public-key fingerprint and waits for explicit local approval.
4. After approval, persist the companion public key/fingerprint. Subsequent connections must prove possession of the matching private key; a changed identity is rejected and requires an explicit re-pair action.
5. The companion performs the reciprocal verification of the desktop identity. Do not treat an encrypted but unverified TLS connection as paired.
6. Only after mutual identity verification may the adapter implement AuthenticatedEncryptedStream and construct SecureTextChannel.
7. On disconnect, discard session-scoped request IDs and in-flight requests. Revoke or rotate trust only through an explicit user action.

## Implementation constraints

- Do not invent a cryptographic handshake, key derivation scheme, or custom encryption format. Use maintained TLS 1.3 implementations and standard certificate/public-key verification APIs.
- Do not use the AirPlay/FairPlay pairing state as a substitute for companion application identity. They are separate protocols and trust domains.
- Do not expose the text listener until mutual authentication and approval are complete. Do not fall back to plaintext when TLS setup fails.
- AuthenticatedEncryptedStream::is_peer_authenticated() must report true only after all peer-identity checks and the encrypted handshake have succeeded.
- authenticated_peer_identity() must return the identity actually verified by the adapter, not an arbitrary client-supplied display name.
- The test stream used in unit tests is only a test double; it is not evidence of transport security.
- A normal iOS application is sandboxed. It can insert text into its own app's focused controls, but cannot provide system-wide typing into other apps without unsupported/private capabilities.

## Current implementation boundary

Implemented:
- Versioned JSON message types and UTF-8 payload validation.
- Bounded length-prefixed framing.
- Request lifecycle limits, timeout, response matching, and cancellation.
- A channel wrapper that refuses streams which do not assert authenticated peer status and a non-empty verified identity.

Not implemented:
- TLS 1.3 client/server adapters.
- Device identity generation and OS-backed private-key storage.
- Pairing coordinator integration into the desktop UI and authenticated network lifecycle.\n- Desktop long-term identity generation/storage, key rotation UX, and real-device interoperability tests.
- A companion app or real-device interoperability tests.

Until those items are implemented and tested, Unicode text transport remains unavailable by design.

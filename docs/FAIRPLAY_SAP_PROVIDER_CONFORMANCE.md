# FairPlay SAP provider conformance contract

Status: integration contract only. This document does not claim that the repository contains a production SAP implementation or that an iPhone can complete mirroring.

## Scope

The built-in RTSP receiver deliberately delegates SAP cryptography to
`FairPlaySapProvider`. A provider is acceptable only when it implements the
complete sender-authentication exchange and the later SETUP key recovery. A
provider that merely returns correctly sized bytes is not conformant.

The wire parser in `src/airplay/fairplay.rs` validates record framing and
field boundaries. Parsing is not authentication.

## Required exchange behavior

### 1. M1 -> M2: `begin`

- Accept only a parsed phase-1 message.
- Validate the sender capability payload and select only a mode that the
  implementation actually supports.
- Generate a fresh receiver challenge for this exchange.
- Return the selected mode, exactly 128 challenge bytes, and opaque
  provider-owned state.
- Bind that state to this RTSP connection and this challenge. Do not share
  mutable exchange state between clients.
- Never log challenge bytes or secret provider state.

### 2. M2 -> M3: `finish`

- Require the exact challenge and provider state returned by this exchange's
  `begin`; reject foreign-session or stale state.
- Authenticate the complete 164-byte M3, not just its mode or 20-byte tail.
- Validate the selected mode against the mode negotiated in M2.
- Validate the 128-byte sender local-SAP field and the 20-byte response using
  the actual mode-specific algorithm.
- Reject altered messages, stale challenges, and replayed M3 messages.
- Return opaque state needed by SETUP only after authentication succeeds.

The RTSP layer sends M4 only after `finish` succeeds. It constructs M4 from
the exact authenticated M3 response tail.

### 3. SETUP -> stream keys: `resolve_stream_keys`

- Require the authenticated M3 bytes and opaque context from the same RTSP
  connection.
- Parse the complete 72-byte ekey record.
- Authenticate its MAC before releasing any candidate key material.
- Perform the real protocol unwrap; returning `wrapped_key XOR mask` is not
  an implementation of the unwrap.
- Apply the negotiated Pair-Verify secret-mixing behavior exactly; do not
  infer it from the presence of a secret.
- Derive stream-specific AES-128-CTR key and IV using the negotiated stream
  connection ID and the repository's tested KDF.
- Return key material in zeroizing containers and never log it.

## Required conformance tests

A production provider must ship deterministic tests for all of the following.
Test data must be independently generated or used with documented permission;
do not copy LGPL/GPL implementation code or its proprietary lookup tables.

| Test | Required assertion |
|---|---|
| M1 parsing | Reject malformed framing and unsupported capability combinations |
| M2 generation | Challenge is exactly 128 bytes; selected mode is supported |
| Session isolation | Two concurrent sessions have distinct opaque contexts and independent challenges |
| Fresh local SAP | Two independent exchanges do not reuse a fixed 128-byte local-SAP body |
| M3 positive vector | Exact 164-byte M3 output matches an independently validated vector |
| M3 negative vectors | Mutated challenge, local SAP, mode, label, or response is rejected as applicable |
| Replay | Reusing a consumed M3 or a challenge from another session is rejected |
| ekey positive vector | A complete 72-byte record authenticates and unwraps to the independently known key |
| ekey negative vectors | Mutated MAC, wrapped key, mask, length, and header fail closed |
| Stream KDF | Legacy and Pair-Verify-mixed key/IV match independently generated vectors |
| Secret handling | Debug output redacts secrets; temporary key material is zeroized on drop |

A round-trip test that encrypts and decrypts with the same implementation is
not an independent correctness vector. At least one externally validated
known-answer vector is required for each cryptographic stage.

## Evidence required before enabling the built-in provider

- Provider implementation source and its licensing/provenance review.
- Reproducible test command and passing known-answer vectors.
- Exact supported mode list; unsupported modes must fail closed.
- A complete iPhone 12 and iPhone 17 test log covering pairing, M1/M2/M3/M4,
  SETUP, RECORD, media transport, decryption, H.264 decode, and preview.
- No success claim based only on mDNS discovery, RTSP connection, M4, or
  receipt of encrypted media packets.

## Current implementation boundary

The repository currently has FPLY framing, per-connection RTSP state,
provider traits, M3 replay protection, ekey field parsing, and stream KDF
helpers. It does not contain a production SAP response algorithm or a
production ekey unwrapper. The normal built-in startup path therefore remains
fail-closed until an authorized provider is supplied.

The repository's root `Cargo.toml` and `LICENSE` currently identify the
project as GPL-3.0-only. Do not describe the repository or this document as
Apache-2.0 without a deliberate, rights-holder-approved licensing change.

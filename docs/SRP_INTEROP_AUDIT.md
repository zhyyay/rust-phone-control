# HAP SRP interoperability audit

## Reference implementation

This review compares `src/airplay/srp.rs` with Apple's public HomeKit ADK interfaces and its Mbed TLS implementation:

- `apple/HomeKitADK/PAL/HAPCrypto.h` defines:
  - `SRP_PUBLIC_KEY_BYTES = 384`
  - `SRP_SECRET_KEY_BYTES = 32`
  - `SRP_PREMASTER_SECRET_BYTES = 384`
  - `SRP_SESSION_KEY_BYTES = 64`
- `apple/HomeKitADK/PAL/Crypto/MbedTLS/HAPMbedTLS.c` implements the transcript encoding:
  - SRP scrambling parameter `u`: hashes fixed-width 384-byte A and B.
  - M1: strips leading zeroes from A and B before hashing the proof transcript.
  - Session key K: strips leading zeroes from the 384-byte premaster-secret S before hashing.
  - M2: hashes the complete fixed-width 384-byte A, followed by M1 and K.

Reference source files:
- https://github.com/apple/HomeKitADK/blob/master/PAL/HAPCrypto.h
- https://github.com/apple/HomeKitADK/blob/master/PAL/Crypto/MbedTLS/HAPMbedTLS.c

## Fix applied

The previous Rust M2 proof path used the minimal encoding of A. Apple's implementation hashes the complete 384-byte A buffer for M2. This difference can cause Pair-Setup M4 proof verification to fail even when the SRP shared secret and M1 proof are correct.

The Rust implementation now:
- keeps fixed-width A/B for `u`;
- keeps minimal A/B for M1;
- keeps minimal S for K, matching Apple's `HAP_srp_session_key`;
- hashes fixed-width A for M2;
- generates the production server private ephemeral as 32 bytes, matching `SRP_SECRET_KEY_BYTES`.

The deterministic SRP test client was updated to use the same distinct encodings. The constant-time 3072-bit modular arithmetic remains in `srp_ct.rs`; public transcript serialization and HAP's canonical leading-zero handling are kept separate from secret-exponent arithmetic.

## Security note

HAP's specified/API-compatible K derivation removes leading zeroes from S before SHA-512. The length of this canonical encoding is therefore data-dependent. This behavior is present in Apple's reference implementation as well and is retained for interoperability; do not claim that every operation in the entire SRP exchange is constant-time. The modular exponentiation and fixed-width arithmetic use the constant-time `crypto-bigint` operations in `srp_ct.rs`. Any attempt to change the K encoding must first prove interoperability against official HAP vectors and real Apple controllers.

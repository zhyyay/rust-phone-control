//! Independent AirPlay mirror-stream cryptographic primitives.
//!
//! This module does not implement FairPlay key unwrapping. The production
//! media path accepts per-stream AES key/IV material supplied by an authorized
//! FairPlay provider, then decrypts type-110 video payloads. The explicit
//! Pair-Verify/ECDH derivation helper below is retained for independent
//! verification and is not used by the provider-backed RTSP media path.
//! AES-CTR keystream position remains continuous across all video payload bytes,
//! including partial blocks split by TCP media-packet boundaries.

use aes::{
    Aes128,
    cipher::{Block, BlockEncrypt, KeyInit},
};
use zeroize::{Zeroize, ZeroizeOnDrop};

const AES_BLOCK_BYTES: usize = 16;

/// Derive the type-110 AirPlay mirror AES-128 key and CTR IV after the
/// FairPlay provider has independently unwrapped the 16-byte session key.
///
/// The derivation is SHA-512 based:
/// 1. SHA512(unwrapped_fairplay_key || Pair-Verify ECDH shared secret)
/// 2. SHA512("AirPlayStreamKey" || unsigned_decimal(stream_id) || eaes_hash[0..16])
/// 3. SHA512("AirPlayStreamIv"  || unsigned_decimal(stream_id) || eaes_hash[0..16])
///
/// The first 16 bytes of steps 2 and 3 are the AES key and IV. This helper
/// deliberately does not unwrap ekey or authenticate the FairPlay M3 exchange.
pub fn derive_mirror_stream_key_material(
    unwrapped_fairplay_key: &[u8; AES_BLOCK_BYTES],
    pair_verify_shared_secret: &[u8; 32],
    stream_connection_id: u64,
) -> MirrorStreamKeyMaterial {
    use sha2::{Digest, Sha512};

    let mut first_stage = Sha512::new();
    first_stage.update(unwrapped_fairplay_key);
    first_stage.update(pair_verify_shared_secret);
    let eaes_hash: zeroize::Zeroizing<[u8; 64]> =
        zeroize::Zeroizing::new(first_stage.finalize().into());

    let stream_id = stream_connection_id.to_string();
    let mut key_hash = Sha512::new();
    key_hash.update(b"AirPlayStreamKey");
    key_hash.update(stream_id.as_bytes());
    key_hash.update(&eaes_hash[..16]);
    let key_digest: zeroize::Zeroizing<[u8; 64]> =
        zeroize::Zeroizing::new(key_hash.finalize().into());

    let mut iv_hash = Sha512::new();
    iv_hash.update(b"AirPlayStreamIv");
    iv_hash.update(stream_id.as_bytes());
    iv_hash.update(&eaes_hash[..16]);
    let iv_digest: zeroize::Zeroizing<[u8; 64]> =
        zeroize::Zeroizing::new(iv_hash.finalize().into());

    let mut key = [0u8; AES_BLOCK_BYTES];
    let mut iv = [0u8; AES_BLOCK_BYTES];
    key.copy_from_slice(&key_digest[..AES_BLOCK_BYTES]);
    iv.copy_from_slice(&iv_digest[..AES_BLOCK_BYTES]);

    MirrorStreamKeyMaterial { key, iv }
}

/// Derive legacy type-110 stream key material when Pair-Verify/ECDH mixing
/// is not negotiated.
///
/// Legacy AirPlay uses the unwrapped FairPlay session key directly as the
/// input to the stream KDF and uses the legacy uppercase AirPlayStreamIV
/// label. This function deliberately takes no Pair-Verify secret so callers
/// cannot accidentally mix an unrelated secret into legacy sessions.
pub fn derive_legacy_mirror_stream_key_material(
    unwrapped_fairplay_key: &[u8; AES_BLOCK_BYTES],
    stream_connection_id: u64,
) -> MirrorStreamKeyMaterial {
    use sha2::{Digest, Sha512};

    let stream_id = stream_connection_id.to_string();

    let mut key_hash = Sha512::new();
    key_hash.update(b"AirPlayStreamKey");
    key_hash.update(stream_id.as_bytes());
    key_hash.update(unwrapped_fairplay_key);
    let key_digest: zeroize::Zeroizing<[u8; 64]> =
        zeroize::Zeroizing::new(key_hash.finalize().into());

    let mut iv_hash = Sha512::new();
    iv_hash.update(b"AirPlayStreamIV");
    iv_hash.update(stream_id.as_bytes());
    iv_hash.update(unwrapped_fairplay_key);
    let iv_digest: zeroize::Zeroizing<[u8; 64]> =
        zeroize::Zeroizing::new(iv_hash.finalize().into());

    let mut key = [0u8; AES_BLOCK_BYTES];
    let mut iv = [0u8; AES_BLOCK_BYTES];
    key.copy_from_slice(&key_digest[..AES_BLOCK_BYTES]);
    iv.copy_from_slice(&iv_digest[..AES_BLOCK_BYTES]);

    MirrorStreamKeyMaterial { key, iv }
}

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct MirrorStreamKeyMaterial {
    key: [u8; AES_BLOCK_BYTES],
    iv: [u8; AES_BLOCK_BYTES],
}

impl std::fmt::Debug for MirrorStreamKeyMaterial {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MirrorStreamKeyMaterial")
            .field("key", &"[REDACTED]")
            .field("iv", &"[REDACTED]")
            .finish()
    }
}

impl MirrorStreamKeyMaterial {
    /// Build stream key material supplied by an authorized protocol provider.
    ///
    /// This is the preferred boundary for integrations that already completed
    /// the protocol-specific key negotiation. The inputs are consumed and
    /// zeroized on drop; this function does not derive, unwrap, or validate
    /// protocol credentials.
    pub fn from_provider_output(
        key: zeroize::Zeroizing<[u8; AES_BLOCK_BYTES]>,
        iv: zeroize::Zeroizing<[u8; AES_BLOCK_BYTES]>,
    ) -> Self {
        Self { key: *key, iv: *iv }
    }

    pub fn key(&self) -> &[u8; AES_BLOCK_BYTES] {
        &self.key
    }

    pub fn iv(&self) -> &[u8; AES_BLOCK_BYTES] {
        &self.iv
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorCryptoError {
    CounterExhausted,
}

impl std::fmt::Display for MirrorCryptoError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CounterExhausted => formatter.write_str("AES-CTR counter exhausted"),
        }
    }
}

impl std::error::Error for MirrorCryptoError {}

/// Stateful AES-128-CTR decryptor for one AirPlay mirror TCP stream.
///
/// Counter bytes are incremented as a big-endian 128-bit integer. The
/// keystream remains continuous across packet boundaries, including a
/// partially consumed AES block at the end of a payload.
/// The AES-128 implementation is built with its `zeroize` feature enabled,
/// so its expanded backend key schedule is cleared when this field is dropped.
pub struct MirrorStreamCipher {
    cipher: Aes128,
    /// Counter for the next keystream block that has not yet been generated.
    counter: [u8; AES_BLOCK_BYTES],
    /// Cached keystream block, retained when a TCP media packet ends mid-block.
    keystream_block: [u8; AES_BLOCK_BYTES],
    /// Next byte in `keystream_block`; AES_BLOCK_BYTES means no cached bytes remain.
    keystream_offset: usize,
}

impl Drop for MirrorStreamCipher {
    fn drop(&mut self) {
        self.counter.zeroize();
        self.keystream_block.zeroize();
        self.keystream_offset = AES_BLOCK_BYTES;
    }
}

impl std::fmt::Debug for MirrorStreamCipher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MirrorStreamCipher")
            .field("counter", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl MirrorStreamCipher {
    pub fn new(material: &MirrorStreamKeyMaterial) -> Self {
        Self {
            cipher: Aes128::new_from_slice(&material.key)
                .expect("AES-128 key material always has 16 bytes"),
            counter: material.iv,
            keystream_block: [0u8; AES_BLOCK_BYTES],
            keystream_offset: AES_BLOCK_BYTES,
        }
    }

    /// Decrypt one complete mirror payload in place.
    ///
    /// The byte offset within the current AES block is retained between calls:
    /// TCP media packet boundaries do not reset or round the CTR keystream.
    pub fn decrypt_packet(&mut self, payload: &mut [u8]) -> Result<(), MirrorCryptoError> {
        let cached_bytes = AES_BLOCK_BYTES.saturating_sub(self.keystream_offset);
        let bytes_requiring_new_blocks = payload.len().saturating_sub(cached_bytes);
        let block_count = bytes_requiring_new_blocks.div_ceil(AES_BLOCK_BYTES);
        if !counter_can_advance(&self.counter, block_count) {
            return Err(MirrorCryptoError::CounterExhausted);
        }

        for byte in payload.iter_mut() {
            if self.keystream_offset == AES_BLOCK_BYTES {
                let mut counter_block = Block::<Aes128>::clone_from_slice(&self.counter);
                self.cipher.encrypt_block(&mut counter_block);
                self.keystream_block.copy_from_slice(&counter_block);
                counter_block.zeroize();
                increment_counter(&mut self.counter)?;
                self.keystream_offset = 0;
            }

            *byte ^= self.keystream_block[self.keystream_offset];
            self.keystream_offset += 1;
        }
        Ok(())
    }
}

/// Check counter capacity before mutating plaintext. This makes exhaustion
/// atomic: callers never receive a partially decrypted payload on error.
fn counter_can_advance(counter: &[u8; AES_BLOCK_BYTES], blocks: usize) -> bool {
    let value = u128::from_be_bytes(*counter);
    value.checked_add(blocks as u128).is_some()
}

fn increment_counter(counter: &mut [u8; AES_BLOCK_BYTES]) -> Result<(), MirrorCryptoError> {
    for byte in counter.iter_mut().rev() {
        let (next, carry) = byte.overflowing_add(1);
        *byte = next;
        if !carry {
            return Ok(());
        }
    }
    Err(MirrorCryptoError::CounterExhausted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::Zeroizing;

    fn hex<const N: usize>(value: &str) -> [u8; N] {
        assert_eq!(value.len(), N * 2);
        let mut output = [0u8; N];
        for (index, byte) in output.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
                .expect("valid hexadecimal test vector");
        }
        output
    }

    #[test]
    fn derives_airplay_type_110_stream_key_and_iv_from_sha512_vector() {
        // Independently calculated SHA-512 vector:
        // aes key = 00..0f, ECDH secret = 20..3f,
        // streamConnectionID = 0x123456789abcdef0 (unsigned decimal).
        let mut fairplay_key = [0u8; AES_BLOCK_BYTES];
        for (index, byte) in fairplay_key.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let mut shared_secret = [0u8; 32];
        for (index, byte) in shared_secret.iter_mut().enumerate() {
            *byte = (index + 32) as u8;
        }

        let material =
            derive_mirror_stream_key_material(&fairplay_key, &shared_secret, 0x1234_5678_9ABC_DEF0);
        assert_eq!(material.key(), &hex("1c6d4d16d1633cb6d4bee09c265478f4"));
        assert_eq!(material.iv(), &hex("ff218b20afecfb9080fb49c44599e014"));
    }

    #[test]
    fn derives_legacy_stream_key_material_without_pair_verify_mix() {
        let material = derive_legacy_mirror_stream_key_material(
            &hex("000102030405060708090a0b0c0d0e0f"),
            0x1234_5678_9ABC_DEF0,
        );

        // Independent SHA-512 vector for the legacy KDF:
        // key = SHA512("AirPlayStreamKey" + decimal(id) + aeskey)[0..16]
        // iv  = SHA512("AirPlayStreamIV"  + decimal(id) + aeskey)[0..16]
        assert_eq!(material.key(), &hex("22a3bf674cf5a5a88899d6ffcd381d68"));
        assert_eq!(material.iv(), &hex("cc0a414d74b109201a12fff7d3b2aa42"));
    }

    #[test]
    fn stream_key_derivation_uses_unsigned_decimal_stream_connection_id() {
        let material =
            derive_mirror_stream_key_material(&[0x11; AES_BLOCK_BYTES], &[0x22; 32], u64::MAX);
        let expected = derive_mirror_stream_key_material(
            &[0x11; AES_BLOCK_BYTES],
            &[0x22; 32],
            18_446_744_073_709_551_615,
        );
        assert_eq!(material.key(), expected.key());
        assert_eq!(material.iv(), expected.iv());
    }

    #[test]
    fn aes_backend_expanded_key_schedule_is_zeroized_on_drop() {
        fn assert_zeroize_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<Aes128>();
    }

    #[test]
    fn accepts_explicit_provider_output_without_deriving_material() {
        let key = Zeroizing::new([0xA5; AES_BLOCK_BYTES]);
        let iv = Zeroizing::new([0x5A; AES_BLOCK_BYTES]);
        let material = MirrorStreamKeyMaterial::from_provider_output(key, iv);
        assert_eq!(material.key(), &[0xA5; AES_BLOCK_BYTES]);
        assert_eq!(material.iv(), &[0x5A; AES_BLOCK_BYTES]);
    }

    #[test]
    fn key_material_debug_output_never_exposes_key_or_iv() {
        let material = MirrorStreamKeyMaterial {
            key: [0xA5; AES_BLOCK_BYTES],
            iv: [0x5A; AES_BLOCK_BYTES],
        };
        let debug = format!("{material:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("A5"));
        assert!(!debug.contains("5A"));
    }

    #[test]
    fn provider_supplied_key_and_iv_drive_aes_ctr_decryption() {
        // NIST SP 800-38A AES-128-CTR vector. Supplying it through the same
        // constructor used by the FairPlay provider verifies that provider
        // output, rather than a locally-derived substitute, initializes AES.
        let material = MirrorStreamKeyMaterial::from_provider_output(
            Zeroizing::new(hex("2b7e151628aed2a6abf7158809cf4f3c")),
            Zeroizing::new(hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff")),
        );
        let mut cipher = MirrorStreamCipher::new(&material);
        let mut payload: [u8; AES_BLOCK_BYTES] = hex("6bc1bee22e409f96e93d7e117393172a");
        cipher.decrypt_packet(&mut payload).expect("decrypt block");
        assert_eq!(payload, hex("874d6191b620e3261bef6864990db6ce"));
    }

    #[test]
    fn aes_ctr_keystream_continues_across_partial_packet_boundaries() {
        let material = MirrorStreamKeyMaterial::from_provider_output(
            Zeroizing::new(hex("2b7e151628aed2a6abf7158809cf4f3c")),
            Zeroizing::new(hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff")),
        );

        // Decrypt the same 32-byte ciphertext as one payload and as 7+25
        // bytes. A stream cipher must produce identical plaintext regardless
        // of how the TCP receiver partitions the encrypted byte stream.
        let ciphertext =
            hex::<32>("874d6191b620e3261bef6864990db6ceae1e5f7b7d5a2d2c5e5f4c8d9a0b1c2d");

        let mut whole = ciphertext;
        let mut whole_cipher = MirrorStreamCipher::new(&material);
        whole_cipher
            .decrypt_packet(&mut whole)
            .expect("decrypt complete payload");

        let mut split_cipher = MirrorStreamCipher::new(&material);
        let mut first = ciphertext[..7].to_vec();
        let mut second = ciphertext[7..].to_vec();
        split_cipher
            .decrypt_packet(&mut first)
            .expect("decrypt first partial packet");
        split_cipher
            .decrypt_packet(&mut second)
            .expect("decrypt second packet");

        let mut split = first;
        split.extend_from_slice(&second);
        assert_eq!(split, whole);
    }

    #[test]
    fn separate_provider_sessions_do_not_share_cipher_state_or_keys() {
        let first_material = MirrorStreamKeyMaterial::from_provider_output(
            Zeroizing::new([0xA5; AES_BLOCK_BYTES]),
            Zeroizing::new([0x5A; AES_BLOCK_BYTES]),
        );
        let second_material = MirrorStreamKeyMaterial::from_provider_output(
            Zeroizing::new([0xA6; AES_BLOCK_BYTES]),
            Zeroizing::new([0x5B; AES_BLOCK_BYTES]),
        );

        let mut first = MirrorStreamCipher::new(&first_material);
        let mut second = MirrorStreamCipher::new(&second_material);
        let mut first_payload = [0x3C; AES_BLOCK_BYTES];
        let mut second_payload = [0x3C; AES_BLOCK_BYTES];
        first
            .decrypt_packet(&mut first_payload)
            .expect("first session");
        second
            .decrypt_packet(&mut second_payload)
            .expect("second session");
        assert_ne!(
            first_payload, second_payload,
            "different provider key material must produce independent stream output"
        );

        // A reconnect starts from its own IV/counter and cannot inherit the
        // prior session's advanced CTR position.
        let mut reconnected = MirrorStreamCipher::new(&second_material);
        let mut reconnect_payload = [0x3C; AES_BLOCK_BYTES];
        reconnected
            .decrypt_packet(&mut reconnect_payload)
            .expect("reconnected session starts with a fresh CTR state");
        assert_eq!(
            reconnect_payload, second_payload,
            "a fresh session with the same key and IV must start from the initial counter"
        );
    }
}

//! Independent AirPlay mirror-stream cryptographic primitives.
//!
//! This module does not implement FairPlay key unwrapping. The production
//! media path accepts per-stream AES key/IV material supplied by an authorized
//! FairPlay provider, then decrypts type-110 video payloads. The legacy
//! derivation helper below is retained only for compatibility and is not used
//! by the provider-backed RTSP media path.
//! AES-CTR keystream position remains continuous across all video payload bytes,
//! including partial blocks split by TCP media-packet boundaries.

use aes::{
    Aes128,
    cipher::{Block, BlockEncrypt, KeyInit},
};
use sha2::{Digest, Sha512};
use zeroize::{Zeroize, ZeroizeOnDrop};

const AES_BLOCK_BYTES: usize = 16;
const FAIRPLAY_KEY_BYTES: usize = 16;
const X25519_SHARED_SECRET_BYTES: usize = 32;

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
    InvalidFairPlayKeyLength(usize),
    InvalidSharedSecretLength(usize),
    CounterExhausted,
}

impl std::fmt::Display for MirrorCryptoError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidFairPlayKeyLength(length) => {
                write!(
                    formatter,
                    "FairPlay video key must be 16 bytes, got {length}"
                )
            }
            Self::InvalidSharedSecretLength(length) => {
                write!(
                    formatter,
                    "X25519 shared secret must be 32 bytes, got {length}"
                )
            }
            Self::CounterExhausted => formatter.write_str("AES-CTR counter exhausted"),
        }
    }
}

impl std::error::Error for MirrorCryptoError {}

/// Experimental legacy key derivation retained for regression tests only.
///
/// This construction is not verified against an authoritative AirPlay
/// specification or a captured, successful iPhone session. It does not
/// unwrap the sender's FairPlay ekey and MUST NOT be used by the production
/// media path. Production stream keys must come from an independently
/// validated FairPlay provider via `MirrorStreamKeyMaterial::from_provider_output`.
pub fn derive_mirror_stream_keys(
    fairplay_video_key: &[u8],
    pair_verify_shared_secret: Option<&[u8]>,
    stream_connection_id: u64,
) -> Result<MirrorStreamKeyMaterial, MirrorCryptoError> {
    if fairplay_video_key.len() != FAIRPLAY_KEY_BYTES {
        return Err(MirrorCryptoError::InvalidFairPlayKeyLength(
            fairplay_video_key.len(),
        ));
    }

    // These legacy derivation branches are preserved only to keep their
    // deterministic behavior covered by regression tests. Their protocol
    // correctness has not been established; do not route production traffic
    // through this helper.
    let mut seed: [u8; FAIRPLAY_KEY_BYTES] = match pair_verify_shared_secret {
        Some(shared_secret) => {
            if shared_secret.len() != X25519_SHARED_SECRET_BYTES {
                return Err(MirrorCryptoError::InvalidSharedSecretLength(
                    shared_secret.len(),
                ));
            }
            let mut digest = Sha512::new();
            digest.update(fairplay_video_key);
            digest.update(shared_secret);
            let digest = digest.finalize();
            let mut seed = [0u8; FAIRPLAY_KEY_BYTES];
            seed.copy_from_slice(&digest[..FAIRPLAY_KEY_BYTES]);
            seed
        }
        None => {
            let mut seed = [0u8; FAIRPLAY_KEY_BYTES];
            seed.copy_from_slice(fairplay_video_key);
            seed
        }
    };

    let stream_id = stream_connection_id.to_string();
    let key_label = format!("AirPlayStreamKey{stream_id}");
    let iv_label = format!("AirPlayStreamIV{stream_id}");

    let mut key_digest = Sha512::new();
    key_digest.update(key_label.as_bytes());
    key_digest.update(seed);
    let key_hash = key_digest.finalize();

    let mut iv_digest = Sha512::new();
    iv_digest.update(iv_label.as_bytes());
    iv_digest.update(seed);
    let iv_hash = iv_digest.finalize();

    let mut key = [0u8; AES_BLOCK_BYTES];
    let mut iv = [0u8; AES_BLOCK_BYTES];
    key.copy_from_slice(&key_hash[..AES_BLOCK_BYTES]);
    iv.copy_from_slice(&iv_hash[..AES_BLOCK_BYTES]);
    seed.zeroize();

    Ok(MirrorStreamKeyMaterial { key, iv })
}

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
            .expect("reconnected session");
        assert_eq!(reconnect_payload, second_payload);
    }

    #[test]
    fn partial_payload_consumes_the_rest_of_its_counter_block() {
        let material = MirrorStreamKeyMaterial {
            key: [0x11; AES_BLOCK_BYTES],
            iv: [0x22; AES_BLOCK_BYTES],
        };
        let mut whole = vec![0u8; 63];
        let mut reference = MirrorStreamCipher::new(&material);
        reference
            .decrypt_packet(&mut whole)
            .expect("reference stream");

        let mut split = MirrorStreamCipher::new(&material);
        let mut first = vec![0u8; 17];
        let mut second = vec![0u8; 31];
        split.decrypt_packet(&mut first).expect("first packet");
        split.decrypt_packet(&mut second).expect("second packet");

        assert_eq!(&whole[..17], first.as_slice());
        assert_eq!(&whole[17..48], second.as_slice());
    }

    #[test]
    fn discarded_video_packet_keeps_ctr_synchronized_for_following_idr() {
        let material = MirrorStreamKeyMaterial {
            key: [0x37; AES_BLOCK_BYTES],
            iv: [0x91; AES_BLOCK_BYTES],
        };
        let discarded_delta_packet = [0xA5; 19];
        let idr_packet = [0x5A; 24];

        // The RTSP recovery gate decrypts delta pictures but does not submit
        // them to the decoder. The next IDR must use the advanced CTR state.
        let mut stream = MirrorStreamCipher::new(&material);
        let mut discarded = discarded_delta_packet;
        stream
            .decrypt_packet(&mut discarded)
            .expect("decrypt discarded delta packet");
        let mut recovered_idr = idr_packet;
        stream
            .decrypt_packet(&mut recovered_idr)
            .expect("decrypt following IDR");

        let mut reference = MirrorStreamCipher::new(&material);
        let mut reference_delta = discarded_delta_packet;
        reference
            .decrypt_packet(&mut reference_delta)
            .expect("advance reference over delta packet");
        let mut expected_idr = idr_packet;
        reference
            .decrypt_packet(&mut expected_idr)
            .expect("decrypt reference IDR");
        assert_eq!(recovered_idr, expected_idr);

        let mut unsynchronized = MirrorStreamCipher::new(&material);
        let mut incorrectly_decrypted_idr = idr_packet;
        unsynchronized
            .decrypt_packet(&mut incorrectly_decrypted_idr)
            .expect("decrypt IDR from fresh cipher");
        assert_ne!(recovered_idr, incorrectly_decrypted_idr);
    }

    #[test]
    fn derives_distinct_keys_for_stream_ids() {
        let fairplay_key = [0x5a; FAIRPLAY_KEY_BYTES];
        let first = derive_mirror_stream_keys(&fairplay_key, None, 7).unwrap();
        let second = derive_mirror_stream_keys(&fairplay_key, None, 8).unwrap();
        assert_ne!(first.key(), second.key());
        assert_ne!(first.iv(), second.iv());
    }

    #[test]
    fn derives_expected_legacy_stream_key_and_iv_vector() {
        let material = derive_mirror_stream_keys(&[0x5a; 16], None, 7).unwrap();
        assert_eq!(material.key(), &hex("fd5d96a562458132f0570f3e6767ec94"));
        assert_eq!(material.iv(), &hex("9aed3fdb8c1a350dd4c9196598126771"));
    }

    #[test]
    fn includes_pair_verify_secret_when_supplied() {
        let fairplay_key = [0x5a; FAIRPLAY_KEY_BYTES];
        let shared_secret = [0xa5; X25519_SHARED_SECRET_BYTES];
        let legacy = derive_mirror_stream_keys(&fairplay_key, None, 7).unwrap();
        let paired = derive_mirror_stream_keys(&fairplay_key, Some(&shared_secret), 7).unwrap();
        assert_ne!(legacy.key(), paired.key());
        assert_ne!(legacy.iv(), paired.iv());
    }

    #[test]
    fn derives_expected_pair_verify_stream_key_and_iv_vector() {
        let material = derive_mirror_stream_keys(&[0x5a; 16], Some(&[0xa5; 32]), 7).unwrap();
        assert_eq!(material.key(), &hex("3f8251c13e9102c0d002d64d323a4fe1"));
        assert_eq!(material.iv(), &hex("3adc1a20eae4a5efc7eec9b89ee39e35"));
    }

    #[test]
    fn rejects_invalid_secret_lengths() {
        assert_eq!(
            derive_mirror_stream_keys(&[0; 15], None, 1).unwrap_err(),
            MirrorCryptoError::InvalidFairPlayKeyLength(15)
        );
        assert_eq!(
            derive_mirror_stream_keys(&[0; 16], Some(&[0; 31]), 1).unwrap_err(),
            MirrorCryptoError::InvalidSharedSecretLength(31)
        );
    }

    #[test]
    fn fails_closed_without_partially_mutating_payload_when_counter_would_wrap() {
        let material = MirrorStreamKeyMaterial {
            key: [0; AES_BLOCK_BYTES],
            iv: [0xff; AES_BLOCK_BYTES],
        };
        let mut cipher = MirrorStreamCipher::new(&material);
        let mut payload = [0x5a; 17];
        assert_eq!(
            cipher.decrypt_packet(&mut payload),
            Err(MirrorCryptoError::CounterExhausted)
        );
        assert_eq!(payload, [0x5a; 17]);
    }

    #[test]
    fn counter_exhaustion_does_not_consume_cached_keystream_bytes() {
        let material = MirrorStreamKeyMaterial {
            key: [0x31; AES_BLOCK_BYTES],
            iv: {
                let mut iv = [0xff; AES_BLOCK_BYTES];
                iv[AES_BLOCK_BYTES - 1] = 0xfe;
                iv
            },
        };
        let mut actual = MirrorStreamCipher::new(&material);
        let mut expected = MirrorStreamCipher::new(&material);

        let mut first_actual = [0x11];
        let mut first_expected = [0x11];
        actual
            .decrypt_packet(&mut first_actual)
            .expect("consume one byte from the penultimate counter block");
        expected
            .decrypt_packet(&mut first_expected)
            .expect("advance reference cipher");

        // One byte would require a new counter block after the cached 15
        // bytes, but the 128-bit counter has no representable successor.
        let mut rejected = [0x22; AES_BLOCK_BYTES];
        assert_eq!(
            actual.decrypt_packet(&mut rejected),
            Err(MirrorCryptoError::CounterExhausted)
        );
        assert_eq!(rejected, [0x22; AES_BLOCK_BYTES]);

        // The rejected call must not consume the 15 cached bytes. A payload
        // that fits entirely in the cache still decrypts identically.
        let mut cached_actual = [0x33; AES_BLOCK_BYTES - 1];
        let mut cached_expected = [0x33; AES_BLOCK_BYTES - 1];
        actual
            .decrypt_packet(&mut cached_actual)
            .expect("consume remaining cached keystream");
        expected
            .decrypt_packet(&mut cached_expected)
            .expect("consume reference cached keystream");
        assert_eq!(cached_actual, cached_expected);
    }

    #[test]
    fn empty_payload_does_not_consume_a_counter_block() {
        let material = MirrorStreamKeyMaterial {
            key: [0x31; AES_BLOCK_BYTES],
            iv: [0x42; AES_BLOCK_BYTES],
        };
        let mut cipher = MirrorStreamCipher::new(&material);
        cipher.decrypt_packet(&mut []).expect("empty payload");
        let mut actual = [0u8; AES_BLOCK_BYTES];
        let mut expected = [0u8; AES_BLOCK_BYTES];
        let mut fresh = MirrorStreamCipher::new(&material);
        cipher
            .decrypt_packet(&mut actual)
            .expect("decrypt after empty payload");
        fresh
            .decrypt_packet(&mut expected)
            .expect("decrypt first block");
        assert_eq!(actual, expected);
    }
}

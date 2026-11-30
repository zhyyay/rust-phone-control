use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    ChaCha20Poly1305, Key, Nonce, Tag,
};

//! Bounded RTP packet inspection for the AirPlay type-96 audio track.
//!
//! This stage deliberately observes transport framing only. It does not guess
//! an AAC-ELD payload format or claim to decode audio until the sender's actual
//! packetization and encryption have been verified from captured packets.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RtpParseError {
    TooShort,
    UnsupportedVersion(u8),
    TruncatedCsrc,
    TruncatedExtension,
    InvalidPadding,
    EmptyPayload,

    #[test]
    fn parses_single_aac_eld_au_header() {
        // AU-header-length = 16 bits; AU-size = 24 bytes; AU-index = 0.
        let mut packet = vec![0x00, 0x10, 0x00, 0xC0];
        packet.extend(std::iter::repeat_n(0x5A, 24));
        let au = parse_aac_eld_access_unit(&packet).expect("parse AAC-ELD AU");
        assert_eq!(au.payload.len(), 24);
        assert!(au.payload.iter().all(|byte| *byte == 0x5A));
    }

    #[test]
    fn rejects_truncated_aac_eld_au() {
        assert_eq!(
            parse_aac_eld_access_unit(&[0, 0]),
            Err("AAC-ELD RTP payload is too short for an AU header")
        );
        assert_eq!(
            parse_aac_eld_access_unit(&[0, 15, 0, 0]),
            Err("AAC-ELD AU-header length is not a positive 16-bit multiple")
        );
        assert_eq!(
            parse_aac_eld_access_unit(&[0, 16, 0, 0]),
            Err("AAC-ELD AU-size is not byte aligned")
        );
    }

}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RtpPacket<'a> {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

/// Decrypts the AirPlay 2 audio RTP construction observed with a 32-byte
/// shared RTP key: ciphertext || Poly1305 tag || 8-byte transmitted nonce
/// suffix. The RTP timestamp and SSRC form the additional authenticated data.
pub(super) struct AudioRtpDecryptor {
    cipher: ChaCha20Poly1305,
}

impl AudioRtpDecryptor {
    pub fn new(shared_key: &[u8]) -> Option<Self> {
        if shared_key.len() != 32 {
            return None;
        }
        Some(Self {
            cipher: ChaCha20Poly1305::new(Key::from_slice(shared_key)),
        })
    }

    pub fn decrypt(&self, packet: &RtpPacket<'_>) -> Result<Vec<u8>, &'static str> {
        const TAG_BYTES: usize = 16;
        const NONCE_SUFFIX_BYTES: usize = 8;
        if packet.payload.len() < TAG_BYTES + NONCE_SUFFIX_BYTES {
            return Err("encrypted audio payload is shorter than tag+nonce");
        }

        let split = packet.payload.len() - TAG_BYTES - NONCE_SUFFIX_BYTES;
        let (ciphertext, trailer) = packet.payload.split_at(split);
        let (tag_bytes, nonce_suffix) = trailer.split_at(TAG_BYTES);

        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[4..12].copy_from_slice(nonce_suffix);

        let mut plaintext = ciphertext.to_vec();
        let mut aad = [0u8; 8];
        aad[..4].copy_from_slice(&packet.timestamp.to_be_bytes());
        aad[4..].copy_from_slice(&packet.ssrc.to_be_bytes());

        self.cipher
            .decrypt_in_place_detached(
                Nonce::from_slice(&nonce_bytes),
                &aad,
                &mut plaintext,
                Tag::from_slice(tag_bytes),
            )
            .map_err(|_| "AirPlay audio RTP authentication failed")?;

        Ok(plaintext)
    }
}

pub(super) fn parse_rtp_packet(bytes: &[u8]) -> Result<RtpPacket<'_>, RtpParseError> {
    if bytes.len() < 12 {
        return Err(RtpParseError::TooShort);
    }
    let version = bytes[0] >> 6;
    if version != 2 {
        return Err(RtpParseError::UnsupportedVersion(version));
    }
    let csrc_count = usize::from(bytes[0] & 0x0f);
    let has_extension = bytes[0] & 0x10 != 0;
    let has_padding = bytes[0] & 0x20 != 0;
    let csrc_bytes = csrc_count.checked_mul(4).ok_or(RtpParseError::TruncatedCsrc)?;
    let mut offset = 12usize.checked_add(csrc_bytes).ok_or(RtpParseError::TruncatedCsrc)?;
    if offset > bytes.len() {
        return Err(RtpParseError::TruncatedCsrc);
    }
    if has_extension {
        if bytes.len().saturating_sub(offset) < 4 {
            return Err(RtpParseError::TruncatedExtension);
        }
        let words = usize::from(u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]));
        let extension_bytes = words.checked_mul(4).ok_or(RtpParseError::TruncatedExtension)?;
        offset = offset
            .checked_add(4)
            .and_then(|value| value.checked_add(extension_bytes))
            .ok_or(RtpParseError::TruncatedExtension)?;
        if offset > bytes.len() {
            return Err(RtpParseError::TruncatedExtension);
        }
    }
    let mut payload_end = bytes.len();
    if has_padding {
        let padding = usize::from(*bytes.last().ok_or(RtpParseError::InvalidPadding)?);
        if padding == 0 || padding > payload_end.saturating_sub(offset) {
            return Err(RtpParseError::InvalidPadding);
        }
        payload_end -= padding;
    }
    if payload_end <= offset {
        return Err(RtpParseError::EmptyPayload);
    }
    Ok(RtpPacket {
        marker: bytes[1] & 0x80 != 0,
        payload_type: bytes[1] & 0x7f,
        sequence: u16::from_be_bytes([bytes[2], bytes[3]]),
        timestamp: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        ssrc: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        payload: &bytes[offset..payload_end],
    })
}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AacEldAccessUnit<'a> {
    pub payload: &'a [u8],
}

/// Parse the MPEG-4 generic AU-header section used by the observed AAC-ELD
/// RTP profile. The default AAC-ELD profile uses a 13-bit AU-size field and a
/// 3-bit AU-index field. We deliberately reject ambiguous/truncated headers
/// instead of treating arbitrary decrypted bytes as AAC.
pub(super) fn parse_aac_eld_access_unit(
    plaintext: &[u8],
) -> Result<AacEldAccessUnit<'_>, &'static str> {
    if plaintext.len() < 4 {
        return Err("AAC-ELD RTP payload is too short for an AU header");
    }

    let au_header_bits = u16::from_be_bytes([plaintext[0], plaintext[1]]);
    if au_header_bits == 0 || au_header_bits % 16 != 0 {
        return Err("AAC-ELD AU-header length is not a positive 16-bit multiple");
    }

    let au_header_bytes = usize::from(au_header_bits / 8);
    if plaintext.len() < 2 + au_header_bytes {
        return Err("AAC-ELD AU-header section is truncated");
    }

    // One 16-bit AU header is sufficient for the normal one-frame-per-packet
    // case: 13 bits of AU-size followed by 3 bits of AU-index.
    if au_header_bytes < 2 {
        return Err("AAC-ELD RTP payload has no complete AU header");
    }

    let header = u16::from_be_bytes([plaintext[2], plaintext[3]]);
    let au_size_bits = usize::from(header >> 3);
    if au_size_bits == 0 || au_size_bits % 8 != 0 {
        return Err("AAC-ELD AU-size is not byte aligned");
    }

    let au_size = au_size_bits / 8;
    let payload_offset = 2 + au_header_bytes;
    let payload_end = payload_offset
        .checked_add(au_size)
        .ok_or("AAC-ELD AU payload length overflow")?;
    if payload_end > plaintext.len() {
        return Err("AAC-ELD AU payload is truncated");
    }

    Ok(AacEldAccessUnit {
        payload: &plaintext[payload_offset..payload_end],
    })
}

/// Tracks RTP sequence continuity with wrap-aware arithmetic. Reordered and
/// duplicate packets are counted separately from forward packet loss.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RtpSequenceTracker {
    last_sequence: Option<u16>,
    pub received: u64,
    pub lost: u64,
    pub reordered: u64,
    pub duplicates: u64,
}

impl RtpSequenceTracker {
    pub fn observe(&mut self, sequence: u16) {
        self.received = self.received.saturating_add(1);
        let Some(previous) = self.last_sequence else {
            self.last_sequence = Some(sequence);
            return;
        };
        let delta = sequence.wrapping_sub(previous);
        match delta {
            0 => self.duplicates = self.duplicates.saturating_add(1),
            1..=0x7fff => {
                self.lost = self.lost.saturating_add(u64::from(delta - 1));
                self.last_sequence = Some(sequence);
            }
            _ => self.reordered = self.reordered.saturating_add(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet_header(sequence: u16) -> Vec<u8> {
        let mut bytes = vec![0x80, 0xe0];
        bytes.extend_from_slice(&sequence.to_be_bytes());
        bytes.extend_from_slice(&0x0102_0304u32.to_be_bytes());
        bytes.extend_from_slice(&0xaabb_ccddu32.to_be_bytes());
        bytes.extend_from_slice(&[1, 2, 3]);
        bytes
    }

    #[test]
    fn parses_basic_rtp_header_and_payload() {
        let bytes = packet_header(0x1234);
        let packet = parse_rtp_packet(&bytes).unwrap();
        assert!(packet.marker);
        assert_eq!(packet.payload_type, 96);
        assert_eq!(packet.sequence, 0x1234);
        assert_eq!(packet.timestamp, 0x0102_0304);
        assert_eq!(packet.ssrc, 0xaabb_ccdd);
        assert_eq!(packet.payload, &[1, 2, 3]);
    }

    #[test]
    fn parses_csrc_extension_and_padding() {
        let mut bytes = vec![0xb1, 96, 0, 7, 0, 0, 0, 9, 0, 0, 0, 1];
        bytes.extend_from_slice(&[0, 0, 0, 2]); // one CSRC
        bytes.extend_from_slice(&[0xbe, 0xde, 0, 1]); // one extension word
        bytes.extend_from_slice(&[9, 8, 7, 6]);
        bytes.extend_from_slice(&[4, 5, 0, 2]); // two padding bytes
        let packet = parse_rtp_packet(&bytes).unwrap();
        assert_eq!(packet.sequence, 7);
        assert_eq!(packet.payload, &[4, 5]);
    }

    #[test]
    fn rejects_truncated_headers_extensions_and_bad_padding() {
        assert_eq!(parse_rtp_packet(&[0; 11]), Err(RtpParseError::TooShort));
        let mut csrc = vec![0x81, 96];
        csrc.resize(12, 0);
        assert_eq!(parse_rtp_packet(&csrc), Err(RtpParseError::TruncatedCsrc));
        let mut extension = packet_header(1);
        extension[0] |= 0x10;
        assert_eq!(parse_rtp_packet(&extension), Err(RtpParseError::TruncatedExtension));
        let mut padding = packet_header(1);
        padding[0] |= 0x20;
        padding[12] = 4;
        assert_eq!(parse_rtp_packet(&padding), Err(RtpParseError::InvalidPadding));
    }

    #[test]
    fn sequence_tracker_handles_loss_reordering_duplicates_and_wrap() {
        let mut tracker = RtpSequenceTracker::default();
        for sequence in [65534, 65535, 1, 1, 0, 2] {
            tracker.observe(sequence);
        }
        assert_eq!(tracker.received, 6);
        assert_eq!(tracker.lost, 1);
        assert_eq!(tracker.duplicates, 1);
        assert_eq!(tracker.reordered, 1);
    }
    #[test]
    fn parses_single_aac_eld_au_header() {
        // AU-header-length = 16 bits; AU-size = 24 bytes; AU-index = 0.
        let mut packet = vec![0x00, 0x10, 0x00, 0xC0];
        packet.extend(std::iter::repeat_n(0x5A, 24));
        let au = parse_aac_eld_access_unit(&packet).expect("parse AAC-ELD AU");
        assert_eq!(au.payload.len(), 24);
        assert!(au.payload.iter().all(|byte| *byte == 0x5A));
    }

    #[test]
    fn rejects_truncated_aac_eld_au() {
        assert_eq!(
            parse_aac_eld_access_unit(&[0, 0]),
            Err("AAC-ELD RTP payload is too short for an AU header")
        );
        assert_eq!(
            parse_aac_eld_access_unit(&[0, 15, 0, 0]),
            Err("AAC-ELD AU-header length is not a positive 16-bit multiple")
        );
        assert_eq!(
            parse_aac_eld_access_unit(&[0, 16, 0, 0]),
            Err("AAC-ELD AU-size is not byte aligned")
        );
    }

}



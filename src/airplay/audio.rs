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
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RtpPacket<'a> {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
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
    let csrc_bytes = csrc_count
        .checked_mul(4)
        .ok_or(RtpParseError::TruncatedCsrc)?;
    let mut offset = 12usize
        .checked_add(csrc_bytes)
        .ok_or(RtpParseError::TruncatedCsrc)?;
    if offset > bytes.len() {
        return Err(RtpParseError::TruncatedCsrc);
    }
    if has_extension {
        if bytes.len().saturating_sub(offset) < 4 {
            return Err(RtpParseError::TruncatedExtension);
        }
        let words = usize::from(u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]));
        let extension_bytes = words
            .checked_mul(4)
            .ok_or(RtpParseError::TruncatedExtension)?;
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
        assert_eq!(
            parse_rtp_packet(&extension),
            Err(RtpParseError::TruncatedExtension)
        );
        let mut padding = packet_header(1);
        padding[0] |= 0x20;
        // The final byte declares the padding length; four exceeds the
        // three-byte payload and must be rejected as invalid padding.
        padding[14] = 4;
        assert_eq!(
            parse_rtp_packet(&padding),
            Err(RtpParseError::InvalidPadding)
        );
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
}

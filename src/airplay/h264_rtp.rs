//! RFC 6184 H.264 depacketization for RTP packetization mode 1.
//!
//! This helper is intentionally not wired into the AirPlay screen-mirroring
//! transport: callers must select it only when negotiation identifies an
//! RTP/H.264 stream. It produces Annex-B access units and drops incomplete
//! access units after sequence gaps or malformed fragmentation.

use super::media::RtpPacket;

const START_CODE: &[u8; 4] = &[0, 0, 0, 1];
const MAX_ACCESS_UNIT_SIZE: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264RtpError {
    SequenceDiscontinuity { expected: u16, received: u16 },
    EmptyPayload,
    UnsupportedNalType(u8),
    InvalidStapA,
    InvalidFuA,
    FragmentSequence,
    AccessUnitTooLarge,
}

#[derive(Debug, Default)]
pub struct H264RtpDepacketizer {
    expected_sequence: Option<u16>,
    timestamp: Option<u32>,
    access_unit: Vec<u8>,
    fu_active: bool,
}

impl H264RtpDepacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push one RTP packet. Returns a complete Annex-B access unit only when
    /// the RTP marker bit closes the unit. A sequence gap discards the
    /// incomplete unit and reports the discontinuity.
    pub fn push(&mut self, packet: &RtpPacket<'_>) -> Result<Option<Vec<u8>>, H264RtpError> {
        if packet.payload.is_empty() {
            self.reset_access_unit();
            self.expected_sequence = Some(packet.sequence_number.wrapping_add(1));
            return Err(H264RtpError::EmptyPayload);
        }

        if let Some(expected) = self.expected_sequence {
            if packet.sequence_number != expected {
                self.reset_access_unit();
                self.expected_sequence = Some(packet.sequence_number.wrapping_add(1));
                return Err(H264RtpError::SequenceDiscontinuity {
                    expected,
                    received: packet.sequence_number,
                });
            }
        }
        self.expected_sequence = Some(packet.sequence_number.wrapping_add(1));

        if self
            .timestamp
            .is_some_and(|timestamp| timestamp != packet.timestamp)
        {
            self.reset_access_unit();
        }
        self.timestamp = Some(packet.timestamp);

        let payload = packet.payload;
        let nal_type = payload[0] & 0x1f;
        let result = match nal_type {
            1..=23 => {
                if self.fu_active {
                    Err(H264RtpError::FragmentSequence)
                } else {
                    self.append_nal(payload)
                }
            }
            24 => self.push_stap_a(payload),
            28 => self.push_fu_a(payload),
            other => Err(H264RtpError::UnsupportedNalType(other)),
        };

        if let Err(error) = result {
            self.reset_access_unit();
            return Err(error);
        }

        if packet.marker {
            if self.fu_active || self.access_unit.is_empty() {
                self.reset_access_unit();
                return Err(H264RtpError::FragmentSequence);
            }
            let completed = std::mem::take(&mut self.access_unit);
            self.timestamp = None;
            self.fu_active = false;
            return Ok(Some(completed));
        }
        Ok(None)
    }

    fn append_nal(&mut self, nal: &[u8]) -> Result<(), H264RtpError> {
        if nal.is_empty()
            || self
                .access_unit
                .len()
                .saturating_add(START_CODE.len())
                .saturating_add(nal.len())
                > MAX_ACCESS_UNIT_SIZE
        {
            return Err(H264RtpError::AccessUnitTooLarge);
        }
        self.access_unit.extend_from_slice(START_CODE);
        self.access_unit.extend_from_slice(nal);
        Ok(())
    }

    fn push_stap_a(&mut self, payload: &[u8]) -> Result<(), H264RtpError> {
        if self.fu_active || payload.len() < 4 {
            return Err(H264RtpError::InvalidStapA);
        }
        let mut offset = 1;
        let mut count = 0usize;
        while offset < payload.len() {
            if payload.len() - offset < 2 {
                return Err(H264RtpError::InvalidStapA);
            }
            let size = usize::from(u16::from_be_bytes([payload[offset], payload[offset + 1]]));
            offset += 2;
            let end = offset.checked_add(size).ok_or(H264RtpError::InvalidStapA)?;
            if size == 0 || end > payload.len() {
                return Err(H264RtpError::InvalidStapA);
            }
            let nal = &payload[offset..end];
            let nal_type = nal[0] & 0x1f;
            if !(1..=23).contains(&nal_type) {
                return Err(H264RtpError::InvalidStapA);
            }
            self.append_nal(nal)?;
            count += 1;
            offset = end;
        }
        if count == 0 {
            return Err(H264RtpError::InvalidStapA);
        }
        Ok(())
    }

    fn push_fu_a(&mut self, payload: &[u8]) -> Result<(), H264RtpError> {
        if payload.len() < 3 {
            return Err(H264RtpError::InvalidFuA);
        }
        let indicator = payload[0];
        let header = payload[1];
        let start = header & 0x80 != 0;
        let end = header & 0x40 != 0;
        let reserved = header & 0x20 != 0;
        let nal_type = header & 0x1f;
        if reserved || !(1..=23).contains(&nal_type) || (start && end) {
            return Err(H264RtpError::InvalidFuA);
        }

        if start {
            if self.fu_active {
                return Err(H264RtpError::InvalidFuA);
            }
            let reconstructed_header = (indicator & 0xe0) | nal_type;
            self.append_nal_header(reconstructed_header)?;
            self.fu_active = true;
        } else if !self.fu_active {
            return Err(H264RtpError::InvalidFuA);
        }

        let fragment = &payload[2..];
        if self.access_unit.len().saturating_add(fragment.len()) > MAX_ACCESS_UNIT_SIZE {
            return Err(H264RtpError::AccessUnitTooLarge);
        }
        self.access_unit.extend_from_slice(fragment);
        if end {
            self.fu_active = false;
        }
        Ok(())
    }

    fn append_nal_header(&mut self, header: u8) -> Result<(), H264RtpError> {
        if self.access_unit.len().saturating_add(5) > MAX_ACCESS_UNIT_SIZE {
            return Err(H264RtpError::AccessUnitTooLarge);
        }
        self.access_unit.extend_from_slice(START_CODE);
        self.access_unit.push(header);
        Ok(())
    }

    fn reset_access_unit(&mut self) {
        self.timestamp = None;
        self.access_unit.clear();
        self.fu_active = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::media::parse_rtp_packet;

    fn packet(sequence: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x80, (if marker { 0x80 } else { 0 }) | 96];
        bytes.extend_from_slice(&sequence.to_be_bytes());
        bytes.extend_from_slice(&timestamp.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn assembles_single_nal_into_annex_b_access_unit() {
        let bytes = packet(10, 7, true, &[0x65, 0xAA]);
        let parsed = parse_rtp_packet(&bytes).unwrap();
        let output = H264RtpDepacketizer::new().push(&parsed).unwrap().unwrap();
        assert_eq!(output, [0, 0, 0, 1, 0x65, 0xAA]);
    }

    #[test]
    fn reassembles_fu_a_fragments_and_checks_sequence() {
        let first = packet(20, 9, false, &[0x7c, 0x85, 0xAA]);
        let last = packet(21, 9, true, &[0x7c, 0x45, 0xBB]);
        let mut depacketizer = H264RtpDepacketizer::new();
        assert!(
            depacketizer
                .push(&parse_rtp_packet(&first).unwrap())
                .unwrap()
                .is_none()
        );
        let output = depacketizer
            .push(&parse_rtp_packet(&last).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(output, [0, 0, 0, 1, 0x65, 0xAA, 0xBB]);
    }

    #[test]
    fn drops_access_unit_after_sequence_gap() {
        let first = packet(30, 11, false, &[0x61, 0xAA]);
        let skipped = packet(32, 11, true, &[0x61, 0xBB]);
        let mut depacketizer = H264RtpDepacketizer::new();
        assert!(
            depacketizer
                .push(&parse_rtp_packet(&first).unwrap())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            depacketizer.push(&parse_rtp_packet(&skipped).unwrap()),
            Err(H264RtpError::SequenceDiscontinuity {
                expected: 31,
                received: 32
            })
        );
    }

    #[test]
    fn parses_stap_a_and_rejects_truncated_nal_length() {
        let valid = packet(1, 1, true, &[0x78, 0, 2, 0x67, 0x11, 0, 2, 0x68, 0x22]);
        let output = H264RtpDepacketizer::new()
            .push(&parse_rtp_packet(&valid).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(output, [0, 0, 0, 1, 0x67, 0x11, 0, 0, 0, 1, 0x68, 0x22]);

        let invalid = packet(2, 2, true, &[0x78, 0, 5, 0x67]);
        assert_eq!(
            H264RtpDepacketizer::new().push(&parse_rtp_packet(&invalid).unwrap()),
            Err(H264RtpError::InvalidStapA)
        );
    }

    #[test]
    fn discards_incomplete_fu_a_when_marker_arrives() {
        let bytes = packet(4, 3, true, &[0x7c, 0x85, 0xAA]);
        assert_eq!(
            H264RtpDepacketizer::new().push(&parse_rtp_packet(&bytes).unwrap()),
            Err(H264RtpError::FragmentSequence)
        );
    }

    #[test]
    fn accepts_sequence_number_wraparound() {
        let first = packet(u16::MAX, 5, false, &[0x61, 0xAA]);
        let last = packet(0, 5, true, &[0x61, 0xBB]);
        let mut depacketizer = H264RtpDepacketizer::new();
        assert!(
            depacketizer
                .push(&parse_rtp_packet(&first).unwrap())
                .unwrap()
                .is_none()
        );
        let output = depacketizer
            .push(&parse_rtp_packet(&last).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(output, [0, 0, 0, 1, 0x61, 0xAA, 0, 0, 0, 1, 0x61, 0xBB]);
    }

    #[test]
    fn timestamp_change_discards_previous_incomplete_access_unit() {
        let stale = packet(10, 100, false, &[0x61, 0xAA]);
        let current = packet(11, 101, true, &[0x65, 0xBB]);
        let mut depacketizer = H264RtpDepacketizer::new();
        assert!(
            depacketizer
                .push(&parse_rtp_packet(&stale).unwrap())
                .unwrap()
                .is_none()
        );
        let output = depacketizer
            .push(&parse_rtp_packet(&current).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(output, [0, 0, 0, 1, 0x65, 0xBB]);
    }

    #[test]
    fn reassembles_three_fu_a_fragments() {
        let start = packet(20, 9, false, &[0x7c, 0x85, 0xAA]);
        let middle = packet(21, 9, false, &[0x7c, 0x05, 0xBB]);
        let end = packet(22, 9, true, &[0x7c, 0x45, 0xCC]);
        let mut depacketizer = H264RtpDepacketizer::new();
        for bytes in [&start, &middle] {
            assert!(
                depacketizer
                    .push(&parse_rtp_packet(bytes).unwrap())
                    .unwrap()
                    .is_none()
            );
        }
        let output = depacketizer
            .push(&parse_rtp_packet(&end).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(output, [0, 0, 0, 1, 0x65, 0xAA, 0xBB, 0xCC]);
    }
}

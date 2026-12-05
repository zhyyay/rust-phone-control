//! Loopback RTP/H.264 ingest for an external AirPlay receiver pipeline.
//!
//! Accepts RFC 6184 single-NAL, STAP-A and FU-A packets, reassembles complete
//! access units in sender order, and forwards Annex-B units through a bounded
//! queue. Only localhost clients are accepted. This is transport/depacketization
//! only: it does not decrypt AirPlay/FairPlay payloads.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::media::{RtpPacket, parse_rtp_packet};

pub const MAX_H264_ACCESS_UNIT_SIZE: usize = 8 * 1024 * 1024;
/// Keep at most two complete access units waiting for decode (about 33 ms at 60 fps).
/// If the decoder falls behind, the existing IDR recovery path prevents stale-frame playback.
pub const DEFAULT_RTP_QUEUE_CAPACITY: usize = 2;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const ANNEX_B_START_CODE: &[u8] = &[0, 0, 0, 1];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264RtpError {
    EmptyPayload,
    UnsupportedPacketization(u8),
    InvalidStapA,
    InvalidFuA,
    FragmentSequence,
    AccessUnitTooLarge,
}

impl std::fmt::Display for H264RtpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyPayload => f.write_str("empty H.264 RTP payload"),
            Self::UnsupportedPacketization(kind) => {
                write!(f, "unsupported H.264 RTP packetization type {kind}")
            }
            Self::InvalidStapA => f.write_str("malformed H.264 STAP-A packet"),
            Self::InvalidFuA => f.write_str("malformed H.264 FU-A packet"),
            Self::FragmentSequence => f.write_str("H.264 FU-A fragment sequence is discontinuous"),
            Self::AccessUnitTooLarge => {
                f.write_str("H.264 RTP access unit exceeds the configured limit")
            }
        }
    }
}

impl std::error::Error for H264RtpError {}

/// Reassembles one RTP stream into complete Annex-B H.264 access units.
#[derive(Default)]
pub struct H264RtpAssembler {
    timestamp: Option<u32>,
    last_sequence: Option<u16>,
    access_unit: Vec<u8>,
    fu_active: bool,
    fu_nal_header: Option<u8>,
    discard_until_marker: bool,
    recovery_required: bool,
    ssrc: Option<u32>,
    stream_generation: u64,
}

impl H264RtpAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push one parsed RTP packet. Incomplete access units are never emitted.
    pub fn push(&mut self, packet: &RtpPacket<'_>) -> Result<Option<Vec<u8>>, H264RtpError> {
        if self.ssrc.is_some_and(|ssrc| ssrc != packet.ssrc) {
            // A new synchronization source is a new RTP stream. Discard any
            // partial access unit and require a fresh decoder reference chain.
            self.recovery_required = true;
            self.stream_generation = self.stream_generation.wrapping_add(1);
            self.reset_access_unit();
            self.discard_until_marker = false;
            self.timestamp = None;
            self.last_sequence = None;
        }
        self.ssrc = Some(packet.ssrc);

        if packet.payload.is_empty() {
            self.recovery_required = true;
            self.reset_access_unit();
            self.discard_until_marker = !packet.marker;
            self.last_sequence = Some(packet.sequence_number);
            self.timestamp = if packet.marker {
                None
            } else {
                Some(packet.timestamp)
            };
            return Err(H264RtpError::EmptyPayload);
        }

        let sequence_gap = self
            .last_sequence
            .is_some_and(|previous| packet.sequence_number != previous.wrapping_add(1));
        let new_timestamp = self
            .timestamp
            .is_some_and(|timestamp| timestamp != packet.timestamp);
        if new_timestamp {
            // A new RTP timestamp starts a new video access unit. If the
            // previous unit never reached its marker, treat it as packet loss.
            if !self.access_unit.is_empty() || self.fu_active {
                self.recovery_required = true;
            }
            self.reset_access_unit();
            self.discard_until_marker = false;
        } else if sequence_gap {
            self.recovery_required = true;
            // A missing packet invalidates the entire current access unit,
            // including later fragments that happen to arrive before marker.
            self.reset_access_unit();
            self.discard_until_marker = true;
        }
        self.timestamp = Some(packet.timestamp);
        self.last_sequence = Some(packet.sequence_number);

        if self.discard_until_marker {
            if packet.marker {
                self.discard_until_marker = false;
                self.timestamp = None;
            }
            return Ok(None);
        }

        if let Err(error) = self.push_payload(packet.payload) {
            self.recovery_required = true;
            self.reset_access_unit();
            self.discard_until_marker = !packet.marker;
            if packet.marker {
                self.timestamp = None;
            }
            return Err(error);
        }
        if !packet.marker {
            return Ok(None);
        }
        if self.fu_active || self.access_unit.is_empty() {
            if self.fu_active {
                // A marker closes the access unit; an unfinished FU-A at this
                // boundary is truncated and the decoder must recover at an IDR.
                self.recovery_required = true;
            }
            self.reset_access_unit();
            self.discard_until_marker = false;
            self.timestamp = None;
            return Ok(None);
        }

        let completed = std::mem::take(&mut self.access_unit);
        self.timestamp = None;
        self.fu_active = false;
        Ok(Some(completed))
    }

    fn push_payload(&mut self, payload: &[u8]) -> Result<(), H264RtpError> {
        let nal_type = payload[0] & 0x1f;
        match nal_type {
            1..=23 => self.append_nal(payload),
            24 => self.append_stap_a(payload),
            28 => self.append_fu_a(payload),
            other => Err(H264RtpError::UnsupportedPacketization(other)),
        }
    }

    fn append_stap_a(&mut self, payload: &[u8]) -> Result<(), H264RtpError> {
        if payload.len() == 1 || payload[0] & 0x80 != 0 {
            return Err(H264RtpError::InvalidStapA);
        }
        let mut offset = 1usize;
        let mut max_nri = 0u8;
        while offset < payload.len() {
            if payload.len() - offset < 2 {
                return Err(H264RtpError::InvalidStapA);
            }
            let length = usize::from(u16::from_be_bytes([payload[offset], payload[offset + 1]]));
            offset += 2;
            if length == 0 || length > payload.len() - offset {
                return Err(H264RtpError::InvalidStapA);
            }
            let nal = &payload[offset..offset + length];
            if nal[0] & 0x80 != 0 || !(1..=23).contains(&(nal[0] & 0x1f)) {
                return Err(H264RtpError::InvalidStapA);
            }
            max_nri = max_nri.max(nal[0] & 0x60);
            self.append_nal(nal)?;
            offset += length;
        }
        if offset != payload.len() || payload[0] & 0x60 != max_nri {
            return Err(H264RtpError::InvalidStapA);
        }
        Ok(())
    }

    fn append_fu_a(&mut self, payload: &[u8]) -> Result<(), H264RtpError> {
        if payload.len() < 3 {
            return Err(H264RtpError::InvalidFuA);
        }
        let indicator = payload[0];
        if indicator & 0x80 != 0 {
            return Err(H264RtpError::InvalidFuA);
        }
        let header = payload[1];
        let start = header & 0x80 != 0;
        let end = header & 0x40 != 0;
        let reserved = header & 0x20 != 0;
        let nal_type = header & 0x1f;
        if reserved || nal_type == 0 || nal_type >= 24 || (start && end) {
            return Err(H264RtpError::InvalidFuA);
        }

        if start {
            if self.fu_active {
                return Err(H264RtpError::FragmentSequence);
            }
            let reconstructed_header = (indicator & 0xe0) | nal_type;
            self.append_bytes(ANNEX_B_START_CODE)?;
            self.append_bytes(&[reconstructed_header])?;
            self.append_bytes(&payload[2..])?;
            self.fu_active = true;
            self.fu_nal_header = Some(reconstructed_header);
        } else {
            if !self.fu_active || self.fu_nal_header != Some((indicator & 0xe0) | nal_type) {
                return Err(H264RtpError::FragmentSequence);
            }
            self.append_bytes(&payload[2..])?;
        }
        if end {
            self.fu_active = false;
            self.fu_nal_header = None;
        }
        Ok(())
    }

    fn append_nal(&mut self, nal: &[u8]) -> Result<(), H264RtpError> {
        if nal.is_empty() || nal[0] & 0x80 != 0 || nal[0] & 0x1f == 0 {
            return Err(H264RtpError::InvalidStapA);
        }
        self.append_bytes(ANNEX_B_START_CODE)?;
        self.append_bytes(nal)
    }

    fn append_bytes(&mut self, bytes: &[u8]) -> Result<(), H264RtpError> {
        let next = self
            .access_unit
            .len()
            .checked_add(bytes.len())
            .ok_or(H264RtpError::AccessUnitTooLarge)?;
        if next > MAX_H264_ACCESS_UNIT_SIZE {
            self.reset_access_unit();
            return Err(H264RtpError::AccessUnitTooLarge);
        }
        self.access_unit.extend_from_slice(bytes);
        Ok(())
    }

    fn reset_access_unit(&mut self) {
        self.access_unit.clear();
        self.fu_active = false;
        self.fu_nal_header = None;
    }

    pub fn discard_until_marker(&mut self) {
        self.recovery_required = true;
        self.reset_access_unit();
        self.discard_until_marker = true;
    }

    /// Report whether packet loss or malformed data invalidated a reference chain.
    pub fn take_recovery_required(&mut self) -> bool {
        std::mem::take(&mut self.recovery_required)
    }

    pub fn stream_generation(&self) -> u64 {
        self.stream_generation
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264RtpAccessUnit {
    pub timestamp: u32,
    pub stream_generation: u64,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct H264RtpIpcStats {
    pub packets_received: u64,
    pub last_packet_unix_ms: u64,
    pub stream_generation: u64,
    pub bytes_received: u64,
    pub malformed_rtp_packets: u64,
    pub malformed_h264_packets: u64,
    pub recovery_events: u64,
    pub access_units_forwarded: u64,
    pub queue_drops: u64,
}

#[derive(Default)]
struct AtomicRtpStats {
    packets_received: std::sync::atomic::AtomicU64,
    last_packet_unix_ms: std::sync::atomic::AtomicU64,
    stream_generation: std::sync::atomic::AtomicU64,
    bytes_received: std::sync::atomic::AtomicU64,
    malformed_rtp_packets: std::sync::atomic::AtomicU64,
    malformed_h264_packets: std::sync::atomic::AtomicU64,
    recovery_events: std::sync::atomic::AtomicU64,
    access_units_forwarded: std::sync::atomic::AtomicU64,
    queue_drops: std::sync::atomic::AtomicU64,
}

impl AtomicRtpStats {
    fn snapshot(&self) -> H264RtpIpcStats {
        use std::sync::atomic::Ordering::Relaxed;
        H264RtpIpcStats {
            packets_received: self.packets_received.load(Relaxed),
            last_packet_unix_ms: self.last_packet_unix_ms.load(Relaxed),
            stream_generation: self.stream_generation.load(Relaxed),
            bytes_received: self.bytes_received.load(Relaxed),
            malformed_rtp_packets: self.malformed_rtp_packets.load(Relaxed),
            malformed_h264_packets: self.malformed_h264_packets.load(Relaxed),
            recovery_events: self.recovery_events.load(Relaxed),
            access_units_forwarded: self.access_units_forwarded.load(Relaxed),
            queue_drops: self.queue_drops.load(Relaxed),
        }
    }
}

pub struct H264RtpIpcReceiver {
    local_addr: SocketAddr,
    receiver: Receiver<H264RtpAccessUnit>,
    stop: Arc<AtomicBool>,
    stats: Arc<AtomicRtpStats>,
    worker: Option<JoinHandle<()>>,
}

impl H264RtpIpcReceiver {
    pub fn bind() -> Result<Self> {
        Self::bind_with_capacity(DEFAULT_RTP_QUEUE_CAPACITY)
    }

    pub fn bind_with_capacity(capacity: usize) -> Result<Self> {
        if capacity == 0 {
            bail!("RTP IPC queue capacity must be greater than zero");
        }
        let socket =
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).context("bind H.264 RTP IPC to localhost")?;
        socket
            .set_read_timeout(Some(POLL_INTERVAL))
            .context("set H.264 RTP IPC read timeout")?;
        let local_addr = socket.local_addr().context("read H.264 RTP IPC address")?;
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let stats = Arc::new(AtomicRtpStats::default());
        let worker_stats = Arc::clone(&stats);
        let worker = thread::Builder::new()
            .name("h264-rtp-ipc".to_owned())
            .spawn(move || receive_loop(socket, sender, worker_stop, worker_stats))
            .context("spawn H.264 RTP IPC worker")?;
        tracing::info!(%local_addr, capacity, "Local H.264 RTP IPC receiver started");
        Ok(Self {
            local_addr,
            receiver,
            stop,
            stats,
            worker: Some(worker),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn try_recv(&self) -> std::result::Result<H264RtpAccessUnit, TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn stats(&self) -> H264RtpIpcStats {
        self.stats.snapshot()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("H.264 RTP IPC worker panicked during shutdown");
            }
        }
    }
}

impl Drop for H264RtpIpcReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

fn should_forward_access_unit(awaiting_keyframe: &mut bool, bytes: &[u8]) -> bool {
    let is_idr = super::video::access_unit_contains_h264_idr(bytes);
    let mut has_parameter_set = false;
    for unit in super::video::split_annex_b(bytes) {
        if unit.bytes.is_empty() {
            continue;
        }
        if matches!(unit.bytes[0] & 0x1f, 7 | 8) {
            has_parameter_set = true;
        }
    }
    // SPS and PPS are commonly delivered in separate access units. Forward
    // either one while waiting for the IDR so the decoder can cache both.
    // Dependent pictures remain gated until an IDR establishes a reference chain.
    if *awaiting_keyframe && !is_idr && !has_parameter_set {
        return false;
    }
    if is_idr {
        *awaiting_keyframe = false;
    }
    true
}

fn receive_loop(
    socket: UdpSocket,
    sender: SyncSender<H264RtpAccessUnit>,
    stop: Arc<AtomicBool>,
    stats: Arc<AtomicRtpStats>,
) {
    let mut buffer = [0u8; 65_535];
    let mut assembler = H264RtpAssembler::new();
    // Never feed a decoder arbitrary P-frames after startup or packet loss.
    // Resume only at an IDR so Media Foundation receives a valid reference chain.
    let mut awaiting_keyframe = true;
    while !stop.load(Ordering::Acquire) {
        match socket.recv_from(&mut buffer) {
            Ok((length, peer)) => {
                if !peer.ip().is_loopback() {
                    tracing::warn!(%peer, "Rejected non-loopback RTP IPC datagram");
                    continue;
                }
                stats.packets_received.fetch_add(1, Ordering::Relaxed);
                stats
                    .bytes_received
                    .fetch_add(length as u64, Ordering::Relaxed);
                let packet = match parse_rtp_packet(&buffer[..length]) {
                    Ok(packet) => packet,
                    Err(error) => {
                        stats.malformed_rtp_packets.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(%peer, %error, "Discarding invalid RTP IPC packet");
                        continue;
                    }
                };
                let packet_unix_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                stats
                    .last_packet_unix_ms
                    .store(packet_unix_ms, Ordering::Relaxed);
                let assembled = assembler.push(&packet);
                stats
                    .stream_generation
                    .store(assembler.stream_generation(), Ordering::Release);
                if assembler.take_recovery_required() {
                    stats.recovery_events.fetch_add(1, Ordering::Relaxed);
                    awaiting_keyframe = true;
                }
                match assembled {
                    Ok(Some(bytes)) => {
                        if !should_forward_access_unit(&mut awaiting_keyframe, &bytes) {
                            continue;
                        }
                        let unit = H264RtpAccessUnit {
                            timestamp: packet.timestamp,
                            stream_generation: assembler.stream_generation(),
                            bytes,
                        };
                        match sender.try_send(unit) {
                            Ok(()) => {
                                stats.access_units_forwarded.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(TrySendError::Full(_)) => {
                                stats.queue_drops.fetch_add(1, Ordering::Relaxed);
                                stats.recovery_events.fetch_add(1, Ordering::Relaxed);
                                awaiting_keyframe = true;
                                tracing::warn!(%peer, "H.264 RTP IPC queue full; waiting for the next IDR access unit");
                            }
                            Err(TrySendError::Disconnected(_)) => break,
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        stats.malformed_h264_packets.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(%peer, %error, "Discarding malformed H.264 RTP payload");
                        // push() has already invalidated this access unit and
                        // retained the correct marker-boundary recovery state.
                    }
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => {
                tracing::error!(%error, "H.264 RTP IPC socket failed");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::media::parse_rtp_packet;

    fn packet(sequence: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x80, if marker { 0x80 | 96 } else { 96 }];
        bytes.extend_from_slice(&sequence.to_be_bytes());
        bytes.extend_from_slice(&timestamp.to_be_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn loopback_udp_ingest_forwards_a_complete_idr_access_unit() {
        use std::net::UdpSocket;
        use std::time::{Duration, Instant};

        let receiver = H264RtpIpcReceiver::bind().expect("bind loopback RTP receiver");
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind RTP test sender");
        sender
            .set_write_timeout(Some(Duration::from_secs(1)))
            .expect("set sender timeout");

        let datagram = packet(7, 0x1020_3040, true, &[0x65, 0x88, 0x84, 0x21]);
        sender
            .send_to(&datagram, receiver.local_addr())
            .expect("send H.264 IDR RTP packet");

        let unit = receiver
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("receive assembled H.264 access unit");
        assert_eq!(unit.timestamp, 0x1020_3040);
        assert_eq!(unit.stream_generation, 0);
        assert_eq!(unit.bytes, [0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);

        let deadline = Instant::now() + Duration::from_secs(1);
        let stats = loop {
            let stats = receiver.stats();
            if stats.packets_received == 1 && stats.access_units_forwarded == 1
                || Instant::now() >= deadline
            {
                break stats;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(stats.packets_received, 1);
        assert_eq!(stats.access_units_forwarded, 1);
        assert_eq!(stats.malformed_rtp_packets, 0);
        assert_eq!(stats.malformed_h264_packets, 0);
        assert!(stats.last_packet_unix_ms > 0);
    }

    #[test]
    fn forwards_parameter_sets_before_the_first_idr() {
        let mut awaiting = true;
        let parameter_sets = [0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 0, 1, 0x68, 0xce];
        let delta = [0, 0, 0, 1, 0x41, 0xaa];
        let idr = [0, 0, 0, 1, 0x65, 0xbb];
        assert!(should_forward_access_unit(&mut awaiting, &parameter_sets));
        assert!(awaiting);
        assert!(!should_forward_access_unit(&mut awaiting, &delta));
        assert!(should_forward_access_unit(&mut awaiting, &idr));
        assert!(!awaiting);
    }

    #[test]
    fn forwards_sps_and_pps_when_they_arrive_in_separate_access_units() {
        let mut awaiting = true;
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0, 0x1e];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        let delta = [0, 0, 0, 1, 0x41, 0xaa];
        let idr = [0, 0, 0, 1, 0x65, 0xbb];

        assert!(should_forward_access_unit(&mut awaiting, &sps));
        assert!(awaiting);
        assert!(should_forward_access_unit(&mut awaiting, &pps));
        assert!(awaiting);
        assert!(!should_forward_access_unit(&mut awaiting, &delta));
        assert!(should_forward_access_unit(&mut awaiting, &idr));
        assert!(!awaiting);
    }

    #[test]
    fn queue_recovery_waits_for_an_idr_after_startup_or_overflow() {
        let mut awaiting = true;
        assert!(!should_forward_access_unit(
            &mut awaiting,
            &[0, 0, 0, 1, 0x41, 0xaa]
        ));
        assert!(should_forward_access_unit(
            &mut awaiting,
            &[0, 0, 0, 1, 0x65, 0xaa]
        ));
        assert!(!awaiting);

        // Simulate queue overflow: only an IDR may restart the decode chain.
        awaiting = true;
        assert!(!should_forward_access_unit(
            &mut awaiting,
            &[0, 0, 0, 1, 0x41, 0xbb]
        ));
        assert!(should_forward_access_unit(
            &mut awaiting,
            &[0, 0, 0, 1, 0x65, 0xbb]
        ));
    }

    #[test]
    fn reassembles_single_nal_and_stap_a_into_annex_b() {
        let mut assembler = H264RtpAssembler::new();
        let first = packet(10, 100, false, &[0x67, 0x42, 0, 0x1e]);
        assert!(
            assembler
                .push(&parse_rtp_packet(&first).unwrap())
                .unwrap()
                .is_none()
        );
        let second = packet(11, 100, true, &[0x68, 0xee]);
        assert_eq!(
            assembler
                .push(&parse_rtp_packet(&second).unwrap())
                .unwrap()
                .unwrap(),
            [0, 0, 0, 1, 0x67, 0x42, 0, 0x1e, 0, 0, 0, 1, 0x68, 0xee]
        );

        let stap = packet(12, 200, true, &[0x78, 0, 2, 0x67, 0x42, 0, 2, 0x68, 0xee]);
        assert_eq!(
            assembler
                .push(&parse_rtp_packet(&stap).unwrap())
                .unwrap()
                .unwrap(),
            [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xee]
        );
    }

    #[test]
    fn reassembles_fu_a_fragments() {
        let mut assembler = H264RtpAssembler::new();
        let start = packet(1, 55, false, &[0x7c, 0x85, 0xaa, 0xbb]);
        let end = packet(2, 55, true, &[0x7c, 0x45, 0xcc, 0xdd]);
        assert!(
            assembler
                .push(&parse_rtp_packet(&start).unwrap())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            assembler
                .push(&parse_rtp_packet(&end).unwrap())
                .unwrap()
                .unwrap(),
            [0, 0, 0, 1, 0x65, 0xaa, 0xbb, 0xcc, 0xdd]
        );
    }

    #[test]
    fn rejects_fu_a_fragments_with_a_changed_nal_header() {
        let mut assembler = H264RtpAssembler::new();
        let start = packet(1, 55, false, &[0x7c, 0x85, 0xaa]);
        let changed_header = packet(2, 55, true, &[0x5c, 0x45, 0xbb]);

        assert!(
            assembler
                .push(&parse_rtp_packet(&start).unwrap())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            assembler.push(&parse_rtp_packet(&changed_header).unwrap()),
            Err(H264RtpError::FragmentSequence)
        );
        assert!(assembler.take_recovery_required());
    }

    #[test]
    fn timestamp_change_discards_an_incomplete_fu_a_and_recovers() {
        let mut assembler = H264RtpAssembler::new();
        let start = packet(1, 55, false, &[0x7c, 0x85, 0xaa]);
        let next_frame = packet(2, 56, true, &[0x65, 0xbb]);

        assert!(
            assembler
                .push(&parse_rtp_packet(&start).unwrap())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            assembler
                .push(&parse_rtp_packet(&next_frame).unwrap())
                .unwrap()
                .unwrap(),
            [0, 0, 0, 1, 0x65, 0xbb]
        );
        assert!(assembler.take_recovery_required());
    }

    #[test]
    fn marker_before_fu_a_end_discards_the_truncated_access_unit() {
        let mut assembler = H264RtpAssembler::new();
        let start = packet(1, 55, false, &[0x7c, 0x85, 0xaa]);
        let premature_marker = packet(2, 55, true, &[0x7c, 0x05, 0xbb]);

        assert!(
            assembler
                .push(&parse_rtp_packet(&start).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            assembler
                .push(&parse_rtp_packet(&premature_marker).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(assembler.take_recovery_required());
        assert!(!assembler.fu_active);
        assert!(assembler.access_unit.is_empty());
    }

    #[test]
    fn rejects_malformed_stap_a_lengths_and_nal_types() {
        let mut assembler = H264RtpAssembler::new();
        for payload in [
            &[0x78, 0, 0][..],
            &[0x78, 0, 3, 0x67][..],
            &[0x78, 0, 1, 0x00][..],
            &[0x78, 0, 1, 0x80][..],
            // STAP-A NRI must equal the highest NRI of its contained NAL units.
            &[0x58, 0, 1, 0x67][..],
        ] {
            assert_eq!(
                assembler.append_stap_a(payload),
                Err(H264RtpError::InvalidStapA)
            );
            assembler.reset_access_unit();
        }
    }

    #[test]
    fn rejects_forbidden_zero_bit_in_stap_a_and_fu_a_headers() {
        let mut assembler = H264RtpAssembler::new();
        assert_eq!(
            assembler.append_stap_a(&[0x78]),
            Err(H264RtpError::InvalidStapA)
        );
        assert_eq!(
            assembler.append_stap_a(&[0xf8, 0, 1, 0x67]),
            Err(H264RtpError::InvalidStapA)
        );
        assert_eq!(
            assembler.append_fu_a(&[0xfc, 0x85, 0xaa]),
            Err(H264RtpError::InvalidFuA)
        );
    }

    #[test]
    fn reports_packet_loss_to_the_decoder_recovery_gate() {
        let mut assembler = H264RtpAssembler::new();
        let first = packet(40, 1000, false, &[0x61, 0xaa]);
        let gap = packet(42, 1000, false, &[0x61, 0xbb]);
        assert!(
            assembler
                .push(&parse_rtp_packet(&first).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(!assembler.take_recovery_required());
        assert!(
            assembler
                .push(&parse_rtp_packet(&gap).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(assembler.take_recovery_required());
        assert!(!assembler.take_recovery_required());
    }

    #[test]
    fn drops_the_remainder_of_a_lost_access_unit_then_recovers_on_next_timestamp() {
        let mut assembler = H264RtpAssembler::new();
        let first = packet(20, 700, false, &[0x61, 0xaa]);
        let lost_gap = packet(22, 700, false, &[0x61, 0xbb]);
        let marker = packet(23, 700, true, &[0x61, 0xcc]);
        let next_frame = packet(24, 701, true, &[0x65, 0xdd]);

        assert!(
            assembler
                .push(&parse_rtp_packet(&first).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            assembler
                .push(&parse_rtp_packet(&lost_gap).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            assembler
                .push(&parse_rtp_packet(&marker).unwrap())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            assembler
                .push(&parse_rtp_packet(&next_frame).unwrap())
                .unwrap()
                .unwrap(),
            [0, 0, 0, 1, 0x65, 0xdd]
        );
    }

    #[test]
    fn resets_partial_access_unit_and_requests_keyframe_on_ssrc_change() {
        let mut assembler = H264RtpAssembler::new();
        let first = packet(10, 100, false, &[0x61, 0xaa]);
        assert!(
            assembler
                .push(&parse_rtp_packet(&first).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(!assembler.take_recovery_required());

        let mut next_stream = packet(1, 200, true, &[0x65, 0xbb]);
        next_stream[8..12].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(
            assembler
                .push(&parse_rtp_packet(&next_stream).unwrap())
                .unwrap()
                .unwrap(),
            [0, 0, 0, 1, 0x65, 0xbb]
        );
        assert!(assembler.take_recovery_required());
        assert!(!assembler.take_recovery_required());
    }

    #[test]
    fn accepts_rtp_sequence_number_wraparound() {
        let mut assembler = H264RtpAssembler::new();
        let first = packet(u16::MAX, 900, false, &[0x67, 0x42]);
        let last = packet(0, 900, true, &[0x68, 0xee]);
        assert!(
            assembler
                .push(&parse_rtp_packet(&first).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            assembler
                .push(&parse_rtp_packet(&last).unwrap())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn discards_discontinuous_fu_a_and_oversized_packets() {
        let mut assembler = H264RtpAssembler::new();
        let start = packet(1, 55, false, &[0x7c, 0x85, 0xaa]);
        let gap = packet(3, 55, true, &[0x7c, 0x45, 0xbb]);
        assert!(
            assembler
                .push(&parse_rtp_packet(&start).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            assembler
                .push(&parse_rtp_packet(&gap).unwrap())
                .unwrap()
                .is_none()
        );

        let too_large = vec![0x61; MAX_H264_ACCESS_UNIT_SIZE + 1];
        assert_eq!(
            assembler.append_nal(&too_large),
            Err(H264RtpError::AccessUnitTooLarge)
        );
    }
}

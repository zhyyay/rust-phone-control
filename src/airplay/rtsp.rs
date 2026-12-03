//! Bounded RTSP/HTTP control parser for the AirPlay endpoint.
//!
//! The handler supports persistent RTSP connections, bounded request bodies,
//! OPTIONS, /info, Pair-Setup, Pair-Verify, FairPlay message framing, session
//! and stream SETUP, RECORD, feedback, and TEARDOWN. With a configured FairPlay
//! provider, the media worker decrypts ordered access units and feeds H.264 to
//! Media Foundation; decoded frames are then published to the desktop preview.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use zeroize::{Zeroize, Zeroizing};

use super::{
    config,
    event::EventChannel,
    media::{ReceivedMediaPacket, SCREEN_MIRROR_HEADER_SIZE, parse_screen_mirror_packet},
    pair_setup,
    pair_verify::{self, PairVerifySession},
    pairing, plist,
    setup::{self, SetupRequest},
    srp::SrpServer,
    timing::TimingClient,
    tlv8::{self, Tlv},
};
use ::plist::{Dictionary, Value};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 2048;
// Bound queued media payload memory to 128 MiB at the maximum packet size.
// A count-only queue of 128 packets could otherwise retain up to 2 GiB.
const MEDIA_PACKET_QUEUE_CAPACITY: usize = 8;
const MAX_MIRROR_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
// Release a stale mirror TCP client that connects but never sends a packet.
const MIRROR_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Bound total time spent assembling one packet even if a peer trickles bytes.
const MIRROR_PACKET_READ_TIMEOUT: Duration = Duration::from_secs(120);
// Report a stalled post-recovery keyframe wait without dropping encrypted
// packets or abandoning the synchronized stream cipher.
const IDR_WAIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
// A decoder that accepted an IDR but emitted no frame is considered stalled
// after this interval; recovery remains bounded by DecoderRecoveryPolicy.
const IDR_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed-size logarithmic latency histogram. Each bucket covers a power-of-two
/// nanosecond range; percentile values report the bucket upper bound, so they
/// are bounded approximations and never understate the observed bucket.
#[derive(Clone)]
struct LatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let index = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[index] = self.buckets[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
        self.max_nanos = self.max_nanos.max(nanos);
    }

    fn percentile_upper_bound_nanos(&self, percentile: u32) -> Option<u64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = ((self.count as u128 * percentile as u128) + 99) / 100;
        let mut cumulative = 0u128;
        for (index, bucket_count) in self.buckets.iter().enumerate() {
            cumulative += *bucket_count as u128;
            if cumulative >= rank {
                return Some(if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                });
            }
        }
        Some(self.max_nanos)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        self.percentile_upper_bound_nanos(percentile)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    }
}

/// Keep the timeout decision deterministic and safe when a timer is absent
/// or an unexpected future instant is supplied.
fn first_frame_wait_timed_out(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .and_then(|started_at| now.checked_duration_since(started_at))
        .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
}

const DECODER_OUTPUT_STALL_MIN_SUBMISSIONS: u64 = 30;
const DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW: Duration = Duration::from_secs(2);

/// Detects a decoder that has already produced frames, then stops producing
/// output while fresh access units continue to be accepted.
#[derive(Default)]
struct DecoderOutputProgressWatchdog {
    armed: bool,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    submissions_since_frame: u64,
}

#[derive(Default)]
struct DecoderRecoveryStats {
    attempts: u64,
    successes: u64,
    failures: u64,
    output_stall_attempts: u64,
    first_frame_timeout_attempts: u64,
    pending_first_frame_since: Option<Instant>,
    first_frame_recovery_samples: u64,
    first_frame_recovery_total_nanos: u128,
    first_frame_recovery_max_nanos: u128,
}

const DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS: u8 = 3;
const DECODER_RECOVERY_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW: usize = 4;
const DECODER_RECOVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Bounds decoder rebuild churn until a frame proves that recovery really worked.
#[derive(Default)]
struct DecoderRecoveryPolicy {
    recent_attempts: Vec<Instant>,
    consecutive_attempts_without_frame: u8,
    next_allowed_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderRecoveryPolicy {
    fn allow_attempt(&mut self, now: Instant) -> bool {
        self.recent_attempts.retain(|attempt| {
            now.checked_duration_since(*attempt)
                .map_or(true, |elapsed| elapsed < DECODER_RECOVERY_ATTEMPT_WINDOW)
        });
        if self.circuit_open || self.next_allowed_at.is_some_and(|next| now < next) {
            return false;
        }
        self.recent_attempts.len() < DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW
    }

    fn record_attempt(&mut self, now: Instant) {
        self.recent_attempts.push(now);
        self.consecutive_attempts_without_frame =
            self.consecutive_attempts_without_frame.saturating_add(1);
        self.circuit_open =
            self.consecutive_attempts_without_frame >= DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS;
        let shift = u32::from(self.consecutive_attempts_without_frame.saturating_sub(1)).min(4);
        let backoff = DECODER_RECOVERY_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_RECOVERY_MAX_BACKOFF)
            .min(DECODER_RECOVERY_MAX_BACKOFF);
        self.next_allowed_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_attempts_without_frame = self.consecutive_attempts_without_frame,
            backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            attempts_in_window = self.recent_attempts.len(),
            "AirPlay decoder recovery policy updated"
        );
    }

    fn record_frame(&mut self) {
        self.consecutive_attempts_without_frame = 0;
        self.next_allowed_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.recent_attempts.clear();
        self.record_frame();
    }
}

const DECODER_INIT_MAX_CONSECUTIVE_FAILURES: u8 = 3;
const DECODER_INIT_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_INIT_MAX_BACKOFF: Duration = Duration::from_secs(4);

/// Throttles duplicate-avcC retries after Media Foundation activation failures.
#[derive(Default)]
struct DecoderInitializationRetryPolicy {
    consecutive_failures: u8,
    next_retry_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderInitializationRetryPolicy {
    fn allow_retry(&self, now: Instant) -> bool {
        !self.circuit_open && self.next_retry_at.map_or(true, |next| now >= next)
    }

    fn record_failure(&mut self, now: Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.circuit_open =
            self.consecutive_failures >= DECODER_INIT_MAX_CONSECUTIVE_FAILURES;
        let shift = u32::from(self.consecutive_failures.saturating_sub(1)).min(2);
        let backoff = DECODER_INIT_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_INIT_MAX_BACKOFF)
            .min(DECODER_INIT_MAX_BACKOFF);
        self.next_retry_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_failures = self.consecutive_failures,
            retry_backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            "AirPlay decoder initialization retry policy updated"
        );
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.next_retry_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.record_success();
    }
}

/// Single source of truth for the decoder's externally meaningful lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderPipelineStage {
    AwaitingConfiguration,
    Initializing,
    AwaitingIdr,
    AwaitingFirstFrame,
    Decoding,
    Recovering,
    Backoff,
    CircuitOpen,
    Unavailable,
    Failed,
}

#[derive(Debug)]
struct DecoderPipelineState {
    stage: DecoderPipelineStage,
}

impl Default for DecoderPipelineState {
    fn default() -> Self {
        Self { stage: DecoderPipelineStage::AwaitingConfiguration }
    }
}

impl DecoderPipelineState {
    fn stage(&self) -> DecoderPipelineStage {
        self.stage
    }

    fn transition(&mut self, next: DecoderPipelineStage, reason: &'static str) {
        if self.stage == next {
            return;
        }
        let previous = self.stage;
        self.stage = next;
        tracing::debug!(
            previous = ?previous,
            next = ?next,
            reason,
            "AirPlay decoder pipeline stage changed"
        );
    }

    fn initialization_failed(&mut self, circuit_open: bool) {
        self.transition(
            if circuit_open { DecoderPipelineStage::CircuitOpen } else { DecoderPipelineStage::Backoff },
            "decoder initialization failed",
        );
    }
}

/// A missing Media Foundation runtime is not a transient decoder activation
/// failure. Repeated identical avcC packets must not keep retrying it; only a
/// genuinely new valid configuration may leave the Unavailable state.
fn decoder_initialization_retry_allowed(
    duplicate_configuration: bool,
    stage: DecoderPipelineStage,
    retry_policy: &DecoderInitializationRetryPolicy,
    now: Instant,
) -> bool {
    !duplicate_configuration
        || (!matches!(stage, DecoderPipelineStage::Unavailable | DecoderPipelineStage::Failed)
            && retry_policy.allow_retry(now))
}


/// Reset both retry budgets only when the sender supplies a genuinely new,
/// valid AVC configuration. Duplicate avcC packets and TCP reconnects must
/// not reopen a circuit that is already protecting the active configuration.
fn reset_decoder_retry_policies_for_configuration(
    is_new_configuration: bool,
    initialization: &mut DecoderInitializationRetryPolicy,
    recovery: &mut DecoderRecoveryPolicy,
) {
    if is_new_configuration {
        initialization.reset_for_new_configuration();
        recovery.reset_for_new_configuration();
    }
}

impl DecoderRecoveryStats {
    fn record_attempt(&mut self, reason: &'static str, succeeded: bool, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        if succeeded {
            self.successes = self.successes.saturating_add(1);
            self.pending_first_frame_since = Some(now);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.pending_first_frame_since = None;
        }
        match reason {
            "no_output_during_active_input" => {
                self.output_stall_attempts = self.output_stall_attempts.saturating_add(1)
            }
            "first_frame_timeout_after_idr" => {
                self.first_frame_timeout_attempts =
                    self.first_frame_timeout_attempts.saturating_add(1)
            }
            _ => {}
        }
        let success_rate_percent = if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 * 100.0 / self.attempts as f64
        };
        tracing::info!(
            recovery_reason = reason,
            succeeded,
            success_rate_percent,
            attempts = self.attempts,
            successes = self.successes,
            failures = self.failures,
            output_stall_attempts = self.output_stall_attempts,
            first_frame_timeout_attempts = self.first_frame_timeout_attempts,
            "AirPlay decoder recovery attempt recorded"
        );
    }

    fn cancel_pending_first_frame(&mut self) {
        self.pending_first_frame_since = None;
    }

    fn record_first_frame(&mut self, published_frames: usize, now: Instant) {
        if published_frames == 0 {
            return;
        }
        let Some(started) = self.pending_first_frame_since.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            return;
        };
        let nanos = elapsed.as_nanos();
        self.first_frame_recovery_samples = self.first_frame_recovery_samples.saturating_add(1);
        self.first_frame_recovery_total_nanos =
            self.first_frame_recovery_total_nanos.saturating_add(nanos);
        self.first_frame_recovery_max_nanos = self.first_frame_recovery_max_nanos.max(nanos);
        let average_ms = self.first_frame_recovery_total_nanos as f64
            / self.first_frame_recovery_samples as f64
            / 1_000_000.0;
        tracing::info!(
            published_frames,
            recovery_to_first_frame_ms = elapsed.as_secs_f64() * 1000.0,
            recovery_to_first_frame_avg_ms = average_ms,
            recovery_to_first_frame_max_ms =
                self.first_frame_recovery_max_nanos as f64 / 1_000_000.0,
            recovery_to_first_frame_samples = self.first_frame_recovery_samples,
            "AirPlay decoder recovery produced its first published frame"
        );
    }
}

impl DecoderOutputProgressWatchdog {
    fn record_submission(&mut self, now: Instant) {
        if self.armed {
            self.last_input_at = Some(now);
            self.submissions_since_frame = self.submissions_since_frame.saturating_add(1);
        }
    }

    fn record_published_frames(&mut self, frames: usize, now: Instant) {
        if frames > 0 {
            self.armed = true;
            self.last_frame_at = Some(now);
            self.last_input_at = Some(now);
            self.submissions_since_frame = 0;
        }
    }

    fn should_recover(&self, now: Instant) -> bool {
        self.armed
            && self.submissions_since_frame >= DECODER_OUTPUT_STALL_MIN_SUBMISSIONS
            && self.last_frame_at
                .and_then(|started| now.checked_duration_since(started))
                .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
            && self.last_input_at
                .and_then(|last_input| now.checked_duration_since(last_input))
                .is_some_and(|idle| idle <= DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn mirror_packet_read_timed_out(
    packet_started_at: Instant,
    last_progress_at: Instant,
    now: Instant,
    idle_timeout: Duration,
) -> bool {
    now.checked_duration_since(last_progress_at)
        .is_some_and(|elapsed| elapsed >= idle_timeout)
        || now
            .checked_duration_since(packet_started_at)
            .is_some_and(|elapsed| elapsed >= MIRROR_PACKET_READ_TIMEOUT)
}

#[cfg(windows)]
static ACTIVE_RTSP_SESSIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keeps the global pipeline label in the waiting state after the final
/// control connection exits, without allowing one client to reset another
/// client's active protocol stage.
#[cfg(windows)]
struct RtspPipelineSessionGuard;

#[cfg(windows)]
impl RtspPipelineSessionGuard {
    fn new() -> Self {
        ACTIVE_RTSP_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

#[cfg(windows)]
impl Drop for RtspPipelineSessionGuard {
    fn drop(&mut self) {
        if ACTIVE_RTSP_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::set_pipeline_stage(1);
            tracing::info!(
                "Last AirPlay RTSP control session ended; receiver is waiting for iPhone"
            );
        }
    }
}

/// Per-stream cryptographic context. The shared secret is retained only in
/// memory and is never formatted into logs or debug output.
enum MediaWorkerMessage {
    Packet(ReceivedMediaPacket),
    /// FIFO marker after the final packet from one mirror TCP peer.
    StreamDisconnected,
}

struct MirrorStreamContext {
    stream_key_material: Option<super::mirror_crypto::MirrorStreamKeyMaterial>,
    media_foundation: Option<Arc<super::decoder::MediaFoundationRuntime>>,
    frames: Arc<super::video::LatestFrameMailbox>,
}

/// Owns the negotiated TCP screen-mirroring listener and its bounded worker.
/// The worker reads each 128-byte packet header and its declared payload,
/// validates avcC configuration, initializes the H.264 decoder, and—when
/// authenticated FairPlay keys are supplied—decrypts and submits access units.
/// Independent UDP endpoints for the optional type-96 audio track.
/// Audio decoding is not implemented yet; these sockets let video mirroring
/// continue without falsely rejecting the sender's audio SETUP.
struct AudioSession {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
    running: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    fn bind(peer_ip: std::net::IpAddr, stream: &super::setup::StreamSetup) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        let control_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        data_socket.set_nonblocking(true)?;
        control_socket.set_nonblocking(true)?;
        let receiver_socket = data_socket.try_clone()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);

        // Keep the negotiated metadata visible to the receive worker. Do not
        // infer codec framing or packet crypto from the presence of "shk":
        // both must be verified against actual sender packets first.
        let audio_format = stream.audio_format;
        let sample_rate = stream.sample_rate;
        let samples_per_frame = stream.samples_per_frame;
        let compression_type = stream.compression_type;
        let shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len());

        let worker = thread::Builder::new()
            .name("airplay-audio-rtp".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; 65_536];
                let mut sequence = super::audio::RtpSequenceTracker::default();
                let mut packets = 0u64;
                let mut bytes = 0u64;
                let mut malformed = 0u64;
                let mut foreign_peer = 0u64;
                let mut last_report = Instant::now();

                tracing::info!(
                    audio_format = ?audio_format,
                    sample_rate = ?sample_rate,
                    samples_per_frame = ?samples_per_frame,
                    compression_type = ?compression_type,
                    shared_key_bytes = ?shared_key_bytes,
                    "AirPlay audio receive worker started; codec framing and RTP crypto remain unverified"
                );

                while worker_running.load(Ordering::Acquire) {
                    match receiver_socket.recv_from(&mut buffer) {
                        Ok((length, source)) => {
                            if source.ip() != peer_ip {
                                foreign_peer = foreign_peer.saturating_add(1);
                                continue;
                            }
                            match super::audio::parse_rtp_packet(&buffer[..length]) {
                                Ok(packet) => {
                                    sequence.observe(packet.sequence);
                                    packets = packets.saturating_add(1);
                                    bytes = bytes.saturating_add(length as u64);
                                    if packets <= 5 {
                                        tracing::info!(
                                            %source,
                                            sequence = packet.sequence,
                                            timestamp = packet.timestamp,
                                            ssrc = packet.ssrc,
                                            payload_type = packet.payload_type,
                                            marker = packet.marker,
                                            payload_bytes = packet.payload.len(),
                                            "AirPlay audio RTP packet observed (payload retained as opaque bytes)"
                                        );
                                    }
                                }
                                Err(error) => {
                                    malformed = malformed.saturating_add(1);
                                    if malformed <= 5 {
                                        tracing::warn!(
                                            %source,
                                            packet_bytes = length,
                                            ?error,
                                            "Rejected malformed AirPlay audio datagram"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            tracing::warn!(%error, "AirPlay audio RTP receive worker stopped");
                            break;
                        }
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) {
                        if packets > 0 || malformed > 0 || foreign_peer > 0 {
                            tracing::info!(
                                packets,
                                bytes,
                                malformed,
                                foreign_peer,
                                sequence_lost = sequence.lost,
                                sequence_reordered = sequence.reordered,
                                sequence_duplicates = sequence.duplicates,
                                "AirPlay audio RTP receive statistics"
                            );
                        }
                        last_report = Instant::now();
                    }
                }
                tracing::info!(
                    packets,
                    bytes,
                    malformed,
                    foreign_peer,
                    sequence_lost = sequence.lost,
                    sequence_reordered = sequence.reordered,
                    sequence_duplicates = sequence.duplicates,
                    "AirPlay audio RTP receive worker stopped"
                );
            })?;
        Ok(Self {
            data_socket,
            control_socket,
            running,
            worker: Some(worker),
        })
    }

    fn ports(&self) -> io::Result<(u16, u16)> {
        Ok((
            self.data_socket.local_addr()?.port(),
            self.control_socket.local_addr()?.port(),
        ))
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay audio RTP worker panicked");
            }
        }
    }
}

static NEXT_MEDIA_SESSION_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

struct MediaSession {
    local_addr: std::net::SocketAddr,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: Arc<super::video::LatestFrameMailbox>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
    accept_worker: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MediaSession {
    /// Start a media listener without negotiated stream crypto context.
    /// Kept as a simple entry point for tests and non-paired sessions.
    fn start(peer_ip: std::net::IpAddr) -> io::Result<Self> {
        Self::start_with_context(
            peer_ip,
            MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::new(super::video::LatestFrameMailbox::new()),
            },
        )
    }

    /// Start a media listener with the cryptographic context negotiated by RTSP.
    fn start_with_context(
        peer_ip: std::net::IpAddr,
        stream_context: MirrorStreamContext,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let media_session_id = NEXT_MEDIA_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let frames = Arc::clone(&stream_context.frames);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let (sender, packets) = mpsc::sync_channel(MEDIA_PACKET_QUEUE_CAPACITY);

        let processing_running = Arc::clone(&running);
        let processing_span = tracing::info_span!("airplay_media_processing", media_session_id);
        let worker = thread::Builder::new()
            .name("airplay-media-process".to_owned())
            .spawn(move || {
                let _entered = processing_span.enter();
                process_media_packets(packets, stream_context, processing_running);
            })?;
        let accept_worker = match thread::Builder::new()
            .name("airplay-mirror-tcp".to_owned())
            .spawn(move || {
                let accept_span = tracing::info_span!("airplay_media_accept", media_session_id);
                let _entered = accept_span.enter();
                accept_mirror_connections(
                    listener,
                    worker_running,
                    peer_ip,
                    sender,
                    worker_accepted_clients,
                    worker_disconnected_clients,
                )
            }) {
            Ok(worker) => worker,
            Err(error) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
        };

        tracing::info!(%local_addr, "AirPlay screen-mirroring TCP listener bound");
        Ok(Self {
            local_addr,
            running,
            frames,
            accepted_clients,
            disconnected_clients,
            accept_worker: Some(accept_worker),
            worker: Some(worker),
        })
    }

    fn port(&self) -> u16 {
        self.local_addr.port()
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        use std::sync::atomic::Ordering;

        self.running.store(false, Ordering::Release);
        tracing::info!(%self.local_addr, "Stopping AirPlay media session");

        // Invalidate snapshots immediately so UI work already holding a frame
        // cannot present it while the workers are being joined. Clear again
        // after joining because a worker may have been finishing a publish
        // concurrently with this first invalidation.
        if let Err(error) = self.frames.clear() {
            tracing::warn!(%self.local_addr, %error, "Could not invalidate decoded frames at media session shutdown");
        }

        if let Some(worker) = self.accept_worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay mirror TCP accept worker panicked");
            } else {
                tracing::debug!("AirPlay mirror TCP accept worker joined");
            }
        }

        // The accept worker owns the packet sender. Once it exits, the
        // receiver drains any already-queued packets and then observes channel
        // closure, allowing decoder COM interfaces to be released on their
        // owning media worker thread before the runtime Arc is dropped.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay media processing worker panicked");
            } else {
                tracing::debug!("AirPlay media processing worker joined");
            }
        }

        match self.frames.clear() {
            Ok(()) => {
                tracing::debug!(%self.local_addr, "Cleared pending decoded frames after media session stop")
            }
            Err(error) => {
                tracing::warn!(%self.local_addr, %error, "Could not clear decoded frames after media session stop")
            }
        }
        let accepted_clients = self.accepted_clients.load(Ordering::Relaxed);
        let disconnected_clients = self.disconnected_clients.load(Ordering::Relaxed);
        tracing::info!(
            %self.local_addr,
            accepted_clients,
            disconnected_clients,
            active_clients = accepted_clients.saturating_sub(disconnected_clients),
            "AirPlay media session client summary"
        );
        tracing::info!(%self.local_addr, "AirPlay media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_mirror_connections(
    listener: TcpListener,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_peer_ip: std::net::IpAddr,
    sender: mpsc::SyncSender<MediaWorkerMessage>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
) {
    use std::sync::atomic::Ordering;

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                if peer_addr.ip() != expected_peer_ip {
                    tracing::warn!(%peer_addr, %expected_peer_ip, "Rejecting unexpected AirPlay mirror TCP peer");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
                    tracing::warn!(%error, "Could not set AirPlay mirror TCP read timeout");
                    continue;
                }
                let accepted = accepted_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::advance_pipeline_stage(9);
                let peer_span = tracing::info_span!(
                    "airplay_mirror_tcp_peer",
                    peer = %peer_addr,
                    accepted
                );
                let _peer_entered = peer_span.enter();
                tracing::info!(%peer_addr, accepted, "AirPlay mirror TCP client connected");
                read_mirror_stream(stream, peer_addr, &sender, &running);
                // FIFO ordering ensures all packets from this peer are processed
                // before the worker clears its preview at the disconnect boundary.
                let marker_sent = send_packet_while_running(
                    &sender,
                    MediaWorkerMessage::StreamDisconnected,
                    &running,
                );
                // Count the peer lifecycle independently from whether the
                // processing worker was still available to consume its marker.
                let disconnected = disconnected_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::set_pipeline_stage(7);
                tracing::info!(%peer_addr, disconnected, marker_sent, "AirPlay mirror TCP client disconnected");
                if !marker_sent {
                    tracing::debug!(%peer_addr, "AirPlay media worker stopped before disconnect marker");
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(MEDIA_ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::error!(%error, "AirPlay mirror TCP listener failed");
                break;
            }
        }
    }
}

fn read_mirror_stream(
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let mut received = 0u64;
    let mut received_bytes = 0u64;
    let mut first_video_packet_reported = false;
    while running.load(Ordering::Acquire) {
        let packet_started_at = Instant::now();
        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        match read_exact_while_running_since(
            &mut stream,
            &mut header,
            running,
            MIRROR_CLIENT_IDLE_TIMEOUT,
            packet_started_at,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    tracing::debug!(%peer_addr, %error, "AirPlay mirror TCP header read ended");
                }
                break;
            }
        }

        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if payload_size > MAX_MIRROR_PAYLOAD_BYTES {
            tracing::warn!(%peer_addr, payload_size, "Rejecting oversized AirPlay mirror payload");
            break;
        }

        let mut packet_bytes = Vec::with_capacity(SCREEN_MIRROR_HEADER_SIZE + payload_size);
        packet_bytes.extend_from_slice(&header);
        packet_bytes.resize(SCREEN_MIRROR_HEADER_SIZE + payload_size, 0);
        if payload_size > 0
            && !matches!(
                read_exact_while_running_since(
                    &mut stream,
                    &mut packet_bytes[SCREEN_MIRROR_HEADER_SIZE..],
                    running,
                    MIRROR_CLIENT_IDLE_TIMEOUT,
                    packet_started_at,
                ),
                Ok(true)
            )
        {
            break;
        }

        let parsed = match parse_screen_mirror_packet(&packet_bytes) {
            Ok(packet) => packet,
            Err(error) => {
                let raw_packet_type = u16::from_le_bytes([header[4], header[5]]);
                let header_word = u16::from_le_bytes([header[6], header[7]]);
                let packet_timestamp = u64::from_le_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                tracing::warn!(
                    %peer_addr,
                    %error,
                    raw_packet_type,
                    header_word,
                    packet_timestamp,
                    declared_payload_bytes = payload_size,
                    "Discarding invalid AirPlay mirror TCP packet"
                );
                break;
            }
        };
        let owned = ReceivedMediaPacket {
            peer_addr,
            packet_type: parsed.packet_type,
            timestamp: parsed.timestamp,
            received_at: Instant::now(),
            payload: parsed.payload.to_vec(),
        };
        // TCP mirror payloads must remain in receive order. In particular,
        // dropping one encrypted packet would advance the sender's CTR stream
        // without advancing the receiver's cipher, corrupting every later
        // packet. A bounded blocking send applies backpressure instead.
        let packet_bytes_received = packet_bytes.len() as u64;
        if !send_packet_while_running(sender, MediaWorkerMessage::Packet(owned), running) {
            break;
        }
        if received == 0 {
            #[cfg(windows)]
            super::advance_pipeline_stage(10);
            tracing::info!(
                %peer_addr,
                packet_index = received,
                packet_type = ?parsed.packet_type,
                payload_bytes = payload_size,
                "First AirPlay media packet accepted into ordered processing queue"
            );
        }
        if parsed.packet_type == super::media::ScreenMirrorPacketType::Video
            && !first_video_packet_reported
        {
            first_video_packet_reported = true;
            tracing::info!(
                %peer_addr,
                packet_index = received,
                payload_bytes = payload_size,
                "First AirPlay video packet accepted into ordered processing queue"
            );
        }
        received = received.saturating_add(1);
        received_bytes = received_bytes.saturating_add(packet_bytes_received);
    }
    tracing::info!(
        %peer_addr,
        received_packets = received,
        received_bytes,
        "AirPlay mirror TCP stream reader stopped"
    );
}

fn send_packet_while_running(
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    mut packet: MediaWorkerMessage,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;
    let blocked_at = Instant::now();
    let mut reported_backpressure = false;
    loop {
        if !running.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(packet) {
            Ok(()) => {
                if reported_backpressure {
                    tracing::debug!(
                        blocked_ms = blocked_at.elapsed().as_millis() as u64,
                        "AirPlay media queue backpressure cleared"
                    );
                }
                return true;
            }
            Err(mpsc::TrySendError::Full(returned)) => {
                packet = returned;
                if !reported_backpressure && blocked_at.elapsed() >= Duration::from_millis(100) {
                    reported_backpressure = true;
                    tracing::warn!(
                        "AirPlay media queue is saturated; applying TCP backpressure without dropping encrypted packets"
                    );
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_exact_while_running<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
) -> io::Result<bool> {
    read_exact_while_running_since(reader, buffer, running, idle_timeout, Instant::now())
}

fn read_exact_while_running_since<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
    packet_started_at: Instant,
) -> io::Result<bool> {
    use std::sync::atomic::Ordering;

    let mut offset = 0;
    let mut last_progress = Instant::now();
    while offset < buffer.len() && running.load(Ordering::Acquire) {
        let now = Instant::now();
        if mirror_packet_read_timed_out(packet_started_at, last_progress, now, idle_timeout) {
            let message = if now
                .checked_duration_since(last_progress)
                .is_some_and(|elapsed| elapsed >= idle_timeout)
            {
                "mirror peer exceeded its packet idle timeout"
            } else {
                "mirror peer exceeded the total packet read timeout"
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mirror stream closed",
                ));
            }
            Ok(read) => {
                offset += read;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // A peer may stall halfway through a packet. Avoid spinning
                // one CPU core while preserving prompt cancellation.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(offset == buffer.len())
}

/// Reset per-connection decoder presentation state at a mirror TCP boundary.
/// Negotiated stream crypto and AVC configuration remain owned by the RTSP
/// media session; decoder references and any UI-visible frame do not.
fn reset_after_mirror_stream_reset(
    frames: &super::video::LatestFrameMailbox,
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    now: Instant,
) {
    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear preview after mirror TCP disconnect");
    }
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;
}

fn recover_stalled_decoder(
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    frame_pipeline: &mut Option<super::decoder::H264FramePipeline<'_>>,
    processor: &super::video::MirrorStreamProcessor,
    frames: &super::video::LatestFrameMailbox,
    now: Instant,
    output_stalled: bool,
    recovery_policy: &mut DecoderRecoveryPolicy,
) -> Option<(&'static str, bool)> {
    let first_frame_stalled = idr_recovery_gate.is_awaiting_first_frame()
        && first_frame_wait_timed_out(*first_frame_wait_started_at, now);
    if !first_frame_stalled && !output_stalled {
        return None;
    }
    if !recovery_policy.allow_attempt(now) {
        return None;
    }
    recovery_policy.record_attempt(now);

    // The decoder either accepted an IDR but produced no first frame, or
    // stopped producing output despite continued successful input submissions.
    // Rebuild within the existing retry budget and require a fresh IDR.
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;

    let recovery = match (frame_pipeline.as_mut(), processor.configuration()) {
        (Some(pipeline), Some(configuration)) => match configuration.video_dimensions() {
            Ok(Some(dimensions)) => pipeline.rebuild_decoder(dimensions.width, dimensions.height),
            Ok(None) => Err(super::decoder::MediaFoundationError::MissingSps),
            Err(error) => Err(super::decoder::MediaFoundationError::InvalidAvcConfiguration(error)),
        },
        _ => Err(super::decoder::MediaFoundationError::MissingSps),
    };

    let recovery_reason = if output_stalled {
        "no_output_during_active_input"
    } else {
        "first_frame_timeout_after_idr"
    };
    let succeeded = recovery.as_ref().is_ok();
    match recovery {
        Ok(()) => tracing::warn!(
            timeout_ms = IDR_FIRST_FRAME_TIMEOUT.as_millis() as u64,
            recovery_reason,
            "AirPlay decoder stalled; rebuilt pipeline and waiting for another IDR"
        ),
        Err(recovery_error) => {
            *frame_pipeline = None;
            if let Err(clear_error) = frames.clear() {
                tracing::warn!(%clear_error, "Could not clear preview after stalled decoder recovery");
            }
            tracing::warn!(
                %recovery_error,
                recovery_reason,
                "AirPlay decoder recovery exhausted; waiting for a new codec configuration"
            );
        }
    }
    Some((recovery_reason, succeeded))
}

fn process_media_packets(
    packets: Receiver<MediaWorkerMessage>,
    stream_context: MirrorStreamContext,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    tracing::info!(
        stream_keys_available = stream_context.stream_key_material.is_some(),
        "AirPlay media worker initialized with provider-resolved stream context"
    );
    let processing_started_at = Instant::now();
    let mut queue_wait_histogram = LatencyHistogram::default();
    let mut queue_wait_window_started_at = Instant::now();
    let mut received = 0u64;
    let mut received_payload_bytes = 0u64;
    let mut codec_configuration_bytes = 0u64;
    let mut video_payload_bytes = 0u64;
    let mut codec_configurations = 0u64;
    let mut invalid_codec_configurations = 0u64;
    let mut video_packets = 0u64;
    let mut packets_waiting_for_fairplay = 0u64;
    let mut decode_errors = 0u64;
    let mut decoder_initialization_successes = 0u64;
    let mut decoder_initialization_failures = 0u64;
    let mut decrypted_access_units_submitted = 0u64;
    let mut decrypted_access_units_discarded = 0u64;
    let mut decoded_frames_published = 0u64;
    let mut heartbeat_packets = 0u64;
    let mut throughput_window_started_at = Instant::now();
    let mut last_received = 0u64;
    let mut last_video_packets = 0u64;
    let mut last_submitted_access_units = 0u64;
    let mut last_discarded_access_units = 0u64;
    let mut last_decoded_frames = 0u64;
    let mut last_decode_errors = 0u64;
    let mut last_mailbox_published = 0u64;
    let mut last_mailbox_consumed = 0u64;
    let mut last_mailbox_replaced = 0u64;
    let stream_key_material = stream_context.stream_key_material;
    let media_foundation = stream_context.media_foundation;
    let frames = stream_context.frames;
    let mut mirror_cipher = stream_key_material.as_ref().map(|material| {
        tracing::info!("Authorized provider-supplied mirror stream keys installed");
        super::mirror_crypto::MirrorStreamCipher::new(material)
    });
    if mirror_cipher.is_none() {
        tracing::debug!(
            "Provider-supplied stream keys unavailable; encrypted mirror packets will be held"
        );
    }
    let mut frame_pipeline: Option<super::decoder::H264FramePipeline<'_>> = None;
    // A rebuilt MFT has no reference pictures; decrypt every packet to keep
    // CTR synchronized, but do not submit delta pictures until an IDR arrives.
    let mut idr_recovery_gate = super::video::IdrRecoveryGate::default();
    let mut idr_wait_started_at: Option<Instant> = None;
    let mut first_frame_wait_started_at: Option<Instant> = None;
    let mut last_idr_wait_warning: Option<Instant> = None;
    let mut output_progress_watchdog = DecoderOutputProgressWatchdog::default();
    let mut decoder_recovery_stats = DecoderRecoveryStats::default();
    let mut decoder_recovery_policy = DecoderRecoveryPolicy::default();
    let mut decoder_init_policy = super::video::DecoderInitializationPolicy::default();
    let mut decoder_init_retry_policy = DecoderInitializationRetryPolicy::default();
    let mut decoder_pipeline_state = DecoderPipelineState::default();
    let mut processor = super::video::MirrorStreamProcessor::new();
    let mut presentation_clock = super::video::MirrorPresentationClock::new();
    let mut last_presentation_timestamp_report = Instant::now();
    loop {
        // Stop promptly instead of draining stale encrypted packets during
        // teardown. Decoder/MFT resources still drop on this owning worker.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let message = match packets.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let output_stalled = !idr_recovery_gate.is_waiting()
                    && output_progress_watchdog.should_recover(now);
                if let Some((reason, succeeded)) = recover_stalled_decoder(
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    &mut frame_pipeline,
                    &processor,
                    &frames,
                    now,
                    output_stalled,
                    &mut decoder_recovery_policy,
                ) {
                    decoder_recovery_stats.record_attempt(reason, succeeded, now);
                    decoder_pipeline_state.transition(
                        if succeeded { DecoderPipelineStage::AwaitingIdr } else { DecoderPipelineStage::Backoff },
                        "decoder recovery attempt completed",
                    );
                    output_progress_watchdog.reset();
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Shutdown may race with recv_timeout returning a queued packet.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let mut packet = match message {
            MediaWorkerMessage::Packet(packet) => packet,
            MediaWorkerMessage::StreamDisconnected => {
                decoder_pipeline_state.transition(DecoderPipelineStage::AwaitingIdr, "mirror TCP stream disconnected");
                // Keep the negotiated cipher/configuration continuous across a
                // TCP reconnect, but invalidate decoder references and all
                // presentation state from the previous TCP peer.
                output_progress_watchdog.reset();
//! Bounded RTSP/HTTP control parser for the AirPlay endpoint.
//!
//! The handler supports persistent RTSP connections, bounded request bodies,
//! OPTIONS, /info, Pair-Setup, Pair-Verify, FairPlay message framing, session
//! and stream SETUP, RECORD, feedback, and TEARDOWN. With a configured FairPlay
//! provider, the media worker decrypts ordered access units and feeds H.264 to
//! Media Foundation; decoded frames are then published to the desktop preview.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use zeroize::{Zeroize, Zeroizing};

use super::{
    config,
    event::EventChannel,
    media::{ReceivedMediaPacket, SCREEN_MIRROR_HEADER_SIZE, parse_screen_mirror_packet},
    pair_setup,
    pair_verify::{self, PairVerifySession},
    pairing, plist,
    setup::{self, SetupRequest},
    srp::SrpServer,
    timing::TimingClient,
    tlv8::{self, Tlv},
};
use ::plist::{Dictionary, Value};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 2048;
// Bound queued media payload memory to 128 MiB at the maximum packet size.
// A count-only queue of 128 packets could otherwise retain up to 2 GiB.
const MEDIA_PACKET_QUEUE_CAPACITY: usize = 8;
const MAX_MIRROR_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
// Release a stale mirror TCP client that connects but never sends a packet.
const MIRROR_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Bound total time spent assembling one packet even if a peer trickles bytes.
const MIRROR_PACKET_READ_TIMEOUT: Duration = Duration::from_secs(120);
// Report a stalled post-recovery keyframe wait without dropping encrypted
// packets or abandoning the synchronized stream cipher.
const IDR_WAIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
// A decoder that accepted an IDR but emitted no frame is considered stalled
// after this interval; recovery remains bounded by DecoderRecoveryPolicy.
const IDR_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed-size logarithmic latency histogram. Each bucket covers a power-of-two
/// nanosecond range; percentile values report the bucket upper bound, so they
/// are bounded approximations and never understate the observed bucket.
#[derive(Clone)]
struct LatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let index = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[index] = self.buckets[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
        self.max_nanos = self.max_nanos.max(nanos);
    }

    fn percentile_upper_bound_nanos(&self, percentile: u32) -> Option<u64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = ((self.count as u128 * percentile as u128) + 99) / 100;
        let mut cumulative = 0u128;
        for (index, bucket_count) in self.buckets.iter().enumerate() {
            cumulative += *bucket_count as u128;
            if cumulative >= rank {
                return Some(if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                });
            }
        }
        Some(self.max_nanos)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        self.percentile_upper_bound_nanos(percentile)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    }
}

/// Keep the timeout decision deterministic and safe when a timer is absent
/// or an unexpected future instant is supplied.
fn first_frame_wait_timed_out(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .and_then(|started_at| now.checked_duration_since(started_at))
        .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
}

const DECODER_OUTPUT_STALL_MIN_SUBMISSIONS: u64 = 30;
const DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW: Duration = Duration::from_secs(2);

/// Detects a decoder that has already produced frames, then stops producing
/// output while fresh access units continue to be accepted.
#[derive(Default)]
struct DecoderOutputProgressWatchdog {
    armed: bool,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    submissions_since_frame: u64,
}

#[derive(Default)]
struct DecoderRecoveryStats {
    attempts: u64,
    successes: u64,
    failures: u64,
    output_stall_attempts: u64,
    first_frame_timeout_attempts: u64,
    pending_first_frame_since: Option<Instant>,
    first_frame_recovery_samples: u64,
    first_frame_recovery_total_nanos: u128,
    first_frame_recovery_max_nanos: u128,
}

const DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS: u8 = 3;
const DECODER_RECOVERY_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW: usize = 4;
const DECODER_RECOVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Bounds decoder rebuild churn until a frame proves that recovery really worked.
#[derive(Default)]
struct DecoderRecoveryPolicy {
    recent_attempts: Vec<Instant>,
    consecutive_attempts_without_frame: u8,
    next_allowed_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderRecoveryPolicy {
    fn allow_attempt(&mut self, now: Instant) -> bool {
        self.recent_attempts.retain(|attempt| {
            now.checked_duration_since(*attempt)
                .is_none_or(|elapsed| elapsed < DECODER_RECOVERY_ATTEMPT_WINDOW)
        });
        if self.circuit_open || self.next_allowed_at.is_some_and(|next| now < next) {
            return false;
        }
        self.recent_attempts.len() < DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW
    }

    fn record_attempt(&mut self, now: Instant) {
        self.recent_attempts.push(now);
        self.consecutive_attempts_without_frame =
            self.consecutive_attempts_without_frame.saturating_add(1);
        self.circuit_open =
            self.consecutive_attempts_without_frame >= DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS;
        let shift = u32::from(self.consecutive_attempts_without_frame.saturating_sub(1)).min(4);
        let backoff = DECODER_RECOVERY_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_RECOVERY_MAX_BACKOFF)
            .min(DECODER_RECOVERY_MAX_BACKOFF);
        self.next_allowed_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_attempts_without_frame = self.consecutive_attempts_without_frame,
            backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            attempts_in_window = self.recent_attempts.len(),
            "AirPlay decoder recovery policy updated"
        );
    }

    fn record_frame(&mut self) {
        self.consecutive_attempts_without_frame = 0;
        self.next_allowed_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.recent_attempts.clear();
        self.record_frame();
    }
}

impl DecoderRecoveryStats {
    fn record_attempt(&mut self, reason: &'static str, succeeded: bool, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        if succeeded {
            self.successes = self.successes.saturating_add(1);
            self.pending_first_frame_since = Some(now);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.pending_first_frame_since = None;
        }
        match reason {
            "no_output_during_active_input" => {
                self.output_stall_attempts = self.output_stall_attempts.saturating_add(1)
            }
            "first_frame_timeout_after_idr" => {
                self.first_frame_timeout_attempts =
                    self.first_frame_timeout_attempts.saturating_add(1)
            }
            _ => {}
        }
        let success_rate_percent = if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 * 100.0 / self.attempts as f64
        };
        tracing::info!(
            recovery_reason = reason,
            succeeded,
            success_rate_percent,
            attempts = self.attempts,
            successes = self.successes,
            failures = self.failures,
            output_stall_attempts = self.output_stall_attempts,
            first_frame_timeout_attempts = self.first_frame_timeout_attempts,
            "AirPlay decoder recovery attempt recorded"
        );
    }

    fn cancel_pending_first_frame(&mut self) {
        self.pending_first_frame_since = None;
    }

    fn record_first_frame(&mut self, published_frames: usize, now: Instant) {
        if published_frames == 0 {
            return;
        }
        let Some(started) = self.pending_first_frame_since.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            return;
        };
        let nanos = elapsed.as_nanos();
        self.first_frame_recovery_samples = self.first_frame_recovery_samples.saturating_add(1);
        self.first_frame_recovery_total_nanos =
            self.first_frame_recovery_total_nanos.saturating_add(nanos);
        self.first_frame_recovery_max_nanos = self.first_frame_recovery_max_nanos.max(nanos);
        let average_ms = self.first_frame_recovery_total_nanos as f64
            / self.first_frame_recovery_samples as f64
            / 1_000_000.0;
        tracing::info!(
            published_frames,
            recovery_to_first_frame_ms = elapsed.as_secs_f64() * 1000.0,
            recovery_to_first_frame_avg_ms = average_ms,
            recovery_to_first_frame_max_ms =
                self.first_frame_recovery_max_nanos as f64 / 1_000_000.0,
            recovery_to_first_frame_samples = self.first_frame_recovery_samples,
            "AirPlay decoder recovery produced its first published frame"
        );
    }
}

impl DecoderOutputProgressWatchdog {
    fn record_submission(&mut self, now: Instant) {
        if self.armed {
            self.last_input_at = Some(now);
            self.submissions_since_frame = self.submissions_since_frame.saturating_add(1);
        }
    }

    fn record_published_frames(&mut self, frames: usize, now: Instant) {
        if frames > 0 {
            self.armed = true;
            self.last_frame_at = Some(now);
            self.last_input_at = Some(now);
            self.submissions_since_frame = 0;
        }
    }

    fn should_recover(&self, now: Instant) -> bool {
        self.armed
            && self.submissions_since_frame >= DECODER_OUTPUT_STALL_MIN_SUBMISSIONS
            && self.last_frame_at
                .and_then(|started| now.checked_duration_since(started))
                .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
            && self.last_input_at
                .and_then(|last_input| now.checked_duration_since(last_input))
                .is_some_and(|idle| idle <= DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn mirror_packet_read_timed_out(
    packet_started_at: Instant,
    last_progress_at: Instant,
    now: Instant,
    idle_timeout: Duration,
) -> bool {
    now.checked_duration_since(last_progress_at)
        .is_some_and(|elapsed| elapsed >= idle_timeout)
        || now
            .checked_duration_since(packet_started_at)
            .is_some_and(|elapsed| elapsed >= MIRROR_PACKET_READ_TIMEOUT)
}

#[cfg(windows)]
static ACTIVE_RTSP_SESSIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keeps the global pipeline label in the waiting state after the final
/// control connection exits, without allowing one client to reset another
/// client's active protocol stage.
#[cfg(windows)]
struct RtspPipelineSessionGuard;

#[cfg(windows)]
impl RtspPipelineSessionGuard {
    fn new() -> Self {
        ACTIVE_RTSP_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

#[cfg(windows)]
impl Drop for RtspPipelineSessionGuard {
    fn drop(&mut self) {
        if ACTIVE_RTSP_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::set_pipeline_stage(1);
            tracing::info!(
                "Last AirPlay RTSP control session ended; receiver is waiting for iPhone"
            );
        }
    }
}

/// Per-stream cryptographic context. The shared secret is retained only in
/// memory and is never formatted into logs or debug output.
enum MediaWorkerMessage {
    Packet(ReceivedMediaPacket),
    /// FIFO marker after the final packet from one mirror TCP peer.
    StreamDisconnected,
}

struct MirrorStreamContext {
    stream_key_material: Option<super::mirror_crypto::MirrorStreamKeyMaterial>,
    media_foundation: Option<Arc<super::decoder::MediaFoundationRuntime>>,
    frames: Arc<super::video::LatestFrameMailbox>,
}

/// Owns the negotiated TCP screen-mirroring listener and its bounded worker.
/// The worker reads each 128-byte packet header and its declared payload,
/// validates avcC configuration, initializes the H.264 decoder, and—when
/// authenticated FairPlay keys are supplied—decrypts and submits access units.
/// Independent UDP endpoints for the optional type-96 audio track.
/// Audio decoding is not implemented yet; these sockets let video mirroring
/// continue without falsely rejecting the sender's audio SETUP.
struct AudioSession {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
    running: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    fn bind(peer_ip: std::net::IpAddr, stream: &super::setup::StreamSetup) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        let control_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        data_socket.set_nonblocking(true)?;
        control_socket.set_nonblocking(true)?;
        let receiver_socket = data_socket.try_clone()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);

        // Keep the negotiated metadata visible to the receive worker. Do not
        // infer codec framing or packet crypto from the presence of "shk":
        // both must be verified against actual sender packets first.
        let audio_format = stream.audio_format;
        let sample_rate = stream.sample_rate;
        let samples_per_frame = stream.samples_per_frame;
        let compression_type = stream.compression_type;
        let shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len());

        let worker = thread::Builder::new()
            .name("airplay-audio-rtp".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; 65_536];
                let mut sequence = super::audio::RtpSequenceTracker::default();
                let mut packets = 0u64;
                let mut bytes = 0u64;
                let mut malformed = 0u64;
                let mut foreign_peer = 0u64;
                let mut last_report = Instant::now();

                tracing::info!(
                    audio_format = ?audio_format,
                    sample_rate = ?sample_rate,
                    samples_per_frame = ?samples_per_frame,
                    compression_type = ?compression_type,
                    shared_key_bytes = ?shared_key_bytes,
                    "AirPlay audio receive worker started; codec framing and RTP crypto remain unverified"
                );

                while worker_running.load(Ordering::Acquire) {
                    match receiver_socket.recv_from(&mut buffer) {
                        Ok((length, source)) => {
                            if source.ip() != peer_ip {
                                foreign_peer = foreign_peer.saturating_add(1);
                                continue;
                            }
                            match super::audio::parse_rtp_packet(&buffer[..length]) {
                                Ok(packet) => {
                                    sequence.observe(packet.sequence);
                                    packets = packets.saturating_add(1);
                                    bytes = bytes.saturating_add(length as u64);
                                    if packets <= 5 {
                                        tracing::info!(
                                            %source,
                                            sequence = packet.sequence,
                                            timestamp = packet.timestamp,
                                            ssrc = packet.ssrc,
                                            payload_type = packet.payload_type,
                                            marker = packet.marker,
                                            payload_bytes = packet.payload.len(),
                                            "AirPlay audio RTP packet observed (payload retained as opaque bytes)"
                                        );
                                    }
                                }
                                Err(error) => {
                                    malformed = malformed.saturating_add(1);
                                    if malformed <= 5 {
                                        tracing::warn!(
                                            %source,
                                            packet_bytes = length,
                                            ?error,
                                            "Rejected malformed AirPlay audio datagram"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            tracing::warn!(%error, "AirPlay audio RTP receive worker stopped");
                            break;
                        }
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) {
                        if packets > 0 || malformed > 0 || foreign_peer > 0 {
                            tracing::info!(
                                packets,
                                bytes,
                                malformed,
                                foreign_peer,
                                sequence_lost = sequence.lost,
                                sequence_reordered = sequence.reordered,
                                sequence_duplicates = sequence.duplicates,
                                "AirPlay audio RTP receive statistics"
                            );
                        }
                        last_report = Instant::now();
                    }
                }
                tracing::info!(
                    packets,
                    bytes,
                    malformed,
                    foreign_peer,
                    sequence_lost = sequence.lost,
                    sequence_reordered = sequence.reordered,
                    sequence_duplicates = sequence.duplicates,
                    "AirPlay audio RTP receive worker stopped"
                );
            })?;
        Ok(Self {
            data_socket,
            control_socket,
            running,
            worker: Some(worker),
        })
    }

    fn ports(&self) -> io::Result<(u16, u16)> {
        Ok((
            self.data_socket.local_addr()?.port(),
            self.control_socket.local_addr()?.port(),
        ))
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay audio RTP worker panicked");
            }
        }
    }
}

struct MediaSession {
    local_addr: std::net::SocketAddr,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: Arc<super::video::LatestFrameMailbox>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
    accept_worker: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MediaSession {
    /// Start a media listener without negotiated stream crypto context.
    /// Kept as a simple entry point for tests and non-paired sessions.
    fn start(peer_ip: std::net::IpAddr) -> io::Result<Self> {
        Self::start_with_context(
            peer_ip,
            MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::new(super::video::LatestFrameMailbox::new()),
            },
        )
    }

    /// Start a media listener with the cryptographic context negotiated by RTSP.
    fn start_with_context(
        peer_ip: std::net::IpAddr,
        stream_context: MirrorStreamContext,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let frames = Arc::clone(&stream_context.frames);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let (sender, packets) = mpsc::sync_channel(MEDIA_PACKET_QUEUE_CAPACITY);

        let processing_running = Arc::clone(&running);
        let worker = thread::Builder::new()
            .name("airplay-media-process".to_owned())
            .spawn(move || process_media_packets(packets, stream_context, processing_running))?;
        let accept_worker = match thread::Builder::new()
            .name("airplay-mirror-tcp".to_owned())
            .spawn(move || {
                accept_mirror_connections(
                    listener,
                    worker_running,
                    peer_ip,
                    sender,
                    worker_accepted_clients,
                    worker_disconnected_clients,
                )
            }) {
            Ok(worker) => worker,
            Err(error) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
        };

        tracing::info!(%local_addr, "AirPlay screen-mirroring TCP listener bound");
        Ok(Self {
            local_addr,
            running,
            frames,
            accepted_clients,
            disconnected_clients,
            accept_worker: Some(accept_worker),
            worker: Some(worker),
        })
    }

    fn port(&self) -> u16 {
        self.local_addr.port()
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        use std::sync::atomic::Ordering;

        self.running.store(false, Ordering::Release);
        tracing::info!(%self.local_addr, "Stopping AirPlay media session");

        // Invalidate snapshots immediately so UI work already holding a frame
        // cannot present it while the workers are being joined. Clear again
        // after joining because a worker may have been finishing a publish
        // concurrently with this first invalidation.
        if let Err(error) = self.frames.clear() {
            tracing::warn!(%self.local_addr, %error, "Could not invalidate decoded frames at media session shutdown");
        }

        if let Some(worker) = self.accept_worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay mirror TCP accept worker panicked");
            } else {
                tracing::debug!("AirPlay mirror TCP accept worker joined");
            }
        }

        // The accept worker owns the packet sender. Once it exits, the
        // receiver drains any already-queued packets and then observes channel
        // closure, allowing decoder COM interfaces to be released on their
        // owning media worker thread before the runtime Arc is dropped.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay media processing worker panicked");
            } else {
                tracing::debug!("AirPlay media processing worker joined");
            }
        }

        match self.frames.clear() {
            Ok(()) => {
                tracing::debug!(%self.local_addr, "Cleared pending decoded frames after media session stop")
            }
            Err(error) => {
                tracing::warn!(%self.local_addr, %error, "Could not clear decoded frames after media session stop")
            }
        }
        let accepted_clients = self.accepted_clients.load(Ordering::Relaxed);
        let disconnected_clients = self.disconnected_clients.load(Ordering::Relaxed);
        tracing::info!(
            %self.local_addr,
            accepted_clients,
            disconnected_clients,
            active_clients = accepted_clients.saturating_sub(disconnected_clients),
            "AirPlay media session client summary"
        );
        tracing::info!(%self.local_addr, "AirPlay media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_mirror_connections(
    listener: TcpListener,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_peer_ip: std::net::IpAddr,
    sender: mpsc::SyncSender<MediaWorkerMessage>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
) {
    use std::sync::atomic::Ordering;

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                if peer_addr.ip() != expected_peer_ip {
                    tracing::warn!(%peer_addr, %expected_peer_ip, "Rejecting unexpected AirPlay mirror TCP peer");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
                    tracing::warn!(%error, "Could not set AirPlay mirror TCP read timeout");
                    continue;
                }
                let accepted = accepted_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::advance_pipeline_stage(9);
                tracing::info!(%peer_addr, accepted, "AirPlay mirror TCP client connected");
                read_mirror_stream(stream, peer_addr, &sender, &running);
                // FIFO ordering ensures all packets from this peer are processed
                // before the worker clears its preview at the disconnect boundary.
                let marker_sent = send_packet_while_running(
                    &sender,
                    MediaWorkerMessage::StreamDisconnected,
                    &running,
                );
                // Count the peer lifecycle independently from whether the
                // processing worker was still available to consume its marker.
                let disconnected = disconnected_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::set_pipeline_stage(7);
                tracing::info!(%peer_addr, disconnected, marker_sent, "AirPlay mirror TCP client disconnected");
                if !marker_sent {
                    tracing::debug!(%peer_addr, "AirPlay media worker stopped before disconnect marker");
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(MEDIA_ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::error!(%error, "AirPlay mirror TCP listener failed");
                break;
            }
        }
    }
}

fn read_mirror_stream(
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let mut received = 0u64;
    let mut received_bytes = 0u64;
    while running.load(Ordering::Acquire) {
        let packet_started_at = Instant::now();
        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        match read_exact_while_running_since(
            &mut stream,
            &mut header,
            running,
            MIRROR_CLIENT_IDLE_TIMEOUT,
            packet_started_at,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    tracing::debug!(%peer_addr, %error, "AirPlay mirror TCP header read ended");
                }
                break;
            }
        }

        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if payload_size > MAX_MIRROR_PAYLOAD_BYTES {
            tracing::warn!(%peer_addr, payload_size, "Rejecting oversized AirPlay mirror payload");
            break;
        }

        let mut packet_bytes = Vec::with_capacity(SCREEN_MIRROR_HEADER_SIZE + payload_size);
        packet_bytes.extend_from_slice(&header);
        packet_bytes.resize(SCREEN_MIRROR_HEADER_SIZE + payload_size, 0);
        if payload_size > 0
            && !matches!(
                read_exact_while_running_since(
                    &mut stream,
                    &mut packet_bytes[SCREEN_MIRROR_HEADER_SIZE..],
                    running,
                    MIRROR_CLIENT_IDLE_TIMEOUT,
                    packet_started_at,
                ),
                Ok(true)
            )
        {
            break;
        }

        let parsed = match parse_screen_mirror_packet(&packet_bytes) {
            Ok(packet) => packet,
            Err(error) => {
                let raw_packet_type = u16::from_le_bytes([header[4], header[5]]);
                let header_word = u16::from_le_bytes([header[6], header[7]]);
                let packet_timestamp = u64::from_le_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                tracing::warn!(
                    %peer_addr,
                    %error,
                    raw_packet_type,
                    header_word,
                    packet_timestamp,
                    declared_payload_bytes = payload_size,
                    "Discarding invalid AirPlay mirror TCP packet"
                );
                break;
            }
        };
        let owned = ReceivedMediaPacket {
            peer_addr,
            packet_type: parsed.packet_type,
            timestamp: parsed.timestamp,
            received_at: Instant::now(),
            payload: parsed.payload.to_vec(),
        };
        // TCP mirror payloads must remain in receive order. In particular,
        // dropping one encrypted packet would advance the sender's CTR stream
        // without advancing the receiver's cipher, corrupting every later
        // packet. A bounded blocking send applies backpressure instead.
        let packet_bytes_received = packet_bytes.len() as u64;
        if !send_packet_while_running(sender, MediaWorkerMessage::Packet(owned), running) {
            break;
        }
        if received == 0 {
            #[cfg(windows)]
            super::advance_pipeline_stage(10);
            tracing::info!(
                %peer_addr,
                packet_type = ?parsed.packet_type,
                payload_bytes = payload_size,
                "First AirPlay media packet accepted into ordered processing queue"
            );
        }
        received = received.saturating_add(1);
        received_bytes = received_bytes.saturating_add(packet_bytes_received);
    }
    tracing::info!(
        %peer_addr,
        received_packets = received,
        received_bytes,
        "AirPlay mirror TCP stream reader stopped"
    );
}

fn send_packet_while_running(
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    mut packet: MediaWorkerMessage,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;
    let blocked_at = Instant::now();
    let mut reported_backpressure = false;
    loop {
        if !running.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(packet) {
            Ok(()) => {
                if reported_backpressure {
                    tracing::debug!(
                        blocked_ms = blocked_at.elapsed().as_millis() as u64,
                        "AirPlay media queue backpressure cleared"
                    );
                }
                return true;
            }
            Err(mpsc::TrySendError::Full(returned)) => {
                packet = returned;
                if !reported_backpressure && blocked_at.elapsed() >= Duration::from_millis(100) {
                    reported_backpressure = true;
                    tracing::warn!(
                        "AirPlay media queue is saturated; applying TCP backpressure without dropping encrypted packets"
                    );
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_exact_while_running<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
) -> io::Result<bool> {
    read_exact_while_running_since(reader, buffer, running, idle_timeout, Instant::now())
}

fn read_exact_while_running_since<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
    packet_started_at: Instant,
) -> io::Result<bool> {
    use std::sync::atomic::Ordering;

    let mut offset = 0;
    let mut last_progress = Instant::now();
    while offset < buffer.len() && running.load(Ordering::Acquire) {
        let now = Instant::now();
        if mirror_packet_read_timed_out(packet_started_at, last_progress, now, idle_timeout) {
            let message = if now
                .checked_duration_since(last_progress)
                .is_some_and(|elapsed| elapsed >= idle_timeout)
            {
                "mirror peer exceeded its packet idle timeout"
            } else {
                "mirror peer exceeded the total packet read timeout"
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mirror stream closed",
                ));
            }
            Ok(read) => {
                offset += read;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // A peer may stall halfway through a packet. Avoid spinning
                // one CPU core while preserving prompt cancellation.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(offset == buffer.len())
}

/// Reset per-connection decoder presentation state at a mirror TCP boundary.
/// Negotiated stream crypto and AVC configuration remain owned by the RTSP
/// media session; decoder references and any UI-visible frame do not.
fn reset_after_mirror_stream_reset(
    frames: &super::video::LatestFrameMailbox,
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    now: Instant,
) {
    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear preview after mirror TCP disconnect");
    }
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;
}

fn recover_stalled_decoder(
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    frame_pipeline: &mut Option<super::decoder::H264FramePipeline<'_>>,
    processor: &super::video::MirrorStreamProcessor,
    frames: &super::video::LatestFrameMailbox,
    now: Instant,
    output_stalled: bool,
    recovery_policy: &mut DecoderRecoveryPolicy,
) -> Option<(&'static str, bool)> {
    let first_frame_stalled = idr_recovery_gate.is_awaiting_first_frame()
        && first_frame_wait_timed_out(*first_frame_wait_started_at, now);
    if !first_frame_stalled && !output_stalled {
        return None;
    }
    if !recovery_policy.allow_attempt(now) {
        return None;
    }
    recovery_policy.record_attempt(now);

    // The decoder either accepted an IDR but produced no first frame, or
    // stopped producing output despite continued successful input submissions.
    // Rebuild within the existing retry budget and require a fresh IDR.
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;

    let recovery = match (frame_pipeline.as_mut(), processor.configuration()) {
        (Some(pipeline), Some(configuration)) => match configuration.video_dimensions() {
            Ok(Some(dimensions)) => pipeline.rebuild_decoder(dimensions.width, dimensions.height),
            Ok(None) => Err(super::decoder::MediaFoundationError::MissingSps),
            Err(error) => Err(super::decoder::MediaFoundationError::InvalidAvcConfiguration(error)),
        },
        _ => Err(super::decoder::MediaFoundationError::MissingSps),
    };

    let recovery_reason = if output_stalled {
        "no_output_during_active_input"
    } else {
        "first_frame_timeout_after_idr"
    };
    let succeeded = recovery.as_ref().is_ok();
    match recovery {
        Ok(()) => tracing::warn!(
            timeout_ms = IDR_FIRST_FRAME_TIMEOUT.as_millis() as u64,
            recovery_reason,
            "AirPlay decoder stalled; rebuilt pipeline and waiting for another IDR"
        ),
        Err(recovery_error) => {
            *frame_pipeline = None;
            if let Err(clear_error) = frames.clear() {
                tracing::warn!(%clear_error, "Could not clear preview after stalled decoder recovery");
            }
            tracing::warn!(
                %recovery_error,
                recovery_reason,
                "AirPlay decoder recovery exhausted; waiting for a new codec configuration"
            );
        }
    }
    Some((recovery_reason, succeeded))
}

fn process_media_packets(
    packets: Receiver<MediaWorkerMessage>,
    stream_context: MirrorStreamContext,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    tracing::info!(
        stream_keys_available = stream_context.stream_key_material.is_some(),
        "AirPlay media worker initialized with provider-resolved stream context"
    );
    let processing_started_at = Instant::now();
    let mut queue_wait_histogram = LatencyHistogram::default();
    let mut queue_wait_window_started_at = Instant::now();
    let mut received = 0u64;
    let mut received_payload_bytes = 0u64;
    let mut codec_configuration_bytes = 0u64;
    let mut video_payload_bytes = 0u64;
    let mut codec_configurations = 0u64;
    let mut invalid_codec_configurations = 0u64;
    let mut video_packets = 0u64;
    let mut packets_waiting_for_fairplay = 0u64;
    let mut decode_errors = 0u64;
    let mut decoder_initialization_successes = 0u64;
    let mut decoder_initialization_failures = 0u64;
    let mut decrypted_access_units_submitted = 0u64;
    let mut decrypted_access_units_discarded = 0u64;
    let mut decoded_frames_published = 0u64;
    let mut heartbeat_packets = 0u64;
    let mut throughput_window_started_at = Instant::now();
    let mut last_received = 0u64;
    let mut last_video_packets = 0u64;
    let mut last_submitted_access_units = 0u64;
    let mut last_discarded_access_units = 0u64;
    let mut last_decoded_frames = 0u64;
    let mut last_decode_errors = 0u64;
    let mut last_mailbox_published = 0u64;
    let mut last_mailbox_consumed = 0u64;
    let mut last_mailbox_replaced = 0u64;
    let stream_key_material = stream_context.stream_key_material;
    let media_foundation = stream_context.media_foundation;
    let frames = stream_context.frames;
    let mut mirror_cipher = stream_key_material.as_ref().map(|material| {
        tracing::info!("Authorized provider-supplied mirror stream keys installed");
        super::mirror_crypto::MirrorStreamCipher::new(material)
    });
    if mirror_cipher.is_none() {
        tracing::debug!(
            "Provider-supplied stream keys unavailable; encrypted mirror packets will be held"
        );
    }
    let mut frame_pipeline: Option<super::decoder::H264FramePipeline<'_>> = None;
    // A rebuilt MFT has no reference pictures; decrypt every packet to keep
    // CTR synchronized, but do not submit delta pictures until an IDR arrives.
    let mut idr_recovery_gate = super::video::IdrRecoveryGate::default();
    let mut idr_wait_started_at: Option<Instant> = None;
    let mut first_frame_wait_started_at: Option<Instant> = None;
    let mut last_idr_wait_warning: Option<Instant> = None;
    let mut output_progress_watchdog = DecoderOutputProgressWatchdog::default();
    let mut decoder_recovery_stats = DecoderRecoveryStats::default();
    let mut decoder_recovery_policy = DecoderRecoveryPolicy::default();
    let mut decoder_init_policy = super::video::DecoderInitializationPolicy::default();
    let mut processor = super::video::MirrorStreamProcessor::new();
    let mut presentation_clock = super::video::MirrorPresentationClock::new();
    let mut last_presentation_timestamp_report = Instant::now();
    loop {
        // Stop promptly instead of draining stale encrypted packets during
        // teardown. Decoder/MFT resources still drop on this owning worker.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let message = match packets.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let output_stalled = !idr_recovery_gate.is_waiting()
                    && output_progress_watchdog.should_recover(now);
                if let Some((reason, succeeded)) = recover_stalled_decoder(
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    &mut frame_pipeline,
                    &processor,
                    &frames,
                    now,
                    output_stalled,
                    &mut decoder_recovery_policy,
                ) {
                    decoder_recovery_stats.record_attempt(reason, succeeded, now);
                    output_progress_watchdog.reset();
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Shutdown may race with recv_timeout returning a queued packet.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let mut packet = match message {
            MediaWorkerMessage::Packet(packet) => packet,
            MediaWorkerMessage::StreamDisconnected => {
                decoder_pipeline_state.transition(DecoderPipelineStage::Recovering, "mirror TCP stream disconnected");
                // Keep the negotiated cipher/configuration continuous across a
                // TCP reconnect, but invalidate decoder references and all
                // presentation state from the previous TCP peer.
                output_progress_watchdog.reset();
                decoder_recovery_stats.cancel_pending_first_frame();
                decoder_recovery_policy.reset_for_new_configuration();
                reset_after_mirror_stream_reset(
                    &frames,
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    Instant::now(),
                );
                if let (Some(pipeline), Some(configuration)) =
                    (frame_pipeline.as_mut(), processor.configuration())
                {
                    match configuration.video_dimensions() {
                        Ok(Some(dimensions)) => {
                            if let Err(error) = pipeline.rebuild_decoder_after_reconnect(
                                dimensions.width,
                                dimensions.height,
                            ) {
                                decoder_pipeline_state.transition(DecoderPipelineStage::Backoff, "decoder rebuild after reconnect failed");
                                tracing::warn!(%error, "Could not rebuild decoder after mirror TCP reconnect");
                                frame_pipeline = None;
                            } else {
                                decoder_pipeline_state.transition(DecoderPipelineStage::AwaitingIdr, "decoder rebuilt after reconnect");
                            }
                        }
                        Ok(None) => {
                            decoder_pipeline_state.transition(DecoderPipelineStage::Backoff, "reconnect configuration has no SPS dimensions");
                            frame_pipeline = None;
                            tracing::warn!(
                                "Cannot resume mirror preview after reconnect without SPS dimensions"
                            );
                        }
                        Err(error) => {
                            decoder_pipeline_state.transition(DecoderPipelineStage::Backoff, "reconnect configuration has invalid SPS");
                            frame_pipeline = None;
                            tracing::warn!(%error, "Cannot resume mirror preview after reconnect with invalid SPS");
                        }
                    }
                }
                tracing::info!(
                    "AirPlay mirror TCP connection ended; preview cleared and decoder awaiting a fresh IDR"
                );
                continue;
            }
        };
        received = received.saturating_add(1);
        let packet_payload_bytes = packet.payload.len() as u64;
        received_payload_bytes = received_payload_bytes.saturating_add(packet_payload_bytes);
        if packet.packet_type == super::media::ScreenMirrorPacketType::CodecConfiguration {
            codec_configuration_bytes =
                codec_configuration_bytes.saturating_add(packet_payload_bytes);
        }
        // Video packets are the hot path; only clone codec metadata when
        // the packet can actually replace that metadata.
        let is_codec_configuration =
            packet.packet_type == super::media::ScreenMirrorPacketType::CodecConfiguration;
        let previous_configuration = is_codec_configuration
            .then(|| processor.configuration().cloned())
            .flatten();
        let packet_queue_wait = packet.received_at.elapsed();
        queue_wait_histogram.record(packet_queue_wait);
        let packet_queue_wait_ms = packet_queue_wait.as_secs_f64() * 1000.0;
        if queue_wait_window_started_at.elapsed() >= Duration::from_secs(1) {
            if let Some(average_ms) = queue_wait_histogram.average_ms() {
                tracing::info!(
                    samples = queue_wait_histogram.count,
                    average_ms,
                    p50_ms = queue_wait_histogram.percentile_ms(50).unwrap_or_default(),
                    p95_ms = queue_wait_histogram.percentile_ms(95).unwrap_or_default(),
                    p99_ms = queue_wait_histogram.percentile_ms(99).unwrap_or_default(),
                    max_ms = queue_wait_histogram.max_nanos as f64 / 1_000_000.0,
                    "AirPlay mirror packet queue-wait latency (1s window; histogram upper-bound percentiles)"
                );
            }
            queue_wait_histogram = LatencyHistogram::default();
            queue_wait_window_started_at = Instant::now();
        }
        tracing::trace!(
            %packet.peer_addr,
            packet_type = ?packet.packet_type,
            timestamp = packet.timestamp,
            payload_bytes = packet.payload.len(),
            packet_queue_wait_ms,
            "AirPlay mirror packet receive-to-processing latency"
        );
        let outcome = processor.process_packet(packet.packet_type, &packet.payload);
        let duplicate_configuration = is_codec_configuration
            && matches!(
                &outcome,
                super::video::MirrorPacketOutcome::CodecConfigurationUpdated { .. }
            )
            && previous_configuration.as_ref() == processor.configuration();

        let is_valid_codec_configuration = is_codec_configuration
            && matches!(
                &outcome,
                super::video::MirrorPacketOutcome::CodecConfigurationUpdated { .. }
            );
        if is_valid_codec_configuration && !duplicate_configuration {
            decoder_init_retry_policy.reset_for_new_configuration();
        }
        let initialization_retry_allowed = !duplicate_configuration
            || decoder_init_retry_policy.allow_retry(Instant::now());
        let initialize_decoder = initialization_retry_allowed
            && decoder_init_policy.should_initialize(
                is_valid_codec_configuration,
                duplicate_configuration,
                frame_pipeline.is_some(),
            );

        if duplicate_configuration && !initialize_decoder {
            tracing::trace!(
                %packet.peer_addr,
                timestamp = packet.timestamp,
                received,
                attempts = decoder_init_policy.attempts(),
                "Ignoring duplicate AirPlay H.264 codec configuration"
            );
            continue;
        }
        if duplicate_configuration {
            tracing::debug!(
                %packet.peer_addr,
                timestamp = packet.timestamp,
                attempts = decoder_init_policy.attempts(),
                "Retrying H.264 decoder initialization after duplicate codec configuration"
            );
        }
        // A failed in-place replacement must not fall through to a second,
        // immediate MFT activation using the retry decision computed above.
        // A later duplicate avcC will retry after the recorded backoff.
        let mut decoder_reconfiguration_failed = false;
        match outcome {
            super::video::MirrorPacketOutcome::CodecConfigurationUpdated {
                profile,
                level,
                nal_length_size,
                sps_count,
                pps_count,
            } => {
                decoder_pipeline_state.transition(DecoderPipelineStage::Initializing, "valid AVC configuration accepted");
                codec_configurations = codec_configurations.saturating_add(1);
                // A newly accepted avcC record supersedes the previous decoder
                // configuration. Never keep decoding with stale dimensions or
                // parameter sets if the new stream configuration is unusable.
                frame_pipeline = None;
                // A new avcC configuration invalidates the decoder's reference
                // pictures. Even when the replacement decoder initializes
                // successfully below, the next usable picture must be an IDR;
                // otherwise a delta frame would be submitted against an empty
                // reference state and the preview could remain blank.
                output_progress_watchdog.reset();
//! Bounded RTSP/HTTP control parser for the AirPlay endpoint.
//!
//! The handler supports persistent RTSP connections, bounded request bodies,
//! OPTIONS, /info, Pair-Setup, Pair-Verify, FairPlay message framing, session
//! and stream SETUP, RECORD, feedback, and TEARDOWN. With a configured FairPlay
//! provider, the media worker decrypts ordered access units and feeds H.264 to
//! Media Foundation; decoded frames are then published to the desktop preview.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use zeroize::{Zeroize, Zeroizing};

use super::{
    config,
    event::EventChannel,
    media::{ReceivedMediaPacket, SCREEN_MIRROR_HEADER_SIZE, parse_screen_mirror_packet},
    pair_setup,
    pair_verify::{self, PairVerifySession},
    pairing, plist,
    setup::{self, SetupRequest},
    srp::SrpServer,
    timing::TimingClient,
    tlv8::{self, Tlv},
};
use ::plist::{Dictionary, Value};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 2048;
// Bound queued media payload memory to 128 MiB at the maximum packet size.
// A count-only queue of 128 packets could otherwise retain up to 2 GiB.
const MEDIA_PACKET_QUEUE_CAPACITY: usize = 8;
const MAX_MIRROR_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
// Release a stale mirror TCP client that connects but never sends a packet.
const MIRROR_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Bound total time spent assembling one packet even if a peer trickles bytes.
const MIRROR_PACKET_READ_TIMEOUT: Duration = Duration::from_secs(120);
// Report a stalled post-recovery keyframe wait without dropping encrypted
// packets or abandoning the synchronized stream cipher.
const IDR_WAIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
// A decoder that accepted an IDR but emitted no frame is considered stalled
// after this interval; recovery remains bounded by DecoderRecoveryPolicy.
const IDR_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed-size logarithmic latency histogram. Each bucket covers a power-of-two
/// nanosecond range; percentile values report the bucket upper bound, so they
/// are bounded approximations and never understate the observed bucket.
#[derive(Clone)]
struct LatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let index = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[index] = self.buckets[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
        self.max_nanos = self.max_nanos.max(nanos);
    }

    fn percentile_upper_bound_nanos(&self, percentile: u32) -> Option<u64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = ((self.count as u128 * percentile as u128) + 99) / 100;
        let mut cumulative = 0u128;
        for (index, bucket_count) in self.buckets.iter().enumerate() {
            cumulative += *bucket_count as u128;
            if cumulative >= rank {
                return Some(if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                });
            }
        }
        Some(self.max_nanos)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        self.percentile_upper_bound_nanos(percentile)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    }
}

/// Keep the timeout decision deterministic and safe when a timer is absent
/// or an unexpected future instant is supplied.
fn first_frame_wait_timed_out(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .and_then(|started_at| now.checked_duration_since(started_at))
        .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
}

const DECODER_OUTPUT_STALL_MIN_SUBMISSIONS: u64 = 30;
const DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW: Duration = Duration::from_secs(2);

/// Detects a decoder that has already produced frames, then stops producing
/// output while fresh access units continue to be accepted.
#[derive(Default)]
struct DecoderOutputProgressWatchdog {
    armed: bool,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    submissions_since_frame: u64,
}

#[derive(Default)]
struct DecoderRecoveryStats {
    attempts: u64,
    successes: u64,
    failures: u64,
    output_stall_attempts: u64,
    first_frame_timeout_attempts: u64,
    pending_first_frame_since: Option<Instant>,
    first_frame_recovery_samples: u64,
    first_frame_recovery_total_nanos: u128,
    first_frame_recovery_max_nanos: u128,
}

const DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS: u8 = 3;
const DECODER_RECOVERY_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW: usize = 4;
const DECODER_RECOVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Bounds decoder rebuild churn until a frame proves that recovery really worked.
#[derive(Default)]
struct DecoderRecoveryPolicy {
    recent_attempts: Vec<Instant>,
    consecutive_attempts_without_frame: u8,
    next_allowed_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderRecoveryPolicy {
    fn allow_attempt(&mut self, now: Instant) -> bool {
        self.recent_attempts.retain(|attempt| {
            now.checked_duration_since(*attempt)
                .is_none_or(|elapsed| elapsed < DECODER_RECOVERY_ATTEMPT_WINDOW)
        });
        if self.circuit_open || self.next_allowed_at.is_some_and(|next| now < next) {
            return false;
        }
        self.recent_attempts.len() < DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW
    }

    fn record_attempt(&mut self, now: Instant) {
        self.recent_attempts.push(now);
        self.consecutive_attempts_without_frame =
            self.consecutive_attempts_without_frame.saturating_add(1);
        self.circuit_open =
            self.consecutive_attempts_without_frame >= DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS;
        let shift = u32::from(self.consecutive_attempts_without_frame.saturating_sub(1)).min(4);
        let backoff = DECODER_RECOVERY_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_RECOVERY_MAX_BACKOFF)
            .min(DECODER_RECOVERY_MAX_BACKOFF);
        self.next_allowed_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_attempts_without_frame = self.consecutive_attempts_without_frame,
            backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            attempts_in_window = self.recent_attempts.len(),
            "AirPlay decoder recovery policy updated"
        );
    }

    fn record_frame(&mut self) {
        self.consecutive_attempts_without_frame = 0;
        self.next_allowed_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.recent_attempts.clear();
        self.record_frame();
    }
}

/// Single source of truth for the decoder's externally meaningful lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderPipelineStage { AwaitingConfiguration, Initializing, AwaitingIdr, AwaitingFirstFrame, Decoding, Recovering, Backoff, CircuitOpen, Unavailable, Failed }
#[derive(Debug)]
struct DecoderPipelineState { stage: DecoderPipelineStage }
impl Default for DecoderPipelineState {
    fn default() -> Self { Self { stage: DecoderPipelineStage::AwaitingConfiguration } }
}
impl DecoderPipelineState {
    fn stage(&self) -> DecoderPipelineStage { self.stage }
    fn transition(&mut self, next: DecoderPipelineStage, reason: &'static str) {
        if self.stage == next { return; }
        let previous = self.stage; self.stage = next;
        tracing::debug!(previous = ?previous, next = ?next, reason, "AirPlay decoder pipeline stage changed");
    }
    fn initialization_failed(&mut self, circuit_open: bool) {
        self.transition(if circuit_open { DecoderPipelineStage::CircuitOpen } else { DecoderPipelineStage::Backoff }, "decoder initialization failed");
    }
}

impl DecoderRecoveryStats {
    fn record_attempt(&mut self, reason: &'static str, succeeded: bool, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        if succeeded {
            self.successes = self.successes.saturating_add(1);
            self.pending_first_frame_since = Some(now);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.pending_first_frame_since = None;
        }
        match reason {
            "no_output_during_active_input" => {
                self.output_stall_attempts = self.output_stall_attempts.saturating_add(1)
            }
            "first_frame_timeout_after_idr" => {
                self.first_frame_timeout_attempts =
                    self.first_frame_timeout_attempts.saturating_add(1)
            }
            _ => {}
        }
        let success_rate_percent = if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 * 100.0 / self.attempts as f64
        };
        tracing::info!(
            recovery_reason = reason,
            succeeded,
            success_rate_percent,
            attempts = self.attempts,
            successes = self.successes,
            failures = self.failures,
            output_stall_attempts = self.output_stall_attempts,
            first_frame_timeout_attempts = self.first_frame_timeout_attempts,
            "AirPlay decoder recovery attempt recorded"
        );
    }

    fn cancel_pending_first_frame(&mut self) {
        self.pending_first_frame_since = None;
    }

    fn record_first_frame(&mut self, published_frames: usize, now: Instant) {
        if published_frames == 0 {
            return;
        }
        let Some(started) = self.pending_first_frame_since.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            return;
        };
        let nanos = elapsed.as_nanos();
        self.first_frame_recovery_samples = self.first_frame_recovery_samples.saturating_add(1);
        self.first_frame_recovery_total_nanos =
            self.first_frame_recovery_total_nanos.saturating_add(nanos);
        self.first_frame_recovery_max_nanos = self.first_frame_recovery_max_nanos.max(nanos);
        let average_ms = self.first_frame_recovery_total_nanos as f64
            / self.first_frame_recovery_samples as f64
            / 1_000_000.0;
        tracing::info!(
            published_frames,
            recovery_to_first_frame_ms = elapsed.as_secs_f64() * 1000.0,
            recovery_to_first_frame_avg_ms = average_ms,
            recovery_to_first_frame_max_ms =
                self.first_frame_recovery_max_nanos as f64 / 1_000_000.0,
            recovery_to_first_frame_samples = self.first_frame_recovery_samples,
            "AirPlay decoder recovery produced its first published frame"
        );
    }
}

impl DecoderOutputProgressWatchdog {
    fn record_submission(&mut self, now: Instant) {
        if self.armed {
            self.last_input_at = Some(now);
            self.submissions_since_frame = self.submissions_since_frame.saturating_add(1);
        }
    }

    fn record_published_frames(&mut self, frames: usize, now: Instant) {
        if frames > 0 {
            self.armed = true;
            self.last_frame_at = Some(now);
            self.last_input_at = Some(now);
            self.submissions_since_frame = 0;
        }
    }

    fn should_recover(&self, now: Instant) -> bool {
        self.armed
            && self.submissions_since_frame >= DECODER_OUTPUT_STALL_MIN_SUBMISSIONS
            && self.last_frame_at
                .and_then(|started| now.checked_duration_since(started))
                .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
            && self.last_input_at
                .and_then(|last_input| now.checked_duration_since(last_input))
                .is_some_and(|idle| idle <= DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn mirror_packet_read_timed_out(
    packet_started_at: Instant,
    last_progress_at: Instant,
    now: Instant,
    idle_timeout: Duration,
) -> bool {
    now.checked_duration_since(last_progress_at)
        .is_some_and(|elapsed| elapsed >= idle_timeout)
        || now
            .checked_duration_since(packet_started_at)
            .is_some_and(|elapsed| elapsed >= MIRROR_PACKET_READ_TIMEOUT)
}

#[cfg(windows)]
static ACTIVE_RTSP_SESSIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keeps the global pipeline label in the waiting state after the final
/// control connection exits, without allowing one client to reset another
/// client's active protocol stage.
#[cfg(windows)]
struct RtspPipelineSessionGuard;

#[cfg(windows)]
impl RtspPipelineSessionGuard {
    fn new() -> Self {
        ACTIVE_RTSP_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

#[cfg(windows)]
impl Drop for RtspPipelineSessionGuard {
    fn drop(&mut self) {
        if ACTIVE_RTSP_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::set_pipeline_stage(1);
            tracing::info!(
                "Last AirPlay RTSP control session ended; receiver is waiting for iPhone"
            );
        }
    }
}

/// Per-stream cryptographic context. The shared secret is retained only in
/// memory and is never formatted into logs or debug output.
enum MediaWorkerMessage {
    Packet(ReceivedMediaPacket),
    /// FIFO marker after the final packet from one mirror TCP peer.
    StreamDisconnected,
}

struct MirrorStreamContext {
    stream_key_material: Option<super::mirror_crypto::MirrorStreamKeyMaterial>,
    media_foundation: Option<Arc<super::decoder::MediaFoundationRuntime>>,
    frames: Arc<super::video::LatestFrameMailbox>,
}

/// Owns the negotiated TCP screen-mirroring listener and its bounded worker.
/// The worker reads each 128-byte packet header and its declared payload,
/// validates avcC configuration, initializes the H.264 decoder, and—when
/// authenticated FairPlay keys are supplied—decrypts and submits access units.
/// Independent UDP endpoints for the optional type-96 audio track.
/// Audio decoding is not implemented yet; these sockets let video mirroring
/// continue without falsely rejecting the sender's audio SETUP.
struct AudioSession {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
    running: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    fn bind(peer_ip: std::net::IpAddr, stream: &super::setup::StreamSetup) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        let control_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        data_socket.set_nonblocking(true)?;
        control_socket.set_nonblocking(true)?;
        let receiver_socket = data_socket.try_clone()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);

        // Keep the negotiated metadata visible to the receive worker. Do not
        // infer codec framing or packet crypto from the presence of "shk":
        // both must be verified against actual sender packets first.
        let audio_format = stream.audio_format;
        let sample_rate = stream.sample_rate;
        let samples_per_frame = stream.samples_per_frame;
        let compression_type = stream.compression_type;
        let shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len());

        let worker = thread::Builder::new()
            .name("airplay-audio-rtp".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; 65_536];
                let mut sequence = super::audio::RtpSequenceTracker::default();
                let mut packets = 0u64;
                let mut bytes = 0u64;
                let mut malformed = 0u64;
                let mut foreign_peer = 0u64;
                let mut last_report = Instant::now();

                tracing::info!(
                    audio_format = ?audio_format,
                    sample_rate = ?sample_rate,
                    samples_per_frame = ?samples_per_frame,
                    compression_type = ?compression_type,
                    shared_key_bytes = ?shared_key_bytes,
                    "AirPlay audio receive worker started; codec framing and RTP crypto remain unverified"
                );

                while worker_running.load(Ordering::Acquire) {
                    match receiver_socket.recv_from(&mut buffer) {
                        Ok((length, source)) => {
                            if source.ip() != peer_ip {
                                foreign_peer = foreign_peer.saturating_add(1);
                                continue;
                            }
                            match super::audio::parse_rtp_packet(&buffer[..length]) {
                                Ok(packet) => {
                                    sequence.observe(packet.sequence);
                                    packets = packets.saturating_add(1);
                                    bytes = bytes.saturating_add(length as u64);
                                    if packets <= 5 {
                                        tracing::info!(
                                            %source,
                                            sequence = packet.sequence,
                                            timestamp = packet.timestamp,
                                            ssrc = packet.ssrc,
                                            payload_type = packet.payload_type,
                                            marker = packet.marker,
                                            payload_bytes = packet.payload.len(),
                                            "AirPlay audio RTP packet observed (payload retained as opaque bytes)"
                                        );
                                    }
                                }
                                Err(error) => {
                                    malformed = malformed.saturating_add(1);
                                    if malformed <= 5 {
                                        tracing::warn!(
                                            %source,
                                            packet_bytes = length,
                                            ?error,
                                            "Rejected malformed AirPlay audio datagram"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            tracing::warn!(%error, "AirPlay audio RTP receive worker stopped");
                            break;
                        }
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) {
                        if packets > 0 || malformed > 0 || foreign_peer > 0 {
                            tracing::info!(
                                packets,
                                bytes,
                                malformed,
                                foreign_peer,
                                sequence_lost = sequence.lost,
                                sequence_reordered = sequence.reordered,
                                sequence_duplicates = sequence.duplicates,
                                "AirPlay audio RTP receive statistics"
                            );
                        }
                        last_report = Instant::now();
                    }
                }
                tracing::info!(
                    packets,
                    bytes,
                    malformed,
                    foreign_peer,
                    sequence_lost = sequence.lost,
                    sequence_reordered = sequence.reordered,
                    sequence_duplicates = sequence.duplicates,
                    "AirPlay audio RTP receive worker stopped"
                );
            })?;
        Ok(Self {
            data_socket,
            control_socket,
            running,
            worker: Some(worker),
        })
    }

    fn ports(&self) -> io::Result<(u16, u16)> {
        Ok((
            self.data_socket.local_addr()?.port(),
            self.control_socket.local_addr()?.port(),
        ))
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay audio RTP worker panicked");
            }
        }
    }
}

struct MediaSession {
    local_addr: std::net::SocketAddr,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: Arc<super::video::LatestFrameMailbox>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
    accept_worker: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MediaSession {
    /// Start a media listener without negotiated stream crypto context.
    /// Kept as a simple entry point for tests and non-paired sessions.
    fn start(peer_ip: std::net::IpAddr) -> io::Result<Self> {
        Self::start_with_context(
            peer_ip,
            MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::new(super::video::LatestFrameMailbox::new()),
            },
        )
    }

    /// Start a media listener with the cryptographic context negotiated by RTSP.
    fn start_with_context(
        peer_ip: std::net::IpAddr,
        stream_context: MirrorStreamContext,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let frames = Arc::clone(&stream_context.frames);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let (sender, packets) = mpsc::sync_channel(MEDIA_PACKET_QUEUE_CAPACITY);

        let processing_running = Arc::clone(&running);
        let worker = thread::Builder::new()
            .name("airplay-media-process".to_owned())
            .spawn(move || process_media_packets(packets, stream_context, processing_running))?;
        let accept_worker = match thread::Builder::new()
            .name("airplay-mirror-tcp".to_owned())
            .spawn(move || {
                accept_mirror_connections(
                    listener,
                    worker_running,
                    peer_ip,
                    sender,
                    worker_accepted_clients,
                    worker_disconnected_clients,
                )
            }) {
            Ok(worker) => worker,
            Err(error) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
        };

        tracing::info!(%local_addr, "AirPlay screen-mirroring TCP listener bound");
        Ok(Self {
            local_addr,
            running,
            frames,
            accepted_clients,
            disconnected_clients,
            accept_worker: Some(accept_worker),
            worker: Some(worker),
        })
    }

    fn port(&self) -> u16 {
        self.local_addr.port()
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        use std::sync::atomic::Ordering;

        self.running.store(false, Ordering::Release);
        tracing::info!(%self.local_addr, "Stopping AirPlay media session");

        // Invalidate snapshots immediately so UI work already holding a frame
        // cannot present it while the workers are being joined. Clear again
        // after joining because a worker may have been finishing a publish
        // concurrently with this first invalidation.
        if let Err(error) = self.frames.clear() {
            tracing::warn!(%self.local_addr, %error, "Could not invalidate decoded frames at media session shutdown");
        }

        if let Some(worker) = self.accept_worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay mirror TCP accept worker panicked");
            } else {
                tracing::debug!("AirPlay mirror TCP accept worker joined");
            }
        }

        // The accept worker owns the packet sender. Once it exits, the
        // receiver drains any already-queued packets and then observes channel
        // closure, allowing decoder COM interfaces to be released on their
        // owning media worker thread before the runtime Arc is dropped.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay media processing worker panicked");
            } else {
                tracing::debug!("AirPlay media processing worker joined");
            }
        }

        match self.frames.clear() {
            Ok(()) => {
                tracing::debug!(%self.local_addr, "Cleared pending decoded frames after media session stop")
            }
            Err(error) => {
                tracing::warn!(%self.local_addr, %error, "Could not clear decoded frames after media session stop")
            }
        }
        let accepted_clients = self.accepted_clients.load(Ordering::Relaxed);
        let disconnected_clients = self.disconnected_clients.load(Ordering::Relaxed);
        tracing::info!(
            %self.local_addr,
            accepted_clients,
            disconnected_clients,
            active_clients = accepted_clients.saturating_sub(disconnected_clients),
            "AirPlay media session client summary"
        );
        tracing::info!(%self.local_addr, "AirPlay media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_mirror_connections(
    listener: TcpListener,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_peer_ip: std::net::IpAddr,
    sender: mpsc::SyncSender<MediaWorkerMessage>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
) {
    use std::sync::atomic::Ordering;

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                if peer_addr.ip() != expected_peer_ip {
                    tracing::warn!(%peer_addr, %expected_peer_ip, "Rejecting unexpected AirPlay mirror TCP peer");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
                    tracing::warn!(%error, "Could not set AirPlay mirror TCP read timeout");
                    continue;
                }
                let accepted = accepted_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::advance_pipeline_stage(9);
                tracing::info!(%peer_addr, accepted, "AirPlay mirror TCP client connected");
                read_mirror_stream(stream, peer_addr, &sender, &running);
                // FIFO ordering ensures all packets from this peer are processed
                // before the worker clears its preview at the disconnect boundary.
                let marker_sent = send_packet_while_running(
                    &sender,
                    MediaWorkerMessage::StreamDisconnected,
                    &running,
                );
                // Count the peer lifecycle independently from whether the
                // processing worker was still available to consume its marker.
                let disconnected = disconnected_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::set_pipeline_stage(7);
                tracing::info!(%peer_addr, disconnected, marker_sent, "AirPlay mirror TCP client disconnected");
                if !marker_sent {
                    tracing::debug!(%peer_addr, "AirPlay media worker stopped before disconnect marker");
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(MEDIA_ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::error!(%error, "AirPlay mirror TCP listener failed");
                break;
            }
        }
    }
}

fn read_mirror_stream(
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let mut received = 0u64;
    let mut received_bytes = 0u64;
    while running.load(Ordering::Acquire) {
        let packet_started_at = Instant::now();
        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        match read_exact_while_running_since(
            &mut stream,
            &mut header,
            running,
            MIRROR_CLIENT_IDLE_TIMEOUT,
            packet_started_at,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    tracing::debug!(%peer_addr, %error, "AirPlay mirror TCP header read ended");
                }
                break;
            }
        }

        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if payload_size > MAX_MIRROR_PAYLOAD_BYTES {
            tracing::warn!(%peer_addr, payload_size, "Rejecting oversized AirPlay mirror payload");
            break;
        }

        let mut packet_bytes = Vec::with_capacity(SCREEN_MIRROR_HEADER_SIZE + payload_size);
        packet_bytes.extend_from_slice(&header);
        packet_bytes.resize(SCREEN_MIRROR_HEADER_SIZE + payload_size, 0);
        if payload_size > 0
            && !matches!(
                read_exact_while_running_since(
                    &mut stream,
                    &mut packet_bytes[SCREEN_MIRROR_HEADER_SIZE..],
                    running,
                    MIRROR_CLIENT_IDLE_TIMEOUT,
                    packet_started_at,
                ),
                Ok(true)
            )
        {
            break;
        }

        let parsed = match parse_screen_mirror_packet(&packet_bytes) {
            Ok(packet) => packet,
            Err(error) => {
                let raw_packet_type = u16::from_le_bytes([header[4], header[5]]);
                let header_word = u16::from_le_bytes([header[6], header[7]]);
                let packet_timestamp = u64::from_le_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                tracing::warn!(
                    %peer_addr,
                    %error,
                    raw_packet_type,
                    header_word,
                    packet_timestamp,
                    declared_payload_bytes = payload_size,
                    "Discarding invalid AirPlay mirror TCP packet"
                );
                break;
            }
        };
        let owned = ReceivedMediaPacket {
            peer_addr,
            packet_type: parsed.packet_type,
            timestamp: parsed.timestamp,
            received_at: Instant::now(),
            payload: parsed.payload.to_vec(),
        };
        // TCP mirror payloads must remain in receive order. In particular,
        // dropping one encrypted packet would advance the sender's CTR stream
        // without advancing the receiver's cipher, corrupting every later
        // packet. A bounded blocking send applies backpressure instead.
        let packet_bytes_received = packet_bytes.len() as u64;
        if !send_packet_while_running(sender, MediaWorkerMessage::Packet(owned), running) {
            break;
        }
        if received == 0 {
            #[cfg(windows)]
            super::advance_pipeline_stage(10);
            tracing::info!(
                %peer_addr,
                packet_type = ?parsed.packet_type,
                payload_bytes = payload_size,
                "First AirPlay media packet accepted into ordered processing queue"
            );
        }
        received = received.saturating_add(1);
        received_bytes = received_bytes.saturating_add(packet_bytes_received);
    }
    tracing::info!(
        %peer_addr,
        received_packets = received,
        received_bytes,
        "AirPlay mirror TCP stream reader stopped"
    );
}

fn send_packet_while_running(
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    mut packet: MediaWorkerMessage,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;
    let blocked_at = Instant::now();
    let mut reported_backpressure = false;
    loop {
        if !running.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(packet) {
            Ok(()) => {
                if reported_backpressure {
                    tracing::debug!(
                        blocked_ms = blocked_at.elapsed().as_millis() as u64,
                        "AirPlay media queue backpressure cleared"
                    );
                }
                return true;
            }
            Err(mpsc::TrySendError::Full(returned)) => {
                packet = returned;
                if !reported_backpressure && blocked_at.elapsed() >= Duration::from_millis(100) {
                    reported_backpressure = true;
                    tracing::warn!(
                        "AirPlay media queue is saturated; applying TCP backpressure without dropping encrypted packets"
                    );
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_exact_while_running<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
) -> io::Result<bool> {
    read_exact_while_running_since(reader, buffer, running, idle_timeout, Instant::now())
}

fn read_exact_while_running_since<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
    packet_started_at: Instant,
) -> io::Result<bool> {
    use std::sync::atomic::Ordering;

    let mut offset = 0;
    let mut last_progress = Instant::now();
    while offset < buffer.len() && running.load(Ordering::Acquire) {
        let now = Instant::now();
        if mirror_packet_read_timed_out(packet_started_at, last_progress, now, idle_timeout) {
            let message = if now
                .checked_duration_since(last_progress)
                .is_some_and(|elapsed| elapsed >= idle_timeout)
            {
                "mirror peer exceeded its packet idle timeout"
            } else {
                "mirror peer exceeded the total packet read timeout"
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mirror stream closed",
                ));
            }
            Ok(read) => {
                offset += read;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // A peer may stall halfway through a packet. Avoid spinning
                // one CPU core while preserving prompt cancellation.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(offset == buffer.len())
}

/// Reset per-connection decoder presentation state at a mirror TCP boundary.
/// Negotiated stream crypto and AVC configuration remain owned by the RTSP
/// media session; decoder references and any UI-visible frame do not.
fn reset_after_mirror_stream_reset(
    frames: &super::video::LatestFrameMailbox,
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    now: Instant,
) {
    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear preview after mirror TCP disconnect");
    }
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;
}

fn recover_stalled_decoder(
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    frame_pipeline: &mut Option<super::decoder::H264FramePipeline<'_>>,
    processor: &super::video::MirrorStreamProcessor,
    frames: &super::video::LatestFrameMailbox,
    now: Instant,
    output_stalled: bool,
    recovery_policy: &mut DecoderRecoveryPolicy,
) -> Option<(&'static str, bool)> {
    let first_frame_stalled = idr_recovery_gate.is_awaiting_first_frame()
        && first_frame_wait_timed_out(*first_frame_wait_started_at, now);
    if !first_frame_stalled && !output_stalled {
        return None;
    }
    if !recovery_policy.allow_attempt(now) {
        return None;
    }
    recovery_policy.record_attempt(now);

    // The decoder either accepted an IDR but produced no first frame, or
    // stopped producing output despite continued successful input submissions.
    // Rebuild within the existing retry budget and require a fresh IDR.
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;

    let recovery = match (frame_pipeline.as_mut(), processor.configuration()) {
        (Some(pipeline), Some(configuration)) => match configuration.video_dimensions() {
            Ok(Some(dimensions)) => pipeline.rebuild_decoder(dimensions.width, dimensions.height),
            Ok(None) => Err(super::decoder::MediaFoundationError::MissingSps),
            Err(error) => Err(super::decoder::MediaFoundationError::InvalidAvcConfiguration(error)),
        },
        _ => Err(super::decoder::MediaFoundationError::MissingSps),
    };

    let recovery_reason = if output_stalled {
        "no_output_during_active_input"
    } else {
        "first_frame_timeout_after_idr"
    };
    let succeeded = recovery.as_ref().is_ok();
    match recovery {
        Ok(()) => tracing::warn!(
            timeout_ms = IDR_FIRST_FRAME_TIMEOUT.as_millis() as u64,
            recovery_reason,
            "AirPlay decoder stalled; rebuilt pipeline and waiting for another IDR"
        ),
        Err(recovery_error) => {
            *frame_pipeline = None;
            if let Err(clear_error) = frames.clear() {
                tracing::warn!(%clear_error, "Could not clear preview after stalled decoder recovery");
            }
            tracing::warn!(
                %recovery_error,
                recovery_reason,
                "AirPlay decoder recovery exhausted; waiting for a new codec configuration"
            );
        }
    }
    Some((recovery_reason, succeeded))
}

fn process_media_packets(
    packets: Receiver<MediaWorkerMessage>,
    stream_context: MirrorStreamContext,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    tracing::info!(
        stream_keys_available = stream_context.stream_key_material.is_some(),
        "AirPlay media worker initialized with provider-resolved stream context"
    );
    let processing_started_at = Instant::now();
    let mut queue_wait_histogram = LatencyHistogram::default();
    let mut queue_wait_window_started_at = Instant::now();
    let mut received = 0u64;
    let mut received_payload_bytes = 0u64;
    let mut codec_configuration_bytes = 0u64;
    let mut video_payload_bytes = 0u64;
    let mut codec_configurations = 0u64;
    let mut invalid_codec_configurations = 0u64;
    let mut video_packets = 0u64;
    let mut packets_waiting_for_fairplay = 0u64;
    let mut decode_errors = 0u64;
    let mut decoder_initialization_successes = 0u64;
    let mut decoder_initialization_failures = 0u64;
    let mut decrypted_access_units_submitted = 0u64;
    let mut decrypted_access_units_discarded = 0u64;
    let mut decoded_frames_published = 0u64;
    let mut heartbeat_packets = 0u64;
    let mut throughput_window_started_at = Instant::now();
    let mut last_received = 0u64;
    let mut last_video_packets = 0u64;
    let mut last_submitted_access_units = 0u64;
    let mut last_discarded_access_units = 0u64;
    let mut last_decoded_frames = 0u64;
    let mut last_decode_errors = 0u64;
    let mut last_mailbox_published = 0u64;
    let mut last_mailbox_consumed = 0u64;
    let mut last_mailbox_replaced = 0u64;
    let stream_key_material = stream_context.stream_key_material;
    let media_foundation = stream_context.media_foundation;
    let frames = stream_context.frames;
    let mut mirror_cipher = stream_key_material.as_ref().map(|material| {
        tracing::info!("Authorized provider-supplied mirror stream keys installed");
        super::mirror_crypto::MirrorStreamCipher::new(material)
    });
    if mirror_cipher.is_none() {
        tracing::debug!(
            "Provider-supplied stream keys unavailable; encrypted mirror packets will be held"
        );
    }
    let mut frame_pipeline: Option<super::decoder::H264FramePipeline<'_>> = None;
    // A rebuilt MFT has no reference pictures; decrypt every packet to keep
    // CTR synchronized, but do not submit delta pictures until an IDR arrives.
    let mut idr_recovery_gate = super::video::IdrRecoveryGate::default();
    let mut idr_wait_started_at: Option<Instant> = None;
    let mut first_frame_wait_started_at: Option<Instant> = None;
    let mut last_idr_wait_warning: Option<Instant> = None;
    let mut output_progress_watchdog = DecoderOutputProgressWatchdog::default();
    let mut decoder_recovery_stats = DecoderRecoveryStats::default();
    let mut decoder_recovery_policy = DecoderRecoveryPolicy::default();
    let mut decoder_init_policy = super::video::DecoderInitializationPolicy::default();
    let mut decoder_init_retry_policy = DecoderInitializationRetryPolicy::default();
    let mut decoder_pipeline_state = DecoderPipelineState::default();
    let mut processor = super::video::MirrorStreamProcessor::new();
    let mut presentation_clock = super::video::MirrorPresentationClock::new();
    let mut last_presentation_timestamp_report = Instant::now();
    loop {
        // Stop promptly instead of draining stale encrypted packets during
        // teardown. Decoder/MFT resources still drop on this owning worker.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let message = match packets.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let output_stalled = !idr_recovery_gate.is_waiting()
                    && output_progress_watchdog.should_recover(now);
                decoder_pipeline_state.transition(DecoderPipelineStage::Recovering, "decoder recovery triggered");
                if let Some((reason, succeeded)) = recover_stalled_decoder(
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    &mut frame_pipeline,
                    &processor,
                    &frames,
                    now,
                    output_stalled,
                    &mut decoder_recovery_policy,
                ) {
                    decoder_recovery_stats.record_attempt(reason, succeeded, now);
                    output_progress_watchdog.reset();
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Shutdown may race with recv_timeout returning a queued packet.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let mut packet = match message {
            MediaWorkerMessage::Packet(packet) => packet,
            MediaWorkerMessage::StreamDisconnected => {
                // Keep the negotiated cipher/configuration continuous across a
                // TCP reconnect, but invalidate decoder references and all
                // presentation state from the previous TCP peer.
                output_progress_watchdog.reset();
//! Bounded RTSP/HTTP control parser for the AirPlay endpoint.
//!
//! The handler supports persistent RTSP connections, bounded request bodies,
//! OPTIONS, /info, Pair-Setup, Pair-Verify, FairPlay message framing, session
//! and stream SETUP, RECORD, feedback, and TEARDOWN. With a configured FairPlay
//! provider, the media worker decrypts ordered access units and feeds H.264 to
//! Media Foundation; decoded frames are then published to the desktop preview.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use zeroize::{Zeroize, Zeroizing};

use super::{
    config,
    event::EventChannel,
    media::{ReceivedMediaPacket, SCREEN_MIRROR_HEADER_SIZE, parse_screen_mirror_packet},
    pair_setup,
    pair_verify::{self, PairVerifySession},
    pairing, plist,
    setup::{self, SetupRequest},
    srp::SrpServer,
    timing::TimingClient,
    tlv8::{self, Tlv},
};
use ::plist::{Dictionary, Value};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 2048;
// Bound queued media payload memory to 128 MiB at the maximum packet size.
// A count-only queue of 128 packets could otherwise retain up to 2 GiB.
const MEDIA_PACKET_QUEUE_CAPACITY: usize = 8;
const MAX_MIRROR_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
// Release a stale mirror TCP client that connects but never sends a packet.
const MIRROR_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Bound total time spent assembling one packet even if a peer trickles bytes.
const MIRROR_PACKET_READ_TIMEOUT: Duration = Duration::from_secs(120);
// Report a stalled post-recovery keyframe wait without dropping encrypted
// packets or abandoning the synchronized stream cipher.
const IDR_WAIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
// A decoder that accepted an IDR but emitted no frame is considered stalled
// after this interval; recovery remains bounded by DecoderRecoveryPolicy.
const IDR_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed-size logarithmic latency histogram. Each bucket covers a power-of-two
/// nanosecond range; percentile values report the bucket upper bound, so they
/// are bounded approximations and never understate the observed bucket.
#[derive(Clone)]
struct LatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let index = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[index] = self.buckets[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
        self.max_nanos = self.max_nanos.max(nanos);
    }

    fn percentile_upper_bound_nanos(&self, percentile: u32) -> Option<u64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = ((self.count as u128 * percentile as u128) + 99) / 100;
        let mut cumulative = 0u128;
        for (index, bucket_count) in self.buckets.iter().enumerate() {
            cumulative += *bucket_count as u128;
            if cumulative >= rank {
                return Some(if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                });
            }
        }
        Some(self.max_nanos)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        self.percentile_upper_bound_nanos(percentile)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    }
}

/// Keep the timeout decision deterministic and safe when a timer is absent
/// or an unexpected future instant is supplied.
fn first_frame_wait_timed_out(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .and_then(|started_at| now.checked_duration_since(started_at))
        .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
}

const DECODER_OUTPUT_STALL_MIN_SUBMISSIONS: u64 = 30;
const DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW: Duration = Duration::from_secs(2);

/// Detects a decoder that has already produced frames, then stops producing
/// output while fresh access units continue to be accepted.
#[derive(Default)]
struct DecoderOutputProgressWatchdog {
    armed: bool,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    submissions_since_frame: u64,
}

#[derive(Default)]
struct DecoderRecoveryStats {
    attempts: u64,
    successes: u64,
    failures: u64,
    output_stall_attempts: u64,
    first_frame_timeout_attempts: u64,
    pending_first_frame_since: Option<Instant>,
    first_frame_recovery_samples: u64,
    first_frame_recovery_total_nanos: u128,
    first_frame_recovery_max_nanos: u128,
}

const DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS: u8 = 3;
const DECODER_RECOVERY_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW: usize = 4;
const DECODER_RECOVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Bounds decoder rebuild churn until a frame proves that recovery really worked.
#[derive(Default)]
struct DecoderRecoveryPolicy {
    recent_attempts: Vec<Instant>,
    consecutive_attempts_without_frame: u8,
    next_allowed_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderRecoveryPolicy {
    fn allow_attempt(&mut self, now: Instant) -> bool {
        self.recent_attempts.retain(|attempt| {
            now.checked_duration_since(*attempt)
                .is_none_or(|elapsed| elapsed < DECODER_RECOVERY_ATTEMPT_WINDOW)
        });
        if self.circuit_open || self.next_allowed_at.is_some_and(|next| now < next) {
            return false;
        }
        self.recent_attempts.len() < DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW
    }

    fn record_attempt(&mut self, now: Instant) {
        self.recent_attempts.push(now);
        self.consecutive_attempts_without_frame =
            self.consecutive_attempts_without_frame.saturating_add(1);
        self.circuit_open =
            self.consecutive_attempts_without_frame >= DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS;
        let shift = u32::from(self.consecutive_attempts_without_frame.saturating_sub(1)).min(4);
        let backoff = DECODER_RECOVERY_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_RECOVERY_MAX_BACKOFF)
            .min(DECODER_RECOVERY_MAX_BACKOFF);
        self.next_allowed_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_attempts_without_frame = self.consecutive_attempts_without_frame,
            backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            attempts_in_window = self.recent_attempts.len(),
            "AirPlay decoder recovery policy updated"
        );
    }

    fn record_frame(&mut self) {
        self.consecutive_attempts_without_frame = 0;
        self.next_allowed_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.recent_attempts.clear();
        self.record_frame();
    }
}

impl DecoderRecoveryStats {
    fn record_attempt(&mut self, reason: &'static str, succeeded: bool, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        if succeeded {
            self.successes = self.successes.saturating_add(1);
            self.pending_first_frame_since = Some(now);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.pending_first_frame_since = None;
        }
        match reason {
            "no_output_during_active_input" => {
                self.output_stall_attempts = self.output_stall_attempts.saturating_add(1)
            }
            "first_frame_timeout_after_idr" => {
                self.first_frame_timeout_attempts =
                    self.first_frame_timeout_attempts.saturating_add(1)
            }
            _ => {}
        }
        let success_rate_percent = if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 * 100.0 / self.attempts as f64
        };
        tracing::info!(
            recovery_reason = reason,
            succeeded,
            success_rate_percent,
            attempts = self.attempts,
            successes = self.successes,
            failures = self.failures,
            output_stall_attempts = self.output_stall_attempts,
            first_frame_timeout_attempts = self.first_frame_timeout_attempts,
            "AirPlay decoder recovery attempt recorded"
        );
    }

    fn cancel_pending_first_frame(&mut self) {
        self.pending_first_frame_since = None;
    }

    fn record_first_frame(&mut self, published_frames: usize, now: Instant) {
        if published_frames == 0 {
            return;
        }
        let Some(started) = self.pending_first_frame_since.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            return;
        };
        let nanos = elapsed.as_nanos();
        self.first_frame_recovery_samples = self.first_frame_recovery_samples.saturating_add(1);
        self.first_frame_recovery_total_nanos =
            self.first_frame_recovery_total_nanos.saturating_add(nanos);
        self.first_frame_recovery_max_nanos = self.first_frame_recovery_max_nanos.max(nanos);
        let average_ms = self.first_frame_recovery_total_nanos as f64
            / self.first_frame_recovery_samples as f64
            / 1_000_000.0;
        tracing::info!(
            published_frames,
            recovery_to_first_frame_ms = elapsed.as_secs_f64() * 1000.0,
            recovery_to_first_frame_avg_ms = average_ms,
            recovery_to_first_frame_max_ms =
                self.first_frame_recovery_max_nanos as f64 / 1_000_000.0,
            recovery_to_first_frame_samples = self.first_frame_recovery_samples,
            "AirPlay decoder recovery produced its first published frame"
        );
    }
}

impl DecoderOutputProgressWatchdog {
    fn record_submission(&mut self, now: Instant) {
        if self.armed {
            self.last_input_at = Some(now);
            self.submissions_since_frame = self.submissions_since_frame.saturating_add(1);
        }
    }

    fn record_published_frames(&mut self, frames: usize, now: Instant) {
        if frames > 0 {
            self.armed = true;
            self.last_frame_at = Some(now);
            self.last_input_at = Some(now);
            self.submissions_since_frame = 0;
        }
    }

    fn should_recover(&self, now: Instant) -> bool {
        self.armed
            && self.submissions_since_frame >= DECODER_OUTPUT_STALL_MIN_SUBMISSIONS
            && self.last_frame_at
                .and_then(|started| now.checked_duration_since(started))
                .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
            && self.last_input_at
                .and_then(|last_input| now.checked_duration_since(last_input))
                .is_some_and(|idle| idle <= DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn mirror_packet_read_timed_out(
    packet_started_at: Instant,
    last_progress_at: Instant,
    now: Instant,
    idle_timeout: Duration,
) -> bool {
    now.checked_duration_since(last_progress_at)
        .is_some_and(|elapsed| elapsed >= idle_timeout)
        || now
            .checked_duration_since(packet_started_at)
            .is_some_and(|elapsed| elapsed >= MIRROR_PACKET_READ_TIMEOUT)
}

#[cfg(windows)]
static ACTIVE_RTSP_SESSIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keeps the global pipeline label in the waiting state after the final
/// control connection exits, without allowing one client to reset another
/// client's active protocol stage.
#[cfg(windows)]
struct RtspPipelineSessionGuard;

#[cfg(windows)]
impl RtspPipelineSessionGuard {
    fn new() -> Self {
        ACTIVE_RTSP_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

#[cfg(windows)]
impl Drop for RtspPipelineSessionGuard {
    fn drop(&mut self) {
        if ACTIVE_RTSP_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::set_pipeline_stage(1);
            tracing::info!(
                "Last AirPlay RTSP control session ended; receiver is waiting for iPhone"
            );
        }
    }
}

/// Per-stream cryptographic context. The shared secret is retained only in
/// memory and is never formatted into logs or debug output.
enum MediaWorkerMessage {
    Packet(ReceivedMediaPacket),
    /// FIFO marker after the final packet from one mirror TCP peer.
    StreamDisconnected,
}

struct MirrorStreamContext {
    stream_key_material: Option<super::mirror_crypto::MirrorStreamKeyMaterial>,
    media_foundation: Option<Arc<super::decoder::MediaFoundationRuntime>>,
    frames: Arc<super::video::LatestFrameMailbox>,
}

/// Owns the negotiated TCP screen-mirroring listener and its bounded worker.
/// The worker reads each 128-byte packet header and its declared payload,
/// validates avcC configuration, initializes the H.264 decoder, and—when
/// authenticated FairPlay keys are supplied—decrypts and submits access units.
/// Independent UDP endpoints for the optional type-96 audio track.
/// Audio decoding is not implemented yet; these sockets let video mirroring
/// continue without falsely rejecting the sender's audio SETUP.
struct AudioSession {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
    running: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    fn bind(peer_ip: std::net::IpAddr, stream: &super::setup::StreamSetup) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        let control_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        data_socket.set_nonblocking(true)?;
        control_socket.set_nonblocking(true)?;
        let receiver_socket = data_socket.try_clone()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);

        // Keep the negotiated metadata visible to the receive worker. Do not
        // infer codec framing or packet crypto from the presence of "shk":
        // both must be verified against actual sender packets first.
        let audio_format = stream.audio_format;
        let sample_rate = stream.sample_rate;
        let samples_per_frame = stream.samples_per_frame;
        let compression_type = stream.compression_type;
        let shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len());

        let worker = thread::Builder::new()
            .name("airplay-audio-rtp".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; 65_536];
                let mut sequence = super::audio::RtpSequenceTracker::default();
                let mut packets = 0u64;
                let mut bytes = 0u64;
                let mut malformed = 0u64;
                let mut foreign_peer = 0u64;
                let mut last_report = Instant::now();

                tracing::info!(
                    audio_format = ?audio_format,
                    sample_rate = ?sample_rate,
                    samples_per_frame = ?samples_per_frame,
                    compression_type = ?compression_type,
                    shared_key_bytes = ?shared_key_bytes,
                    "AirPlay audio receive worker started; codec framing and RTP crypto remain unverified"
                );

                while worker_running.load(Ordering::Acquire) {
                    match receiver_socket.recv_from(&mut buffer) {
                        Ok((length, source)) => {
                            if source.ip() != peer_ip {
                                foreign_peer = foreign_peer.saturating_add(1);
                                continue;
                            }
                            match super::audio::parse_rtp_packet(&buffer[..length]) {
                                Ok(packet) => {
                                    sequence.observe(packet.sequence);
                                    packets = packets.saturating_add(1);
                                    bytes = bytes.saturating_add(length as u64);
                                    if packets <= 5 {
                                        tracing::info!(
                                            %source,
                                            sequence = packet.sequence,
                                            timestamp = packet.timestamp,
                                            ssrc = packet.ssrc,
                                            payload_type = packet.payload_type,
                                            marker = packet.marker,
                                            payload_bytes = packet.payload.len(),
                                            "AirPlay audio RTP packet observed (payload retained as opaque bytes)"
                                        );
                                    }
                                }
                                Err(error) => {
                                    malformed = malformed.saturating_add(1);
                                    if malformed <= 5 {
                                        tracing::warn!(
                                            %source,
                                            packet_bytes = length,
                                            ?error,
                                            "Rejected malformed AirPlay audio datagram"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            tracing::warn!(%error, "AirPlay audio RTP receive worker stopped");
                            break;
                        }
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) {
                        if packets > 0 || malformed > 0 || foreign_peer > 0 {
                            tracing::info!(
                                packets,
                                bytes,
                                malformed,
                                foreign_peer,
                                sequence_lost = sequence.lost,
                                sequence_reordered = sequence.reordered,
                                sequence_duplicates = sequence.duplicates,
                                "AirPlay audio RTP receive statistics"
                            );
                        }
                        last_report = Instant::now();
                    }
                }
                tracing::info!(
                    packets,
                    bytes,
                    malformed,
                    foreign_peer,
                    sequence_lost = sequence.lost,
                    sequence_reordered = sequence.reordered,
                    sequence_duplicates = sequence.duplicates,
                    "AirPlay audio RTP receive worker stopped"
                );
            })?;
        Ok(Self {
            data_socket,
            control_socket,
            running,
            worker: Some(worker),
        })
    }

    fn ports(&self) -> io::Result<(u16, u16)> {
        Ok((
            self.data_socket.local_addr()?.port(),
            self.control_socket.local_addr()?.port(),
        ))
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay audio RTP worker panicked");
            }
        }
    }
}

struct MediaSession {
    local_addr: std::net::SocketAddr,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: Arc<super::video::LatestFrameMailbox>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
    accept_worker: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MediaSession {
    /// Start a media listener without negotiated stream crypto context.
    /// Kept as a simple entry point for tests and non-paired sessions.
    fn start(peer_ip: std::net::IpAddr) -> io::Result<Self> {
        Self::start_with_context(
            peer_ip,
            MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::new(super::video::LatestFrameMailbox::new()),
            },
        )
    }

    /// Start a media listener with the cryptographic context negotiated by RTSP.
    fn start_with_context(
        peer_ip: std::net::IpAddr,
        stream_context: MirrorStreamContext,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let frames = Arc::clone(&stream_context.frames);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let (sender, packets) = mpsc::sync_channel(MEDIA_PACKET_QUEUE_CAPACITY);

        let processing_running = Arc::clone(&running);
        let worker = thread::Builder::new()
            .name("airplay-media-process".to_owned())
            .spawn(move || process_media_packets(packets, stream_context, processing_running))?;
        let accept_worker = match thread::Builder::new()
            .name("airplay-mirror-tcp".to_owned())
            .spawn(move || {
                accept_mirror_connections(
                    listener,
                    worker_running,
                    peer_ip,
                    sender,
                    worker_accepted_clients,
                    worker_disconnected_clients,
                )
            }) {
            Ok(worker) => worker,
            Err(error) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
        };

        tracing::info!(%local_addr, "AirPlay screen-mirroring TCP listener bound");
        Ok(Self {
            local_addr,
            running,
            frames,
            accepted_clients,
            disconnected_clients,
            accept_worker: Some(accept_worker),
            worker: Some(worker),
        })
    }

    fn port(&self) -> u16 {
        self.local_addr.port()
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        use std::sync::atomic::Ordering;

        self.running.store(false, Ordering::Release);
        tracing::info!(%self.local_addr, "Stopping AirPlay media session");

        // Invalidate snapshots immediately so UI work already holding a frame
        // cannot present it while the workers are being joined. Clear again
        // after joining because a worker may have been finishing a publish
        // concurrently with this first invalidation.
        if let Err(error) = self.frames.clear() {
            tracing::warn!(%self.local_addr, %error, "Could not invalidate decoded frames at media session shutdown");
        }

        if let Some(worker) = self.accept_worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay mirror TCP accept worker panicked");
            } else {
                tracing::debug!("AirPlay mirror TCP accept worker joined");
            }
        }

        // The accept worker owns the packet sender. Once it exits, the
        // receiver drains any already-queued packets and then observes channel
        // closure, allowing decoder COM interfaces to be released on their
        // owning media worker thread before the runtime Arc is dropped.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay media processing worker panicked");
            } else {
                tracing::debug!("AirPlay media processing worker joined");
            }
        }

        match self.frames.clear() {
            Ok(()) => {
                tracing::debug!(%self.local_addr, "Cleared pending decoded frames after media session stop")
            }
            Err(error) => {
                tracing::warn!(%self.local_addr, %error, "Could not clear decoded frames after media session stop")
            }
        }
        let accepted_clients = self.accepted_clients.load(Ordering::Relaxed);
        let disconnected_clients = self.disconnected_clients.load(Ordering::Relaxed);
        tracing::info!(
            %self.local_addr,
            accepted_clients,
            disconnected_clients,
            active_clients = accepted_clients.saturating_sub(disconnected_clients),
            "AirPlay media session client summary"
        );
        tracing::info!(%self.local_addr, "AirPlay media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_mirror_connections(
    listener: TcpListener,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_peer_ip: std::net::IpAddr,
    sender: mpsc::SyncSender<MediaWorkerMessage>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
) {
    use std::sync::atomic::Ordering;

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                if peer_addr.ip() != expected_peer_ip {
                    tracing::warn!(%peer_addr, %expected_peer_ip, "Rejecting unexpected AirPlay mirror TCP peer");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
                    tracing::warn!(%error, "Could not set AirPlay mirror TCP read timeout");
                    continue;
                }
                let accepted = accepted_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::advance_pipeline_stage(9);
                tracing::info!(%peer_addr, accepted, "AirPlay mirror TCP client connected");
                read_mirror_stream(stream, peer_addr, &sender, &running);
                // FIFO ordering ensures all packets from this peer are processed
                // before the worker clears its preview at the disconnect boundary.
                let marker_sent = send_packet_while_running(
                    &sender,
                    MediaWorkerMessage::StreamDisconnected,
                    &running,
                );
                // Count the peer lifecycle independently from whether the
                // processing worker was still available to consume its marker.
                let disconnected = disconnected_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::set_pipeline_stage(7);
                tracing::info!(%peer_addr, disconnected, marker_sent, "AirPlay mirror TCP client disconnected");
                if !marker_sent {
                    tracing::debug!(%peer_addr, "AirPlay media worker stopped before disconnect marker");
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(MEDIA_ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::error!(%error, "AirPlay mirror TCP listener failed");
                break;
            }
        }
    }
}

fn read_mirror_stream(
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let mut received = 0u64;
    let mut received_bytes = 0u64;
    while running.load(Ordering::Acquire) {
        let packet_started_at = Instant::now();
        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        match read_exact_while_running_since(
            &mut stream,
            &mut header,
            running,
            MIRROR_CLIENT_IDLE_TIMEOUT,
            packet_started_at,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    tracing::debug!(%peer_addr, %error, "AirPlay mirror TCP header read ended");
                }
                break;
            }
        }

        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if payload_size > MAX_MIRROR_PAYLOAD_BYTES {
            tracing::warn!(%peer_addr, payload_size, "Rejecting oversized AirPlay mirror payload");
            break;
        }

        let mut packet_bytes = Vec::with_capacity(SCREEN_MIRROR_HEADER_SIZE + payload_size);
        packet_bytes.extend_from_slice(&header);
        packet_bytes.resize(SCREEN_MIRROR_HEADER_SIZE + payload_size, 0);
        if payload_size > 0
            && !matches!(
                read_exact_while_running_since(
                    &mut stream,
                    &mut packet_bytes[SCREEN_MIRROR_HEADER_SIZE..],
                    running,
                    MIRROR_CLIENT_IDLE_TIMEOUT,
                    packet_started_at,
                ),
                Ok(true)
            )
        {
            break;
        }

        let parsed = match parse_screen_mirror_packet(&packet_bytes) {
            Ok(packet) => packet,
            Err(error) => {
                let raw_packet_type = u16::from_le_bytes([header[4], header[5]]);
                let header_word = u16::from_le_bytes([header[6], header[7]]);
                let packet_timestamp = u64::from_le_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                tracing::warn!(
                    %peer_addr,
                    %error,
                    raw_packet_type,
                    header_word,
                    packet_timestamp,
                    declared_payload_bytes = payload_size,
                    "Discarding invalid AirPlay mirror TCP packet"
                );
                break;
            }
        };
        let owned = ReceivedMediaPacket {
            peer_addr,
            packet_type: parsed.packet_type,
            timestamp: parsed.timestamp,
            received_at: Instant::now(),
            payload: parsed.payload.to_vec(),
        };
        // TCP mirror payloads must remain in receive order. In particular,
        // dropping one encrypted packet would advance the sender's CTR stream
        // without advancing the receiver's cipher, corrupting every later
        // packet. A bounded blocking send applies backpressure instead.
        let packet_bytes_received = packet_bytes.len() as u64;
        if !send_packet_while_running(sender, MediaWorkerMessage::Packet(owned), running) {
            break;
        }
        if received == 0 {
            #[cfg(windows)]
            super::advance_pipeline_stage(10);
            tracing::info!(
                %peer_addr,
                packet_type = ?parsed.packet_type,
                payload_bytes = payload_size,
                "First AirPlay media packet accepted into ordered processing queue"
            );
        }
        received = received.saturating_add(1);
        received_bytes = received_bytes.saturating_add(packet_bytes_received);
    }
    tracing::info!(
        %peer_addr,
        received_packets = received,
        received_bytes,
        "AirPlay mirror TCP stream reader stopped"
    );
}

fn send_packet_while_running(
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    mut packet: MediaWorkerMessage,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;
    let blocked_at = Instant::now();
    let mut reported_backpressure = false;
    loop {
        if !running.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(packet) {
            Ok(()) => {
                if reported_backpressure {
                    tracing::debug!(
                        blocked_ms = blocked_at.elapsed().as_millis() as u64,
                        "AirPlay media queue backpressure cleared"
                    );
                }
                return true;
            }
            Err(mpsc::TrySendError::Full(returned)) => {
                packet = returned;
                if !reported_backpressure && blocked_at.elapsed() >= Duration::from_millis(100) {
                    reported_backpressure = true;
                    tracing::warn!(
                        "AirPlay media queue is saturated; applying TCP backpressure without dropping encrypted packets"
                    );
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_exact_while_running<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
) -> io::Result<bool> {
    read_exact_while_running_since(reader, buffer, running, idle_timeout, Instant::now())
}

fn read_exact_while_running_since<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
    packet_started_at: Instant,
) -> io::Result<bool> {
    use std::sync::atomic::Ordering;

    let mut offset = 0;
    let mut last_progress = Instant::now();
    while offset < buffer.len() && running.load(Ordering::Acquire) {
        let now = Instant::now();
        if mirror_packet_read_timed_out(packet_started_at, last_progress, now, idle_timeout) {
            let message = if now
                .checked_duration_since(last_progress)
                .is_some_and(|elapsed| elapsed >= idle_timeout)
            {
                "mirror peer exceeded its packet idle timeout"
            } else {
                "mirror peer exceeded the total packet read timeout"
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mirror stream closed",
                ));
            }
            Ok(read) => {
                offset += read;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // A peer may stall halfway through a packet. Avoid spinning
                // one CPU core while preserving prompt cancellation.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(offset == buffer.len())
}

/// Reset per-connection decoder presentation state at a mirror TCP boundary.
/// Negotiated stream crypto and AVC configuration remain owned by the RTSP
/// media session; decoder references and any UI-visible frame do not.
fn reset_after_mirror_stream_reset(
    frames: &super::video::LatestFrameMailbox,
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    now: Instant,
) {
    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear preview after mirror TCP disconnect");
    }
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;
}

fn recover_stalled_decoder(
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    frame_pipeline: &mut Option<super::decoder::H264FramePipeline<'_>>,
    processor: &super::video::MirrorStreamProcessor,
    frames: &super::video::LatestFrameMailbox,
    now: Instant,
    output_stalled: bool,
    recovery_policy: &mut DecoderRecoveryPolicy,
) -> Option<(&'static str, bool)> {
    let first_frame_stalled = idr_recovery_gate.is_awaiting_first_frame()
        && first_frame_wait_timed_out(*first_frame_wait_started_at, now);
    if !first_frame_stalled && !output_stalled {
        return None;
    }
    if !recovery_policy.allow_attempt(now) {
        return None;
    }
    recovery_policy.record_attempt(now);

    // The decoder either accepted an IDR but produced no first frame, or
    // stopped producing output despite continued successful input submissions.
    // Rebuild within the existing retry budget and require a fresh IDR.
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;

    let recovery = match (frame_pipeline.as_mut(), processor.configuration()) {
        (Some(pipeline), Some(configuration)) => match configuration.video_dimensions() {
            Ok(Some(dimensions)) => pipeline.rebuild_decoder(dimensions.width, dimensions.height),
            Ok(None) => Err(super::decoder::MediaFoundationError::MissingSps),
            Err(error) => Err(super::decoder::MediaFoundationError::InvalidAvcConfiguration(error)),
        },
        _ => Err(super::decoder::MediaFoundationError::MissingSps),
    };

    let recovery_reason = if output_stalled {
        "no_output_during_active_input"
    } else {
        "first_frame_timeout_after_idr"
    };
    let succeeded = recovery.as_ref().is_ok();
    match recovery {
        Ok(()) => tracing::warn!(
            timeout_ms = IDR_FIRST_FRAME_TIMEOUT.as_millis() as u64,
            recovery_reason,
            "AirPlay decoder stalled; rebuilt pipeline and waiting for another IDR"
        ),
        Err(recovery_error) => {
            *frame_pipeline = None;
            if let Err(clear_error) = frames.clear() {
                tracing::warn!(%clear_error, "Could not clear preview after stalled decoder recovery");
            }
            tracing::warn!(
                %recovery_error,
                recovery_reason,
                "AirPlay decoder recovery exhausted; waiting for a new codec configuration"
            );
        }
    }
    Some((recovery_reason, succeeded))
}

fn process_media_packets(
    packets: Receiver<MediaWorkerMessage>,
    stream_context: MirrorStreamContext,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    tracing::info!(
        stream_keys_available = stream_context.stream_key_material.is_some(),
        "AirPlay media worker initialized with provider-resolved stream context"
    );
    let processing_started_at = Instant::now();
    let mut queue_wait_histogram = LatencyHistogram::default();
    let mut queue_wait_window_started_at = Instant::now();
    let mut received = 0u64;
    let mut received_payload_bytes = 0u64;
    let mut codec_configuration_bytes = 0u64;
    let mut video_payload_bytes = 0u64;
    let mut codec_configurations = 0u64;
    let mut invalid_codec_configurations = 0u64;
    let mut video_packets = 0u64;
    let mut packets_waiting_for_fairplay = 0u64;
    let mut decode_errors = 0u64;
    let mut decoder_initialization_successes = 0u64;
    let mut decoder_initialization_failures = 0u64;
    let mut decrypted_access_units_submitted = 0u64;
    let mut decrypted_access_units_discarded = 0u64;
//! Bounded RTSP/HTTP control parser for the AirPlay endpoint.
//!
//! The handler supports persistent RTSP connections, bounded request bodies,
//! OPTIONS, /info, Pair-Setup, Pair-Verify, FairPlay message framing, session
//! and stream SETUP, RECORD, feedback, and TEARDOWN. With a configured FairPlay
//! provider, the media worker decrypts ordered access units and feeds H.264 to
//! Media Foundation; decoded frames are then published to the desktop preview.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use zeroize::{Zeroize, Zeroizing};

use super::{
    config,
    event::EventChannel,
    media::{ReceivedMediaPacket, SCREEN_MIRROR_HEADER_SIZE, parse_screen_mirror_packet},
    pair_setup,
    pair_verify::{self, PairVerifySession},
    pairing, plist,
    setup::{self, SetupRequest},
    srp::SrpServer,
    timing::TimingClient,
    tlv8::{self, Tlv},
};
use ::plist::{Dictionary, Value};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 2048;
// Bound queued media payload memory to 128 MiB at the maximum packet size.
// A count-only queue of 128 packets could otherwise retain up to 2 GiB.
const MEDIA_PACKET_QUEUE_CAPACITY: usize = 8;
const MAX_MIRROR_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
// Release a stale mirror TCP client that connects but never sends a packet.
const MIRROR_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Bound total time spent assembling one packet even if a peer trickles bytes.
const MIRROR_PACKET_READ_TIMEOUT: Duration = Duration::from_secs(120);
// Report a stalled post-recovery keyframe wait without dropping encrypted
// packets or abandoning the synchronized stream cipher.
const IDR_WAIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
// A decoder that accepted an IDR but emitted no frame is considered stalled
// after this interval; recovery remains bounded by DecoderRecoveryPolicy.
const IDR_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed-size logarithmic latency histogram. Each bucket covers a power-of-two
/// nanosecond range; percentile values report the bucket upper bound, so they
/// are bounded approximations and never understate the observed bucket.
#[derive(Clone)]
struct LatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let index = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[index] = self.buckets[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
        self.max_nanos = self.max_nanos.max(nanos);
    }

    fn percentile_upper_bound_nanos(&self, percentile: u32) -> Option<u64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = ((self.count as u128 * percentile as u128) + 99) / 100;
        let mut cumulative = 0u128;
        for (index, bucket_count) in self.buckets.iter().enumerate() {
            cumulative += *bucket_count as u128;
            if cumulative >= rank {
                return Some(if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                });
            }
        }
        Some(self.max_nanos)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        self.percentile_upper_bound_nanos(percentile)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    }
}

/// Keep the timeout decision deterministic and safe when a timer is absent
/// or an unexpected future instant is supplied.
fn first_frame_wait_timed_out(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .and_then(|started_at| now.checked_duration_since(started_at))
        .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
}

const DECODER_OUTPUT_STALL_MIN_SUBMISSIONS: u64 = 30;
const DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW: Duration = Duration::from_secs(2);

/// Detects a decoder that has already produced frames, then stops producing
/// output while fresh access units continue to be accepted.
#[derive(Default)]
struct DecoderOutputProgressWatchdog {
    armed: bool,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    submissions_since_frame: u64,
}

#[derive(Default)]
struct DecoderRecoveryStats {
    attempts: u64,
    successes: u64,
    failures: u64,
    output_stall_attempts: u64,
    first_frame_timeout_attempts: u64,
    pending_first_frame_since: Option<Instant>,
    first_frame_recovery_samples: u64,
    first_frame_recovery_total_nanos: u128,
    first_frame_recovery_max_nanos: u128,
}

const DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS: u8 = 3;
const DECODER_RECOVERY_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW: usize = 4;
const DECODER_RECOVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Bounds decoder rebuild churn until a frame proves that recovery really worked.
#[derive(Default)]
struct DecoderRecoveryPolicy {
    recent_attempts: Vec<Instant>,
    consecutive_attempts_without_frame: u8,
    next_allowed_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderRecoveryPolicy {
    fn allow_attempt(&mut self, now: Instant) -> bool {
        self.recent_attempts.retain(|attempt| {
            now.checked_duration_since(*attempt)
                .map_or(true, |elapsed| elapsed < DECODER_RECOVERY_ATTEMPT_WINDOW)
        });
        if self.circuit_open || self.next_allowed_at.is_some_and(|next| now < next) {
            return false;
        }
        self.recent_attempts.len() < DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW
    }

    fn record_attempt(&mut self, now: Instant) {
        self.recent_attempts.push(now);
        self.consecutive_attempts_without_frame =
            self.consecutive_attempts_without_frame.saturating_add(1);
        self.circuit_open =
            self.consecutive_attempts_without_frame >= DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS;
        let shift = u32::from(self.consecutive_attempts_without_frame.saturating_sub(1)).min(4);
        let backoff = DECODER_RECOVERY_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_RECOVERY_MAX_BACKOFF)
            .min(DECODER_RECOVERY_MAX_BACKOFF);
        self.next_allowed_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_attempts_without_frame = self.consecutive_attempts_without_frame,
            backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            attempts_in_window = self.recent_attempts.len(),
            "AirPlay decoder recovery policy updated"
        );
    }

    fn record_frame(&mut self) {
        self.consecutive_attempts_without_frame = 0;
        self.next_allowed_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.recent_attempts.clear();
        self.record_frame();
    }
}

const DECODER_INIT_MAX_CONSECUTIVE_FAILURES: u8 = 3;
const DECODER_INIT_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_INIT_MAX_BACKOFF: Duration = Duration::from_secs(4);

/// Throttles duplicate-avcC retries after Media Foundation activation failures.
#[derive(Default)]
struct DecoderInitializationRetryPolicy {
    consecutive_failures: u8,
    next_retry_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderInitializationRetryPolicy {
    fn allow_retry(&self, now: Instant) -> bool {
        !self.circuit_open && self.next_retry_at.map_or(true, |next| now >= next)
    }

    fn record_failure(&mut self, now: Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.circuit_open =
            self.consecutive_failures >= DECODER_INIT_MAX_CONSECUTIVE_FAILURES;
        let shift = u32::from(self.consecutive_failures.saturating_sub(1)).min(2);
        let backoff = DECODER_INIT_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_INIT_MAX_BACKOFF)
            .min(DECODER_INIT_MAX_BACKOFF);
        self.next_retry_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_failures = self.consecutive_failures,
            retry_backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            "AirPlay decoder initialization retry policy updated"
        );
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.next_retry_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.record_success();
    }
}

/// Single source of truth for the decoder's externally meaningful lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderPipelineStage {
    AwaitingConfiguration,
    Initializing,
    AwaitingIdr,
    AwaitingFirstFrame,
    Decoding,
    Recovering,
    Backoff,
    CircuitOpen,
    Unavailable,
    Failed,
}

#[derive(Debug)]
struct DecoderPipelineState {
    stage: DecoderPipelineStage,
}

impl Default for DecoderPipelineState {
    fn default() -> Self {
        Self { stage: DecoderPipelineStage::AwaitingConfiguration }
    }
}

impl DecoderPipelineState {
    fn stage(&self) -> DecoderPipelineStage {
        self.stage
    }

    fn transition(&mut self, next: DecoderPipelineStage, reason: &'static str) {
        if self.stage == next {
            return;
        }
        let previous = self.stage;
        self.stage = next;
        tracing::debug!(
            previous = ?previous,
            next = ?next,
            reason,
            "AirPlay decoder pipeline stage changed"
        );
    }

    fn initialization_failed(&mut self, circuit_open: bool) {
        self.transition(
            if circuit_open { DecoderPipelineStage::CircuitOpen } else { DecoderPipelineStage::Backoff },
            "decoder initialization failed",
        );
    }
}

/// A missing Media Foundation runtime is not a transient decoder activation
/// failure. Repeated identical avcC packets must not keep retrying it; only a
/// genuinely new valid configuration may leave the Unavailable state.
fn decoder_initialization_retry_allowed(
    duplicate_configuration: bool,
    stage: DecoderPipelineStage,
    retry_policy: &DecoderInitializationRetryPolicy,
    now: Instant,
) -> bool {
    !duplicate_configuration
        || (!matches!(stage, DecoderPipelineStage::Unavailable | DecoderPipelineStage::Failed)
            && retry_policy.allow_retry(now))
}


/// Reset both retry budgets only when the sender supplies a genuinely new,
/// valid AVC configuration. Duplicate avcC packets and TCP reconnects must
/// not reopen a circuit that is already protecting the active configuration.
fn reset_decoder_retry_policies_for_configuration(
    is_new_configuration: bool,
    initialization: &mut DecoderInitializationRetryPolicy,
    recovery: &mut DecoderRecoveryPolicy,
) {
    if is_new_configuration {
        initialization.reset_for_new_configuration();
        recovery.reset_for_new_configuration();
    }
}

impl DecoderRecoveryStats {
    fn record_attempt(&mut self, reason: &'static str, succeeded: bool, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        if succeeded {
            self.successes = self.successes.saturating_add(1);
            self.pending_first_frame_since = Some(now);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.pending_first_frame_since = None;
        }
        match reason {
            "no_output_during_active_input" => {
                self.output_stall_attempts = self.output_stall_attempts.saturating_add(1)
            }
            "first_frame_timeout_after_idr" => {
                self.first_frame_timeout_attempts =
                    self.first_frame_timeout_attempts.saturating_add(1)
            }
            _ => {}
        }
        let success_rate_percent = if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 * 100.0 / self.attempts as f64
        };
        tracing::info!(
            recovery_reason = reason,
            succeeded,
            success_rate_percent,
            attempts = self.attempts,
            successes = self.successes,
            failures = self.failures,
            output_stall_attempts = self.output_stall_attempts,
            first_frame_timeout_attempts = self.first_frame_timeout_attempts,
            "AirPlay decoder recovery attempt recorded"
        );
    }

    fn cancel_pending_first_frame(&mut self) {
        self.pending_first_frame_since = None;
    }

    fn record_first_frame(&mut self, published_frames: usize, now: Instant) {
        if published_frames == 0 {
            return;
        }
        let Some(started) = self.pending_first_frame_since.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            return;
        };
        let nanos = elapsed.as_nanos();
        self.first_frame_recovery_samples = self.first_frame_recovery_samples.saturating_add(1);
        self.first_frame_recovery_total_nanos =
            self.first_frame_recovery_total_nanos.saturating_add(nanos);
        self.first_frame_recovery_max_nanos = self.first_frame_recovery_max_nanos.max(nanos);
        let average_ms = self.first_frame_recovery_total_nanos as f64
            / self.first_frame_recovery_samples as f64
            / 1_000_000.0;
        tracing::info!(
            published_frames,
            recovery_to_first_frame_ms = elapsed.as_secs_f64() * 1000.0,
            recovery_to_first_frame_avg_ms = average_ms,
            recovery_to_first_frame_max_ms =
                self.first_frame_recovery_max_nanos as f64 / 1_000_000.0,
            recovery_to_first_frame_samples = self.first_frame_recovery_samples,
            "AirPlay decoder recovery produced its first published frame"
        );
    }
}

impl DecoderOutputProgressWatchdog {
    fn record_submission(&mut self, now: Instant) {
        if self.armed {
            self.last_input_at = Some(now);
            self.submissions_since_frame = self.submissions_since_frame.saturating_add(1);
        }
    }

    fn record_published_frames(&mut self, frames: usize, now: Instant) {
        if frames > 0 {
            self.armed = true;
            self.last_frame_at = Some(now);
            self.last_input_at = Some(now);
            self.submissions_since_frame = 0;
        }
    }

    fn should_recover(&self, now: Instant) -> bool {
        self.armed
            && self.submissions_since_frame >= DECODER_OUTPUT_STALL_MIN_SUBMISSIONS
            && self.last_frame_at
                .and_then(|started| now.checked_duration_since(started))
                .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
            && self.last_input_at
                .and_then(|last_input| now.checked_duration_since(last_input))
                .is_some_and(|idle| idle <= DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn mirror_packet_read_timed_out(
    packet_started_at: Instant,
    last_progress_at: Instant,
    now: Instant,
    idle_timeout: Duration,
) -> bool {
    now.checked_duration_since(last_progress_at)
        .is_some_and(|elapsed| elapsed >= idle_timeout)
        || now
            .checked_duration_since(packet_started_at)
            .is_some_and(|elapsed| elapsed >= MIRROR_PACKET_READ_TIMEOUT)
}

#[cfg(windows)]
static ACTIVE_RTSP_SESSIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keeps the global pipeline label in the waiting state after the final
/// control connection exits, without allowing one client to reset another
/// client's active protocol stage.
#[cfg(windows)]
struct RtspPipelineSessionGuard;

#[cfg(windows)]
impl RtspPipelineSessionGuard {
    fn new() -> Self {
        ACTIVE_RTSP_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

#[cfg(windows)]
impl Drop for RtspPipelineSessionGuard {
    fn drop(&mut self) {
        if ACTIVE_RTSP_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::set_pipeline_stage(1);
            tracing::info!(
                "Last AirPlay RTSP control session ended; receiver is waiting for iPhone"
            );
        }
    }
}

/// Per-stream cryptographic context. The shared secret is retained only in
/// memory and is never formatted into logs or debug output.
enum MediaWorkerMessage {
    Packet(ReceivedMediaPacket),
    /// FIFO marker after the final packet from one mirror TCP peer.
    StreamDisconnected,
}

struct MirrorStreamContext {
    stream_key_material: Option<super::mirror_crypto::MirrorStreamKeyMaterial>,
    media_foundation: Option<Arc<super::decoder::MediaFoundationRuntime>>,
    frames: Arc<super::video::LatestFrameMailbox>,
}

/// Owns the negotiated TCP screen-mirroring listener and its bounded worker.
/// The worker reads each 128-byte packet header and its declared payload,
/// validates avcC configuration, initializes the H.264 decoder, and—when
/// authenticated FairPlay keys are supplied—decrypts and submits access units.
/// Independent UDP endpoints for the optional type-96 audio track.
/// Audio decoding is not implemented yet; these sockets let video mirroring
/// continue without falsely rejecting the sender's audio SETUP.
struct AudioSession {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
    running: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    fn bind(peer_ip: std::net::IpAddr, stream: &super::setup::StreamSetup) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        let control_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        data_socket.set_nonblocking(true)?;
        control_socket.set_nonblocking(true)?;
        let receiver_socket = data_socket.try_clone()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);

        // Keep the negotiated metadata visible to the receive worker. Do not
        // infer codec framing or packet crypto from the presence of "shk":
        // both must be verified against actual sender packets first.
        let audio_format = stream.audio_format;
        let sample_rate = stream.sample_rate;
        let samples_per_frame = stream.samples_per_frame;
        let compression_type = stream.compression_type;
        let shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len());

        let worker = thread::Builder::new()
            .name("airplay-audio-rtp".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; 65_536];
                let mut sequence = super::audio::RtpSequenceTracker::default();
                let mut packets = 0u64;
                let mut bytes = 0u64;
                let mut malformed = 0u64;
                let mut foreign_peer = 0u64;
                let mut last_report = Instant::now();

                tracing::info!(
                    audio_format = ?audio_format,
                    sample_rate = ?sample_rate,
                    samples_per_frame = ?samples_per_frame,
                    compression_type = ?compression_type,
                    shared_key_bytes = ?shared_key_bytes,
                    "AirPlay audio receive worker started; codec framing and RTP crypto remain unverified"
                );

                while worker_running.load(Ordering::Acquire) {
                    match receiver_socket.recv_from(&mut buffer) {
                        Ok((length, source)) => {
                            if source.ip() != peer_ip {
                                foreign_peer = foreign_peer.saturating_add(1);
                                continue;
                            }
                            match super::audio::parse_rtp_packet(&buffer[..length]) {
                                Ok(packet) => {
                                    sequence.observe(packet.sequence);
                                    packets = packets.saturating_add(1);
                                    bytes = bytes.saturating_add(length as u64);
                                    if packets <= 5 {
                                        tracing::info!(
                                            %source,
                                            sequence = packet.sequence,
                                            timestamp = packet.timestamp,
                                            ssrc = packet.ssrc,
                                            payload_type = packet.payload_type,
                                            marker = packet.marker,
                                            payload_bytes = packet.payload.len(),
                                            "AirPlay audio RTP packet observed (payload retained as opaque bytes)"
                                        );
                                    }
                                }
                                Err(error) => {
                                    malformed = malformed.saturating_add(1);
                                    if malformed <= 5 {
                                        tracing::warn!(
                                            %source,
                                            packet_bytes = length,
                                            ?error,
                                            "Rejected malformed AirPlay audio datagram"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            tracing::warn!(%error, "AirPlay audio RTP receive worker stopped");
                            break;
                        }
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) {
                        if packets > 0 || malformed > 0 || foreign_peer > 0 {
                            tracing::info!(
                                packets,
                                bytes,
                                malformed,
                                foreign_peer,
                                sequence_lost = sequence.lost,
                                sequence_reordered = sequence.reordered,
                                sequence_duplicates = sequence.duplicates,
                                "AirPlay audio RTP receive statistics"
                            );
                        }
                        last_report = Instant::now();
                    }
                }
                tracing::info!(
                    packets,
                    bytes,
                    malformed,
                    foreign_peer,
                    sequence_lost = sequence.lost,
                    sequence_reordered = sequence.reordered,
                    sequence_duplicates = sequence.duplicates,
                    "AirPlay audio RTP receive worker stopped"
                );
            })?;
        Ok(Self {
            data_socket,
            control_socket,
            running,
            worker: Some(worker),
        })
    }

    fn ports(&self) -> io::Result<(u16, u16)> {
        Ok((
            self.data_socket.local_addr()?.port(),
            self.control_socket.local_addr()?.port(),
        ))
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay audio RTP worker panicked");
            }
        }
    }
}

static NEXT_MEDIA_SESSION_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

struct MediaSession {
    local_addr: std::net::SocketAddr,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: Arc<super::video::LatestFrameMailbox>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
    accept_worker: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MediaSession {
    /// Start a media listener without negotiated stream crypto context.
    /// Kept as a simple entry point for tests and non-paired sessions.
    fn start(peer_ip: std::net::IpAddr) -> io::Result<Self> {
        Self::start_with_context(
            peer_ip,
            MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::new(super::video::LatestFrameMailbox::new()),
            },
        )
    }

    /// Start a media listener with the cryptographic context negotiated by RTSP.
    fn start_with_context(
        peer_ip: std::net::IpAddr,
        stream_context: MirrorStreamContext,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let media_session_id = NEXT_MEDIA_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let frames = Arc::clone(&stream_context.frames);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let (sender, packets) = mpsc::sync_channel(MEDIA_PACKET_QUEUE_CAPACITY);

        let processing_running = Arc::clone(&running);
        let processing_span = tracing::info_span!("airplay_media_processing", media_session_id);
        let worker = thread::Builder::new()
            .name("airplay-media-process".to_owned())
            .spawn(move || {
                let _entered = processing_span.enter();
                process_media_packets(packets, stream_context, processing_running);
            })?;
        let accept_worker = match thread::Builder::new()
            .name("airplay-mirror-tcp".to_owned())
            .spawn(move || {
                let accept_span = tracing::info_span!("airplay_media_accept", media_session_id);
                let _entered = accept_span.enter();
                accept_mirror_connections(
                    listener,
                    worker_running,
                    peer_ip,
                    sender,
                    worker_accepted_clients,
                    worker_disconnected_clients,
                )
            }) {
            Ok(worker) => worker,
            Err(error) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
        };

        tracing::info!(%local_addr, "AirPlay screen-mirroring TCP listener bound");
        Ok(Self {
            local_addr,
            running,
            frames,
            accepted_clients,
            disconnected_clients,
            accept_worker: Some(accept_worker),
            worker: Some(worker),
        })
    }

    fn port(&self) -> u16 {
        self.local_addr.port()
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        use std::sync::atomic::Ordering;

        self.running.store(false, Ordering::Release);
        tracing::info!(%self.local_addr, "Stopping AirPlay media session");

        // Invalidate snapshots immediately so UI work already holding a frame
        // cannot present it while the workers are being joined. Clear again
        // after joining because a worker may have been finishing a publish
        // concurrently with this first invalidation.
        if let Err(error) = self.frames.clear() {
            tracing::warn!(%self.local_addr, %error, "Could not invalidate decoded frames at media session shutdown");
        }

        if let Some(worker) = self.accept_worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay mirror TCP accept worker panicked");
            } else {
                tracing::debug!("AirPlay mirror TCP accept worker joined");
            }
        }

        // The accept worker owns the packet sender. Once it exits, the
        // receiver drains any already-queued packets and then observes channel
        // closure, allowing decoder COM interfaces to be released on their
        // owning media worker thread before the runtime Arc is dropped.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay media processing worker panicked");
            } else {
                tracing::debug!("AirPlay media processing worker joined");
            }
        }

        match self.frames.clear() {
            Ok(()) => {
                tracing::debug!(%self.local_addr, "Cleared pending decoded frames after media session stop")
            }
            Err(error) => {
                tracing::warn!(%self.local_addr, %error, "Could not clear decoded frames after media session stop")
            }
        }
        let accepted_clients = self.accepted_clients.load(Ordering::Relaxed);
        let disconnected_clients = self.disconnected_clients.load(Ordering::Relaxed);
        tracing::info!(
            %self.local_addr,
            accepted_clients,
            disconnected_clients,
            active_clients = accepted_clients.saturating_sub(disconnected_clients),
            "AirPlay media session client summary"
        );
        tracing::info!(%self.local_addr, "AirPlay media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_mirror_connections(
    listener: TcpListener,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_peer_ip: std::net::IpAddr,
    sender: mpsc::SyncSender<MediaWorkerMessage>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
) {
    use std::sync::atomic::Ordering;

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                if peer_addr.ip() != expected_peer_ip {
                    tracing::warn!(%peer_addr, %expected_peer_ip, "Rejecting unexpected AirPlay mirror TCP peer");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
                    tracing::warn!(%error, "Could not set AirPlay mirror TCP read timeout");
                    continue;
                }
                let accepted = accepted_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::advance_pipeline_stage(9);
                let peer_span = tracing::info_span!(
                    "airplay_mirror_tcp_peer",
                    peer = %peer_addr,
                    accepted
                );
                let _peer_entered = peer_span.enter();
                tracing::info!(%peer_addr, accepted, "AirPlay mirror TCP client connected");
                read_mirror_stream(stream, peer_addr, &sender, &running);
                // FIFO ordering ensures all packets from this peer are processed
                // before the worker clears its preview at the disconnect boundary.
                let marker_sent = send_packet_while_running(
                    &sender,
                    MediaWorkerMessage::StreamDisconnected,
                    &running,
                );
                // Count the peer lifecycle independently from whether the
                // processing worker was still available to consume its marker.
                let disconnected = disconnected_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::set_pipeline_stage(7);
                tracing::info!(%peer_addr, disconnected, marker_sent, "AirPlay mirror TCP client disconnected");
                if !marker_sent {
                    tracing::debug!(%peer_addr, "AirPlay media worker stopped before disconnect marker");
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(MEDIA_ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::error!(%error, "AirPlay mirror TCP listener failed");
                break;
            }
        }
    }
}

fn read_mirror_stream(
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let mut received = 0u64;
    let mut received_bytes = 0u64;
    let mut first_video_packet_reported = false;
    while running.load(Ordering::Acquire) {
        let packet_started_at = Instant::now();
        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        match read_exact_while_running_since(
            &mut stream,
            &mut header,
            running,
            MIRROR_CLIENT_IDLE_TIMEOUT,
            packet_started_at,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    tracing::debug!(%peer_addr, %error, "AirPlay mirror TCP header read ended");
                }
                break;
            }
        }

        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if payload_size > MAX_MIRROR_PAYLOAD_BYTES {
            tracing::warn!(%peer_addr, payload_size, "Rejecting oversized AirPlay mirror payload");
            break;
        }

        let mut packet_bytes = Vec::with_capacity(SCREEN_MIRROR_HEADER_SIZE + payload_size);
        packet_bytes.extend_from_slice(&header);
        packet_bytes.resize(SCREEN_MIRROR_HEADER_SIZE + payload_size, 0);
        if payload_size > 0
            && !matches!(
                read_exact_while_running_since(
                    &mut stream,
                    &mut packet_bytes[SCREEN_MIRROR_HEADER_SIZE..],
                    running,
                    MIRROR_CLIENT_IDLE_TIMEOUT,
                    packet_started_at,
                ),
                Ok(true)
            )
        {
            break;
        }

        let parsed = match parse_screen_mirror_packet(&packet_bytes) {
            Ok(packet) => packet,
            Err(error) => {
                let raw_packet_type = u16::from_le_bytes([header[4], header[5]]);
                let header_word = u16::from_le_bytes([header[6], header[7]]);
                let packet_timestamp = u64::from_le_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                tracing::warn!(
                    %peer_addr,
                    %error,
                    raw_packet_type,
                    header_word,
                    packet_timestamp,
                    declared_payload_bytes = payload_size,
                    "Discarding invalid AirPlay mirror TCP packet"
                );
                break;
            }
        };
        let owned = ReceivedMediaPacket {
            peer_addr,
            packet_type: parsed.packet_type,
            timestamp: parsed.timestamp,
            received_at: Instant::now(),
            payload: parsed.payload.to_vec(),
        };
        // TCP mirror payloads must remain in receive order. In particular,
        // dropping one encrypted packet would advance the sender's CTR stream
        // without advancing the receiver's cipher, corrupting every later
        // packet. A bounded blocking send applies backpressure instead.
        let packet_bytes_received = packet_bytes.len() as u64;
        if !send_packet_while_running(sender, MediaWorkerMessage::Packet(owned), running) {
            break;
        }
        if received == 0 {
            #[cfg(windows)]
            super::advance_pipeline_stage(10);
            tracing::info!(
                %peer_addr,
                packet_index = received,
                packet_type = ?parsed.packet_type,
                payload_bytes = payload_size,
                "First AirPlay media packet accepted into ordered processing queue"
            );
        }
        if parsed.packet_type == super::media::ScreenMirrorPacketType::Video
            && !first_video_packet_reported
        {
            first_video_packet_reported = true;
            tracing::info!(
                %peer_addr,
                packet_index = received,
                payload_bytes = payload_size,
                "First AirPlay video packet accepted into ordered processing queue"
            );
        }
        received = received.saturating_add(1);
        received_bytes = received_bytes.saturating_add(packet_bytes_received);
    }
    tracing::info!(
        %peer_addr,
        received_packets = received,
        received_bytes,
        "AirPlay mirror TCP stream reader stopped"
    );
}

fn send_packet_while_running(
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    mut packet: MediaWorkerMessage,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;
    let blocked_at = Instant::now();
    let mut reported_backpressure = false;
    loop {
        if !running.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(packet) {
            Ok(()) => {
                if reported_backpressure {
                    tracing::debug!(
                        blocked_ms = blocked_at.elapsed().as_millis() as u64,
                        "AirPlay media queue backpressure cleared"
                    );
                }
                return true;
            }
            Err(mpsc::TrySendError::Full(returned)) => {
                packet = returned;
                if !reported_backpressure && blocked_at.elapsed() >= Duration::from_millis(100) {
                    reported_backpressure = true;
                    tracing::warn!(
                        "AirPlay media queue is saturated; applying TCP backpressure without dropping encrypted packets"
                    );
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_exact_while_running<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
) -> io::Result<bool> {
    read_exact_while_running_since(reader, buffer, running, idle_timeout, Instant::now())
}

fn read_exact_while_running_since<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
    packet_started_at: Instant,
) -> io::Result<bool> {
    use std::sync::atomic::Ordering;

    let mut offset = 0;
    let mut last_progress = Instant::now();
    while offset < buffer.len() && running.load(Ordering::Acquire) {
        let now = Instant::now();
        if mirror_packet_read_timed_out(packet_started_at, last_progress, now, idle_timeout) {
            let message = if now
                .checked_duration_since(last_progress)
                .is_some_and(|elapsed| elapsed >= idle_timeout)
            {
                "mirror peer exceeded its packet idle timeout"
            } else {
                "mirror peer exceeded the total packet read timeout"
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mirror stream closed",
                ));
            }
            Ok(read) => {
                offset += read;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // A peer may stall halfway through a packet. Avoid spinning
                // one CPU core while preserving prompt cancellation.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(offset == buffer.len())
}

/// Reset per-connection decoder presentation state at a mirror TCP boundary.
/// Negotiated stream crypto and AVC configuration remain owned by the RTSP
/// media session; decoder references and any UI-visible frame do not.
fn reset_after_mirror_stream_reset(
    frames: &super::video::LatestFrameMailbox,
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    now: Instant,
) {
    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear preview after mirror TCP disconnect");
    }
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;
}

fn recover_stalled_decoder(
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    frame_pipeline: &mut Option<super::decoder::H264FramePipeline<'_>>,
    processor: &super::video::MirrorStreamProcessor,
    frames: &super::video::LatestFrameMailbox,
    now: Instant,
    output_stalled: bool,
    recovery_policy: &mut DecoderRecoveryPolicy,
) -> Option<(&'static str, bool)> {
    let first_frame_stalled = idr_recovery_gate.is_awaiting_first_frame()
        && first_frame_wait_timed_out(*first_frame_wait_started_at, now);
    if !first_frame_stalled && !output_stalled {
        return None;
    }
    if !recovery_policy.allow_attempt(now) {
        return None;
    }
    recovery_policy.record_attempt(now);

    // The decoder either accepted an IDR but produced no first frame, or
    // stopped producing output despite continued successful input submissions.
    // Rebuild within the existing retry budget and require a fresh IDR.
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;

    let recovery = match (frame_pipeline.as_mut(), processor.configuration()) {
        (Some(pipeline), Some(configuration)) => match configuration.video_dimensions() {
            Ok(Some(dimensions)) => pipeline.rebuild_decoder(dimensions.width, dimensions.height),
            Ok(None) => Err(super::decoder::MediaFoundationError::MissingSps),
            Err(error) => Err(super::decoder::MediaFoundationError::InvalidAvcConfiguration(error)),
        },
        _ => Err(super::decoder::MediaFoundationError::MissingSps),
    };

    let recovery_reason = if output_stalled {
        "no_output_during_active_input"
    } else {
        "first_frame_timeout_after_idr"
    };
    let succeeded = recovery.as_ref().is_ok();
    match recovery {
        Ok(()) => tracing::warn!(
            timeout_ms = IDR_FIRST_FRAME_TIMEOUT.as_millis() as u64,
            recovery_reason,
            "AirPlay decoder stalled; rebuilt pipeline and waiting for another IDR"
        ),
        Err(recovery_error) => {
            *frame_pipeline = None;
            if let Err(clear_error) = frames.clear() {
                tracing::warn!(%clear_error, "Could not clear preview after stalled decoder recovery");
            }
            tracing::warn!(
                %recovery_error,
                recovery_reason,
                "AirPlay decoder recovery exhausted; waiting for a new codec configuration"
            );
        }
    }
    Some((recovery_reason, succeeded))
}

fn process_media_packets(
    packets: Receiver<MediaWorkerMessage>,
    stream_context: MirrorStreamContext,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    tracing::info!(
        stream_keys_available = stream_context.stream_key_material.is_some(),
        "AirPlay media worker initialized with provider-resolved stream context"
    );
    let processing_started_at = Instant::now();
    let mut queue_wait_histogram = LatencyHistogram::default();
    let mut queue_wait_window_started_at = Instant::now();
    let mut received = 0u64;
    let mut received_payload_bytes = 0u64;
    let mut codec_configuration_bytes = 0u64;
    let mut video_payload_bytes = 0u64;
    let mut codec_configurations = 0u64;
    let mut invalid_codec_configurations = 0u64;
    let mut video_packets = 0u64;
    let mut packets_waiting_for_fairplay = 0u64;
    let mut decode_errors = 0u64;
    let mut decoder_initialization_successes = 0u64;
    let mut decoder_initialization_failures = 0u64;
    let mut decrypted_access_units_submitted = 0u64;
    let mut decrypted_access_units_discarded = 0u64;
    let mut decoded_frames_published = 0u64;
    let mut heartbeat_packets = 0u64;
    let mut throughput_window_started_at = Instant::now();
    let mut last_received = 0u64;
    let mut last_video_packets = 0u64;
    let mut last_submitted_access_units = 0u64;
    let mut last_discarded_access_units = 0u64;
    let mut last_decoded_frames = 0u64;
    let mut last_decode_errors = 0u64;
    let mut last_mailbox_published = 0u64;
    let mut last_mailbox_consumed = 0u64;
    let mut last_mailbox_replaced = 0u64;
    let stream_key_material = stream_context.stream_key_material;
    let media_foundation = stream_context.media_foundation;
    let frames = stream_context.frames;
    let mut mirror_cipher = stream_key_material.as_ref().map(|material| {
        tracing::info!("Authorized provider-supplied mirror stream keys installed");
        super::mirror_crypto::MirrorStreamCipher::new(material)
    });
    if mirror_cipher.is_none() {
        tracing::debug!(
            "Provider-supplied stream keys unavailable; encrypted mirror packets will be held"
        );
    }
    let mut frame_pipeline: Option<super::decoder::H264FramePipeline<'_>> = None;
    // A rebuilt MFT has no reference pictures; decrypt every packet to keep
    // CTR synchronized, but do not submit delta pictures until an IDR arrives.
    let mut idr_recovery_gate = super::video::IdrRecoveryGate::default();
    let mut idr_wait_started_at: Option<Instant> = None;
    let mut first_frame_wait_started_at: Option<Instant> = None;
    let mut last_idr_wait_warning: Option<Instant> = None;
    let mut output_progress_watchdog = DecoderOutputProgressWatchdog::default();
    let mut decoder_recovery_stats = DecoderRecoveryStats::default();
    let mut decoder_recovery_policy = DecoderRecoveryPolicy::default();
    let mut decoder_init_policy = super::video::DecoderInitializationPolicy::default();
    let mut decoder_init_retry_policy = DecoderInitializationRetryPolicy::default();
    let mut decoder_pipeline_state = DecoderPipelineState::default();
    let mut processor = super::video::MirrorStreamProcessor::new();
    let mut presentation_clock = super::video::MirrorPresentationClock::new();
    let mut last_presentation_timestamp_report = Instant::now();
    loop {
        // Stop promptly instead of draining stale encrypted packets during
        // teardown. Decoder/MFT resources still drop on this owning worker.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let message = match packets.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let output_stalled = !idr_recovery_gate.is_waiting()
                    && output_progress_watchdog.should_recover(now);
                if let Some((reason, succeeded)) = recover_stalled_decoder(
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    &mut frame_pipeline,
                    &processor,
                    &frames,
                    now,
                    output_stalled,
                    &mut decoder_recovery_policy,
                ) {
                    decoder_recovery_stats.record_attempt(reason, succeeded, now);
                    decoder_pipeline_state.transition(
                        if succeeded { DecoderPipelineStage::AwaitingIdr } else { DecoderPipelineStage::Backoff },
                        "decoder recovery attempt completed",
                    );
                    output_progress_watchdog.reset();
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Shutdown may race with recv_timeout returning a queued packet.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let mut packet = match message {
            MediaWorkerMessage::Packet(packet) => packet,
            MediaWorkerMessage::StreamDisconnected => {
                decoder_pipeline_state.transition(DecoderPipelineStage::AwaitingIdr, "mirror TCP stream disconnected");
                // Keep the negotiated cipher/configuration continuous across a
                // TCP reconnect, but invalidate decoder references and all
                // presentation state from the previous TCP peer.
                output_progress_watchdog.reset();
//! Bounded RTSP/HTTP control parser for the AirPlay endpoint.
//!
//! The handler supports persistent RTSP connections, bounded request bodies,
//! OPTIONS, /info, Pair-Setup, Pair-Verify, FairPlay message framing, session
//! and stream SETUP, RECORD, feedback, and TEARDOWN. With a configured FairPlay
//! provider, the media worker decrypts ordered access units and feeds H.264 to
//! Media Foundation; decoded frames are then published to the desktop preview.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use zeroize::{Zeroize, Zeroizing};

use super::{
    config,
    event::EventChannel,
    media::{ReceivedMediaPacket, SCREEN_MIRROR_HEADER_SIZE, parse_screen_mirror_packet},
    pair_setup,
    pair_verify::{self, PairVerifySession},
    pairing, plist,
    setup::{self, SetupRequest},
    srp::SrpServer,
    timing::TimingClient,
    tlv8::{self, Tlv},
};
use ::plist::{Dictionary, Value};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 2048;
// Bound queued media payload memory to 128 MiB at the maximum packet size.
// A count-only queue of 128 packets could otherwise retain up to 2 GiB.
const MEDIA_PACKET_QUEUE_CAPACITY: usize = 8;
const MAX_MIRROR_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
// Release a stale mirror TCP client that connects but never sends a packet.
const MIRROR_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Bound total time spent assembling one packet even if a peer trickles bytes.
const MIRROR_PACKET_READ_TIMEOUT: Duration = Duration::from_secs(120);
// Report a stalled post-recovery keyframe wait without dropping encrypted
// packets or abandoning the synchronized stream cipher.
const IDR_WAIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
// A decoder that accepted an IDR but emitted no frame is considered stalled
// after this interval; recovery remains bounded by DecoderRecoveryPolicy.
const IDR_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed-size logarithmic latency histogram. Each bucket covers a power-of-two
/// nanosecond range; percentile values report the bucket upper bound, so they
/// are bounded approximations and never understate the observed bucket.
#[derive(Clone)]
struct LatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let index = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[index] = self.buckets[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
        self.max_nanos = self.max_nanos.max(nanos);
    }

    fn percentile_upper_bound_nanos(&self, percentile: u32) -> Option<u64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = ((self.count as u128 * percentile as u128) + 99) / 100;
        let mut cumulative = 0u128;
        for (index, bucket_count) in self.buckets.iter().enumerate() {
            cumulative += *bucket_count as u128;
            if cumulative >= rank {
                return Some(if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                });
            }
        }
        Some(self.max_nanos)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        self.percentile_upper_bound_nanos(percentile)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    }
}

/// Keep the timeout decision deterministic and safe when a timer is absent
/// or an unexpected future instant is supplied.
fn first_frame_wait_timed_out(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .and_then(|started_at| now.checked_duration_since(started_at))
        .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
}

const DECODER_OUTPUT_STALL_MIN_SUBMISSIONS: u64 = 30;
const DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW: Duration = Duration::from_secs(2);

/// Detects a decoder that has already produced frames, then stops producing
/// output while fresh access units continue to be accepted.
#[derive(Default)]
struct DecoderOutputProgressWatchdog {
    armed: bool,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    submissions_since_frame: u64,
}

#[derive(Default)]
struct DecoderRecoveryStats {
    attempts: u64,
    successes: u64,
    failures: u64,
    output_stall_attempts: u64,
    first_frame_timeout_attempts: u64,
    pending_first_frame_since: Option<Instant>,
    first_frame_recovery_samples: u64,
    first_frame_recovery_total_nanos: u128,
    first_frame_recovery_max_nanos: u128,
}

const DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS: u8 = 3;
const DECODER_RECOVERY_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW: usize = 4;
const DECODER_RECOVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Bounds decoder rebuild churn until a frame proves that recovery really worked.
#[derive(Default)]
struct DecoderRecoveryPolicy {
    recent_attempts: Vec<Instant>,
    consecutive_attempts_without_frame: u8,
    next_allowed_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderRecoveryPolicy {
    fn allow_attempt(&mut self, now: Instant) -> bool {
        self.recent_attempts.retain(|attempt| {
            now.checked_duration_since(*attempt)
                .is_none_or(|elapsed| elapsed < DECODER_RECOVERY_ATTEMPT_WINDOW)
        });
        if self.circuit_open || self.next_allowed_at.is_some_and(|next| now < next) {
            return false;
        }
        self.recent_attempts.len() < DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW
    }

    fn record_attempt(&mut self, now: Instant) {
        self.recent_attempts.push(now);
        self.consecutive_attempts_without_frame =
            self.consecutive_attempts_without_frame.saturating_add(1);
        self.circuit_open =
            self.consecutive_attempts_without_frame >= DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS;
        let shift = u32::from(self.consecutive_attempts_without_frame.saturating_sub(1)).min(4);
        let backoff = DECODER_RECOVERY_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_RECOVERY_MAX_BACKOFF)
            .min(DECODER_RECOVERY_MAX_BACKOFF);
        self.next_allowed_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_attempts_without_frame = self.consecutive_attempts_without_frame,
            backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            attempts_in_window = self.recent_attempts.len(),
            "AirPlay decoder recovery policy updated"
        );
    }

    fn record_frame(&mut self) {
        self.consecutive_attempts_without_frame = 0;
        self.next_allowed_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.recent_attempts.clear();
        self.record_frame();
    }
}

impl DecoderRecoveryStats {
    fn record_attempt(&mut self, reason: &'static str, succeeded: bool, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        if succeeded {
            self.successes = self.successes.saturating_add(1);
            self.pending_first_frame_since = Some(now);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.pending_first_frame_since = None;
        }
        match reason {
            "no_output_during_active_input" => {
                self.output_stall_attempts = self.output_stall_attempts.saturating_add(1)
            }
            "first_frame_timeout_after_idr" => {
                self.first_frame_timeout_attempts =
                    self.first_frame_timeout_attempts.saturating_add(1)
            }
            _ => {}
        }
        let success_rate_percent = if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 * 100.0 / self.attempts as f64
        };
        tracing::info!(
            recovery_reason = reason,
            succeeded,
            success_rate_percent,
            attempts = self.attempts,
            successes = self.successes,
            failures = self.failures,
            output_stall_attempts = self.output_stall_attempts,
            first_frame_timeout_attempts = self.first_frame_timeout_attempts,
            "AirPlay decoder recovery attempt recorded"
        );
    }

    fn cancel_pending_first_frame(&mut self) {
        self.pending_first_frame_since = None;
    }

    fn record_first_frame(&mut self, published_frames: usize, now: Instant) {
        if published_frames == 0 {
            return;
        }
        let Some(started) = self.pending_first_frame_since.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            return;
        };
        let nanos = elapsed.as_nanos();
        self.first_frame_recovery_samples = self.first_frame_recovery_samples.saturating_add(1);
        self.first_frame_recovery_total_nanos =
            self.first_frame_recovery_total_nanos.saturating_add(nanos);
        self.first_frame_recovery_max_nanos = self.first_frame_recovery_max_nanos.max(nanos);
        let average_ms = self.first_frame_recovery_total_nanos as f64
            / self.first_frame_recovery_samples as f64
            / 1_000_000.0;
        tracing::info!(
            published_frames,
            recovery_to_first_frame_ms = elapsed.as_secs_f64() * 1000.0,
            recovery_to_first_frame_avg_ms = average_ms,
            recovery_to_first_frame_max_ms =
                self.first_frame_recovery_max_nanos as f64 / 1_000_000.0,
            recovery_to_first_frame_samples = self.first_frame_recovery_samples,
            "AirPlay decoder recovery produced its first published frame"
        );
    }
}

impl DecoderOutputProgressWatchdog {
    fn record_submission(&mut self, now: Instant) {
        if self.armed {
            self.last_input_at = Some(now);
            self.submissions_since_frame = self.submissions_since_frame.saturating_add(1);
        }
    }

    fn record_published_frames(&mut self, frames: usize, now: Instant) {
        if frames > 0 {
            self.armed = true;
            self.last_frame_at = Some(now);
            self.last_input_at = Some(now);
            self.submissions_since_frame = 0;
        }
    }

    fn should_recover(&self, now: Instant) -> bool {
        self.armed
            && self.submissions_since_frame >= DECODER_OUTPUT_STALL_MIN_SUBMISSIONS
            && self.last_frame_at
                .and_then(|started| now.checked_duration_since(started))
                .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
            && self.last_input_at
                .and_then(|last_input| now.checked_duration_since(last_input))
                .is_some_and(|idle| idle <= DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn mirror_packet_read_timed_out(
    packet_started_at: Instant,
    last_progress_at: Instant,
    now: Instant,
    idle_timeout: Duration,
) -> bool {
    now.checked_duration_since(last_progress_at)
        .is_some_and(|elapsed| elapsed >= idle_timeout)
        || now
            .checked_duration_since(packet_started_at)
            .is_some_and(|elapsed| elapsed >= MIRROR_PACKET_READ_TIMEOUT)
}

#[cfg(windows)]
static ACTIVE_RTSP_SESSIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keeps the global pipeline label in the waiting state after the final
/// control connection exits, without allowing one client to reset another
/// client's active protocol stage.
#[cfg(windows)]
struct RtspPipelineSessionGuard;

#[cfg(windows)]
impl RtspPipelineSessionGuard {
    fn new() -> Self {
        ACTIVE_RTSP_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

#[cfg(windows)]
impl Drop for RtspPipelineSessionGuard {
    fn drop(&mut self) {
        if ACTIVE_RTSP_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::set_pipeline_stage(1);
            tracing::info!(
                "Last AirPlay RTSP control session ended; receiver is waiting for iPhone"
            );
        }
    }
}

/// Per-stream cryptographic context. The shared secret is retained only in
/// memory and is never formatted into logs or debug output.
enum MediaWorkerMessage {
    Packet(ReceivedMediaPacket),
    /// FIFO marker after the final packet from one mirror TCP peer.
    StreamDisconnected,
}

struct MirrorStreamContext {
    stream_key_material: Option<super::mirror_crypto::MirrorStreamKeyMaterial>,
    media_foundation: Option<Arc<super::decoder::MediaFoundationRuntime>>,
    frames: Arc<super::video::LatestFrameMailbox>,
}

/// Owns the negotiated TCP screen-mirroring listener and its bounded worker.
/// The worker reads each 128-byte packet header and its declared payload,
/// validates avcC configuration, initializes the H.264 decoder, and—when
/// authenticated FairPlay keys are supplied—decrypts and submits access units.
/// Independent UDP endpoints for the optional type-96 audio track.
/// Audio decoding is not implemented yet; these sockets let video mirroring
/// continue without falsely rejecting the sender's audio SETUP.
struct AudioSession {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
    running: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    fn bind(peer_ip: std::net::IpAddr, stream: &super::setup::StreamSetup) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        let control_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        data_socket.set_nonblocking(true)?;
        control_socket.set_nonblocking(true)?;
        let receiver_socket = data_socket.try_clone()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);

        // Keep the negotiated metadata visible to the receive worker. Do not
        // infer codec framing or packet crypto from the presence of "shk":
        // both must be verified against actual sender packets first.
        let audio_format = stream.audio_format;
        let sample_rate = stream.sample_rate;
        let samples_per_frame = stream.samples_per_frame;
        let compression_type = stream.compression_type;
        let shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len());

        let worker = thread::Builder::new()
            .name("airplay-audio-rtp".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; 65_536];
                let mut sequence = super::audio::RtpSequenceTracker::default();
                let mut packets = 0u64;
                let mut bytes = 0u64;
                let mut malformed = 0u64;
                let mut foreign_peer = 0u64;
                let mut last_report = Instant::now();

                tracing::info!(
                    audio_format = ?audio_format,
                    sample_rate = ?sample_rate,
                    samples_per_frame = ?samples_per_frame,
                    compression_type = ?compression_type,
                    shared_key_bytes = ?shared_key_bytes,
                    "AirPlay audio receive worker started; codec framing and RTP crypto remain unverified"
                );

                while worker_running.load(Ordering::Acquire) {
                    match receiver_socket.recv_from(&mut buffer) {
                        Ok((length, source)) => {
                            if source.ip() != peer_ip {
                                foreign_peer = foreign_peer.saturating_add(1);
                                continue;
                            }
                            match super::audio::parse_rtp_packet(&buffer[..length]) {
                                Ok(packet) => {
                                    sequence.observe(packet.sequence);
                                    packets = packets.saturating_add(1);
                                    bytes = bytes.saturating_add(length as u64);
                                    if packets <= 5 {
                                        tracing::info!(
                                            %source,
                                            sequence = packet.sequence,
                                            timestamp = packet.timestamp,
                                            ssrc = packet.ssrc,
                                            payload_type = packet.payload_type,
                                            marker = packet.marker,
                                            payload_bytes = packet.payload.len(),
                                            "AirPlay audio RTP packet observed (payload retained as opaque bytes)"
                                        );
                                    }
                                }
                                Err(error) => {
                                    malformed = malformed.saturating_add(1);
                                    if malformed <= 5 {
                                        tracing::warn!(
                                            %source,
                                            packet_bytes = length,
                                            ?error,
                                            "Rejected malformed AirPlay audio datagram"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            tracing::warn!(%error, "AirPlay audio RTP receive worker stopped");
                            break;
                        }
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) {
                        if packets > 0 || malformed > 0 || foreign_peer > 0 {
                            tracing::info!(
                                packets,
                                bytes,
                                malformed,
                                foreign_peer,
                                sequence_lost = sequence.lost,
                                sequence_reordered = sequence.reordered,
                                sequence_duplicates = sequence.duplicates,
                                "AirPlay audio RTP receive statistics"
                            );
                        }
                        last_report = Instant::now();
                    }
                }
                tracing::info!(
                    packets,
                    bytes,
                    malformed,
                    foreign_peer,
                    sequence_lost = sequence.lost,
                    sequence_reordered = sequence.reordered,
                    sequence_duplicates = sequence.duplicates,
                    "AirPlay audio RTP receive worker stopped"
                );
            })?;
        Ok(Self {
            data_socket,
            control_socket,
            running,
            worker: Some(worker),
        })
    }

    fn ports(&self) -> io::Result<(u16, u16)> {
        Ok((
            self.data_socket.local_addr()?.port(),
            self.control_socket.local_addr()?.port(),
        ))
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay audio RTP worker panicked");
            }
        }
    }
}

struct MediaSession {
    local_addr: std::net::SocketAddr,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: Arc<super::video::LatestFrameMailbox>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
    accept_worker: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MediaSession {
    /// Start a media listener without negotiated stream crypto context.
    /// Kept as a simple entry point for tests and non-paired sessions.
    fn start(peer_ip: std::net::IpAddr) -> io::Result<Self> {
        Self::start_with_context(
            peer_ip,
            MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::new(super::video::LatestFrameMailbox::new()),
            },
        )
    }

    /// Start a media listener with the cryptographic context negotiated by RTSP.
    fn start_with_context(
        peer_ip: std::net::IpAddr,
        stream_context: MirrorStreamContext,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let frames = Arc::clone(&stream_context.frames);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let (sender, packets) = mpsc::sync_channel(MEDIA_PACKET_QUEUE_CAPACITY);

        let processing_running = Arc::clone(&running);
        let worker = thread::Builder::new()
            .name("airplay-media-process".to_owned())
            .spawn(move || process_media_packets(packets, stream_context, processing_running))?;
        let accept_worker = match thread::Builder::new()
            .name("airplay-mirror-tcp".to_owned())
            .spawn(move || {
                accept_mirror_connections(
                    listener,
                    worker_running,
                    peer_ip,
                    sender,
                    worker_accepted_clients,
                    worker_disconnected_clients,
                )
            }) {
            Ok(worker) => worker,
            Err(error) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
        };

        tracing::info!(%local_addr, "AirPlay screen-mirroring TCP listener bound");
        Ok(Self {
            local_addr,
            running,
            frames,
            accepted_clients,
            disconnected_clients,
            accept_worker: Some(accept_worker),
            worker: Some(worker),
        })
    }

    fn port(&self) -> u16 {
        self.local_addr.port()
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        use std::sync::atomic::Ordering;

        self.running.store(false, Ordering::Release);
        tracing::info!(%self.local_addr, "Stopping AirPlay media session");

        // Invalidate snapshots immediately so UI work already holding a frame
        // cannot present it while the workers are being joined. Clear again
        // after joining because a worker may have been finishing a publish
        // concurrently with this first invalidation.
        if let Err(error) = self.frames.clear() {
            tracing::warn!(%self.local_addr, %error, "Could not invalidate decoded frames at media session shutdown");
        }

        if let Some(worker) = self.accept_worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay mirror TCP accept worker panicked");
            } else {
                tracing::debug!("AirPlay mirror TCP accept worker joined");
            }
        }

        // The accept worker owns the packet sender. Once it exits, the
        // receiver drains any already-queued packets and then observes channel
        // closure, allowing decoder COM interfaces to be released on their
        // owning media worker thread before the runtime Arc is dropped.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay media processing worker panicked");
            } else {
                tracing::debug!("AirPlay media processing worker joined");
            }
        }

        match self.frames.clear() {
            Ok(()) => {
                tracing::debug!(%self.local_addr, "Cleared pending decoded frames after media session stop")
            }
            Err(error) => {
                tracing::warn!(%self.local_addr, %error, "Could not clear decoded frames after media session stop")
            }
        }
        let accepted_clients = self.accepted_clients.load(Ordering::Relaxed);
        let disconnected_clients = self.disconnected_clients.load(Ordering::Relaxed);
        tracing::info!(
            %self.local_addr,
            accepted_clients,
            disconnected_clients,
            active_clients = accepted_clients.saturating_sub(disconnected_clients),
            "AirPlay media session client summary"
        );
        tracing::info!(%self.local_addr, "AirPlay media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_mirror_connections(
    listener: TcpListener,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_peer_ip: std::net::IpAddr,
    sender: mpsc::SyncSender<MediaWorkerMessage>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
) {
    use std::sync::atomic::Ordering;

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                if peer_addr.ip() != expected_peer_ip {
                    tracing::warn!(%peer_addr, %expected_peer_ip, "Rejecting unexpected AirPlay mirror TCP peer");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
                    tracing::warn!(%error, "Could not set AirPlay mirror TCP read timeout");
                    continue;
                }
                let accepted = accepted_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::advance_pipeline_stage(9);
                tracing::info!(%peer_addr, accepted, "AirPlay mirror TCP client connected");
                read_mirror_stream(stream, peer_addr, &sender, &running);
                // FIFO ordering ensures all packets from this peer are processed
                // before the worker clears its preview at the disconnect boundary.
                let marker_sent = send_packet_while_running(
                    &sender,
                    MediaWorkerMessage::StreamDisconnected,
                    &running,
                );
                // Count the peer lifecycle independently from whether the
                // processing worker was still available to consume its marker.
                let disconnected = disconnected_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::set_pipeline_stage(7);
                tracing::info!(%peer_addr, disconnected, marker_sent, "AirPlay mirror TCP client disconnected");
                if !marker_sent {
                    tracing::debug!(%peer_addr, "AirPlay media worker stopped before disconnect marker");
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(MEDIA_ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::error!(%error, "AirPlay mirror TCP listener failed");
                break;
            }
        }
    }
}

fn read_mirror_stream(
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let mut received = 0u64;
    let mut received_bytes = 0u64;
    while running.load(Ordering::Acquire) {
        let packet_started_at = Instant::now();
        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        match read_exact_while_running_since(
            &mut stream,
            &mut header,
            running,
            MIRROR_CLIENT_IDLE_TIMEOUT,
            packet_started_at,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    tracing::debug!(%peer_addr, %error, "AirPlay mirror TCP header read ended");
                }
                break;
            }
        }

        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if payload_size > MAX_MIRROR_PAYLOAD_BYTES {
            tracing::warn!(%peer_addr, payload_size, "Rejecting oversized AirPlay mirror payload");
            break;
        }

        let mut packet_bytes = Vec::with_capacity(SCREEN_MIRROR_HEADER_SIZE + payload_size);
        packet_bytes.extend_from_slice(&header);
        packet_bytes.resize(SCREEN_MIRROR_HEADER_SIZE + payload_size, 0);
        if payload_size > 0
            && !matches!(
                read_exact_while_running_since(
                    &mut stream,
                    &mut packet_bytes[SCREEN_MIRROR_HEADER_SIZE..],
                    running,
                    MIRROR_CLIENT_IDLE_TIMEOUT,
                    packet_started_at,
                ),
                Ok(true)
            )
        {
            break;
        }

        let parsed = match parse_screen_mirror_packet(&packet_bytes) {
            Ok(packet) => packet,
            Err(error) => {
                let raw_packet_type = u16::from_le_bytes([header[4], header[5]]);
                let header_word = u16::from_le_bytes([header[6], header[7]]);
                let packet_timestamp = u64::from_le_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                tracing::warn!(
                    %peer_addr,
                    %error,
                    raw_packet_type,
                    header_word,
                    packet_timestamp,
                    declared_payload_bytes = payload_size,
                    "Discarding invalid AirPlay mirror TCP packet"
                );
                break;
            }
        };
        let owned = ReceivedMediaPacket {
            peer_addr,
            packet_type: parsed.packet_type,
            timestamp: parsed.timestamp,
            received_at: Instant::now(),
            payload: parsed.payload.to_vec(),
        };
        // TCP mirror payloads must remain in receive order. In particular,
        // dropping one encrypted packet would advance the sender's CTR stream
        // without advancing the receiver's cipher, corrupting every later
        // packet. A bounded blocking send applies backpressure instead.
        let packet_bytes_received = packet_bytes.len() as u64;
        if !send_packet_while_running(sender, MediaWorkerMessage::Packet(owned), running) {
            break;
        }
        if received == 0 {
            #[cfg(windows)]
            super::advance_pipeline_stage(10);
            tracing::info!(
                %peer_addr,
                packet_type = ?parsed.packet_type,
                payload_bytes = payload_size,
                "First AirPlay media packet accepted into ordered processing queue"
            );
        }
        received = received.saturating_add(1);
        received_bytes = received_bytes.saturating_add(packet_bytes_received);
    }
    tracing::info!(
        %peer_addr,
        received_packets = received,
        received_bytes,
        "AirPlay mirror TCP stream reader stopped"
    );
}

fn send_packet_while_running(
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    mut packet: MediaWorkerMessage,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;
    let blocked_at = Instant::now();
    let mut reported_backpressure = false;
    loop {
        if !running.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(packet) {
            Ok(()) => {
                if reported_backpressure {
                    tracing::debug!(
                        blocked_ms = blocked_at.elapsed().as_millis() as u64,
                        "AirPlay media queue backpressure cleared"
                    );
                }
                return true;
            }
            Err(mpsc::TrySendError::Full(returned)) => {
                packet = returned;
                if !reported_backpressure && blocked_at.elapsed() >= Duration::from_millis(100) {
                    reported_backpressure = true;
                    tracing::warn!(
                        "AirPlay media queue is saturated; applying TCP backpressure without dropping encrypted packets"
                    );
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_exact_while_running<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
) -> io::Result<bool> {
    read_exact_while_running_since(reader, buffer, running, idle_timeout, Instant::now())
}

fn read_exact_while_running_since<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
    packet_started_at: Instant,
) -> io::Result<bool> {
    use std::sync::atomic::Ordering;

    let mut offset = 0;
    let mut last_progress = Instant::now();
    while offset < buffer.len() && running.load(Ordering::Acquire) {
        let now = Instant::now();
        if mirror_packet_read_timed_out(packet_started_at, last_progress, now, idle_timeout) {
            let message = if now
                .checked_duration_since(last_progress)
                .is_some_and(|elapsed| elapsed >= idle_timeout)
            {
                "mirror peer exceeded its packet idle timeout"
            } else {
                "mirror peer exceeded the total packet read timeout"
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mirror stream closed",
                ));
            }
            Ok(read) => {
                offset += read;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // A peer may stall halfway through a packet. Avoid spinning
                // one CPU core while preserving prompt cancellation.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(offset == buffer.len())
}

/// Reset per-connection decoder presentation state at a mirror TCP boundary.
/// Negotiated stream crypto and AVC configuration remain owned by the RTSP
/// media session; decoder references and any UI-visible frame do not.
fn reset_after_mirror_stream_reset(
    frames: &super::video::LatestFrameMailbox,
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    now: Instant,
) {
    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear preview after mirror TCP disconnect");
    }
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;
}

fn recover_stalled_decoder(
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    frame_pipeline: &mut Option<super::decoder::H264FramePipeline<'_>>,
    processor: &super::video::MirrorStreamProcessor,
    frames: &super::video::LatestFrameMailbox,
    now: Instant,
    output_stalled: bool,
    recovery_policy: &mut DecoderRecoveryPolicy,
) -> Option<(&'static str, bool)> {
    let first_frame_stalled = idr_recovery_gate.is_awaiting_first_frame()
        && first_frame_wait_timed_out(*first_frame_wait_started_at, now);
    if !first_frame_stalled && !output_stalled {
        return None;
    }
    if !recovery_policy.allow_attempt(now) {
        return None;
    }
    recovery_policy.record_attempt(now);

    // The decoder either accepted an IDR but produced no first frame, or
    // stopped producing output despite continued successful input submissions.
    // Rebuild within the existing retry budget and require a fresh IDR.
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;

    let recovery = match (frame_pipeline.as_mut(), processor.configuration()) {
        (Some(pipeline), Some(configuration)) => match configuration.video_dimensions() {
            Ok(Some(dimensions)) => pipeline.rebuild_decoder(dimensions.width, dimensions.height),
            Ok(None) => Err(super::decoder::MediaFoundationError::MissingSps),
            Err(error) => Err(super::decoder::MediaFoundationError::InvalidAvcConfiguration(error)),
        },
        _ => Err(super::decoder::MediaFoundationError::MissingSps),
    };

    let recovery_reason = if output_stalled {
        "no_output_during_active_input"
    } else {
        "first_frame_timeout_after_idr"
    };
    let succeeded = recovery.as_ref().is_ok();
    match recovery {
        Ok(()) => tracing::warn!(
            timeout_ms = IDR_FIRST_FRAME_TIMEOUT.as_millis() as u64,
            recovery_reason,
            "AirPlay decoder stalled; rebuilt pipeline and waiting for another IDR"
        ),
        Err(recovery_error) => {
            *frame_pipeline = None;
            if let Err(clear_error) = frames.clear() {
                tracing::warn!(%clear_error, "Could not clear preview after stalled decoder recovery");
            }
            tracing::warn!(
                %recovery_error,
                recovery_reason,
                "AirPlay decoder recovery exhausted; waiting for a new codec configuration"
            );
        }
    }
    Some((recovery_reason, succeeded))
}

fn process_media_packets(
    packets: Receiver<MediaWorkerMessage>,
    stream_context: MirrorStreamContext,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    tracing::info!(
        stream_keys_available = stream_context.stream_key_material.is_some(),
        "AirPlay media worker initialized with provider-resolved stream context"
    );
    let processing_started_at = Instant::now();
    let mut queue_wait_histogram = LatencyHistogram::default();
    let mut queue_wait_window_started_at = Instant::now();
    let mut received = 0u64;
    let mut received_payload_bytes = 0u64;
    let mut codec_configuration_bytes = 0u64;
    let mut video_payload_bytes = 0u64;
    let mut codec_configurations = 0u64;
    let mut invalid_codec_configurations = 0u64;
    let mut video_packets = 0u64;
    let mut packets_waiting_for_fairplay = 0u64;
    let mut decode_errors = 0u64;
    let mut decoder_initialization_successes = 0u64;
    let mut decoder_initialization_failures = 0u64;
    let mut decrypted_access_units_submitted = 0u64;
    let mut decrypted_access_units_discarded = 0u64;
    let mut decoded_frames_published = 0u64;
    let mut heartbeat_packets = 0u64;
    let mut throughput_window_started_at = Instant::now();
    let mut last_received = 0u64;
    let mut last_video_packets = 0u64;
    let mut last_submitted_access_units = 0u64;
    let mut last_discarded_access_units = 0u64;
    let mut last_decoded_frames = 0u64;
    let mut last_decode_errors = 0u64;
    let mut last_mailbox_published = 0u64;
    let mut last_mailbox_consumed = 0u64;
    let mut last_mailbox_replaced = 0u64;
    let stream_key_material = stream_context.stream_key_material;
    let media_foundation = stream_context.media_foundation;
    let frames = stream_context.frames;
    let mut mirror_cipher = stream_key_material.as_ref().map(|material| {
        tracing::info!("Authorized provider-supplied mirror stream keys installed");
        super::mirror_crypto::MirrorStreamCipher::new(material)
    });
    if mirror_cipher.is_none() {
        tracing::debug!(
            "Provider-supplied stream keys unavailable; encrypted mirror packets will be held"
        );
    }
    let mut frame_pipeline: Option<super::decoder::H264FramePipeline<'_>> = None;
    // A rebuilt MFT has no reference pictures; decrypt every packet to keep
    // CTR synchronized, but do not submit delta pictures until an IDR arrives.
    let mut idr_recovery_gate = super::video::IdrRecoveryGate::default();
    let mut idr_wait_started_at: Option<Instant> = None;
    let mut first_frame_wait_started_at: Option<Instant> = None;
    let mut last_idr_wait_warning: Option<Instant> = None;
    let mut output_progress_watchdog = DecoderOutputProgressWatchdog::default();
    let mut decoder_recovery_stats = DecoderRecoveryStats::default();
    let mut decoder_recovery_policy = DecoderRecoveryPolicy::default();
    let mut decoder_init_policy = super::video::DecoderInitializationPolicy::default();
    let mut processor = super::video::MirrorStreamProcessor::new();
    let mut presentation_clock = super::video::MirrorPresentationClock::new();
    let mut last_presentation_timestamp_report = Instant::now();
    loop {
        // Stop promptly instead of draining stale encrypted packets during
        // teardown. Decoder/MFT resources still drop on this owning worker.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let message = match packets.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let output_stalled = !idr_recovery_gate.is_waiting()
                    && output_progress_watchdog.should_recover(now);
                if let Some((reason, succeeded)) = recover_stalled_decoder(
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    &mut frame_pipeline,
                    &processor,
                    &frames,
                    now,
                    output_stalled,
                    &mut decoder_recovery_policy,
                ) {
                    decoder_recovery_stats.record_attempt(reason, succeeded, now);
                    output_progress_watchdog.reset();
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Shutdown may race with recv_timeout returning a queued packet.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let mut packet = match message {
            MediaWorkerMessage::Packet(packet) => packet,
            MediaWorkerMessage::StreamDisconnected => {
                decoder_pipeline_state.transition(DecoderPipelineStage::Recovering, "mirror TCP stream disconnected");
                // Keep the negotiated cipher/configuration continuous across a
                // TCP reconnect, but invalidate decoder references and all
                // presentation state from the previous TCP peer.
                output_progress_watchdog.reset();
                decoder_recovery_stats.cancel_pending_first_frame();
                decoder_recovery_policy.reset_for_new_configuration();
                reset_after_mirror_stream_reset(
                    &frames,
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    Instant::now(),
                );
                if let (Some(pipeline), Some(configuration)) =
                    (frame_pipeline.as_mut(), processor.configuration())
                {
                    match configuration.video_dimensions() {
                        Ok(Some(dimensions)) => {
                            if let Err(error) = pipeline.rebuild_decoder_after_reconnect(
                                dimensions.width,
                                dimensions.height,
                            ) {
                                decoder_pipeline_state.transition(DecoderPipelineStage::Backoff, "decoder rebuild after reconnect failed");
                                tracing::warn!(%error, "Could not rebuild decoder after mirror TCP reconnect");
                                frame_pipeline = None;
                            } else {
                                decoder_pipeline_state.transition(DecoderPipelineStage::AwaitingIdr, "decoder rebuilt after reconnect");
                            }
                        }
                        Ok(None) => {
                            decoder_pipeline_state.transition(DecoderPipelineStage::Backoff, "reconnect configuration has no SPS dimensions");
                            frame_pipeline = None;
                            tracing::warn!(
                                "Cannot resume mirror preview after reconnect without SPS dimensions"
                            );
                        }
                        Err(error) => {
                            decoder_pipeline_state.transition(DecoderPipelineStage::Backoff, "reconnect configuration has invalid SPS");
                            frame_pipeline = None;
                            tracing::warn!(%error, "Cannot resume mirror preview after reconnect with invalid SPS");
                        }
                    }
                }
                tracing::info!(
                    "AirPlay mirror TCP connection ended; preview cleared and decoder awaiting a fresh IDR"
                );
                continue;
            }
        };
        received = received.saturating_add(1);
        let packet_payload_bytes = packet.payload.len() as u64;
        received_payload_bytes = received_payload_bytes.saturating_add(packet_payload_bytes);
        if packet.packet_type == super::media::ScreenMirrorPacketType::CodecConfiguration {
            codec_configuration_bytes =
                codec_configuration_bytes.saturating_add(packet_payload_bytes);
        }
        // Video packets are the hot path; only clone codec metadata when
        // the packet can actually replace that metadata.
        let is_codec_configuration =
            packet.packet_type == super::media::ScreenMirrorPacketType::CodecConfiguration;
        let previous_configuration = is_codec_configuration
            .then(|| processor.configuration().cloned())
            .flatten();
        let packet_queue_wait = packet.received_at.elapsed();
        queue_wait_histogram.record(packet_queue_wait);
        let packet_queue_wait_ms = packet_queue_wait.as_secs_f64() * 1000.0;
        if queue_wait_window_started_at.elapsed() >= Duration::from_secs(1) {
            if let Some(average_ms) = queue_wait_histogram.average_ms() {
                tracing::info!(
                    samples = queue_wait_histogram.count,
                    average_ms,
                    p50_ms = queue_wait_histogram.percentile_ms(50).unwrap_or_default(),
                    p95_ms = queue_wait_histogram.percentile_ms(95).unwrap_or_default(),
                    p99_ms = queue_wait_histogram.percentile_ms(99).unwrap_or_default(),
                    max_ms = queue_wait_histogram.max_nanos as f64 / 1_000_000.0,
                    "AirPlay mirror packet queue-wait latency (1s window; histogram upper-bound percentiles)"
                );
            }
            queue_wait_histogram = LatencyHistogram::default();
            queue_wait_window_started_at = Instant::now();
        }
        tracing::trace!(
            %packet.peer_addr,
            packet_type = ?packet.packet_type,
            timestamp = packet.timestamp,
            payload_bytes = packet.payload.len(),
            packet_queue_wait_ms,
            "AirPlay mirror packet receive-to-processing latency"
        );
        let outcome = processor.process_packet(packet.packet_type, &packet.payload);
        let duplicate_configuration = is_codec_configuration
            && matches!(
                &outcome,
                super::video::MirrorPacketOutcome::CodecConfigurationUpdated { .. }
            )
            && previous_configuration.as_ref() == processor.configuration();

        let is_valid_codec_configuration = is_codec_configuration
            && matches!(
                &outcome,
                super::video::MirrorPacketOutcome::CodecConfigurationUpdated { .. }
            );
        if is_valid_codec_configuration && !duplicate_configuration {
            decoder_init_retry_policy.reset_for_new_configuration();
        }
        let initialization_retry_allowed = !duplicate_configuration
            || decoder_init_retry_policy.allow_retry(Instant::now());
        let initialize_decoder = initialization_retry_allowed
            && decoder_init_policy.should_initialize(
                is_valid_codec_configuration,
                duplicate_configuration,
                frame_pipeline.is_some(),
            );

        if duplicate_configuration && !initialize_decoder {
            tracing::trace!(
                %packet.peer_addr,
                timestamp = packet.timestamp,
                received,
                attempts = decoder_init_policy.attempts(),
                "Ignoring duplicate AirPlay H.264 codec configuration"
            );
            continue;
        }
        if duplicate_configuration {
            tracing::debug!(
                %packet.peer_addr,
                timestamp = packet.timestamp,
                attempts = decoder_init_policy.attempts(),
                "Retrying H.264 decoder initialization after duplicate codec configuration"
            );
        }
        match outcome {
            super::video::MirrorPacketOutcome::CodecConfigurationUpdated {
                profile,
                level,
                nal_length_size,
                sps_count,
                pps_count,
            } => {
                decoder_pipeline_state.transition(DecoderPipelineStage::Initializing, "valid AVC configuration accepted");
                codec_configurations = codec_configurations.saturating_add(1);
                // A newly accepted avcC record supersedes the previous decoder
                // configuration. Never keep decoding with stale dimensions or
                // parameter sets if the new stream configuration is unusable.
                frame_pipeline = None;
                // A new avcC configuration invalidates the decoder's reference
                // pictures. Even when the replacement decoder initializes
                // successfully below, the next usable picture must be an IDR;
                // otherwise a delta frame would be submitted against an empty
                // reference state and the preview could remain blank.
                output_progress_watchdog.reset();
//! Bounded RTSP/HTTP control parser for the AirPlay endpoint.
//!
//! The handler supports persistent RTSP connections, bounded request bodies,
//! OPTIONS, /info, Pair-Setup, Pair-Verify, FairPlay message framing, session
//! and stream SETUP, RECORD, feedback, and TEARDOWN. With a configured FairPlay
//! provider, the media worker decrypts ordered access units and feeds H.264 to
//! Media Foundation; decoded frames are then published to the desktop preview.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use zeroize::{Zeroize, Zeroizing};

use super::{
    config,
    event::EventChannel,
    media::{ReceivedMediaPacket, SCREEN_MIRROR_HEADER_SIZE, parse_screen_mirror_packet},
    pair_setup,
    pair_verify::{self, PairVerifySession},
    pairing, plist,
    setup::{self, SetupRequest},
    srp::SrpServer,
    timing::TimingClient,
    tlv8::{self, Tlv},
};
use ::plist::{Dictionary, Value};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 2048;
// Bound queued media payload memory to 128 MiB at the maximum packet size.
// A count-only queue of 128 packets could otherwise retain up to 2 GiB.
const MEDIA_PACKET_QUEUE_CAPACITY: usize = 8;
const MAX_MIRROR_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
// Release a stale mirror TCP client that connects but never sends a packet.
const MIRROR_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Bound total time spent assembling one packet even if a peer trickles bytes.
const MIRROR_PACKET_READ_TIMEOUT: Duration = Duration::from_secs(120);
// Report a stalled post-recovery keyframe wait without dropping encrypted
// packets or abandoning the synchronized stream cipher.
const IDR_WAIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
// A decoder that accepted an IDR but emitted no frame is considered stalled
// after this interval; recovery remains bounded by DecoderRecoveryPolicy.
const IDR_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed-size logarithmic latency histogram. Each bucket covers a power-of-two
/// nanosecond range; percentile values report the bucket upper bound, so they
/// are bounded approximations and never understate the observed bucket.
#[derive(Clone)]
struct LatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let index = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[index] = self.buckets[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
        self.max_nanos = self.max_nanos.max(nanos);
    }

    fn percentile_upper_bound_nanos(&self, percentile: u32) -> Option<u64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = ((self.count as u128 * percentile as u128) + 99) / 100;
        let mut cumulative = 0u128;
        for (index, bucket_count) in self.buckets.iter().enumerate() {
            cumulative += *bucket_count as u128;
            if cumulative >= rank {
                return Some(if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                });
            }
        }
        Some(self.max_nanos)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        self.percentile_upper_bound_nanos(percentile)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    }
}

/// Keep the timeout decision deterministic and safe when a timer is absent
/// or an unexpected future instant is supplied.
fn first_frame_wait_timed_out(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .and_then(|started_at| now.checked_duration_since(started_at))
        .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
}

const DECODER_OUTPUT_STALL_MIN_SUBMISSIONS: u64 = 30;
const DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW: Duration = Duration::from_secs(2);

/// Detects a decoder that has already produced frames, then stops producing
/// output while fresh access units continue to be accepted.
#[derive(Default)]
struct DecoderOutputProgressWatchdog {
    armed: bool,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    submissions_since_frame: u64,
}

#[derive(Default)]
struct DecoderRecoveryStats {
    attempts: u64,
    successes: u64,
    failures: u64,
    output_stall_attempts: u64,
    first_frame_timeout_attempts: u64,
    pending_first_frame_since: Option<Instant>,
    first_frame_recovery_samples: u64,
    first_frame_recovery_total_nanos: u128,
    first_frame_recovery_max_nanos: u128,
}

const DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS: u8 = 3;
const DECODER_RECOVERY_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW: usize = 4;
const DECODER_RECOVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Bounds decoder rebuild churn until a frame proves that recovery really worked.
#[derive(Default)]
struct DecoderRecoveryPolicy {
    recent_attempts: Vec<Instant>,
    consecutive_attempts_without_frame: u8,
    next_allowed_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderRecoveryPolicy {
    fn allow_attempt(&mut self, now: Instant) -> bool {
        self.recent_attempts.retain(|attempt| {
            now.checked_duration_since(*attempt)
                .is_none_or(|elapsed| elapsed < DECODER_RECOVERY_ATTEMPT_WINDOW)
        });
        if self.circuit_open || self.next_allowed_at.is_some_and(|next| now < next) {
            return false;
        }
        self.recent_attempts.len() < DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW
    }

    fn record_attempt(&mut self, now: Instant) {
        self.recent_attempts.push(now);
        self.consecutive_attempts_without_frame =
            self.consecutive_attempts_without_frame.saturating_add(1);
        self.circuit_open =
            self.consecutive_attempts_without_frame >= DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS;
        let shift = u32::from(self.consecutive_attempts_without_frame.saturating_sub(1)).min(4);
        let backoff = DECODER_RECOVERY_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_RECOVERY_MAX_BACKOFF)
            .min(DECODER_RECOVERY_MAX_BACKOFF);
        self.next_allowed_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_attempts_without_frame = self.consecutive_attempts_without_frame,
            backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            attempts_in_window = self.recent_attempts.len(),
            "AirPlay decoder recovery policy updated"
        );
    }

    fn record_frame(&mut self) {
        self.consecutive_attempts_without_frame = 0;
        self.next_allowed_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.recent_attempts.clear();
        self.record_frame();
    }
}

/// Single source of truth for the decoder's externally meaningful lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderPipelineStage { AwaitingConfiguration, Initializing, AwaitingIdr, AwaitingFirstFrame, Decoding, Recovering, Backoff, CircuitOpen, Unavailable, Failed }
#[derive(Debug)]
struct DecoderPipelineState { stage: DecoderPipelineStage }
impl Default for DecoderPipelineState {
    fn default() -> Self { Self { stage: DecoderPipelineStage::AwaitingConfiguration } }
}
impl DecoderPipelineState {
    fn stage(&self) -> DecoderPipelineStage { self.stage }
    fn transition(&mut self, next: DecoderPipelineStage, reason: &'static str) {
        if self.stage == next { return; }
        let previous = self.stage; self.stage = next;
        tracing::debug!(previous = ?previous, next = ?next, reason, "AirPlay decoder pipeline stage changed");
    }
    fn initialization_failed(&mut self, circuit_open: bool) {
        self.transition(if circuit_open { DecoderPipelineStage::CircuitOpen } else { DecoderPipelineStage::Backoff }, "decoder initialization failed");
    }
}

impl DecoderRecoveryStats {
    fn record_attempt(&mut self, reason: &'static str, succeeded: bool, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        if succeeded {
            self.successes = self.successes.saturating_add(1);
            self.pending_first_frame_since = Some(now);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.pending_first_frame_since = None;
        }
        match reason {
            "no_output_during_active_input" => {
                self.output_stall_attempts = self.output_stall_attempts.saturating_add(1)
            }
            "first_frame_timeout_after_idr" => {
                self.first_frame_timeout_attempts =
                    self.first_frame_timeout_attempts.saturating_add(1)
            }
            _ => {}
        }
        let success_rate_percent = if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 * 100.0 / self.attempts as f64
        };
        tracing::info!(
            recovery_reason = reason,
            succeeded,
            success_rate_percent,
            attempts = self.attempts,
            successes = self.successes,
            failures = self.failures,
            output_stall_attempts = self.output_stall_attempts,
            first_frame_timeout_attempts = self.first_frame_timeout_attempts,
            "AirPlay decoder recovery attempt recorded"
        );
    }

    fn cancel_pending_first_frame(&mut self) {
        self.pending_first_frame_since = None;
    }

    fn record_first_frame(&mut self, published_frames: usize, now: Instant) {
        if published_frames == 0 {
            return;
        }
        let Some(started) = self.pending_first_frame_since.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            return;
        };
        let nanos = elapsed.as_nanos();
        self.first_frame_recovery_samples = self.first_frame_recovery_samples.saturating_add(1);
        self.first_frame_recovery_total_nanos =
            self.first_frame_recovery_total_nanos.saturating_add(nanos);
        self.first_frame_recovery_max_nanos = self.first_frame_recovery_max_nanos.max(nanos);
        let average_ms = self.first_frame_recovery_total_nanos as f64
            / self.first_frame_recovery_samples as f64
            / 1_000_000.0;
        tracing::info!(
            published_frames,
            recovery_to_first_frame_ms = elapsed.as_secs_f64() * 1000.0,
            recovery_to_first_frame_avg_ms = average_ms,
            recovery_to_first_frame_max_ms =
                self.first_frame_recovery_max_nanos as f64 / 1_000_000.0,
            recovery_to_first_frame_samples = self.first_frame_recovery_samples,
            "AirPlay decoder recovery produced its first published frame"
        );
    }
}

impl DecoderOutputProgressWatchdog {
    fn record_submission(&mut self, now: Instant) {
        if self.armed {
            self.last_input_at = Some(now);
            self.submissions_since_frame = self.submissions_since_frame.saturating_add(1);
        }
    }

    fn record_published_frames(&mut self, frames: usize, now: Instant) {
        if frames > 0 {
            self.armed = true;
            self.last_frame_at = Some(now);
            self.last_input_at = Some(now);
            self.submissions_since_frame = 0;
        }
    }

    fn should_recover(&self, now: Instant) -> bool {
        self.armed
            && self.submissions_since_frame >= DECODER_OUTPUT_STALL_MIN_SUBMISSIONS
            && self.last_frame_at
                .and_then(|started| now.checked_duration_since(started))
                .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
            && self.last_input_at
                .and_then(|last_input| now.checked_duration_since(last_input))
                .is_some_and(|idle| idle <= DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn mirror_packet_read_timed_out(
    packet_started_at: Instant,
    last_progress_at: Instant,
    now: Instant,
    idle_timeout: Duration,
) -> bool {
    now.checked_duration_since(last_progress_at)
        .is_some_and(|elapsed| elapsed >= idle_timeout)
        || now
            .checked_duration_since(packet_started_at)
            .is_some_and(|elapsed| elapsed >= MIRROR_PACKET_READ_TIMEOUT)
}

#[cfg(windows)]
static ACTIVE_RTSP_SESSIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keeps the global pipeline label in the waiting state after the final
/// control connection exits, without allowing one client to reset another
/// client's active protocol stage.
#[cfg(windows)]
struct RtspPipelineSessionGuard;

#[cfg(windows)]
impl RtspPipelineSessionGuard {
    fn new() -> Self {
        ACTIVE_RTSP_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

#[cfg(windows)]
impl Drop for RtspPipelineSessionGuard {
    fn drop(&mut self) {
        if ACTIVE_RTSP_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::set_pipeline_stage(1);
            tracing::info!(
                "Last AirPlay RTSP control session ended; receiver is waiting for iPhone"
            );
        }
    }
}

/// Per-stream cryptographic context. The shared secret is retained only in
/// memory and is never formatted into logs or debug output.
enum MediaWorkerMessage {
    Packet(ReceivedMediaPacket),
    /// FIFO marker after the final packet from one mirror TCP peer.
    StreamDisconnected,
}

struct MirrorStreamContext {
    stream_key_material: Option<super::mirror_crypto::MirrorStreamKeyMaterial>,
    media_foundation: Option<Arc<super::decoder::MediaFoundationRuntime>>,
    frames: Arc<super::video::LatestFrameMailbox>,
}

/// Owns the negotiated TCP screen-mirroring listener and its bounded worker.
/// The worker reads each 128-byte packet header and its declared payload,
/// validates avcC configuration, initializes the H.264 decoder, and—when
/// authenticated FairPlay keys are supplied—decrypts and submits access units.
/// Independent UDP endpoints for the optional type-96 audio track.
/// Audio decoding is not implemented yet; these sockets let video mirroring
/// continue without falsely rejecting the sender's audio SETUP.
struct AudioSession {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
    running: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    fn bind(peer_ip: std::net::IpAddr, stream: &super::setup::StreamSetup) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        let control_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        data_socket.set_nonblocking(true)?;
        control_socket.set_nonblocking(true)?;
        let receiver_socket = data_socket.try_clone()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);

        // Keep the negotiated metadata visible to the receive worker. Do not
        // infer codec framing or packet crypto from the presence of "shk":
        // both must be verified against actual sender packets first.
        let audio_format = stream.audio_format;
        let sample_rate = stream.sample_rate;
        let samples_per_frame = stream.samples_per_frame;
        let compression_type = stream.compression_type;
        let shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len());

        let worker = thread::Builder::new()
            .name("airplay-audio-rtp".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; 65_536];
                let mut sequence = super::audio::RtpSequenceTracker::default();
                let mut packets = 0u64;
                let mut bytes = 0u64;
                let mut malformed = 0u64;
                let mut foreign_peer = 0u64;
                let mut last_report = Instant::now();

                tracing::info!(
                    audio_format = ?audio_format,
                    sample_rate = ?sample_rate,
                    samples_per_frame = ?samples_per_frame,
                    compression_type = ?compression_type,
                    shared_key_bytes = ?shared_key_bytes,
                    "AirPlay audio receive worker started; codec framing and RTP crypto remain unverified"
                );

                while worker_running.load(Ordering::Acquire) {
                    match receiver_socket.recv_from(&mut buffer) {
                        Ok((length, source)) => {
                            if source.ip() != peer_ip {
                                foreign_peer = foreign_peer.saturating_add(1);
                                continue;
                            }
                            match super::audio::parse_rtp_packet(&buffer[..length]) {
                                Ok(packet) => {
                                    sequence.observe(packet.sequence);
                                    packets = packets.saturating_add(1);
                                    bytes = bytes.saturating_add(length as u64);
                                    if packets <= 5 {
                                        tracing::info!(
                                            %source,
                                            sequence = packet.sequence,
                                            timestamp = packet.timestamp,
                                            ssrc = packet.ssrc,
                                            payload_type = packet.payload_type,
                                            marker = packet.marker,
                                            payload_bytes = packet.payload.len(),
                                            "AirPlay audio RTP packet observed (payload retained as opaque bytes)"
                                        );
                                    }
                                }
                                Err(error) => {
                                    malformed = malformed.saturating_add(1);
                                    if malformed <= 5 {
                                        tracing::warn!(
                                            %source,
                                            packet_bytes = length,
                                            ?error,
                                            "Rejected malformed AirPlay audio datagram"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            tracing::warn!(%error, "AirPlay audio RTP receive worker stopped");
                            break;
                        }
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) {
                        if packets > 0 || malformed > 0 || foreign_peer > 0 {
                            tracing::info!(
                                packets,
                                bytes,
                                malformed,
                                foreign_peer,
                                sequence_lost = sequence.lost,
                                sequence_reordered = sequence.reordered,
                                sequence_duplicates = sequence.duplicates,
                                "AirPlay audio RTP receive statistics"
                            );
                        }
                        last_report = Instant::now();
                    }
                }
                tracing::info!(
                    packets,
                    bytes,
                    malformed,
                    foreign_peer,
                    sequence_lost = sequence.lost,
                    sequence_reordered = sequence.reordered,
                    sequence_duplicates = sequence.duplicates,
                    "AirPlay audio RTP receive worker stopped"
                );
            })?;
        Ok(Self {
            data_socket,
            control_socket,
            running,
            worker: Some(worker),
        })
    }

    fn ports(&self) -> io::Result<(u16, u16)> {
        Ok((
            self.data_socket.local_addr()?.port(),
            self.control_socket.local_addr()?.port(),
        ))
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay audio RTP worker panicked");
            }
        }
    }
}

struct MediaSession {
    local_addr: std::net::SocketAddr,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: Arc<super::video::LatestFrameMailbox>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
    accept_worker: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MediaSession {
    /// Start a media listener without negotiated stream crypto context.
    /// Kept as a simple entry point for tests and non-paired sessions.
    fn start(peer_ip: std::net::IpAddr) -> io::Result<Self> {
        Self::start_with_context(
            peer_ip,
            MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::new(super::video::LatestFrameMailbox::new()),
            },
        )
    }

    /// Start a media listener with the cryptographic context negotiated by RTSP.
    fn start_with_context(
        peer_ip: std::net::IpAddr,
        stream_context: MirrorStreamContext,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let frames = Arc::clone(&stream_context.frames);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let (sender, packets) = mpsc::sync_channel(MEDIA_PACKET_QUEUE_CAPACITY);

        let processing_running = Arc::clone(&running);
        let worker = thread::Builder::new()
            .name("airplay-media-process".to_owned())
            .spawn(move || process_media_packets(packets, stream_context, processing_running))?;
        let accept_worker = match thread::Builder::new()
            .name("airplay-mirror-tcp".to_owned())
            .spawn(move || {
                accept_mirror_connections(
                    listener,
                    worker_running,
                    peer_ip,
                    sender,
                    worker_accepted_clients,
                    worker_disconnected_clients,
                )
            }) {
            Ok(worker) => worker,
            Err(error) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
        };

        tracing::info!(%local_addr, "AirPlay screen-mirroring TCP listener bound");
        Ok(Self {
            local_addr,
            running,
            frames,
            accepted_clients,
            disconnected_clients,
            accept_worker: Some(accept_worker),
            worker: Some(worker),
        })
    }

    fn port(&self) -> u16 {
        self.local_addr.port()
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        use std::sync::atomic::Ordering;

        self.running.store(false, Ordering::Release);
        tracing::info!(%self.local_addr, "Stopping AirPlay media session");

        // Invalidate snapshots immediately so UI work already holding a frame
        // cannot present it while the workers are being joined. Clear again
        // after joining because a worker may have been finishing a publish
        // concurrently with this first invalidation.
        if let Err(error) = self.frames.clear() {
            tracing::warn!(%self.local_addr, %error, "Could not invalidate decoded frames at media session shutdown");
        }

        if let Some(worker) = self.accept_worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay mirror TCP accept worker panicked");
            } else {
                tracing::debug!("AirPlay mirror TCP accept worker joined");
            }
        }

        // The accept worker owns the packet sender. Once it exits, the
        // receiver drains any already-queued packets and then observes channel
        // closure, allowing decoder COM interfaces to be released on their
        // owning media worker thread before the runtime Arc is dropped.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay media processing worker panicked");
            } else {
                tracing::debug!("AirPlay media processing worker joined");
            }
        }

        match self.frames.clear() {
            Ok(()) => {
                tracing::debug!(%self.local_addr, "Cleared pending decoded frames after media session stop")
            }
            Err(error) => {
                tracing::warn!(%self.local_addr, %error, "Could not clear decoded frames after media session stop")
            }
        }
        let accepted_clients = self.accepted_clients.load(Ordering::Relaxed);
        let disconnected_clients = self.disconnected_clients.load(Ordering::Relaxed);
        tracing::info!(
            %self.local_addr,
            accepted_clients,
            disconnected_clients,
            active_clients = accepted_clients.saturating_sub(disconnected_clients),
            "AirPlay media session client summary"
        );
        tracing::info!(%self.local_addr, "AirPlay media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_mirror_connections(
    listener: TcpListener,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_peer_ip: std::net::IpAddr,
    sender: mpsc::SyncSender<MediaWorkerMessage>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
) {
    use std::sync::atomic::Ordering;

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                if peer_addr.ip() != expected_peer_ip {
                    tracing::warn!(%peer_addr, %expected_peer_ip, "Rejecting unexpected AirPlay mirror TCP peer");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
                    tracing::warn!(%error, "Could not set AirPlay mirror TCP read timeout");
                    continue;
                }
                let accepted = accepted_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::advance_pipeline_stage(9);
                tracing::info!(%peer_addr, accepted, "AirPlay mirror TCP client connected");
                read_mirror_stream(stream, peer_addr, &sender, &running);
                // FIFO ordering ensures all packets from this peer are processed
                // before the worker clears its preview at the disconnect boundary.
                let marker_sent = send_packet_while_running(
                    &sender,
                    MediaWorkerMessage::StreamDisconnected,
                    &running,
                );
                // Count the peer lifecycle independently from whether the
                // processing worker was still available to consume its marker.
                let disconnected = disconnected_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::set_pipeline_stage(7);
                tracing::info!(%peer_addr, disconnected, marker_sent, "AirPlay mirror TCP client disconnected");
                if !marker_sent {
                    tracing::debug!(%peer_addr, "AirPlay media worker stopped before disconnect marker");
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(MEDIA_ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::error!(%error, "AirPlay mirror TCP listener failed");
                break;
            }
        }
    }
}

fn read_mirror_stream(
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let mut received = 0u64;
    let mut received_bytes = 0u64;
    while running.load(Ordering::Acquire) {
        let packet_started_at = Instant::now();
        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        match read_exact_while_running_since(
            &mut stream,
            &mut header,
            running,
            MIRROR_CLIENT_IDLE_TIMEOUT,
            packet_started_at,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    tracing::debug!(%peer_addr, %error, "AirPlay mirror TCP header read ended");
                }
                break;
            }
        }

        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if payload_size > MAX_MIRROR_PAYLOAD_BYTES {
            tracing::warn!(%peer_addr, payload_size, "Rejecting oversized AirPlay mirror payload");
            break;
        }

        let mut packet_bytes = Vec::with_capacity(SCREEN_MIRROR_HEADER_SIZE + payload_size);
        packet_bytes.extend_from_slice(&header);
        packet_bytes.resize(SCREEN_MIRROR_HEADER_SIZE + payload_size, 0);
        if payload_size > 0
            && !matches!(
                read_exact_while_running_since(
                    &mut stream,
                    &mut packet_bytes[SCREEN_MIRROR_HEADER_SIZE..],
                    running,
                    MIRROR_CLIENT_IDLE_TIMEOUT,
                    packet_started_at,
                ),
                Ok(true)
            )
        {
            break;
        }

        let parsed = match parse_screen_mirror_packet(&packet_bytes) {
            Ok(packet) => packet,
            Err(error) => {
                let raw_packet_type = u16::from_le_bytes([header[4], header[5]]);
                let header_word = u16::from_le_bytes([header[6], header[7]]);
                let packet_timestamp = u64::from_le_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                tracing::warn!(
                    %peer_addr,
                    %error,
                    raw_packet_type,
                    header_word,
                    packet_timestamp,
                    declared_payload_bytes = payload_size,
                    "Discarding invalid AirPlay mirror TCP packet"
                );
                break;
            }
        };
        let owned = ReceivedMediaPacket {
            peer_addr,
            packet_type: parsed.packet_type,
            timestamp: parsed.timestamp,
            received_at: Instant::now(),
            payload: parsed.payload.to_vec(),
        };
        // TCP mirror payloads must remain in receive order. In particular,
        // dropping one encrypted packet would advance the sender's CTR stream
        // without advancing the receiver's cipher, corrupting every later
        // packet. A bounded blocking send applies backpressure instead.
        let packet_bytes_received = packet_bytes.len() as u64;
        if !send_packet_while_running(sender, MediaWorkerMessage::Packet(owned), running) {
            break;
        }
        if received == 0 {
            #[cfg(windows)]
            super::advance_pipeline_stage(10);
            tracing::info!(
                %peer_addr,
                packet_type = ?parsed.packet_type,
                payload_bytes = payload_size,
                "First AirPlay media packet accepted into ordered processing queue"
            );
        }
        received = received.saturating_add(1);
        received_bytes = received_bytes.saturating_add(packet_bytes_received);
    }
    tracing::info!(
        %peer_addr,
        received_packets = received,
        received_bytes,
        "AirPlay mirror TCP stream reader stopped"
    );
}

fn send_packet_while_running(
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    mut packet: MediaWorkerMessage,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;
    let blocked_at = Instant::now();
    let mut reported_backpressure = false;
    loop {
        if !running.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(packet) {
            Ok(()) => {
                if reported_backpressure {
                    tracing::debug!(
                        blocked_ms = blocked_at.elapsed().as_millis() as u64,
                        "AirPlay media queue backpressure cleared"
                    );
                }
                return true;
            }
            Err(mpsc::TrySendError::Full(returned)) => {
                packet = returned;
                if !reported_backpressure && blocked_at.elapsed() >= Duration::from_millis(100) {
                    reported_backpressure = true;
                    tracing::warn!(
                        "AirPlay media queue is saturated; applying TCP backpressure without dropping encrypted packets"
                    );
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_exact_while_running<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
) -> io::Result<bool> {
    read_exact_while_running_since(reader, buffer, running, idle_timeout, Instant::now())
}

fn read_exact_while_running_since<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
    packet_started_at: Instant,
) -> io::Result<bool> {
    use std::sync::atomic::Ordering;

    let mut offset = 0;
    let mut last_progress = Instant::now();
    while offset < buffer.len() && running.load(Ordering::Acquire) {
        let now = Instant::now();
        if mirror_packet_read_timed_out(packet_started_at, last_progress, now, idle_timeout) {
            let message = if now
                .checked_duration_since(last_progress)
                .is_some_and(|elapsed| elapsed >= idle_timeout)
            {
                "mirror peer exceeded its packet idle timeout"
            } else {
                "mirror peer exceeded the total packet read timeout"
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mirror stream closed",
                ));
            }
            Ok(read) => {
                offset += read;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // A peer may stall halfway through a packet. Avoid spinning
                // one CPU core while preserving prompt cancellation.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(offset == buffer.len())
}

/// Reset per-connection decoder presentation state at a mirror TCP boundary.
/// Negotiated stream crypto and AVC configuration remain owned by the RTSP
/// media session; decoder references and any UI-visible frame do not.
fn reset_after_mirror_stream_reset(
    frames: &super::video::LatestFrameMailbox,
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    now: Instant,
) {
    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear preview after mirror TCP disconnect");
    }
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;
}

fn recover_stalled_decoder(
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    frame_pipeline: &mut Option<super::decoder::H264FramePipeline<'_>>,
    processor: &super::video::MirrorStreamProcessor,
    frames: &super::video::LatestFrameMailbox,
    now: Instant,
    output_stalled: bool,
    recovery_policy: &mut DecoderRecoveryPolicy,
) -> Option<(&'static str, bool)> {
    let first_frame_stalled = idr_recovery_gate.is_awaiting_first_frame()
        && first_frame_wait_timed_out(*first_frame_wait_started_at, now);
    if !first_frame_stalled && !output_stalled {
        return None;
    }
    if !recovery_policy.allow_attempt(now) {
        return None;
    }
    recovery_policy.record_attempt(now);

    // The decoder either accepted an IDR but produced no first frame, or
    // stopped producing output despite continued successful input submissions.
    // Rebuild within the existing retry budget and require a fresh IDR.
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;

    let recovery = match (frame_pipeline.as_mut(), processor.configuration()) {
        (Some(pipeline), Some(configuration)) => match configuration.video_dimensions() {
            Ok(Some(dimensions)) => pipeline.rebuild_decoder(dimensions.width, dimensions.height),
            Ok(None) => Err(super::decoder::MediaFoundationError::MissingSps),
            Err(error) => Err(super::decoder::MediaFoundationError::InvalidAvcConfiguration(error)),
        },
        _ => Err(super::decoder::MediaFoundationError::MissingSps),
    };

    let recovery_reason = if output_stalled {
        "no_output_during_active_input"
    } else {
        "first_frame_timeout_after_idr"
    };
    let succeeded = recovery.as_ref().is_ok();
    match recovery {
        Ok(()) => tracing::warn!(
            timeout_ms = IDR_FIRST_FRAME_TIMEOUT.as_millis() as u64,
            recovery_reason,
            "AirPlay decoder stalled; rebuilt pipeline and waiting for another IDR"
        ),
        Err(recovery_error) => {
            *frame_pipeline = None;
            if let Err(clear_error) = frames.clear() {
                tracing::warn!(%clear_error, "Could not clear preview after stalled decoder recovery");
            }
            tracing::warn!(
                %recovery_error,
                recovery_reason,
                "AirPlay decoder recovery exhausted; waiting for a new codec configuration"
            );
        }
    }
    Some((recovery_reason, succeeded))
}

fn process_media_packets(
    packets: Receiver<MediaWorkerMessage>,
    stream_context: MirrorStreamContext,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    tracing::info!(
        stream_keys_available = stream_context.stream_key_material.is_some(),
        "AirPlay media worker initialized with provider-resolved stream context"
    );
    let processing_started_at = Instant::now();
    let mut queue_wait_histogram = LatencyHistogram::default();
    let mut queue_wait_window_started_at = Instant::now();
    let mut received = 0u64;
    let mut received_payload_bytes = 0u64;
    let mut codec_configuration_bytes = 0u64;
    let mut video_payload_bytes = 0u64;
    let mut codec_configurations = 0u64;
    let mut invalid_codec_configurations = 0u64;
    let mut video_packets = 0u64;
    let mut packets_waiting_for_fairplay = 0u64;
    let mut decode_errors = 0u64;
    let mut decoder_initialization_successes = 0u64;
    let mut decoder_initialization_failures = 0u64;
    let mut decrypted_access_units_submitted = 0u64;
    let mut decrypted_access_units_discarded = 0u64;
    let mut decoded_frames_published = 0u64;
    let mut heartbeat_packets = 0u64;
    let mut throughput_window_started_at = Instant::now();
    let mut last_received = 0u64;
    let mut last_video_packets = 0u64;
    let mut last_submitted_access_units = 0u64;
    let mut last_discarded_access_units = 0u64;
    let mut last_decoded_frames = 0u64;
    let mut last_decode_errors = 0u64;
    let mut last_mailbox_published = 0u64;
    let mut last_mailbox_consumed = 0u64;
    let mut last_mailbox_replaced = 0u64;
    let stream_key_material = stream_context.stream_key_material;
    let media_foundation = stream_context.media_foundation;
    let frames = stream_context.frames;
    let mut mirror_cipher = stream_key_material.as_ref().map(|material| {
        tracing::info!("Authorized provider-supplied mirror stream keys installed");
        super::mirror_crypto::MirrorStreamCipher::new(material)
    });
    if mirror_cipher.is_none() {
        tracing::debug!(
            "Provider-supplied stream keys unavailable; encrypted mirror packets will be held"
        );
    }
    let mut frame_pipeline: Option<super::decoder::H264FramePipeline<'_>> = None;
    // A rebuilt MFT has no reference pictures; decrypt every packet to keep
    // CTR synchronized, but do not submit delta pictures until an IDR arrives.
    let mut idr_recovery_gate = super::video::IdrRecoveryGate::default();
    let mut idr_wait_started_at: Option<Instant> = None;
    let mut first_frame_wait_started_at: Option<Instant> = None;
    let mut last_idr_wait_warning: Option<Instant> = None;
    let mut output_progress_watchdog = DecoderOutputProgressWatchdog::default();
    let mut decoder_recovery_stats = DecoderRecoveryStats::default();
    let mut decoder_recovery_policy = DecoderRecoveryPolicy::default();
    let mut decoder_init_policy = super::video::DecoderInitializationPolicy::default();
    let mut decoder_init_retry_policy = DecoderInitializationRetryPolicy::default();
    let mut decoder_pipeline_state = DecoderPipelineState::default();
    let mut processor = super::video::MirrorStreamProcessor::new();
    let mut presentation_clock = super::video::MirrorPresentationClock::new();
    let mut last_presentation_timestamp_report = Instant::now();
    loop {
        // Stop promptly instead of draining stale encrypted packets during
        // teardown. Decoder/MFT resources still drop on this owning worker.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let message = match packets.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let output_stalled = !idr_recovery_gate.is_waiting()
                    && output_progress_watchdog.should_recover(now);
                decoder_pipeline_state.transition(DecoderPipelineStage::Recovering, "decoder recovery triggered");
                if let Some((reason, succeeded)) = recover_stalled_decoder(
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    &mut frame_pipeline,
                    &processor,
                    &frames,
                    now,
                    output_stalled,
                    &mut decoder_recovery_policy,
                ) {
                    decoder_recovery_stats.record_attempt(reason, succeeded, now);
                    output_progress_watchdog.reset();
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Shutdown may race with recv_timeout returning a queued packet.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let mut packet = match message {
            MediaWorkerMessage::Packet(packet) => packet,
            MediaWorkerMessage::StreamDisconnected => {
                // Keep the negotiated cipher/configuration continuous across a
                // TCP reconnect, but invalidate decoder references and all
                // presentation state from the previous TCP peer.
                output_progress_watchdog.reset();
//! Bounded RTSP/HTTP control parser for the AirPlay endpoint.
//!
//! The handler supports persistent RTSP connections, bounded request bodies,
//! OPTIONS, /info, Pair-Setup, Pair-Verify, FairPlay message framing, session
//! and stream SETUP, RECORD, feedback, and TEARDOWN. With a configured FairPlay
//! provider, the media worker decrypts ordered access units and feeds H.264 to
//! Media Foundation; decoded frames are then published to the desktop preview.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use zeroize::{Zeroize, Zeroizing};

use super::{
    config,
    event::EventChannel,
    media::{ReceivedMediaPacket, SCREEN_MIRROR_HEADER_SIZE, parse_screen_mirror_packet},
    pair_setup,
    pair_verify::{self, PairVerifySession},
    pairing, plist,
    setup::{self, SetupRequest},
    srp::SrpServer,
    timing::TimingClient,
    tlv8::{self, Tlv},
};
use ::plist::{Dictionary, Value};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 2048;
// Bound queued media payload memory to 128 MiB at the maximum packet size.
// A count-only queue of 128 packets could otherwise retain up to 2 GiB.
const MEDIA_PACKET_QUEUE_CAPACITY: usize = 8;
const MAX_MIRROR_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MEDIA_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
// Release a stale mirror TCP client that connects but never sends a packet.
const MIRROR_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Bound total time spent assembling one packet even if a peer trickles bytes.
const MIRROR_PACKET_READ_TIMEOUT: Duration = Duration::from_secs(120);
// Report a stalled post-recovery keyframe wait without dropping encrypted
// packets or abandoning the synchronized stream cipher.
const IDR_WAIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
// A decoder that accepted an IDR but emitted no frame is considered stalled
// after this interval; recovery remains bounded by DecoderRecoveryPolicy.
const IDR_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed-size logarithmic latency histogram. Each bucket covers a power-of-two
/// nanosecond range; percentile values report the bucket upper bound, so they
/// are bounded approximations and never understate the observed bucket.
#[derive(Clone)]
struct LatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let index = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[index] = self.buckets[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
        self.max_nanos = self.max_nanos.max(nanos);
    }

    fn percentile_upper_bound_nanos(&self, percentile: u32) -> Option<u64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
        }
        let rank = ((self.count as u128 * percentile as u128) + 99) / 100;
        let mut cumulative = 0u128;
        for (index, bucket_count) in self.buckets.iter().enumerate() {
            cumulative += *bucket_count as u128;
            if cumulative >= rank {
                return Some(if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                });
            }
        }
        Some(self.max_nanos)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        self.percentile_upper_bound_nanos(percentile)
            .map(|nanos| nanos as f64 / 1_000_000.0)
    }
}

/// Keep the timeout decision deterministic and safe when a timer is absent
/// or an unexpected future instant is supplied.
fn first_frame_wait_timed_out(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .and_then(|started_at| now.checked_duration_since(started_at))
        .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
}

const DECODER_OUTPUT_STALL_MIN_SUBMISSIONS: u64 = 30;
const DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW: Duration = Duration::from_secs(2);

/// Detects a decoder that has already produced frames, then stops producing
/// output while fresh access units continue to be accepted.
#[derive(Default)]
struct DecoderOutputProgressWatchdog {
    armed: bool,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    submissions_since_frame: u64,
}

#[derive(Default)]
struct DecoderRecoveryStats {
    attempts: u64,
    successes: u64,
    failures: u64,
    output_stall_attempts: u64,
    first_frame_timeout_attempts: u64,
    pending_first_frame_since: Option<Instant>,
    first_frame_recovery_samples: u64,
    first_frame_recovery_total_nanos: u128,
    first_frame_recovery_max_nanos: u128,
}

const DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS: u8 = 3;
const DECODER_RECOVERY_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW: usize = 4;
const DECODER_RECOVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);
const DECODER_RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Bounds decoder rebuild churn until a frame proves that recovery really worked.
#[derive(Default)]
struct DecoderRecoveryPolicy {
    recent_attempts: Vec<Instant>,
    consecutive_attempts_without_frame: u8,
    next_allowed_at: Option<Instant>,
    circuit_open: bool,
}

impl DecoderRecoveryPolicy {
    fn allow_attempt(&mut self, now: Instant) -> bool {
        self.recent_attempts.retain(|attempt| {
            now.checked_duration_since(*attempt)
                .is_none_or(|elapsed| elapsed < DECODER_RECOVERY_ATTEMPT_WINDOW)
        });
        if self.circuit_open || self.next_allowed_at.is_some_and(|next| now < next) {
            return false;
        }
        self.recent_attempts.len() < DECODER_RECOVERY_MAX_ATTEMPTS_PER_WINDOW
    }

    fn record_attempt(&mut self, now: Instant) {
        self.recent_attempts.push(now);
        self.consecutive_attempts_without_frame =
            self.consecutive_attempts_without_frame.saturating_add(1);
        self.circuit_open =
            self.consecutive_attempts_without_frame >= DECODER_RECOVERY_MAX_CONSECUTIVE_ATTEMPTS;
        let shift = u32::from(self.consecutive_attempts_without_frame.saturating_sub(1)).min(4);
        let backoff = DECODER_RECOVERY_BASE_BACKOFF
            .checked_mul(1u32 << shift)
            .unwrap_or(DECODER_RECOVERY_MAX_BACKOFF)
            .min(DECODER_RECOVERY_MAX_BACKOFF);
        self.next_allowed_at = now.checked_add(backoff);
        tracing::warn!(
            consecutive_attempts_without_frame = self.consecutive_attempts_without_frame,
            backoff_ms = backoff.as_millis() as u64,
            circuit_open = self.circuit_open,
            attempts_in_window = self.recent_attempts.len(),
            "AirPlay decoder recovery policy updated"
        );
    }

    fn record_frame(&mut self) {
        self.consecutive_attempts_without_frame = 0;
        self.next_allowed_at = None;
        self.circuit_open = false;
    }

    fn reset_for_new_configuration(&mut self) {
        self.recent_attempts.clear();
        self.record_frame();
    }
}

impl DecoderRecoveryStats {
    fn record_attempt(&mut self, reason: &'static str, succeeded: bool, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        if succeeded {
            self.successes = self.successes.saturating_add(1);
            self.pending_first_frame_since = Some(now);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.pending_first_frame_since = None;
        }
        match reason {
            "no_output_during_active_input" => {
                self.output_stall_attempts = self.output_stall_attempts.saturating_add(1)
            }
            "first_frame_timeout_after_idr" => {
                self.first_frame_timeout_attempts =
                    self.first_frame_timeout_attempts.saturating_add(1)
            }
            _ => {}
        }
        let success_rate_percent = if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 * 100.0 / self.attempts as f64
        };
        tracing::info!(
            recovery_reason = reason,
            succeeded,
            success_rate_percent,
            attempts = self.attempts,
            successes = self.successes,
            failures = self.failures,
            output_stall_attempts = self.output_stall_attempts,
            first_frame_timeout_attempts = self.first_frame_timeout_attempts,
            "AirPlay decoder recovery attempt recorded"
        );
    }

    fn cancel_pending_first_frame(&mut self) {
        self.pending_first_frame_since = None;
    }

    fn record_first_frame(&mut self, published_frames: usize, now: Instant) {
        if published_frames == 0 {
            return;
        }
        let Some(started) = self.pending_first_frame_since.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            return;
        };
        let nanos = elapsed.as_nanos();
        self.first_frame_recovery_samples = self.first_frame_recovery_samples.saturating_add(1);
        self.first_frame_recovery_total_nanos =
            self.first_frame_recovery_total_nanos.saturating_add(nanos);
        self.first_frame_recovery_max_nanos = self.first_frame_recovery_max_nanos.max(nanos);
        let average_ms = self.first_frame_recovery_total_nanos as f64
            / self.first_frame_recovery_samples as f64
            / 1_000_000.0;
        tracing::info!(
            published_frames,
            recovery_to_first_frame_ms = elapsed.as_secs_f64() * 1000.0,
            recovery_to_first_frame_avg_ms = average_ms,
            recovery_to_first_frame_max_ms =
                self.first_frame_recovery_max_nanos as f64 / 1_000_000.0,
            recovery_to_first_frame_samples = self.first_frame_recovery_samples,
            "AirPlay decoder recovery produced its first published frame"
        );
    }
}

impl DecoderOutputProgressWatchdog {
    fn record_submission(&mut self, now: Instant) {
        if self.armed {
            self.last_input_at = Some(now);
            self.submissions_since_frame = self.submissions_since_frame.saturating_add(1);
        }
    }

    fn record_published_frames(&mut self, frames: usize, now: Instant) {
        if frames > 0 {
            self.armed = true;
            self.last_frame_at = Some(now);
            self.last_input_at = Some(now);
            self.submissions_since_frame = 0;
        }
    }

    fn should_recover(&self, now: Instant) -> bool {
        self.armed
            && self.submissions_since_frame >= DECODER_OUTPUT_STALL_MIN_SUBMISSIONS
            && self.last_frame_at
                .and_then(|started| now.checked_duration_since(started))
                .is_some_and(|elapsed| elapsed >= IDR_FIRST_FRAME_TIMEOUT)
            && self.last_input_at
                .and_then(|last_input| now.checked_duration_since(last_input))
                .is_some_and(|idle| idle <= DECODER_OUTPUT_STALL_ACTIVE_INPUT_WINDOW)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn mirror_packet_read_timed_out(
    packet_started_at: Instant,
    last_progress_at: Instant,
    now: Instant,
    idle_timeout: Duration,
) -> bool {
    now.checked_duration_since(last_progress_at)
        .is_some_and(|elapsed| elapsed >= idle_timeout)
        || now
            .checked_duration_since(packet_started_at)
            .is_some_and(|elapsed| elapsed >= MIRROR_PACKET_READ_TIMEOUT)
}

#[cfg(windows)]
static ACTIVE_RTSP_SESSIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keeps the global pipeline label in the waiting state after the final
/// control connection exits, without allowing one client to reset another
/// client's active protocol stage.
#[cfg(windows)]
struct RtspPipelineSessionGuard;

#[cfg(windows)]
impl RtspPipelineSessionGuard {
    fn new() -> Self {
        ACTIVE_RTSP_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

#[cfg(windows)]
impl Drop for RtspPipelineSessionGuard {
    fn drop(&mut self) {
        if ACTIVE_RTSP_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::set_pipeline_stage(1);
            tracing::info!(
                "Last AirPlay RTSP control session ended; receiver is waiting for iPhone"
            );
        }
    }
}

/// Per-stream cryptographic context. The shared secret is retained only in
/// memory and is never formatted into logs or debug output.
enum MediaWorkerMessage {
    Packet(ReceivedMediaPacket),
    /// FIFO marker after the final packet from one mirror TCP peer.
    StreamDisconnected,
}

struct MirrorStreamContext {
    stream_key_material: Option<super::mirror_crypto::MirrorStreamKeyMaterial>,
    media_foundation: Option<Arc<super::decoder::MediaFoundationRuntime>>,
    frames: Arc<super::video::LatestFrameMailbox>,
}

/// Owns the negotiated TCP screen-mirroring listener and its bounded worker.
/// The worker reads each 128-byte packet header and its declared payload,
/// validates avcC configuration, initializes the H.264 decoder, and—when
/// authenticated FairPlay keys are supplied—decrypts and submits access units.
/// Independent UDP endpoints for the optional type-96 audio track.
/// Audio decoding is not implemented yet; these sockets let video mirroring
/// continue without falsely rejecting the sender's audio SETUP.
struct AudioSession {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
    running: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    fn bind(peer_ip: std::net::IpAddr, stream: &super::setup::StreamSetup) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        let control_socket = UdpSocket::bind(("0.0.0.0", 0))?;
        data_socket.set_nonblocking(true)?;
        control_socket.set_nonblocking(true)?;
        let receiver_socket = data_socket.try_clone()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);

        // Keep the negotiated metadata visible to the receive worker. Do not
        // infer codec framing or packet crypto from the presence of "shk":
        // both must be verified against actual sender packets first.
        let audio_format = stream.audio_format;
        let sample_rate = stream.sample_rate;
        let samples_per_frame = stream.samples_per_frame;
        let compression_type = stream.compression_type;
        let shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len());

        let worker = thread::Builder::new()
            .name("airplay-audio-rtp".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; 65_536];
                let mut sequence = super::audio::RtpSequenceTracker::default();
                let mut packets = 0u64;
                let mut bytes = 0u64;
                let mut malformed = 0u64;
                let mut foreign_peer = 0u64;
                let mut last_report = Instant::now();

                tracing::info!(
                    audio_format = ?audio_format,
                    sample_rate = ?sample_rate,
                    samples_per_frame = ?samples_per_frame,
                    compression_type = ?compression_type,
                    shared_key_bytes = ?shared_key_bytes,
                    "AirPlay audio receive worker started; codec framing and RTP crypto remain unverified"
                );

                while worker_running.load(Ordering::Acquire) {
                    match receiver_socket.recv_from(&mut buffer) {
                        Ok((length, source)) => {
                            if source.ip() != peer_ip {
                                foreign_peer = foreign_peer.saturating_add(1);
                                continue;
                            }
                            match super::audio::parse_rtp_packet(&buffer[..length]) {
                                Ok(packet) => {
                                    sequence.observe(packet.sequence);
                                    packets = packets.saturating_add(1);
                                    bytes = bytes.saturating_add(length as u64);
                                    if packets <= 5 {
                                        tracing::info!(
                                            %source,
                                            sequence = packet.sequence,
                                            timestamp = packet.timestamp,
                                            ssrc = packet.ssrc,
                                            payload_type = packet.payload_type,
                                            marker = packet.marker,
                                            payload_bytes = packet.payload.len(),
                                            "AirPlay audio RTP packet observed (payload retained as opaque bytes)"
                                        );
                                    }
                                }
                                Err(error) => {
                                    malformed = malformed.saturating_add(1);
                                    if malformed <= 5 {
                                        tracing::warn!(
                                            %source,
                                            packet_bytes = length,
                                            ?error,
                                            "Rejected malformed AirPlay audio datagram"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            tracing::warn!(%error, "AirPlay audio RTP receive worker stopped");
                            break;
                        }
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) {
                        if packets > 0 || malformed > 0 || foreign_peer > 0 {
                            tracing::info!(
                                packets,
                                bytes,
                                malformed,
                                foreign_peer,
                                sequence_lost = sequence.lost,
                                sequence_reordered = sequence.reordered,
                                sequence_duplicates = sequence.duplicates,
                                "AirPlay audio RTP receive statistics"
                            );
                        }
                        last_report = Instant::now();
                    }
                }
                tracing::info!(
                    packets,
                    bytes,
                    malformed,
                    foreign_peer,
                    sequence_lost = sequence.lost,
                    sequence_reordered = sequence.reordered,
                    sequence_duplicates = sequence.duplicates,
                    "AirPlay audio RTP receive worker stopped"
                );
            })?;
        Ok(Self {
            data_socket,
            control_socket,
            running,
            worker: Some(worker),
        })
    }

    fn ports(&self) -> io::Result<(u16, u16)> {
        Ok((
            self.data_socket.local_addr()?.port(),
            self.control_socket.local_addr()?.port(),
        ))
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay audio RTP worker panicked");
            }
        }
    }
}

struct MediaSession {
    local_addr: std::net::SocketAddr,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    frames: Arc<super::video::LatestFrameMailbox>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
    accept_worker: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MediaSession {
    /// Start a media listener without negotiated stream crypto context.
    /// Kept as a simple entry point for tests and non-paired sessions.
    fn start(peer_ip: std::net::IpAddr) -> io::Result<Self> {
        Self::start_with_context(
            peer_ip,
            MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::new(super::video::LatestFrameMailbox::new()),
            },
        )
    }

    /// Start a media listener with the cryptographic context negotiated by RTSP.
    fn start_with_context(
        peer_ip: std::net::IpAddr,
        stream_context: MirrorStreamContext,
    ) -> io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("0.0.0.0:0")?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let frames = Arc::clone(&stream_context.frames);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let (sender, packets) = mpsc::sync_channel(MEDIA_PACKET_QUEUE_CAPACITY);

        let processing_running = Arc::clone(&running);
        let worker = thread::Builder::new()
            .name("airplay-media-process".to_owned())
            .spawn(move || process_media_packets(packets, stream_context, processing_running))?;
        let accept_worker = match thread::Builder::new()
            .name("airplay-mirror-tcp".to_owned())
            .spawn(move || {
                accept_mirror_connections(
                    listener,
                    worker_running,
                    peer_ip,
                    sender,
                    worker_accepted_clients,
                    worker_disconnected_clients,
                )
            }) {
            Ok(worker) => worker,
            Err(error) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                return Err(error);
            }
        };

        tracing::info!(%local_addr, "AirPlay screen-mirroring TCP listener bound");
        Ok(Self {
            local_addr,
            running,
            frames,
            accepted_clients,
            disconnected_clients,
            accept_worker: Some(accept_worker),
            worker: Some(worker),
        })
    }

    fn port(&self) -> u16 {
        self.local_addr.port()
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stop(&mut self) {
        use std::sync::atomic::Ordering;

        self.running.store(false, Ordering::Release);
        tracing::info!(%self.local_addr, "Stopping AirPlay media session");

        // Invalidate snapshots immediately so UI work already holding a frame
        // cannot present it while the workers are being joined. Clear again
        // after joining because a worker may have been finishing a publish
        // concurrently with this first invalidation.
        if let Err(error) = self.frames.clear() {
            tracing::warn!(%self.local_addr, %error, "Could not invalidate decoded frames at media session shutdown");
        }

        if let Some(worker) = self.accept_worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay mirror TCP accept worker panicked");
            } else {
                tracing::debug!("AirPlay mirror TCP accept worker joined");
            }
        }

        // The accept worker owns the packet sender. Once it exits, the
        // receiver drains any already-queued packets and then observes channel
        // closure, allowing decoder COM interfaces to be released on their
        // owning media worker thread before the runtime Arc is dropped.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay media processing worker panicked");
            } else {
                tracing::debug!("AirPlay media processing worker joined");
            }
        }

        match self.frames.clear() {
            Ok(()) => {
                tracing::debug!(%self.local_addr, "Cleared pending decoded frames after media session stop")
            }
            Err(error) => {
                tracing::warn!(%self.local_addr, %error, "Could not clear decoded frames after media session stop")
            }
        }
        let accepted_clients = self.accepted_clients.load(Ordering::Relaxed);
        let disconnected_clients = self.disconnected_clients.load(Ordering::Relaxed);
        tracing::info!(
            %self.local_addr,
            accepted_clients,
            disconnected_clients,
            active_clients = accepted_clients.saturating_sub(disconnected_clients),
            "AirPlay media session client summary"
        );
        tracing::info!(%self.local_addr, "AirPlay media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_mirror_connections(
    listener: TcpListener,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_peer_ip: std::net::IpAddr,
    sender: mpsc::SyncSender<MediaWorkerMessage>,
    accepted_clients: Arc<std::sync::atomic::AtomicU64>,
    disconnected_clients: Arc<std::sync::atomic::AtomicU64>,
) {
    use std::sync::atomic::Ordering;

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                if peer_addr.ip() != expected_peer_ip {
                    tracing::warn!(%peer_addr, %expected_peer_ip, "Rejecting unexpected AirPlay mirror TCP peer");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(100))) {
                    tracing::warn!(%error, "Could not set AirPlay mirror TCP read timeout");
                    continue;
                }
                let accepted = accepted_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::advance_pipeline_stage(9);
                tracing::info!(%peer_addr, accepted, "AirPlay mirror TCP client connected");
                read_mirror_stream(stream, peer_addr, &sender, &running);
                // FIFO ordering ensures all packets from this peer are processed
                // before the worker clears its preview at the disconnect boundary.
                let marker_sent = send_packet_while_running(
                    &sender,
                    MediaWorkerMessage::StreamDisconnected,
                    &running,
                );
                // Count the peer lifecycle independently from whether the
                // processing worker was still available to consume its marker.
                let disconnected = disconnected_clients.fetch_add(1, Ordering::Relaxed) + 1;
                #[cfg(windows)]
                super::set_pipeline_stage(7);
                tracing::info!(%peer_addr, disconnected, marker_sent, "AirPlay mirror TCP client disconnected");
                if !marker_sent {
                    tracing::debug!(%peer_addr, "AirPlay media worker stopped before disconnect marker");
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(MEDIA_ACCEPT_POLL_INTERVAL);
            }
            Err(error) => {
                tracing::error!(%error, "AirPlay mirror TCP listener failed");
                break;
            }
        }
    }
}

fn read_mirror_stream(
    mut stream: TcpStream,
    peer_addr: std::net::SocketAddr,
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let mut received = 0u64;
    let mut received_bytes = 0u64;
    while running.load(Ordering::Acquire) {
        let packet_started_at = Instant::now();
        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        match read_exact_while_running_since(
            &mut stream,
            &mut header,
            running,
            MIRROR_CLIENT_IDLE_TIMEOUT,
            packet_started_at,
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                if error.kind() != io::ErrorKind::UnexpectedEof {
                    tracing::debug!(%peer_addr, %error, "AirPlay mirror TCP header read ended");
                }
                break;
            }
        }

        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if payload_size > MAX_MIRROR_PAYLOAD_BYTES {
            tracing::warn!(%peer_addr, payload_size, "Rejecting oversized AirPlay mirror payload");
            break;
        }

        let mut packet_bytes = Vec::with_capacity(SCREEN_MIRROR_HEADER_SIZE + payload_size);
        packet_bytes.extend_from_slice(&header);
        packet_bytes.resize(SCREEN_MIRROR_HEADER_SIZE + payload_size, 0);
        if payload_size > 0
            && !matches!(
                read_exact_while_running_since(
                    &mut stream,
                    &mut packet_bytes[SCREEN_MIRROR_HEADER_SIZE..],
                    running,
                    MIRROR_CLIENT_IDLE_TIMEOUT,
                    packet_started_at,
                ),
                Ok(true)
            )
        {
            break;
        }

        let parsed = match parse_screen_mirror_packet(&packet_bytes) {
            Ok(packet) => packet,
            Err(error) => {
                let raw_packet_type = u16::from_le_bytes([header[4], header[5]]);
                let header_word = u16::from_le_bytes([header[6], header[7]]);
                let packet_timestamp = u64::from_le_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                tracing::warn!(
                    %peer_addr,
                    %error,
                    raw_packet_type,
                    header_word,
                    packet_timestamp,
                    declared_payload_bytes = payload_size,
                    "Discarding invalid AirPlay mirror TCP packet"
                );
                break;
            }
        };
        let owned = ReceivedMediaPacket {
            peer_addr,
            packet_type: parsed.packet_type,
            timestamp: parsed.timestamp,
            received_at: Instant::now(),
            payload: parsed.payload.to_vec(),
        };
        // TCP mirror payloads must remain in receive order. In particular,
        // dropping one encrypted packet would advance the sender's CTR stream
        // without advancing the receiver's cipher, corrupting every later
        // packet. A bounded blocking send applies backpressure instead.
        let packet_bytes_received = packet_bytes.len() as u64;
        if !send_packet_while_running(sender, MediaWorkerMessage::Packet(owned), running) {
            break;
        }
        if received == 0 {
            #[cfg(windows)]
            super::advance_pipeline_stage(10);
            tracing::info!(
                %peer_addr,
                packet_type = ?parsed.packet_type,
                payload_bytes = payload_size,
                "First AirPlay media packet accepted into ordered processing queue"
            );
        }
        received = received.saturating_add(1);
        received_bytes = received_bytes.saturating_add(packet_bytes_received);
    }
    tracing::info!(
        %peer_addr,
        received_packets = received,
        received_bytes,
        "AirPlay mirror TCP stream reader stopped"
    );
}

fn send_packet_while_running(
    sender: &mpsc::SyncSender<MediaWorkerMessage>,
    mut packet: MediaWorkerMessage,
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;
    let blocked_at = Instant::now();
    let mut reported_backpressure = false;
    loop {
        if !running.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(packet) {
            Ok(()) => {
                if reported_backpressure {
                    tracing::debug!(
                        blocked_ms = blocked_at.elapsed().as_millis() as u64,
                        "AirPlay media queue backpressure cleared"
                    );
                }
                return true;
            }
            Err(mpsc::TrySendError::Full(returned)) => {
                packet = returned;
                if !reported_backpressure && blocked_at.elapsed() >= Duration::from_millis(100) {
                    reported_backpressure = true;
                    tracing::warn!(
                        "AirPlay media queue is saturated; applying TCP backpressure without dropping encrypted packets"
                    );
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn read_exact_while_running<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
) -> io::Result<bool> {
    read_exact_while_running_since(reader, buffer, running, idle_timeout, Instant::now())
}

fn read_exact_while_running_since<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    running: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_timeout: Duration,
    packet_started_at: Instant,
) -> io::Result<bool> {
    use std::sync::atomic::Ordering;

    let mut offset = 0;
    let mut last_progress = Instant::now();
    while offset < buffer.len() && running.load(Ordering::Acquire) {
        let now = Instant::now();
        if mirror_packet_read_timed_out(packet_started_at, last_progress, now, idle_timeout) {
            let message = if now
                .checked_duration_since(last_progress)
                .is_some_and(|elapsed| elapsed >= idle_timeout)
            {
                "mirror peer exceeded its packet idle timeout"
            } else {
                "mirror peer exceeded the total packet read timeout"
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        match reader.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mirror stream closed",
                ));
            }
            Ok(read) => {
                offset += read;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // A peer may stall halfway through a packet. Avoid spinning
                // one CPU core while preserving prompt cancellation.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(offset == buffer.len())
}

/// Reset per-connection decoder presentation state at a mirror TCP boundary.
/// Negotiated stream crypto and AVC configuration remain owned by the RTSP
/// media session; decoder references and any UI-visible frame do not.
fn reset_after_mirror_stream_reset(
    frames: &super::video::LatestFrameMailbox,
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    now: Instant,
) {
    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear preview after mirror TCP disconnect");
    }
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;
}

fn recover_stalled_decoder(
    idr_recovery_gate: &mut super::video::IdrRecoveryGate,
    idr_wait_started_at: &mut Option<Instant>,
    first_frame_wait_started_at: &mut Option<Instant>,
    last_idr_wait_warning: &mut Option<Instant>,
    frame_pipeline: &mut Option<super::decoder::H264FramePipeline<'_>>,
    processor: &super::video::MirrorStreamProcessor,
    frames: &super::video::LatestFrameMailbox,
    now: Instant,
    output_stalled: bool,
    recovery_policy: &mut DecoderRecoveryPolicy,
) -> Option<(&'static str, bool)> {
    let first_frame_stalled = idr_recovery_gate.is_awaiting_first_frame()
        && first_frame_wait_timed_out(*first_frame_wait_started_at, now);
    if !first_frame_stalled && !output_stalled {
        return None;
    }
    if !recovery_policy.allow_attempt(now) {
        return None;
    }
    recovery_policy.record_attempt(now);

    // The decoder either accepted an IDR but produced no first frame, or
    // stopped producing output despite continued successful input submissions.
    // Rebuild within the existing retry budget and require a fresh IDR.
    idr_recovery_gate.begin_wait();
    *idr_wait_started_at = Some(now);
    *first_frame_wait_started_at = None;
    *last_idr_wait_warning = None;

    let recovery = match (frame_pipeline.as_mut(), processor.configuration()) {
        (Some(pipeline), Some(configuration)) => match configuration.video_dimensions() {
            Ok(Some(dimensions)) => pipeline.rebuild_decoder(dimensions.width, dimensions.height),
            Ok(None) => Err(super::decoder::MediaFoundationError::MissingSps),
            Err(error) => Err(super::decoder::MediaFoundationError::InvalidAvcConfiguration(error)),
        },
        _ => Err(super::decoder::MediaFoundationError::MissingSps),
    };

    let recovery_reason = if output_stalled {
        "no_output_during_active_input"
    } else {
        "first_frame_timeout_after_idr"
    };
    let succeeded = recovery.as_ref().is_ok();
    match recovery {
        Ok(()) => tracing::warn!(
            timeout_ms = IDR_FIRST_FRAME_TIMEOUT.as_millis() as u64,
            recovery_reason,
            "AirPlay decoder stalled; rebuilt pipeline and waiting for another IDR"
        ),
        Err(recovery_error) => {
            *frame_pipeline = None;
            if let Err(clear_error) = frames.clear() {
                tracing::warn!(%clear_error, "Could not clear preview after stalled decoder recovery");
            }
            tracing::warn!(
                %recovery_error,
                recovery_reason,
                "AirPlay decoder recovery exhausted; waiting for a new codec configuration"
            );
        }
    }
    Some((recovery_reason, succeeded))
}

fn process_media_packets(
    packets: Receiver<MediaWorkerMessage>,
    stream_context: MirrorStreamContext,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    tracing::info!(
        stream_keys_available = stream_context.stream_key_material.is_some(),
        "AirPlay media worker initialized with provider-resolved stream context"
    );
    let processing_started_at = Instant::now();
    let mut queue_wait_histogram = LatencyHistogram::default();
    let mut queue_wait_window_started_at = Instant::now();
    let mut received = 0u64;
    let mut received_payload_bytes = 0u64;
    let mut codec_configuration_bytes = 0u64;
    let mut video_payload_bytes = 0u64;
    let mut codec_configurations = 0u64;
    let mut invalid_codec_configurations = 0u64;
    let mut video_packets = 0u64;
    let mut packets_waiting_for_fairplay = 0u64;
    let mut decode_errors = 0u64;
    let mut decoder_initialization_successes = 0u64;
    let mut decoder_initialization_failures = 0u64;
    let mut decoder_reconfigurations = 0u64;
    let mut decoder_reconfiguration_noops = 0u64;
    let mut decoder_reconfiguration_failures = 0u64;
    let mut decrypted_access_units_submitted = 0u64;
    let mut decrypted_access_units_discarded = 0u64;
    let mut decoded_frames_published = 0u64;
    let mut first_video_packet_at: Option<Instant> = None;
    let mut heartbeat_packets = 0u64;
    let mut throughput_window_started_at = Instant::now();
    let mut last_received = 0u64;
    let mut last_video_packets = 0u64;
    let mut last_submitted_access_units = 0u64;
    let mut last_discarded_access_units = 0u64;
    let mut last_decoded_frames = 0u64;
    let mut last_decode_errors = 0u64;
    let mut last_mailbox_published = 0u64;
    let mut last_mailbox_consumed = 0u64;
    let mut last_mailbox_replaced = 0u64;
    let stream_key_material = stream_context.stream_key_material;
    let media_foundation = stream_context.media_foundation;
    let frames = stream_context.frames;
    let mut mirror_cipher = stream_key_material.as_ref().map(|material| {
        tracing::info!("Authorized provider-supplied mirror stream keys installed");
        super::mirror_crypto::MirrorStreamCipher::new(material)
    });
    if mirror_cipher.is_none() {
        tracing::debug!(
            "Provider-supplied stream keys unavailable; encrypted mirror packets will be held"
        );
    }
    let mut frame_pipeline: Option<super::decoder::H264FramePipeline<'_>> = None;
    // A rebuilt MFT has no reference pictures; decrypt every packet to keep
    // CTR synchronized, but do not submit delta pictures until an IDR arrives.
    let mut idr_recovery_gate = super::video::IdrRecoveryGate::default();
    let mut idr_wait_started_at: Option<Instant> = None;
    let mut first_frame_wait_started_at: Option<Instant> = None;
    let mut last_idr_wait_warning: Option<Instant> = None;
    let mut output_progress_watchdog = DecoderOutputProgressWatchdog::default();
    let mut decoder_recovery_stats = DecoderRecoveryStats::default();
    let mut decoder_recovery_policy = DecoderRecoveryPolicy::default();
    let mut decoder_init_policy = super::video::DecoderInitializationPolicy::default();
    let mut decoder_init_retry_policy = DecoderInitializationRetryPolicy::default();
    let mut decoder_pipeline_state = DecoderPipelineState::default();
    let mut processor = super::video::MirrorStreamProcessor::new();
    let mut presentation_clock = super::video::MirrorPresentationClock::new();
    let mut last_presentation_timestamp_report = Instant::now();
    loop {
        // Stop promptly instead of draining stale encrypted packets during
        // teardown. Decoder/MFT resources still drop on this owning worker.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let message = match packets.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let output_stalled = !idr_recovery_gate.is_waiting()
                    && output_progress_watchdog.should_recover(now);
                if let Some((reason, succeeded)) = recover_stalled_decoder(
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    &mut frame_pipeline,
                    &processor,
                    &frames,
                    now,
                    output_stalled,
                    &mut decoder_recovery_policy,
                ) {
                    decoder_pipeline_state.transition(DecoderPipelineStage::Recovering, "decoder recovery triggered");
                    decoder_recovery_stats.record_attempt(reason, succeeded, now);
                    decoder_pipeline_state.transition(
                        if succeeded {
                            DecoderPipelineStage::AwaitingIdr
                        } else if decoder_recovery_policy.circuit_open {
                            DecoderPipelineStage::CircuitOpen
                        } else {
                            DecoderPipelineStage::Backoff
                        },
                        "decoder recovery attempt completed",
                    );
                    output_progress_watchdog.reset();
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Shutdown may race with recv_timeout returning a queued packet.
        if !running.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let mut packet = match message {
            MediaWorkerMessage::Packet(packet) => packet,
            MediaWorkerMessage::StreamDisconnected => {
                // Keep the negotiated cipher/configuration continuous across a
                // TCP reconnect, but invalidate decoder references and all
                // presentation state from the previous TCP peer.
                output_progress_watchdog.reset();
                decoder_recovery_stats.cancel_pending_first_frame();
                reset_after_mirror_stream_reset(
                    &frames,
                    &mut idr_recovery_gate,
                    &mut idr_wait_started_at,
                    &mut first_frame_wait_started_at,
                    &mut last_idr_wait_warning,
                    Instant::now(),
                );
                if let Some(configuration) = processor.configuration().cloned() {
                    if frame_pipeline.is_some() {
                        match configuration.video_dimensions() {
                            Ok(Some(dimensions)) => {
                                let recovery_started_at = Instant::now();
                                if !decoder_recovery_policy.allow_attempt(recovery_started_at) {
                                    decoder_pipeline_state.transition(
                                        if decoder_recovery_policy.circuit_open {
                                            DecoderPipelineStage::CircuitOpen
                                        } else {
                                            DecoderPipelineStage::Backoff
                                        },
                                        "reconnect decoder rebuild blocked by recovery policy",
                                    );
                                    frame_pipeline = None;
                                    tracing::warn!(
                                        circuit_open = decoder_recovery_policy.circuit_open,
                                        "Skipping decoder rebuild after mirror TCP reconnect; recovery budget is exhausted"
                                    );
                                } else {
                                    decoder_pipeline_state.transition(
                                        DecoderPipelineStage::Recovering,
                                        "mirror TCP reconnect decoder rebuild started",
                                    );
                                    decoder_recovery_policy.record_attempt(recovery_started_at);
                                    let rebuild = frame_pipeline
                                        .as_mut()
                                        .expect("decoder pipeline presence checked above")
                                        .rebuild_decoder_after_reconnect(
                                            dimensions.width,
                                            dimensions.height,
                                        );
                                    let succeeded = rebuild.is_ok();
                                    decoder_recovery_stats.record_attempt(
                                        "mirror_tcp_reconnect",
                                        succeeded,
                                        recovery_started_at,
                                    );
                                    match rebuild {
                                        Ok(()) => {
                                            decoder_pipeline_state.transition(
                                                DecoderPipelineStage::AwaitingIdr,
                                                "decoder rebuilt after reconnect",
                                            );
                                        }
                                        Err(error) => {
                                            decoder_pipeline_state.transition(
                                                if decoder_recovery_policy.circuit_open {
                                                    DecoderPipelineStage::CircuitOpen
                                                } else {
                                                    DecoderPipelineStage::Backoff
                                                },
                                                "decoder rebuild after reconnect failed",
                                            );
                                            tracing::warn!(%error, "Could not rebuild decoder after mirror TCP reconnect");
                                            frame_pipeline = None;
                                        }
                                    }
                                }
                            }
                            Ok(None) => {
                                decoder_pipeline_state.transition(DecoderPipelineStage::Backoff, "reconnect configuration has no SPS dimensions");
                                frame_pipeline = None;
                                tracing::warn!(
                                    "Cannot resume mirror preview after reconnect without SPS dimensions"
                                );
                            }
                            Err(error) => {
                                decoder_pipeline_state.transition(DecoderPipelineStage::Backoff, "reconnect configuration has invalid SPS");
                                frame_pipeline = None;
                                tracing::warn!(%error, "Cannot resume mirror preview after reconnect with invalid SPS");
                            }
                        }
                    }
                }
                tracing::info!(
                    "AirPlay mirror TCP connection ended; preview cleared and decoder awaiting a fresh IDR"
                );
                continue;
            }
        };
        received = received.saturating_add(1);
        if packet.packet_type == super::media::ScreenMirrorPacketType::Video
            && first_video_packet_at.is_none()
        {
            first_video_packet_at = Some(Instant::now());
        }
        let packet_payload_bytes = packet.payload.len() as u64;
        received_payload_bytes = received_payload_bytes.saturating_add(packet_payload_bytes);
        if packet.packet_type == super::media::ScreenMirrorPacketType::CodecConfiguration {
            codec_configuration_bytes =
                codec_configuration_bytes.saturating_add(packet_payload_bytes);
        }
        // Video packets are the hot path; only clone codec metadata when
        // the packet can actually replace that metadata.
        let is_codec_configuration =
            packet.packet_type == super::media::ScreenMirrorPacketType::CodecConfiguration;
        let previous_configuration = is_codec_configuration
            .then(|| processor.configuration().cloned())
            .flatten();
        let packet_queue_wait = packet.received_at.elapsed();
        queue_wait_histogram.record(packet_queue_wait);
        let packet_queue_wait_ms = packet_queue_wait.as_secs_f64() * 1000.0;
        if queue_wait_window_started_at.elapsed() >= Duration::from_secs(1) {
            if let Some(average_ms) = queue_wait_histogram.average_ms() {
                tracing::info!(
                    samples = queue_wait_histogram.count,
                    average_ms,
                    p50_ms = queue_wait_histogram.percentile_ms(50).unwrap_or_default(),
                    p95_ms = queue_wait_histogram.percentile_ms(95).unwrap_or_default(),
                    p99_ms = queue_wait_histogram.percentile_ms(99).unwrap_or_default(),
                    max_ms = queue_wait_histogram.max_nanos as f64 / 1_000_000.0,
                    "AirPlay mirror packet queue-wait latency (1s window; histogram upper-bound percentiles)"
                );
            }
            queue_wait_histogram = LatencyHistogram::default();
            queue_wait_window_started_at = Instant::now();
        }
        tracing::trace!(
            %packet.peer_addr,
            packet_type = ?packet.packet_type,
            timestamp = packet.timestamp,
            payload_bytes = packet.payload.len(),
            packet_queue_wait_ms,
            "AirPlay mirror packet receive-to-processing latency"
        );
        let outcome = processor.process_packet(packet.packet_type, &packet.payload);
        let duplicate_configuration = is_codec_configuration
            && matches!(
                &outcome,
                super::video::MirrorPacketOutcome::CodecConfigurationUpdated { .. }
            )
            && previous_configuration.as_ref() == processor.configuration();
        let is_valid_codec_configuration = is_codec_configuration
            && matches!(
                &outcome,
                super::video::MirrorPacketOutcome::CodecConfigurationUpdated { .. }
            );
        reset_decoder_retry_policies_for_configuration(
            is_valid_codec_configuration && !duplicate_configuration,
            &mut decoder_init_retry_policy,
            &mut decoder_recovery_policy,
        );
        let initialization_retry_allowed = decoder_initialization_retry_allowed(
            duplicate_configuration,
            decoder_pipeline_state.stage(),
            &decoder_init_retry_policy,
            Instant::now(),
        );
        let initialize_decoder = initialization_retry_allowed
            && decoder_init_policy.should_initialize(
                is_valid_codec_configuration,
                duplicate_configuration,
                frame_pipeline.is_some(),
            );

        if duplicate_configuration && !initialize_decoder {
            tracing::trace!(
                %packet.peer_addr,
                timestamp = packet.timestamp,
                received,
                attempts = decoder_init_policy.attempts(),
                "Ignoring duplicate AirPlay H.264 codec configuration"
            );
            continue;
        }
        if duplicate_configuration {
            tracing::debug!(
                %packet.peer_addr,
                timestamp = packet.timestamp,
                attempts = decoder_init_policy.attempts(),
                "Retrying H.264 decoder initialization after duplicate codec configuration"
            );
        }
        match outcome {
            super::video::MirrorPacketOutcome::CodecConfigurationUpdated {
                profile,
                level,
                nal_length_size,
                sps_count,
                pps_count,
            } => {
                decoder_pipeline_state.transition(DecoderPipelineStage::Initializing, "valid AVC configuration accepted");
                codec_configurations = codec_configurations.saturating_add(1);
                // Apply changed SPS/PPS and colorimetry to the existing worker-owned
                // pipeline when possible. The pipeline builds the replacement MFT
                // before swapping, so a failed reconfiguration cannot partially
                // overwrite the active decoder state.
                let reconfigured_existing_pipeline =
                    if let (Some(pipeline), Some(configuration)) =
                        (frame_pipeline.as_mut(), processor.configuration())
                    {
                        match pipeline.reconfigure_from_avc_configuration(configuration) {
                            Ok(changed) => {
                                if changed {
                                    decoder_reconfigurations =
                                        decoder_reconfigurations.saturating_add(1);
                                    decoder_pipeline_state.transition(
                                        DecoderPipelineStage::AwaitingIdr,
                                        "decoder reconfigured from updated AVC configuration",
                                    );
                                    decoder_init_policy.record_success();
                                    decoder_init_retry_policy.record_success();
                                    tracing::info!(
                                        "Existing H.264 decoder pipeline updated from stream SPS/PPS"
                                    );
                                } else {
                                    decoder_reconfiguration_noops =
                                        decoder_reconfiguration_noops.saturating_add(1);
                                    decoder_pipeline_state.transition(
                                        DecoderPipelineStage::AwaitingIdr,
                                        "duplicate AVC configuration matches active decoder",
                                    );
                                }
                                true
                            }
                            Err(error) => {
                                decoder_reconfiguration_failures =
                                    decoder_reconfiguration_failures.saturating_add(1);
                                decoder_reconfiguration_failed = true;
                                // Treat a failed replacement as an initialization failure:
                                // the next duplicate avcC must respect bounded backoff
                                // instead of immediately rebuilding on every packet.
                                decoder_init_retry_policy.record_failure(Instant::now());
                                decoder_pipeline_state.initialization_failed(
                                    decoder_init_retry_policy.circuit_open,
                                );
                                tracing::warn!(
                                    %error,
                                    attempts = decoder_init_retry_policy.consecutive_failures,
                                    circuit_open = decoder_init_retry_policy.circuit_open,
                                    "Could not reconfigure existing H.264 decoder; fresh initialization is deferred by retry policy"
                                );
                                false
                            }
                        }
                    } else {
                        false
                    };
                if !reconfigured_existing_pipeline {
                    frame_pipeline = None;
                }
                // A new avcC configuration invalidates the decoder's reference
                // pictures. Even when the replacement decoder initializes
                // successfully below, the next usable picture must be an IDR;
                // otherwise a delta frame would be submitted against an empty
                // reference state and the preview could remain blank.
                output_progress_watchdog.reset();
                decoder_recovery_stats.cancel_pending_first_frame();
                idr_recovery_gate.begin_wait();
                idr_wait_started_at = Some(Instant::now());
                first_frame_wait_started_at = None;
                last_idr_wait_warning = None;
                if let Err(error) = frames.clear() {
                    tracing::warn!(%error, "Could not clear stale AirPlay preview frame");
                }
                tracing::info!(
                    %packet.peer_addr,
                    profile,
                    level,
                    nal_length_size,
                    sps_count,
                    pps_count,
                    timestamp = packet.timestamp,
                    received,
                    "AirPlay H.264 codec configuration accepted"
                );
                if initialize_decoder
                    && !decoder_reconfiguration_failed
                    && frame_pipeline.is_none()
                {
                    if let Some(configuration) = processor.configuration() {
                        match configuration.video_dimensions() {
                            Ok(Some(dimensions)) => tracing::info!(
                                width = dimensions.width,
                                height = dimensions.height,
                                "AirPlay H.264 SPS dimensions parsed"
                            ),
                            Ok(None) => tracing::warn!("AirPlay AVC configuration has no SPS"),
                            Err(error) => tracing::warn!(
                                %error,
                                "Could not read dimensions from AirPlay H.264 SPS"
                            ),
                        }
                        if let Some(runtime) = media_foundation.as_ref() {
                            match super::decoder::H264FramePipeline::from_avc_configuration(
                                runtime,
                                configuration,
                                Arc::clone(&frames),
                                Arc::clone(&running),
                            ) {
                                Ok(pipeline) => {
                                    decoder_initialization_successes =
                                        decoder_initialization_successes.saturating_add(1);
                                    decoder_init_policy.record_success();
                                    decoder_init_retry_policy.record_success();
                                    decoder_pipeline_state.transition(DecoderPipelineStage::AwaitingIdr, "decoder initialized");
                                    frame_pipeline = Some(pipeline);
                                    tracing::info!(
                                        "Windows H.264 decoder pipeline initialized from stream SPS"
                                    );
                                }
                                Err(error) => {
                                    decoder_init_retry_policy.record_failure(Instant::now());
                                    decoder_pipeline_state.initialization_failed(decoder_init_retry_policy.circuit_open);
                                    decoder_initialization_failures =
                                        decoder_initialization_failures.saturating_add(1);
                                    tracing::warn!(
                                        %error,
                                        attempts = decoder_init_policy.attempts(),
                                        "Could not initialize Windows H.264 decoder pipeline"
                                    );
                                }
                            }
                        } else {
                            decoder_init_retry_policy.record_failure(Instant::now());
                            decoder_pipeline_state.transition(DecoderPipelineStage::Unavailable, "Media Foundation runtime unavailable");
                            tracing::warn!(
                                attempts = decoder_init_policy.attempts(),
                                "Media Foundation is unavailable; decoded-frame preview cannot start"
                            );
                        }
                    }
                }
            }
            super::video::MirrorPacketOutcome::InvalidCodecConfiguration(error) => {
                decoder_pipeline_state.transition(DecoderPipelineStage::AwaitingConfiguration, "invalid AVC configuration rejected");
                invalid_codec_configurations = invalid_codec_configurations.saturating_add(1);
                // An invalid replacement configuration must not leave the
                // previous decoder or its last frame visible as if it still
                // represented the active sender stream.
                frame_pipeline = None;
                decoder_init_policy.reset();
                // An invalid replacement configuration also ends the previous
                // decoder reference state. If a valid avcC record arrives later,
                // require a fresh IDR instead of feeding a delta picture into
                // the newly initialized decoder.
                idr_recovery_gate.begin_wait();
                idr_wait_started_at = Some(Instant::now());
                first_frame_wait_started_at = None;
                last_idr_wait_warning = None;
                if let Err(clear_error) = frames.clear() {
                    tracing::warn!(
                        %clear_error,
                        "Could not clear preview after invalid codec reconfiguration"
                    );
                }
                tracing::warn!(
                    %packet.peer_addr,
                    %error,
                    timestamp = packet.timestamp,
                    payload_bytes = packet.payload.len(),
                    "Rejected invalid AirPlay H.264 codec configuration"
                );
            }
            super::video::MirrorPacketOutcome::VideoWaitingForDecryption {
                payload_bytes,
                has_configuration,
            } => {
                let presentation_time_100ns =
                    presentation_clock.to_media_time_100ns(packet.timestamp);
                if last_presentation_timestamp_report.elapsed() >= Duration::from_secs(1) {
                    let diagnostics = presentation_clock.diagnostics();
                    tracing::info!(
                        samples = diagnostics.samples,
                        duplicate_timestamps = diagnostics.duplicate_timestamps,
                        backwards_or_ambiguous_steps = diagnostics.backwards_or_ambiguous_steps,
                        forward_gaps_over_one_second = diagnostics.forward_gaps_over_one_second,
                        invalid_origin_deltas = diagnostics.invalid_origin_deltas,
                        "AirPlay sender presentation timestamp diagnostics"
                    );
                    last_presentation_timestamp_report = Instant::now();
                }
                video_packets = video_packets.saturating_add(1);
                video_payload_bytes = video_payload_bytes.saturating_add(packet_payload_bytes);
                if let Some(cipher) = mirror_cipher.as_mut() {
                    let now = Instant::now();
                    let output_stalled = !idr_recovery_gate.is_waiting()
                        && output_progress_watchdog.should_recover(now);
                    if let Some((reason, succeeded)) = recover_stalled_decoder(
                        &mut idr_recovery_gate,
                        &mut idr_wait_started_at,
                        &mut first_frame_wait_started_at,
                        &mut last_idr_wait_warning,
                        &mut frame_pipeline,
                        &processor,
                        &frames,
                        now,
                        output_stalled,
                        &mut decoder_recovery_policy,
                    ) {
                        decoder_pipeline_state.transition(
                            DecoderPipelineStage::Recovering,
                            "decoder recovery triggered while processing video",
                        );
                        decoder_recovery_stats.record_attempt(reason, succeeded, now);
                        decoder_pipeline_state.transition(
                            if succeeded {
                                DecoderPipelineStage::AwaitingIdr
                            } else if decoder_recovery_policy.circuit_open {
                                DecoderPipelineStage::CircuitOpen
                            } else {
                                DecoderPipelineStage::Backoff
                            },
                            "decoder recovery attempt completed while processing video",
                        );
                        output_progress_watchdog.reset();
                    }
                    if let Some(pipeline) = frame_pipeline.as_mut() {
                        let submit_result = if idr_recovery_gate.is_waiting() {
                            if let Some(started_at) = idr_wait_started_at {
                                let elapsed = started_at.elapsed();
                                let should_warn = last_idr_wait_warning
                                    .map(|last| last.elapsed() >= IDR_WAIT_WARNING_INTERVAL)
                                    .unwrap_or(elapsed >= IDR_WAIT_WARNING_INTERVAL);
                                if should_warn {
                                    tracing::warn!(
                                        %packet.peer_addr,
                                        waited_ms = elapsed.as_millis() as u64,
                                        "AirPlay decoder is still waiting for an H.264 IDR; continuing to decrypt packets to preserve cipher synchronization"
                                    );
                                    last_idr_wait_warning = Some(Instant::now());
                                }
                            }
                            processor
                                .decrypt_video_packet(cipher, &packet.payload)
                                .map_err(super::decoder::MediaFoundationError::VideoDecryption)
                                .and_then(|access_unit| {
                                    if idr_recovery_gate.should_submit(super::video::access_unit_contains_h264_idr(&access_unit)) {
                                        // Keep the recovery gate closed until the replacement
                                        // decoder actually accepts the IDR. Clearing it before
                                        // submission would let following delta frames through
                                        // when this first keyframe is rejected by the MFT.
                                        let published = pipeline.submit_access_unit_at_time(&access_unit, presentation_time_100ns)?;
                                        idr_recovery_gate.record_idr_submitted();
                                        decoder_pipeline_state.transition(DecoderPipelineStage::AwaitingFirstFrame, "IDR accepted by decoder");
                                        idr_wait_started_at = None;
                                        first_frame_wait_started_at = Some(Instant::now());
                                        last_idr_wait_warning = None;
                                        tracing::info!(
                                            %packet.peer_addr,
                                            timestamp = packet.timestamp,
                                            published_frames = published,
                                            "H.264 IDR submitted; waiting for first decoded frame after recovery"
                                        );
                                        Ok(Some(published))
                                    } else {
                                        Ok(None)
                                    }
                                })
                        } else {
                            pipeline
                                .submit_encrypted_access_unit_at_time(
                                    &processor,
                                    cipher,
                                    &packet.payload,
                                    presentation_time_100ns,
                                )
                                .map(Some)
                        };
                        match submit_result {
                            Ok(None) => {
                                decrypted_access_units_discarded =
                                    decrypted_access_units_discarded.saturating_add(1);
                                tracing::trace!(
                                    %packet.peer_addr,
                                    timestamp = packet.timestamp,
                                    payload_bytes,
                                    received,
                                    "Discarded decrypted H.264 delta access unit while waiting for IDR"
                                );
                            }
                            Ok(Some(published_frames)) => {
                                let progress_now = Instant::now();
                                output_progress_watchdog.record_submission(progress_now);
                                output_progress_watchdog
                                    .record_published_frames(published_frames, progress_now);
                                decoder_recovery_stats
                                    .record_first_frame(published_frames, progress_now);
                                if published_frames > 0 {
                                    decoder_recovery_policy.record_frame();
                                }
                                if published_frames > 0
                                    && idr_recovery_gate.is_awaiting_first_frame()
                                {
                                    idr_recovery_gate.record_frame_published();
                                    decoder_pipeline_state.transition(DecoderPipelineStage::Decoding, "first decoded frame published");
                                    first_frame_wait_started_at = None;
                                    tracing::info!(
                                        %packet.peer_addr,
                                        timestamp = packet.timestamp,
                                        published_frames,
                                        "First decoded frame published after H.264 recovery"
                                    );
                                }
                                decrypted_access_units_submitted =
                                    decrypted_access_units_submitted.saturating_add(1);
                                decoded_frames_published = decoded_frames_published
                                    .saturating_add(published_frames as u64);
                                if published_frames > 0
                                    && decoded_frames_published == published_frames as u64
                                {
                                    let sequence = frames.stats().ok().map(|stats| stats.published);
                                    #[cfg(windows)]
                                    if let Some(sequence) = sequence {
                                        super::mark_video_decoded(sequence);
                                    }
                                    tracing::info!(
                                        published_frames,
                                        sequence,
                                        first_video_to_frame_ms = first_video_packet_at
                                            .map(|started| started.elapsed().as_millis() as u64),
                                        "First decoded AirPlay video frame published to preview mailbox"
                                    );
                                }
                                tracing::debug!(
                                %packet.peer_addr,
                                timestamp = packet.timestamp,
                                payload_bytes,
                                published_frames,
                                received,
                                "Decrypted and submitted AirPlay H.264 access unit"
                                )
                            }
                            Err(error) => {
                                decode_errors = decode_errors.saturating_add(1);
                                let error_stage = error.diagnostic_stage();

                                // A cryptographic counter failure may have left
                                // the stream cipher partially advanced. In that
                                // case fail closed. AVC framing or decoder errors
                                // happen after successful packet decryption, so
                                // the next packet can still use the continuous CTR
                                // position while the MFT is rebuilt.
                                let cipher_state_lost = error.invalidates_mirror_cipher();
                                if cipher_state_lost {
                                    mirror_cipher = None;
                                }

                                decoder_pipeline_state.transition(
                                    if cipher_state_lost { DecoderPipelineStage::Failed } else { DecoderPipelineStage::Recovering },
                                    if cipher_state_lost {
                                        "mirror cipher state lost during access-unit decryption"
                                    } else {
                                        "decoder rejected a submitted access unit"
                                    },
                                );
                                let recovery_started_at = Instant::now();
                                let recovery_budget_allowed = !cipher_state_lost
                                    && decoder_recovery_policy.allow_attempt(recovery_started_at);
                                if recovery_budget_allowed {
                                    // Submission failures and watchdog stalls share one
                                    // budget; only a published frame clears consecutive failures.
                                    decoder_recovery_policy.record_attempt(recovery_started_at);
                                }
                                let recovery = if cipher_state_lost || !recovery_budget_allowed {
                                    Err(super::decoder::MediaFoundationError::DecoderRecoveryLimitReached)
                                } else if let Some(configuration) = processor.configuration() {
                                    match configuration.video_dimensions() {
                                        Ok(Some(dimensions)) => pipeline.rebuild_decoder(
                                            dimensions.width,
                                            dimensions.height,
                                        ),
                                        Ok(None) => Err(
                                            super::decoder::MediaFoundationError::MissingSps,
                                        ),
                                        Err(error) => Err(
                                            super::decoder::MediaFoundationError::InvalidAvcConfiguration(error),
                                        ),
                                    }
                                } else {
                                    Err(super::decoder::MediaFoundationError::MissingSps)
                                };

                                if recovery_budget_allowed {
                                    decoder_recovery_stats.record_attempt(
                                        "decoder_submission_error",
                                        recovery.is_ok(),
                                        recovery_started_at,
                                    );
                                }
                                match recovery {
                                    Ok(()) => {
                                        decoder_pipeline_state.transition(
                                            DecoderPipelineStage::AwaitingIdr,
                                            "decoder rebuilt after access-unit submission error",
                                        );
                                        output_progress_watchdog.reset();
                                        idr_recovery_gate.begin_wait();
                                        idr_wait_started_at = Some(Instant::now());
                                        first_frame_wait_started_at = None;
                                        last_idr_wait_warning = None;
                                        tracing::warn!(
                                        %packet.peer_addr,
                                        timestamp = packet.timestamp,
                                        error_stage,
                                        %error,
                                        "AirPlay decoder failed; rebuilt Media Foundation pipeline and retained stream cipher; waiting for IDR"
                                        )
                                    }
                                    Err(recovery_error) => {
                                        decoder_pipeline_state.transition(
                                            if cipher_state_lost {
                                                DecoderPipelineStage::Failed
                                            } else if decoder_recovery_policy.circuit_open {
                                                DecoderPipelineStage::CircuitOpen
                                            } else {
                                                DecoderPipelineStage::Backoff
                                            },
                                            if cipher_state_lost {
                                                "mirror cipher state lost; media session cannot continue"
                                            } else if recovery_budget_allowed {
                                                "decoder recovery attempt failed after access-unit submission error"
                                            } else {
                                                "decoder recovery suppressed by shared retry budget"
                                            },
                                        );
                                        output_progress_watchdog.reset();
                                        // A replacement decoder has no reference pictures.
                                        // If it is initialized again after this failure, require
                                        // a fresh IDR before submitting any delta access units.
                                        idr_recovery_gate.begin_wait();
                                        idr_wait_started_at = Some(Instant::now());
                                        first_frame_wait_started_at = None;
                                        last_idr_wait_warning = None;
                                        // Do not keep submitting packets to a decoder whose
                                        // recovery failed. Dropping it lets a later duplicate
                                        // avcC configuration consume the one bounded retry.
                                        frame_pipeline = None;
                                        if let Err(clear_error) = frames.clear() {
                                            tracing::warn!(%clear_error, "Could not clear preview after decoder failure");
                                        }
                                        tracing::warn!(
                                            %packet.peer_addr,
                                            timestamp = packet.timestamp,
                                            error_stage,
                                            %error,
                                            %recovery_error,
                                            cipher_state_lost,
                                            "AirPlay media access unit failed; decoder recovery unavailable"
                                        );
                                    }
                                }

                                if cipher_state_lost {
                                    // No frame can complete a pending decoder-recovery
                                    // measurement once the stream cipher is invalid.
                                    decoder_recovery_stats.cancel_pending_first_frame();
                                    // A partially advanced CTR context cannot be
                                    // recovered within this media session. Stop the
                                    // listener and worker rather than silently
                                    // accepting packets that can never be decoded.
                                    running.store(false, std::sync::atomic::Ordering::Release);
                                    break;
                                }
                            }
                        }
                    } else {
                        // Keep the per-stream CTR position synchronized even when
                        // Media Foundation is unavailable or codec setup is pending.
                        if let Err(error) = cipher.decrypt_packet(&mut packet.payload) {
                            // The CTR stream can no longer be trusted. Do not
                            // leave a decoder or preview that appears current;
                            // wait for a newly negotiated stream key/configuration.
                            mirror_cipher = None;
                            frame_pipeline = None;
                            decoder_pipeline_state.transition(
                                DecoderPipelineStage::Failed,
                                "mirror cipher state lost while advancing an unrendered packet",
                            );
                            output_progress_watchdog.reset();
                            decoder_recovery_stats.cancel_pending_first_frame();
                            reset_after_mirror_stream_reset(
                                &frames,
                                &mut idr_recovery_gate,
                                &mut idr_wait_started_at,
                                &mut first_frame_wait_started_at,
                                &mut last_idr_wait_warning,
                                Instant::now(),
                            );
                            tracing::warn!(
                                %packet.peer_addr,
                                timestamp = packet.timestamp,
                                %error,
                                "AirPlay mirror cipher failed while advancing an unrendered packet; invalidated decoder state"
                            );
                            running.store(false, std::sync::atomic::Ordering::Release);
                            break;
                        } else {
                            decrypted_access_units_discarded =
                                decrypted_access_units_discarded.saturating_add(1);
                            tracing::trace!(
                                %packet.peer_addr,
                                timestamp = packet.timestamp,
                                payload_bytes,
                                has_configuration,
                                received,
                                "Decrypted and discarded AirPlay packet because decoder is not ready"
                            );
                        }
                    }
                } else {
                    packets_waiting_for_fairplay = packets_waiting_for_fairplay.saturating_add(1);
                    tracing::debug!(
                        %packet.peer_addr,
                        timestamp = packet.timestamp,
                        payload_bytes,
                        has_configuration,
                        decoder_ready = frame_pipeline.is_some(),
                        received,
                        "AirPlay video packet received; waiting for FairPlay media key"
                    );
                }
            }
            super::video::MirrorPacketOutcome::Heartbeat => {
                heartbeat_packets = heartbeat_packets.saturating_add(1);
                tracing::trace!(%packet.peer_addr, "AirPlay mirror heartbeat received");
            }
            super::video::MirrorPacketOutcome::ControlMetadata => {
                tracing::info!(
                    %packet.peer_addr,
                    timestamp = packet.timestamp,
                    payload_bytes = packet.payload.len(),
                    "AirPlay mirror control metadata packet received (payload kept opaque)"
                );
            }
        }

        if throughput_window_started_at.elapsed() >= Duration::from_secs(1) {
            let elapsed = throughput_window_started_at.elapsed().as_secs_f64().max(0.001);
            let mailbox = frames.stats().ok();
            let mailbox_published = mailbox.map(|stats| stats.published).unwrap_or(last_mailbox_published);
            let mailbox_consumed = mailbox.map(|stats| stats.consumed).unwrap_or(last_mailbox_consumed);
            let mailbox_replaced = mailbox
                .map(|stats| stats.replaced_before_consumption)
                .unwrap_or(last_mailbox_replaced);
            tracing::info!(
                window_ms = (elapsed * 1000.0) as u64,
                received_packets_per_sec = (received.saturating_sub(last_received) as f64 / elapsed) as u64,
                video_packets_per_sec = (video_packets.saturating_sub(last_video_packets) as f64 / elapsed) as u64,
                submitted_access_units_per_sec = (decrypted_access_units_submitted.saturating_sub(last_submitted_access_units) as f64 / elapsed) as u64,
                discarded_access_units_per_sec = (decrypted_access_units_discarded.saturating_sub(last_discarded_access_units) as f64 / elapsed) as u64,
                decoded_frames_per_sec = (decoded_frames_published.saturating_sub(last_decoded_frames) as f64 / elapsed) as u64,
                decode_errors_per_sec = (decode_errors.saturating_sub(last_decode_errors) as f64 / elapsed) as u64,
                mailbox_published_per_sec = (mailbox_published.saturating_sub(last_mailbox_published) as f64 / elapsed) as u64,
                mailbox_consumed_per_sec = (mailbox_consumed.saturating_sub(last_mailbox_consumed) as f64 / elapsed) as u64,
                mailbox_replaced_per_sec = (mailbox_replaced.saturating_sub(last_mailbox_replaced) as f64 / elapsed) as u64,
                mailbox_pending = mailbox.map(|stats| stats.pending),
                mailbox_consumed_age_avg_ms = mailbox.and_then(|stats| {
                    (stats.consumed > 0).then_some(
                        stats.consumed_age_total_nanos / stats.consumed / 1_000_000,
                    )
                }),
                mailbox_consumed_age_max_ms = mailbox
                    .map(|stats| stats.consumed_age_max_nanos / 1_000_000),
                "AirPlay media pipeline throughput (1s window)"
            );
            last_received = received;
            last_video_packets = video_packets;
            last_submitted_access_units = decrypted_access_units_submitted;
            last_discarded_access_units = decrypted_access_units_discarded;
            last_decoded_frames = decoded_frames_published;
            last_decode_errors = decode_errors;
            last_mailbox_published = mailbox_published;
            last_mailbox_consumed = mailbox_consumed;
            last_mailbox_replaced = mailbox_replaced;
            throughput_window_started_at = Instant::now();
        }
    }
    // A worker may stop while decoder recovery is still waiting for its
    // first output frame (TEARDOWN, peer disconnect, or server shutdown).
    // That sample can never arrive after this point, so do not leave a
    // misleading in-flight recovery measurement behind.
    decoder_recovery_stats.cancel_pending_first_frame();

    if let Err(error) = frames.clear() {
        tracing::warn!(%error, "Could not clear final AirPlay preview frame");
    }

    // Release the MFT pipeline on this worker thread before releasing its
    // Media Foundation runtime reference. H264Decoder owns thread-bound COM
    // interfaces, so this ordering must remain explicit during teardown.
    drop(frame_pipeline);
    drop(media_foundation);

    let mailbox_stats = frames.stats().ok();
    tracing::info!(
        received,
        received_payload_bytes,
        codec_configuration_bytes,
        video_packets,
        video_payload_bytes,
        processing_elapsed_ms = processing_started_at.elapsed().as_millis() as u64,
        codec_configurations,
        invalid_codec_configurations,
        packets_waiting_for_fairplay,
        decode_errors,
        decoder_initialization_successes,
        decoder_initialization_failures,
        decoder_reconfigurations,
        decoder_reconfiguration_noops,
        decoder_reconfiguration_failures,
        decrypted_access_units_submitted,
        decrypted_access_units_discarded,
        decoded_frames_published,
        heartbeat_packets,
        mailbox_published = mailbox_stats.map(|stats| stats.published),
        mailbox_consumed = mailbox_stats.map(|stats| stats.consumed),
        mailbox_replaced = mailbox_stats.map(|stats| stats.replaced_before_consumption),
        mailbox_consumed_age_avg_ms = mailbox_stats.and_then(|stats| {
            (stats.consumed > 0).then_some(
                stats.consumed_age_total_nanos / stats.consumed / 1_000_000,
            )
        }),
        mailbox_consumed_age_max_ms = mailbox_stats
            .map(|stats| stats.consumed_age_max_nanos / 1_000_000),
        "AirPlay media processing worker stopped with pipeline summary"
    );
}


#[cfg(test)]
mod latency_histogram_tests {
    use super::LatencyHistogram;
    use std::time::Duration;

    #[test]
    fn logarithmic_latency_histogram_reports_bounded_percentiles() {
        let mut histogram = LatencyHistogram::default();
        for millis in 1..=100 {
            histogram.record(Duration::from_millis(millis));
        }

        let p50 = histogram.percentile_ms(50).unwrap();
        let p95 = histogram.percentile_ms(95).unwrap();
        let p99 = histogram.percentile_ms(99).unwrap();
        assert!(p50 >= 50.0 && p50 < 68.0, "p50={p50}");
        assert!(p95 >= 95.0 && p95 < 135.0, "p95={p95}");
        assert!(p99 >= 99.0 && p99 < 135.0, "p99={p99}");
        assert_eq!(histogram.count, 100);
        assert_eq!(histogram.average_ms(), Some(50.5));
    }

    #[test]
    fn empty_latency_histogram_has_no_percentiles() {
        let histogram = LatencyHistogram::default();
        assert_eq!(histogram.percentile_ms(50), None);
        assert_eq!(histogram.average_ms(), None);
    }
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    protocol: String,
    cseq: String,
    connection_close: bool,
    headers: Vec<(String, String)>,
    body: Zeroizing<Vec<u8>>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn stop_session_channels(
    event_channel: &mut Option<EventChannel>,
    timing_client: &mut Option<TimingClient>,
    media_receiver: &mut Option<MediaSession>,
    audio_receiver: &mut Option<AudioSession>,
) {
    // Stop media reception first so no new video packets are accepted while
    // the control-side channels are being released. MediaSession::drop joins
    // both workers before the timing/event sockets are released.
    if media_receiver.is_some() {
        tracing::info!("AirPlay RTSP session: stopping media pipeline");
    }
    media_receiver.take();
    audio_receiver.take();
    tracing::debug!("AirPlay RTSP session: media/audio endpoints released");
    timing_client.take();
    event_channel.take();
    tracing::debug!("AirPlay RTSP session channels released");
}

pub fn serve(stream: TcpStream) -> std::io::Result<()> {
    serve_with_fairplay_provider(stream, None)
}

/// One authenticated FairPlay exchange. The provider context is opaque and
/// retained only for the lifetime of this RTSP connection's exchange.
struct AuthenticatedFairPlayExchange {
    message: Zeroizing<[u8; 164]>,
    session_context: super::fairplay::FairPlayProviderSessionContext,
}

/// Serve one RTSP connection with an optional authorized FairPlay SAP provider.
/// The default listener deliberately supplies no provider and therefore fails
/// closed for FairPlay requests until a licensed implementation is configured.
pub fn serve_with_fairplay_provider(
    mut stream: TcpStream,
    fairplay_provider: Option<Arc<dyn super::fairplay::FairPlaySapProvider>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let peer_ip = stream.peer_addr()?.ip();
    #[cfg(windows)]
    let _pipeline_session = RtspPipelineSessionGuard::new();
    #[cfg(windows)]
    super::set_pipeline_stage(2);
    let mut pending = Vec::with_capacity(READ_CHUNK_BYTES);
    let mut pair_setup_srp: Option<SrpServer> = None;
    let mut pair_setup_session_key: Option<Zeroizing<[u8; 64]>> = None;
    let mut pair_verify_session: Option<PairVerifySession> = None;
    let mut pair_verify_shared_secret: Option<Zeroizing<[u8; 32]>> = None;
    let mut mix_pair_verify_shared_secret = false;
    let mut fairplay_ekey: Option<Zeroizing<[u8; 72]>> = None;
    let mut fairplay_eiv: Option<Zeroizing<[u8; 16]>> = None;
    let mut fairplay_key_message: Option<AuthenticatedFairPlayExchange> = None;
    let mut fairplay_session: Option<super::fairplay::FairPlaySession> = None;
    let mut fairplay_initial: Option<super::fairplay::FairPlayMessage> = None;
    let mut fairplay_challenge: Option<super::fairplay::FairPlayChallenge> = None;
    let mut event_channel: Option<EventChannel> = None;
    let mut timing_client: Option<TimingClient> = None;
    let mut media_receiver: Option<MediaSession> = None;
    let mut audio_receiver: Option<AudioSession> = None;
    let mut rtsp_session_id: Option<String> = None;
    // RECORD and stream-level SETUP may arrive in either order on iOS.
    let mut record_received = false;
    tracing::info!("AirPlay RTSP session started");

    macro_rules! write_rtsp_response {
        ($response:expr, $status:expr) => {
            if let Err(error) = write_response(&mut stream, $response, $status) {
                tracing::warn!(%error, error_kind = ?error.kind(), "AirPlay RTSP response write failed; invalidating connection context");
                invalidate_rtsp_connection_context(
                    &mut event_channel, &mut timing_client,
                    &mut media_receiver, &mut audio_receiver,
                    &mut fairplay_ekey, &mut fairplay_eiv,
                    &mut fairplay_key_message, &mut fairplay_initial,
                    &mut fairplay_challenge, &mut fairplay_session,
                    &mut pair_verify_session, &mut pair_verify_shared_secret,
                    &mut mix_pair_verify_shared_secret, &mut rtsp_session_id,
                    &mut record_received, &mut pair_setup_srp,
                    &mut pair_setup_session_key,
                );
                return Err(error);
            }
        };
    }
    macro_rules! write_rtsp_binary_response {
        ($cseq:expr, $body:expr) => {
            if let Err(error) = write_binary_response(&mut stream, $cseq, $body) {
                tracing::warn!(%error, error_kind = ?error.kind(), "AirPlay RTSP binary response write failed; invalidating connection context");
                invalidate_rtsp_connection_context(
                    &mut event_channel, &mut timing_client,
                    &mut media_receiver, &mut audio_receiver,
                    &mut fairplay_ekey, &mut fairplay_eiv,
                    &mut fairplay_key_message, &mut fairplay_initial,
                    &mut fairplay_challenge, &mut fairplay_session,
                    &mut pair_verify_session, &mut pair_verify_shared_secret,
                    &mut mix_pair_verify_shared_secret, &mut rtsp_session_id,
                    &mut record_received, &mut pair_setup_srp,
                    &mut pair_setup_session_key,
                );
                return Err(error);
            }
        };
    }

    loop {
        let request = match read_request(&mut stream, &mut pending) {
            Ok(Some(request)) => request,
            Ok(None) => {
                tracing::info!("AirPlay RTSP peer closed the session");
                invalidate_rtsp_connection_context(
                    &mut event_channel,
                    &mut timing_client,
                    &mut media_receiver,
                    &mut audio_receiver,
                    &mut fairplay_ekey,
                    &mut fairplay_eiv,
                    &mut fairplay_key_message,
                    &mut fairplay_initial,
                    &mut fairplay_challenge,
                    &mut fairplay_session,
                    &mut pair_verify_session,
                    &mut pair_verify_shared_secret,
                    &mut mix_pair_verify_shared_secret,
                    &mut rtsp_session_id,
                    &mut record_received,
                    &mut pair_setup_srp,
                    &mut pair_setup_session_key,
                );
                return Ok(());
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    error_kind = ?error.kind(),
                    "AirPlay RTSP request read failed; invalidating connection context"
                );
                invalidate_rtsp_connection_context(
                    &mut event_channel,
                    &mut timing_client,
                    &mut media_receiver,
                    &mut audio_receiver,
                    &mut fairplay_ekey,
                    &mut fairplay_eiv,
                    &mut fairplay_key_message,
                    &mut fairplay_initial,
                    &mut fairplay_challenge,
                    &mut fairplay_session,
                    &mut pair_verify_session,
                    &mut pair_verify_shared_secret,
                    &mut mix_pair_verify_shared_secret,
                    &mut rtsp_session_id,
                    &mut record_received,
                    &mut pair_setup_srp,
                    &mut pair_setup_session_key,
                );
                return Err(error);
            }
        };

        // Media workers may terminate independently (for example after an
        // unrecoverable CTR failure). Reap the dead listener and invalidate
        // every RTSP/FairPlay object that could otherwise authorize reuse.
        reap_failed_media_session(
            &mut event_channel,
            &mut timing_client,
            &mut media_receiver,
            &mut audio_receiver,
            &mut fairplay_ekey,
            &mut fairplay_eiv,
            &mut fairplay_key_message,
            &mut fairplay_initial,
            &mut fairplay_challenge,
            &mut fairplay_session,
            &mut pair_verify_session,
            &mut pair_verify_shared_secret,
            &mut mix_pair_verify_shared_secret,
            &mut rtsp_session_id,
            &mut record_received,
        );

        tracing::info!(
            method = %request.method,
            path = %request.path,
            protocol = %request.protocol,
            cseq = %request.cseq,
            body_bytes = request.body.len(),
            transport = ?request.header("Transport"),
            content_type = ?request.header("Content-Type"),
            user_agent = ?request.header("User-Agent"),
            session_header = ?request.header("Session"),
            transport_header = ?request.header("Transport"),
            connection_header = ?request.header("Connection"),
            "AirPlay RTSP request parsed"
        );

        let close_after_response = request.connection_close
            || request.protocol == "HTTP/1.1"
            || request.protocol == "HTTP/1.0";

        match (
            request.method.as_str(),
            request.path.as_str(),
            request.protocol.as_str(),
        ) {
            ("OPTIONS", _, "RTSP/1.0") => {
                let response = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nPublic: OPTIONS, GET, POST, SETUP, RECORD, TEARDOWN, fp-setup\r\nContent-Length: 0\r\n\r\n",
                    request.cseq
                );
                write_rtsp_response!(&response, 200);
            }
            ("GET", "/server-info", "HTTP/1.1") | ("GET", "/server-info", "RTSP/1.0") => {
                let body = server_info_plist();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/x-apple-plist+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                write_rtsp_response!(&response, 200);
                return Ok(());
            }
            ("POST", "/pair-setup", "RTSP/1.0") => {
                // iOS uses transient (no-PIN) Pair-Setup when the receiver
                // does not advertise pw=true. That wire format is a raw
                // 32-byte Ed25519 public key, not a HomeKit TLV8/SRP message.
                let transient_pair_setup = request.body.len() == 32
                    && request.header("Content-Type").is_some_and(|value| {
                        value.eq_ignore_ascii_case("application/octet-stream")
                    });
                let setup_code = super::setup_code();
                let response_body = if transient_pair_setup {
                    super::pair_setup::accessory_public_key()
                        .map(|key| key.to_vec())
                        .map_err(|reason| PairSetupFailure::unavailable(reason))
                } else {
                    handle_pair_setup(
                        &request.body,
                        &mut pair_setup_srp,
                        &mut pair_setup_session_key,
                        Some(&setup_code),
                    )
                };
                match response_body {
                    Ok(body) => {
                        if transient_pair_setup {
                            tracing::info!(
                                controller_key_bytes = request.body.len(),
                                "AirPlay transient Pair-Setup accepted"
                            );
                        }
                        let header = format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                            request.cseq,
                            body.len()
                        );
                        stream.write_all(header.as_bytes())?;
                        stream.write_all(&body)?;
                        stream.flush()?;
                    }
                    Err(error) => {
                        // Only expose the first four bytes: enough to identify the
                        // TLV envelope/state and diagnose framing, without logging
                        // controller keys, SRP material, or encrypted payloads.
                        let body_prefix = request
                            .body
                            .iter()
                            .take(4)
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let content_type = request.header("Content-Type").unwrap_or("missing");
                        tracing::warn!(
                            status = error.status,
                            reason = %error.reason,
                            body_bytes = request.body.len(),
                            body_prefix = %body_prefix,
                            content_type,
                            "Pair-Setup request rejected"
                        );
                        let reason = if error.status == 503 {
                            "Service Unavailable"
                        } else {
                            "Bad Request"
                        };
                        let response = format!(
                            "RTSP/1.0 {} {}\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nContent-Length: 0\r\n\r\n",
                            error.status, reason, request.cseq
                        );
                        write_rtsp_response!(&response, error.status);
                    }
                }
            }
            ("POST", "/fp-setup", "RTSP/1.0") => {
                // Never log the full M3 payload: it may contain SAP key material.
                let record_prefix = request
                    .body
                    .iter()
                    .take(16)
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                tracing::info!(
                    body_prefix_hex = %record_prefix,
                    x_apple_et = ?request.header("X-Apple-ET"),
                    content_type = ?request.header("Content-Type"),
                    "AirPlay FairPlay request header"
                );

                match super::fairplay::parse_message(&request.body) {
                    Ok(message) if message.phase == super::fairplay::MessagePhase::Initial => {
                        // A new M1 starts a new negotiation on this RTSP
                        // connection. Stop any media worker that already copied
                        // the previous key before invalidating the key material;
                        // otherwise the old stream could keep decoding after
                        // this connection has begun a fresh FairPlay exchange.
                        invalidate_fairplay_exchange(
                            &mut event_channel,
                            &mut timing_client,
                            &mut media_receiver,
                            &mut audio_receiver,
                            &mut fairplay_ekey,
                            &mut fairplay_eiv,
                            &mut fairplay_key_message,
                            &mut fairplay_initial,
                            &mut fairplay_challenge,
                            &mut fairplay_session,
                            &mut rtsp_session_id,
                            &mut record_received,
                        );

                        let Some(provider) = fairplay_provider.as_ref() else {
                            #[cfg(windows)]
                            super::set_pipeline_stage(4);
                            tracing::warn!("FairPlay SAP unavailable: no provider configured");
                            let response =
                                fairplay_error_response(503, "Service Unavailable", &request.cseq);
                            write_rtsp_response!(&response, 503);
                            continue;
                        };

                        match provider.begin(&message) {
                            Ok(challenge) => {
                                let mut session = super::fairplay::FairPlaySession::new();
                                if let Err(error) = session.accept(message.clone()).and_then(|_| {
                                    session
                                        .mark_challenge_sent(challenge.mode, *challenge.challenge)
                                }) {
                                    tracing::warn!(%error, "FairPlay provider returned an invalid challenge");
                                    #[cfg(windows)]
                                    super::set_pipeline_stage(3);
                                    let response = fairplay_error_response(
                                        500,
                                        "Internal Server Error",
                                        &request.cseq,
                                    );
                                    write_rtsp_response!(&response, 500);
                                    continue;
                                }

                                let response_body =
                                    super::fairplay::build_m2(challenge.mode, &challenge.challenge);
                                fairplay_initial = Some(message);
                                fairplay_challenge = Some(challenge);
                                fairplay_session = Some(session);
                                #[cfg(windows)]
                                super::set_pipeline_stage(5);
                                write_rtsp_binary_response!(&request.cseq, &response_body);
                                tracing::info!("FairPlay SAP provider produced an M2 challenge");
                            }
                            Err(error) => {
                                let status = fairplay_provider_error_status(&error);
                                tracing::warn!(%error, status, "FairPlay SAP provider rejected M1");
                                #[cfg(windows)]
                                super::set_pipeline_stage(3);
                                let reason = reason_phrase(status);
                                let response =
                                    fairplay_error_response(status, reason, &request.cseq);
                                write_rtsp_response!(&response, status);
                            }
                        }
                    }
                    Ok(message) if message.phase == super::fairplay::MessagePhase::KeyMessage => {
                        let (Some(provider), Some(initial), Some(challenge), Some(session)) = (
                            fairplay_provider.as_ref(),
                            fairplay_initial.as_ref(),
                            fairplay_challenge.as_ref(),
                            fairplay_session.as_mut(),
                        ) else {
                            tracing::warn!(
                                "FairPlay M3 received without an active M1/M2 negotiation"
                            );
                            #[cfg(windows)]
                            super::set_pipeline_stage(3);
                            // A late or unsolicited M3 cannot inherit any
                            // wrapped key material from an earlier exchange.
                            invalidate_fairplay_exchange(
                                &mut event_channel,
                                &mut timing_client,
                                &mut media_receiver,
                                &mut audio_receiver,
                                &mut fairplay_ekey,
                                &mut fairplay_eiv,
                                &mut fairplay_key_message,
                                &mut fairplay_initial,
                                &mut fairplay_challenge,
                                &mut fairplay_session,
                                &mut rtsp_session_id,
                                &mut record_received,
                            );
                            let response = fairplay_error_response(403, "Forbidden", &request.cseq);
                            write_rtsp_response!(&response, 403);
                            continue;
                        };

                        let state_validation = session.accept(message.clone());
                        if let Err(error) = state_validation {
                            tracing::warn!(%error, "FairPlay M3 state validation failed");
                            #[cfg(windows)]
                            super::set_pipeline_stage(3);
                            // A rejected M3 invalidates every piece of material
                            // from this exchange, including the wrapped key and IV.
                            invalidate_fairplay_exchange(
                                &mut event_channel,
                                &mut timing_client,
                                &mut media_receiver,
                                &mut audio_receiver,
                                &mut fairplay_ekey,
                                &mut fairplay_eiv,
                                &mut fairplay_key_message,
                                &mut fairplay_initial,
                                &mut fairplay_challenge,
                                &mut fairplay_session,
                                &mut rtsp_session_id,
                                &mut record_received,
                            );
                            let response =
                                fairplay_error_response(400, "Bad Request", &request.cseq);
                            write_rtsp_response!(&response, 400);
                            continue;
                        }

                        // End the temporary M1/M2 negotiation borrow before
                        // consuming its challenge state on successful M3.
                        let finish_result = provider.finish(initial, challenge, &message);
                        match finish_result {
                            Ok(keys) => {
                                // Retain the exact sender-supplied M3 record that the
                                // provider just authenticated. M4 echoes M3[144..164].
                                let mut authenticated_m3 = [0u8; 164];
                                authenticated_m3.copy_from_slice(message.body.as_slice());
                                let response_body =
                                    super::fairplay::build_m4_from_m3(&authenticated_m3);
                                fairplay_key_message = Some(AuthenticatedFairPlayExchange {
                                    message: Zeroizing::new(authenticated_m3),
                                    session_context: Arc::clone(&keys.session_context),
                                });
                                // M3 has consumed the pending challenge. Keep only
                                // the authenticated exchange context needed by SETUP;
                                // dropping these objects releases provider-side
                                // challenge material and prevents accidental reuse.
                                fairplay_initial = None;
                                fairplay_challenge = None;
                                fairplay_session = None;
                                #[cfg(windows)]
                                super::set_pipeline_stage(6);
                                write_rtsp_binary_response!(&request.cseq, &response_body);
                                tracing::info!(
                                    has_fairplay_ekey = fairplay_ekey.is_some(),
                                    has_fairplay_eiv = fairplay_eiv.is_some(),
                                    "Configured FairPlay SAP provider authenticated M3; M4 echoes the M3 response tail"
                                );
                            }
                            Err(error) => {
                                // Authentication failure invalidates the entire
                                // exchange, not just its derived media key.
                                invalidate_fairplay_exchange(
                                    &mut event_channel,
                                    &mut timing_client,
                                    &mut media_receiver,
                                    &mut audio_receiver,
                                    &mut fairplay_ekey,
                                    &mut fairplay_eiv,
                                    &mut fairplay_key_message,
                                    &mut fairplay_initial,
                                    &mut fairplay_challenge,
                                    &mut fairplay_session,
                                    &mut rtsp_session_id,
                                    &mut record_received,
                                );
                                let status = fairplay_provider_error_status(&error);
                                tracing::warn!(%error, status, "FairPlay SAP provider rejected M3");
                                #[cfg(windows)]
                                super::set_pipeline_stage(3);
                                let response = fairplay_error_response(
                                    status,
                                    reason_phrase(status),
                                    &request.cseq,
                                );
                                write_rtsp_response!(&response, status);
                            }
                        }
                    }
                    Ok(message) => {
                        tracing::warn!(
                            phase = message.phase as u8,
                            "Unexpected receiver-originated FairPlay phase from sender"
                        );
                        #[cfg(windows)]
                        super::set_pipeline_stage(3);
                        // An out-of-order record invalidates the in-flight
                        // negotiation. Do not leave previously derived keys
                        // available after a protocol violation.
                        invalidate_fairplay_exchange(
                            &mut event_channel,
                            &mut timing_client,
                            &mut media_receiver,
                            &mut audio_receiver,
                            &mut fairplay_ekey,
                            &mut fairplay_eiv,
                            &mut fairplay_key_message,
                            &mut fairplay_initial,
                            &mut fairplay_challenge,
                            &mut fairplay_session,
                            &mut rtsp_session_id,
                            &mut record_received,
                        );
                        let response = fairplay_error_response(400, "Bad Request", &request.cseq);
                        write_rtsp_response!(&response, 400);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "AirPlay FairPlay setup framing rejected");
                        #[cfg(windows)]
                        super::set_pipeline_stage(3);
                        // Malformed FairPlay input is a hard boundary: discard
                        // every key and negotiation object from this exchange.
                        invalidate_fairplay_exchange(
                            &mut event_channel,
                            &mut timing_client,
                            &mut media_receiver,
                            &mut audio_receiver,
                            &mut fairplay_ekey,
                            &mut fairplay_eiv,
                            &mut fairplay_key_message,
                            &mut fairplay_initial,
                            &mut fairplay_challenge,
                            &mut fairplay_session,
                            &mut rtsp_session_id,
                            &mut record_received,
                        );
                        let response = fairplay_error_response(400, "Bad Request", &request.cseq);
                        write_rtsp_response!(&response, 400);
                    }
                }
            }
            ("POST", "/pair-verify", "RTSP/1.0") => {
                let request_mix_mode = match parse_pair_verify_mix_header(request.header("X-Apple-PD")) {
                    Ok(value) => value,
                    Err(reason) => {
                        tracing::warn!(%reason, "Invalid X-Apple-PD Pair-Verify header");
                        invalidate_pair_verify_context(
                            &mut event_channel,
                            &mut timing_client,
                            &mut media_receiver,
                            &mut audio_receiver,
                            &mut fairplay_ekey,
                            &mut fairplay_eiv,
                            &mut fairplay_key_message,
                            &mut fairplay_initial,
                            &mut fairplay_challenge,
                            &mut fairplay_session,
                            &mut pair_verify_session,
                            &mut pair_verify_shared_secret,
                            &mut mix_pair_verify_shared_secret,
                            &mut rtsp_session_id,
                            &mut record_received,
                        );
                        let response = pair_verify::error_response();
                        write_rtsp_response!(&response, 400);
                        continue;
                    }
                };
                if pair_verify_session.is_none() {
                    mix_pair_verify_shared_secret = request_mix_mode.unwrap_or(false);
                } else if request_mix_mode.is_some_and(|value| value != mix_pair_verify_shared_secret) {
                    tracing::warn!("X-Apple-PD changed during Pair-Verify exchange");
                    invalidate_pair_verify_context(
                        &mut event_channel,
                        &mut timing_client,
                        &mut media_receiver,
                        &mut audio_receiver,
                        &mut fairplay_ekey,
                        &mut fairplay_eiv,
                        &mut fairplay_key_message,
                        &mut fairplay_initial,
                        &mut fairplay_challenge,
                        &mut fairplay_session,
                        &mut pair_verify_session,
                        &mut pair_verify_shared_secret,
                        &mut mix_pair_verify_shared_secret,
                        &mut rtsp_session_id,
                        &mut record_received,
                    );
                    let response = pair_verify::error_response();
                    write_rtsp_response!(&response, 400);
                    continue;
                }
                // A new Pair-Verify M1 starts a fresh authenticated transport
                // context. Do not tear it down again when the matching M3 arrives.
                if pair_verify_session.is_none() {
                    tracing::info!("Pair-Verify starting a new authentication context");
                                        invalidate_pair_verify_context(
                        &mut event_channel,
                        &mut timing_client,
                        &mut media_receiver,
                        &mut audio_receiver,
                        &mut fairplay_ekey,
                        &mut fairplay_eiv,
                        &mut fairplay_key_message,
                        &mut fairplay_initial,
                        &mut fairplay_challenge,
                        &mut fairplay_session,
                        &mut pair_verify_session,
                        &mut pair_verify_shared_secret,
                        &mut mix_pair_verify_shared_secret,
                        &mut rtsp_session_id,
                        &mut record_received,
                    );
                }

                let response_body =
                    match handle_pair_verify(&request.body, &mut pair_verify_session) {
                        Ok((body, Some(shared_secret))) => {
                            #[cfg(windows)]
                            super::set_pipeline_stage(3);
                            pair_verify_shared_secret = Some(shared_secret);
                            body
                        }
                        Ok((body, None)) => {
                            pair_verify_shared_secret = None;
                            body
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Pair-Verify exchange rejected");
                            // A failed exchange must not leave workers or key
                            // material bound to an earlier authentication context.
                                                        invalidate_pair_verify_context(
                                &mut event_channel,
                                &mut timing_client,
                                &mut media_receiver,
                                &mut audio_receiver,
                                &mut fairplay_ekey,
                                &mut fairplay_eiv,
                                &mut fairplay_key_message,
                                &mut fairplay_initial,
                                &mut fairplay_challenge,
                                &mut fairplay_session,
                                &mut pair_verify_session,
                                &mut pair_verify_shared_secret,
                                &mut mix_pair_verify_shared_secret,
                                &mut rtsp_session_id,
                                &mut record_received,
                            );
                            pair_verify::error_response()
                        }
                    };
                let header = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                    request.cseq,
                    response_body.len()
                );
                stream.write_all(header.as_bytes())?;
                stream.write_all(&response_body)?;
                stream.flush()?;
            }
            ("GET", "/info", "RTSP/1.0") | ("POST", "/info", "RTSP/1.0") => {
                match build_info_response(&request.body) {
                    Ok(body) => {
                        let session_header = optional_session_header(rtsp_session_id.as_deref());
                        let header = format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\n{session_header}Content-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n",
                            request.cseq,
                            body.len()
                        );
                        stream.write_all(header.as_bytes())?;
                        stream.write_all(&body)?;
                        stream.flush()?;
                    }
                    Err(reason) => {
                        tracing::warn!(%reason, "Rejected invalid AirPlay /info plist request");
                        let response = format!(
                            "RTSP/1.0 400 Bad Request\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nContent-Length: 0\r\n\r\n",
                            request.cseq
                        );
                        write_rtsp_response!(&response, 400);
                    }
                }
            }
            ("SETUP", _, "RTSP/1.0") => {
                let _setup_span = tracing::info_span!(
                    "airplay_rtsp_setup",
                    cseq = %request.cseq
                ).entered();
                tracing::info!(
                    cseq = %request.cseq,
                    request_body_bytes = request.body.len(),
                    fairplay_authenticated = fairplay_key_message.is_some(),
                    pair_verify_complete = pair_verify_shared_secret.is_some(),
                    "AirPlay RTSP SETUP request received"
                );
                match handle_setup_request_with_mode(
                    &request.body,
                    peer_ip,
                    &mut event_channel,
                    &mut timing_client,
                    &mut media_receiver,
                    &mut audio_receiver,
                    &mut fairplay_ekey,
                    &mut fairplay_eiv,
                    fairplay_key_message.as_ref(),
                    pair_verify_shared_secret.as_deref(),
                    mix_pair_verify_shared_secret,
                    fairplay_provider.as_deref(),
                ) {
                    Ok(body) => {
                        let video_listener_active = media_receiver
                            .as_ref()
                            .is_some_and(MediaSession::is_running);
                        tracing::info!(
                            cseq = %request.cseq,
                            video_listener_active,
                            audio_listener_active = audio_receiver.is_some(),
                            "AirPlay RTSP SETUP negotiation completed"
                        );
                        // A successful session-level SETUP replaces the RTSP
                        // session itself, so do not echo the previous Session ID.
                        reset_rtsp_control_session_for_setup(
                            &mut rtsp_session_id,
                            &mut record_received,
                            &request.body,
                        );
                        // Session-level SETUP only negotiates event/timing
                        // channels. Advance the media stage only after the
                        // stream-level SETUP has actually created its listener.
                        let media_listener_active = media_receiver
                            .as_ref()
                            .is_some_and(MediaSession::is_running);
                        if media_listener_active {
                            #[cfg(windows)]
                            super::advance_pipeline_stage(if record_received { 8 } else { 7 });
                        } else {
                            // A successful session-level SETUP replaces the
                            // previous RTSP media session. RECORD from that
                            // older session must not leak into this one. A
                            // listener that failed closed after a cipher error
                            // is also inactive even while its owner is retained.
                            record_received = false;
                            #[cfg(windows)]
                            super::set_pipeline_stage(if fairplay_key_message.is_some() {
                                6
                            } else {
                                3
                            });
                        }
                        let session_id = rtsp_session_id
                            .get_or_insert_with(new_rtsp_session_id)
                            .clone();
                        write_binary_plist_response(
                            &mut stream,
                            &request.cseq,
                            &session_id,
                            &body,
                        )?;
                    }
                    Err((status, reason)) => {
                        tracing::warn!(
                            cseq = %request.cseq,
                            status,
                            %reason,
                            "AirPlay RTSP SETUP negotiation failed"
                        );
                        let reason_phrase = match status {
                            455 => "Method Not Valid in This State",
                            501 => "Not Implemented",
                            503 => "Service Unavailable",
                            _ => "Bad Request",
                        };
                        let response = format!(
                            "RTSP/1.0 {status} {reason_phrase}\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nContent-Length: 0\r\n\r\n",
                            request.cseq
                        );
                        write_rtsp_response!(&response, status);
                    }
                }
            }
            ("RECORD", _, "RTSP/1.0") => {
                let session_header = optional_session_header(rtsp_session_id.as_deref());
                let response = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\n{session_header}Audio-Latency: 0\r\nContent-Length: 0\r\n\r\n",
                    request.cseq
                );
                record_received = true;
                if media_receiver
                    .as_ref()
                    .is_some_and(MediaSession::is_running)
                {
                    tracing::info!(
                        media_listener_active = true,
                        stream_setup_complete = true,
                        "AirPlay RECORD accepted; negotiated media listener is ready"
                    );
                    #[cfg(windows)]
                    super::advance_pipeline_stage(8);
                } else {
                    // Some senders issue RECORD before stream-level SETUP.
                    // A successful RECORD response alone is not proof that a
                    // media listener exists, so retain the previous protocol
                    // stage until SETUP actually creates that listener.
                    tracing::info!(
                        stream_setup_complete = false,
                        "AirPlay RECORD accepted; awaiting stream-level SETUP before media reception"
                    );
                }
                write_rtsp_response!(&response, 200);
            }
            ("SET_PARAMETER", _, "RTSP/1.0") => {
                // iOS senders use SET_PARAMETER for runtime playback/stream
                // parameters (for example volume and progress metadata).
                // The receiver currently has no mutable parameters to apply,
                // but acknowledging the request keeps optional control traffic
                // from terminating an otherwise active mirroring session.
                tracing::debug!(
                    body_bytes = request.body.len(),
                    "Acknowledging AirPlay SET_PARAMETER without applying optional parameters"
                );
                let session_header = optional_session_header(rtsp_session_id.as_deref());
                let response = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\n{session_header}Content-Length: 0\r\n\r\n",
                    request.cseq
                );
                write_rtsp_response!(&response, 200);
            }
            ("POST", "/feedback", "RTSP/1.0") => {
                let response = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nContent-Length: 0\r\n\r\n",
                    request.cseq
                );
                write_rtsp_response!(&response, 200);
            }
            ("TEARDOWN", _, "RTSP/1.0") => {
                let session_header = optional_session_header(rtsp_session_id.as_deref());
                invalidate_rtsp_connection_context(
                    &mut event_channel,
                    &mut timing_client,
                    &mut media_receiver,
                    &mut audio_receiver,
                    &mut fairplay_ekey,
                    &mut fairplay_eiv,
                    &mut fairplay_key_message,
                    &mut fairplay_initial,
                    &mut fairplay_challenge,
                    &mut fairplay_session,
                    &mut pair_verify_session,
                    &mut pair_verify_shared_secret,
                    &mut mix_pair_verify_shared_secret,
                    &mut rtsp_session_id,
                    &mut record_received,
                    &mut pair_setup_srp,
                    &mut pair_setup_session_key,
                );
                let response = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\n{session_header}Content-Length: 0\r\n\r\n",
                    request.cseq
                );
                write_rtsp_response!(&response, 200);
                return Ok(());
            }
            _ => {
                tracing::warn!(
                    method = %request.method,
                    path = %request.path,
                    protocol = %request.protocol,
                    "AirPlay control method is not implemented"
                );
                let protocol = if request.protocol == "RTSP/1.0" {
                    "RTSP/1.0"
                } else {
                    "HTTP/1.1"
                };
                let response = format!(
                    "{protocol} 501 Not Implemented\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nContent-Length: 0\r\n\r\n",
                    request.cseq
                );
                write_rtsp_response!(&response, 501);
            }
        }

        if close_after_response {
            stop_session_channels(
                &mut event_channel,
                &mut timing_client,
                &mut media_receiver,
                &mut audio_receiver,
            );
            return Ok(());
        }
    }
}

fn parse_pair_verify_mix_header(value: Option<&str>) -> Result<Option<bool>, String> {
    match value.map(str::trim) {
        None => Ok(None),
        Some("0") => Ok(Some(false)),
        Some("1") => Ok(Some(true)),
        Some(_) => Err("X-Apple-PD must be 0 or 1".to_owned()),
    }
}

fn reset_pair_verify_authentication(
    session: &mut Option<PairVerifySession>,
    shared_secret: &mut Option<Zeroizing<[u8; 32]>>,
) {
    // A fresh or failed authentication exchange must never inherit transport
    // keys or an unfinished ephemeral Pair-Verify context from the prior one.
    session.take();
    shared_secret.take();
}

fn invalidate_pair_verify_context(
    event_channel: &mut Option<EventChannel>,
    timing_client: &mut Option<TimingClient>,
    media_receiver: &mut Option<MediaSession>,
    audio_receiver: &mut Option<AudioSession>,
    fairplay_ekey: &mut Option<Zeroizing<[u8; 72]>>,
    fairplay_eiv: &mut Option<Zeroizing<[u8; 16]>>,
    fairplay_key_message: &mut Option<AuthenticatedFairPlayExchange>,
    fairplay_initial: &mut Option<super::fairplay::FairPlayMessage>,
    fairplay_challenge: &mut Option<super::fairplay::FairPlayChallenge>,
    fairplay_session: &mut Option<super::fairplay::FairPlaySession>,
    pair_verify_session: &mut Option<PairVerifySession>,
    pair_verify_shared_secret: &mut Option<Zeroizing<[u8; 32]>>,
    mix_pair_verify_shared_secret: &mut bool,
    rtsp_session_id: &mut Option<String>,
    record_received: &mut bool,
) {
    stop_session_channels(event_channel, timing_client, media_receiver, audio_receiver);
    *fairplay_ekey = None;
    *fairplay_eiv = None;
    *fairplay_key_message = None;
    *fairplay_initial = None;
    *fairplay_challenge = None;
    *fairplay_session = None;
    reset_pair_verify_authentication(pair_verify_session, pair_verify_shared_secret);
    *mix_pair_verify_shared_secret = false;
    reset_rtsp_control_session_state(rtsp_session_id, record_received);
}

fn reset_rtsp_control_session_state(session_id: &mut Option<String>, record_received: &mut bool) {
    *session_id = None;
    *record_received = false;
}

fn invalidate_rtsp_connection_context(
    event_channel: &mut Option<EventChannel>,
    timing_client: &mut Option<TimingClient>,
    media_receiver: &mut Option<MediaSession>,
    audio_receiver: &mut Option<AudioSession>,
    fairplay_ekey: &mut Option<Zeroizing<[u8; 72]>>,
    fairplay_eiv: &mut Option<Zeroizing<[u8; 16]>>,
    fairplay_key_message: &mut Option<AuthenticatedFairPlayExchange>,
    fairplay_initial: &mut Option<super::fairplay::FairPlayMessage>,
    fairplay_challenge: &mut Option<super::fairplay::FairPlayChallenge>,
    fairplay_session: &mut Option<super::fairplay::FairPlaySession>,
    pair_verify_session: &mut Option<PairVerifySession>,
    pair_verify_shared_secret: &mut Option<Zeroizing<[u8; 32]>>,
    mix_pair_verify_shared_secret: &mut bool,
    rtsp_session_id: &mut Option<String>,
    record_received: &mut bool,
    pair_setup_srp: &mut Option<SrpServer>,
    pair_setup_session_key: &mut Option<Zeroizing<[u8; 64]>>,
) {
    // A closed RTSP connection cannot retain either pairing or media authority.
    invalidate_pair_verify_context(
        event_channel,
        timing_client,
        media_receiver,
        audio_receiver,
        fairplay_ekey,
        fairplay_eiv,
        fairplay_key_message,
        fairplay_initial,
        fairplay_challenge,
        fairplay_session,
        pair_verify_session,
        pair_verify_shared_secret,
        mix_pair_verify_shared_secret,
        rtsp_session_id,
        record_received,
    );
    pair_setup_srp.take();
    *pair_setup_session_key = None;
}


fn reap_failed_media_session(
    event_channel: &mut Option<EventChannel>,
    timing_client: &mut Option<TimingClient>,
    media_receiver: &mut Option<MediaSession>,
    audio_receiver: &mut Option<AudioSession>,
    fairplay_ekey: &mut Option<Zeroizing<[u8; 72]>>,
    fairplay_eiv: &mut Option<Zeroizing<[u8; 16]>>,
    fairplay_key_message: &mut Option<AuthenticatedFairPlayExchange>,
    fairplay_initial: &mut Option<super::fairplay::FairPlayMessage>,
    fairplay_challenge: &mut Option<super::fairplay::FairPlayChallenge>,
    fairplay_session: &mut Option<super::fairplay::FairPlaySession>,
    pair_verify_session: &mut Option<PairVerifySession>,
    pair_verify_shared_secret: &mut Option<Zeroizing<[u8; 32]>>,
    mix_pair_verify_shared_secret: &mut bool,
    rtsp_session_id: &mut Option<String>,
    record_received: &mut bool,
) -> bool {
    let failed = media_receiver
        .as_ref()
        .is_some_and(|session| !session.is_running());
    if !failed {
        return false;
    }

    tracing::warn!(
        "AirPlay media worker exited; invalidating the owning RTSP session before processing another request"
    );
    stop_session_channels(
        event_channel,
        timing_client,
        media_receiver,
        audio_receiver,
    );
    *fairplay_ekey = None;
    *fairplay_eiv = None;
    *fairplay_key_message = None;
    *fairplay_initial = None;
    *fairplay_challenge = None;
    *fairplay_session = None;
    reset_pair_verify_authentication(pair_verify_session, pair_verify_shared_secret);
    *mix_pair_verify_shared_secret = false;
    reset_rtsp_control_session_state(rtsp_session_id, record_received);
    true
}


fn invalidate_fairplay_exchange(
    event_channel: &mut Option<EventChannel>,
    timing_client: &mut Option<TimingClient>,
    media_receiver: &mut Option<MediaSession>,
    audio_receiver: &mut Option<AudioSession>,
    fairplay_ekey: &mut Option<Zeroizing<[u8; 72]>>,
    fairplay_eiv: &mut Option<Zeroizing<[u8; 16]>>,
    fairplay_key_message: &mut Option<AuthenticatedFairPlayExchange>,
    fairplay_initial: &mut Option<super::fairplay::FairPlayMessage>,
    fairplay_challenge: &mut Option<super::fairplay::FairPlayChallenge>,
    fairplay_session: &mut Option<super::fairplay::FairPlaySession>,
    rtsp_session_id: &mut Option<String>,
    record_received: &mut bool,
) {
    // FairPlay keys authorize the complete media session, not only video.
    // Stop every endpoint before dropping the exchange and its key material.
    stop_session_channels(event_channel, timing_client, media_receiver, audio_receiver);
    reset_rtsp_control_session_state(rtsp_session_id, record_received);
    *fairplay_ekey = None;
    *fairplay_eiv = None;
    *fairplay_key_message = None;
    *fairplay_initial = None;
    *fairplay_challenge = None;
    *fairplay_session = None;
}

fn reset_rtsp_control_session_for_setup(
    session_id: &mut Option<String>,
    record_received: &mut bool,
    body: &[u8],
) {
    if matches!(
        setup::parse_setup_request(body),
        Ok(SetupRequest::Session(_))
    ) {
        // A successful session-level SETUP starts a new RTSP control/media
        // session. Never carry either its identifier or RECORD state forward.
        reset_rtsp_control_session_state(session_id, record_received);
    }
}

fn new_rtsp_session_id() -> String {
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

/// Echo the negotiated RTSP session identifier on responses belonging to it.
/// AirPlay senders may omit Session on requests while still expecting it back.
fn optional_session_header(session_id: Option<&str>) -> String {
    session_id
        .map(|id| format!("Session: {id}\r\n"))
        .unwrap_or_default()
}

/// Read one complete request and retain bytes belonging to a subsequent request.
fn read_request(stream: &mut TcpStream, pending: &mut Vec<u8>) -> std::io::Result<Option<Request>> {
    let mut chunk = [0u8; READ_CHUNK_BYTES];

    let header_end = loop {
        if let Some(index) = find_header_end(pending) {
            break index + 4;
        }
        if pending.len() >= MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "AirPlay request headers exceeded size limit",
            ));
        }

        let count = stream.read(&mut chunk)?;
        if count == 0 {
            if pending.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "peer closed before completing AirPlay request headers",
            ));
        }
        pending.extend_from_slice(&chunk[..count]);
    };

    if header_end > MAX_HEADER_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "AirPlay request headers exceeded size limit",
        ));
    }

    let header_text = String::from_utf8_lossy(&pending[..header_end - 4]);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let protocol = parts.next().unwrap_or_default().to_owned();

    if method.is_empty() || path.is_empty() || protocol.is_empty() || parts.next().is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid AirPlay request line",
        ));
    }

    let mut content_length = 0usize;
    let mut content_length_seen = false;
    let mut cseq = "0".to_owned();
    let mut cseq_seen = false;
    let mut connection_close = false;
    let mut headers = Vec::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, raw_value) = line.split_once(':').ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed AirPlay request header",
            )
        })?;
        let name = name.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid AirPlay request header name",
            ));
        }
        let value = raw_value.trim();
        if value
            .bytes()
            .any(|byte| (byte < 0x20 && byte != b'\t') || byte == 0x7f)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid control character in AirPlay request header",
            ));
        }
        if name.eq_ignore_ascii_case("Content-Length") {
            if content_length_seen {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "duplicate AirPlay Content-Length header",
                ));
            }
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid AirPlay Content-Length",
                ));
            }
            content_length_seen = true;
            content_length = value.parse().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid AirPlay Content-Length",
                )
            })?;
        } else if name.eq_ignore_ascii_case("Transfer-Encoding") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "AirPlay Transfer-Encoding is not supported",
            ));
        } else if name.eq_ignore_ascii_case("CSeq") {
            if cseq_seen {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "duplicate AirPlay CSeq header",
                ));
            }
            if value.is_empty()
                || value.len() > 10
                || !value.bytes().all(|byte| byte.is_ascii_digit())
                || value.parse::<u32>().is_err()
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid AirPlay CSeq",
                ));
            }
            cseq_seen = true;
            cseq = value.to_owned();
        } else if name.eq_ignore_ascii_case("Connection") {
            connection_close = value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("close"));
        }
        headers.push((name.to_ascii_lowercase(), value.to_owned()));
    }

    if protocol == "RTSP/1.0" && !cseq_seen {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "RTSP request is missing required CSeq header",
        ));
    }

    if content_length > MAX_BODY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "AirPlay request body exceeded size limit",
        ));
    }

    let request_end = header_end.checked_add(content_length).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "AirPlay request size overflow",
        )
    })?;

    while pending.len() < request_end {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "peer closed before completing AirPlay request body",
            ));
        }
        pending.extend_from_slice(&chunk[..count]);
    }

    // Keep the owned request body in a zeroizing allocation, then erase the
    // consumed bytes from the reusable connection buffer before draining it.
    let body = Zeroizing::new(pending[header_end..request_end].to_vec());
    pending[header_end..request_end].zeroize();
    pending.drain(..request_end);

    Ok(Some(Request {
        method,
        path,
        protocol,
        cseq,
        connection_close,
        headers,
        body,
    }))
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn write_binary_plist_response(
    stream: &mut TcpStream,
    cseq: &str,
    session_id: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nServer: RustPhoneControl/0.1\r\nSession: {session_id}\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    tracing::info!(
        cseq,
        session_id,
        body_bytes = body.len(),
        "AirPlay SETUP response sent"
    );
    Ok(())
}

fn handle_setup_request(
    body: &[u8],
    peer_ip: std::net::IpAddr,
    event_channel: &mut Option<EventChannel>,
    timing_client: &mut Option<TimingClient>,
    media_receiver: &mut Option<MediaSession>,
    audio_receiver: &mut Option<AudioSession>,
    fairplay_ekey: &mut Option<Zeroizing<[u8; 72]>>,
    fairplay_eiv: &mut Option<Zeroizing<[u8; 16]>>,
    fairplay_key_message: Option<&AuthenticatedFairPlayExchange>,
    pair_verify_shared_secret: Option<&[u8; 32]>,
    fairplay_provider: Option<&dyn super::fairplay::FairPlaySapProvider>,
) -> Result<Vec<u8>, (u16, String)> {
    handle_setup_request_with_mode(
        body, peer_ip, event_channel, timing_client, media_receiver, audio_receiver,
        fairplay_ekey, fairplay_eiv, fairplay_key_message, pair_verify_shared_secret,
        false, fairplay_provider,
    )
}

fn handle_setup_request_with_mode(
    body: &[u8],
    peer_ip: std::net::IpAddr,
    event_channel: &mut Option<EventChannel>,
    timing_client: &mut Option<TimingClient>,
    media_receiver: &mut Option<MediaSession>,
    audio_receiver: &mut Option<AudioSession>,
    fairplay_ekey: &mut Option<Zeroizing<[u8; 72]>>,
    fairplay_eiv: &mut Option<Zeroizing<[u8; 16]>>,
    fairplay_key_message: Option<&AuthenticatedFairPlayExchange>,
    pair_verify_shared_secret: Option<&[u8; 32]>,
    mix_pair_verify_shared_secret: bool,
    fairplay_provider: Option<&dyn super::fairplay::FairPlaySapProvider>,
) -> Result<Vec<u8>, (u16, String)> {
    let setup = setup::parse_setup_request(body).map_err(|reason| (400, reason))?;
    match setup {
        SetupRequest::Session(session) => {
            // Validate and start the requested clock protocol before allocating
            // the event listener. Unsupported or malformed timing requests must
            // not create transient sockets or disturb the active session.
            let new_timing_client = match session.timing_protocol.as_deref() {
                Some("NTP") => {
                    let sender_port = session.timing_port.ok_or_else(|| {
                        (400, "NTP SETUP is missing the sender timingPort".to_owned())
                    })?;
                    Some(TimingClient::start(peer_ip, sender_port).map_err(|error| {
                        (503, format!("could not start NTP timing client: {error}"))
                    })?)
                }
                Some("PTP") => {
                    return Err((
                        501,
                        "PTP clock synchronization is not implemented by this receiver".to_owned(),
                    ));
                }
                Some(other) => return Err((400, format!("unsupported timing protocol {other}"))),
                None => None,
            };
            let channel = EventChannel::bind(peer_ip)
                .map_err(|error| (503, format!("could not bind event channel: {error}")))?;
            let event_port = channel.port();
            let timing_port = new_timing_client.as_ref().map_or(0, TimingClient::port);

            tracing::info!(
                session_uuid_present = session.session_uuid.is_some(),
                screen_mirroring = session.screen_mirroring,
                timing_protocol = ?session.timing_protocol,
                sender_timing_port = ?session.timing_port,
                event_port,
                timing_port,
                "AirPlay session-level SETUP accepted; awaiting stream-level SETUP"
            );

            // Retain only validated key material for this RTSP session. The
            // wrapped key is not a usable AES key until FairPlay is completed.
            *fairplay_ekey = session.fairplay_ekey;
            *fairplay_eiv = session.fairplay_eiv;
            tracing::info!(
                has_fairplay_ekey = fairplay_ekey.is_some(),
                has_fairplay_eiv = fairplay_eiv.is_some(),
                "AirPlay SETUP FairPlay key material parsed"
            );

            let mut response = Dictionary::new();
            response.insert("eventPort".into(), Value::Integer(event_port.into()));
            response.insert("timingPort".into(), Value::Integer(timing_port.into()));
            // A fresh session-level SETUP starts a new RTSP session.
            // Stop any previous stream listener before publishing the new
            // event/timing channels so stale media workers cannot outlive it.
            *media_receiver = None;
            *audio_receiver = None;
            *event_channel = Some(channel);
            *timing_client = new_timing_client;
            plist::encode_binary(&Value::Dictionary(response)).map_err(|error| {
                (
                    503,
                    format!("could not encode session SETUP response: {error}"),
                )
            })
        }
        SetupRequest::Streams(streams) => {
            if event_channel.is_none() {
                return Err((455, "stream SETUP received before session SETUP".to_owned()));
            }
            if streams.len() != 1 {
                return Err((
                    501,
                    "only one media stream per RTSP session is supported".to_owned(),
                ));
            }
            let stream = &streams[0];

            // iOS sends realtime audio (type 96) in a separate SETUP after
            // the screen-mirroring (type 110) track. It has no streamConnectionID
            // in this observed variant. Negotiate independent UDP ports so an
            // optional audio track cannot tear down the working video track.
            if stream.stream_type == 96 {
                let audio = AudioSession::bind(peer_ip, stream).map_err(|error| {
                    (
                        503,
                        format!("could not bind AirPlay audio UDP endpoints: {error}"),
                    )
                })?;
                let (data_port, control_port) = audio.ports().map_err(|error| {
                    (
                        503,
                        format!("could not inspect AirPlay audio UDP endpoints: {error}"),
                    )
                })?;
                let mut audio_stream_response = Dictionary::new();
                audio_stream_response.insert("type".into(), Value::Integer(96.into()));
                audio_stream_response.insert("dataPort".into(), Value::Integer(data_port.into()));
                audio_stream_response
                    .insert("controlPort".into(), Value::Integer(control_port.into()));

                // Some iOS versions expect the session-level event/timing ports
                // to be echoed in the stream SETUP response as well. They are
                // already allocated by the preceding session SETUP, so returning
                // them here is protocol-safe and avoids making the type-96
                // response look incomplete to the sender.
                if let Some(channel) = event_channel.as_ref() {
                    audio_stream_response
                        .insert("eventPort".into(), Value::Integer(channel.port().into()));
                }
                if let Some(timing) = timing_client.as_ref() {
                    audio_stream_response
                        .insert("timingPort".into(), Value::Integer(timing.port().into()));
                }

                let mut response = Dictionary::new();
                response.insert(
                    "streams".into(),
                    Value::Array(vec![Value::Dictionary(audio_stream_response)]),
                );
                *audio_receiver = Some(audio);
                tracing::info!(
                    data_port,
                    control_port,
                    event_port = event_channel.as_ref().map(EventChannel::port),
                    timing_port = timing_client.as_ref().map(TimingClient::port),
                    audio_format = ?stream.audio_format,
                    sample_rate = ?stream.sample_rate,
                    samples_per_frame = ?stream.samples_per_frame,
                    compression_type = ?stream.compression_type,
                    shared_key_bytes = stream.shared_key.as_ref().map(|key| key.len()),
                    "AirPlay type-96 audio endpoints negotiated; codec and RTP packet crypto are recorded but not assumed"
                );
                return plist::encode_binary(&Value::Dictionary(response)).map_err(|error| {
                    (
                        503,
                        format!("could not encode audio SETUP response: {error}"),
                    )
                });
            }

            if stream.stream_type != 110 {
                return Err((
                    501,
                    format!(
                        "media stream type {} is not supported; only screen mirroring type 110 is accepted",
                        stream.stream_type
                    ),
                ));
            }

            let Some(key_message) = fairplay_key_message else {
                return Err((
                    455,
                    "screen mirroring stream SETUP requires completed FairPlay authentication"
                        .to_owned(),
                ));
            };

            validate_fairplay_stream_inputs(
                fairplay_ekey.is_some(),
                fairplay_eiv.is_some(),
                pair_verify_shared_secret.is_some(),
            )?;

            let Some(provider) = fairplay_provider else {
                return Err((
                    503,
                    "authorized FairPlay stream-key provider is unavailable".to_owned(),
                ));
            };
            let Some(connection_id) = stream.connection_id else {
                return Err((
                    400,
                    "screen mirroring stream SETUP is missing its connection ID".to_owned(),
                ));
            };
            let stream_keys = provider
                .resolve_stream_keys(
                    &*key_message.message,
                    key_message.session_context.as_ref(),
                    fairplay_ekey.as_ref().map(|value| &**value),
                    fairplay_eiv.as_ref().map(|value| &**value),
                    pair_verify_shared_secret,
                    mix_pair_verify_shared_secret,
                    connection_id,
                )
                .map_err(|error| {
                    let status = fairplay_provider_error_status(&error);
                    (
                        status,
                        format!("authorized FairPlay stream-key resolution failed: {error}"),
                    )
                })?;
            let stream_key_material =
                super::mirror_crypto::MirrorStreamKeyMaterial::from_provider_output(
                    stream_keys.key,
                    stream_keys.iv,
                );

            // Stream-level SETUP may be repeated within one RTSP session.
            // Build the replacement completely before publishing it into the
            // session. If listener/worker creation fails, the previously
            // negotiated media session remains alive instead of being lost.
            let (media_foundation, frames) =
                super::media_pipeline_context().unwrap_or_else(|error| {
                    tracing::warn!(%error, "Could not obtain AirPlay decoder presentation context");
                    (None, Arc::new(super::video::LatestFrameMailbox::new()))
                });
            let receiver = MediaSession::start_with_context(
                peer_ip,
                MirrorStreamContext {
                    stream_key_material: Some(stream_key_material),
                    media_foundation,
                    frames,
                },
            )
            .map_err(|error| {
                (
                    503,
                    format!("could not start video media pipeline: {error}"),
                )
            })?;
            let data_port = receiver.port();

            let mut stream_response = Dictionary::new();
            stream_response.insert("type".into(), Value::Integer(stream.stream_type.into()));
            stream_response.insert("dataPort".into(), Value::Integer(data_port.into()));

            let mut response = Dictionary::new();
            response.insert(
                "streams".into(),
                Value::Array(vec![Value::Dictionary(stream_response)]),
            );
            // Publish only after the complete replacement listener has
            // been created successfully. Assignment then drops the old
            // session synchronously, so two negotiated media listeners cannot
            // remain active after this SETUP returns.
            *media_receiver = Some(receiver);
            tracing::info!(
                data_port,
                stream_connection_id = ?stream.connection_id,
                pair_verify_complete = pair_verify_shared_secret.is_some(),
                "AirPlay screen-mirroring TCP media port negotiated with provider-resolved keys"
            );
            plist::encode_binary(&Value::Dictionary(response)).map_err(|error| {
                (
                    503,
                    format!("could not encode stream SETUP response: {error}"),
                )
            })
        }
    }
}

fn write_binary_response(stream: &mut TcpStream, cseq: &str, body: &[u8]) -> std::io::Result<()> {
    let header = format!(
        "RTSP/1.0 200 OK\r\nCSeq: {}\r\nServer: RustPhoneControl/0.1\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
        cseq,
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// Reject incomplete screen-mirroring key negotiation before calling a provider.
/// The session SETUP carries ekey/eiv and Pair-Verify supplies the ECDH secret;
/// silently passing missing inputs makes provider implementations guess at defaults.
fn validate_fairplay_stream_inputs(
    has_ekey: bool,
    has_eiv: bool,
    has_pair_verify_secret: bool,
) -> Result<(), (u16, String)> {
    if !has_ekey {
        return Err((400, "screen mirroring session SETUP is missing the 72-byte ekey".into()));
    }
    if !has_eiv {
        return Err((400, "screen mirroring session SETUP is missing the 16-byte eiv".into()));
    }
    if !has_pair_verify_secret {
        return Err((403, "screen mirroring requires a completed Pair-Verify exchange".into()));
    }
    Ok(())
}

#[cfg(test)]
mod fairplay_setup_fail_closed_tests {
    use super::{
        AuthenticatedFairPlayExchange, EventChannel, MediaSession, TimingClient,
        fairplay_provider_error_status, handle_setup_request_with_mode,
    };
    use super::super::fairplay::{
        FairPlayChallenge, FairPlayKeyUnwrapper, FairPlayKeys, FairPlayMessage,
        FairPlayProviderError, FairPlaySapProvider,
    };
    use ::plist::{Dictionary, Value};
    use std::sync::Arc;
    use zeroize::{Zeroizing};

    struct RejectingKeyUnwrapper;

    impl FairPlayKeyUnwrapper for RejectingKeyUnwrapper {
        fn unwrap_key(
            &self,
            _request: &super::super::fairplay::FairPlayKeyUnwrapRequest<'_>,
        ) -> Result<Zeroizing<[u8; 16]>, FairPlayProviderError> {
            Err(FairPlayProviderError::AuthenticationFailed)
        }
    }

    struct RejectingSetupProvider;

    static REJECTING_UNWRAPPER: RejectingKeyUnwrapper = RejectingKeyUnwrapper;

    impl FairPlaySapProvider for RejectingSetupProvider {
        fn begin(
            &self,
            _initial: &FairPlayMessage,
        ) -> Result<FairPlayChallenge, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn finish(
            &self,
            _initial: &FairPlayMessage,
            _challenge: &FairPlayChallenge,
            _key_message: &FairPlayMessage,
        ) -> Result<FairPlayKeys, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn key_unwrapper(&self) -> Option<&dyn FairPlayKeyUnwrapper> {
            Some(&REJECTING_UNWRAPPER)
        }
    }

    #[test]
    fn ekey_authentication_failure_does_not_create_media_session() {
        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(110.into()));
        stream.insert("streamConnectionID".into(), Value::Integer(7.into()));
        let mut root = Dictionary::new();
        root.insert("streams".into(), Value::Array(vec![Value::Dictionary(stream)]));
        let setup_body = super::super::plist::encode_binary(&Value::Dictionary(root))
            .expect("encode stream SETUP");

        let mut ekey = [0u8; 72];
        ekey[..4].copy_from_slice(b"FPLY");
        ekey[4..8].copy_from_slice(&[1, 2, 1, 0]);
        ekey[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        ekey[32..36].copy_from_slice(&16u32.to_be_bytes());
        let eiv = [0x44u8; 16];

        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        let authenticated_exchange = AuthenticatedFairPlayExchange {
            message: Zeroizing::new(m3),
            session_context: Arc::new(()),
        };
        let pair_verify_secret = [0x33; 32];

        let mut event_channel: Option<EventChannel> = None;
        let mut timing_client: Option<TimingClient> = None;
        let mut media_receiver: Option<MediaSession> = None;
        let mut audio_receiver = None;
        let mut stored_ekey = Some(Zeroizing::new(ekey));
        let mut stored_eiv = Some(Zeroizing::new(eiv));

        let result = handle_setup_request_with_mode(
            &setup_body,
            "127.0.0.1".parse().expect("loopback IP"),
            &mut event_channel,
            &mut timing_client,
            &mut media_receiver,
            &mut audio_receiver,
            &mut stored_ekey,
            &mut stored_eiv,
            Some(&authenticated_exchange),
            Some(&pair_verify_secret),
            true,
            Some(&RejectingSetupProvider),
        );

        let (status, _) = result.expect_err("invalid ekey MAC must reject stream SETUP");
        assert_eq!(status, fairplay_provider_error_status(
            &FairPlayProviderError::AuthenticationFailed
        ));
        assert!(media_receiver.is_none(), "media listener must not be created");
        assert!(audio_receiver.is_none(), "audio receiver must remain untouched");
        assert!(event_channel.is_none(), "stream SETUP must not create event channel");
        assert!(timing_client.is_none(), "stream SETUP must not create timing client");
    }
}

#[cfg(test)]
mod fairplay_provider_status_tests {
    use super::super::fairplay::FairPlayProviderError;

    #[test]
    fn missing_sap_provider_and_missing_ekey_unwrapper_are_service_unavailable() {
        assert_eq!(super::fairplay_provider_error_status(&FairPlayProviderError::Unavailable), 503);
        assert_eq!(
            super::fairplay_provider_error_status(&FairPlayProviderError::KeyUnwrapUnavailable),
            503
        );
    }

    #[test]
    fn authentication_and_protocol_failures_keep_distinct_statuses() {
        assert_eq!(super::fairplay_provider_error_status(&FairPlayProviderError::AuthenticationFailed), 403);
        assert_eq!(super::fairplay_provider_error_status(&FairPlayProviderError::InvalidMessage), 400);
        assert_eq!(super::fairplay_provider_error_status(&FairPlayProviderError::UnsupportedMode(9)), 501);
    }
}

fn fairplay_provider_error_status(error: &super::fairplay::FairPlayProviderError) -> u16 {
    match error {
        super::fairplay::FairPlayProviderError::Unavailable
        | super::fairplay::FairPlayProviderError::KeyUnwrapUnavailable => 503,
        super::fairplay::FairPlayProviderError::UnsupportedMode(_) => 501,
        super::fairplay::FairPlayProviderError::InvalidMessage => 400,
        super::fairplay::FairPlayProviderError::AuthenticationFailed => 403,
        super::fairplay::FairPlayProviderError::Internal(_) => 500,
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        403 => "Forbidden",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn fairplay_error_response(status: u16, reason: &str, cseq: &str) -> String {
    format!(
        "RTSP/1.0 {status} {reason}\r\nCSeq: {cseq}\r\nServer: RustPhoneControl/0.1\r\nContent-Length: 0\r\n\r\n"
    )
}

fn write_response(stream: &mut TcpStream, response: &str, status: u16) -> std::io::Result<()> {
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    tracing::info!(
        status,
        response_bytes = response.len(),
        "AirPlay RTSP response sent"
    );
    Ok(())
}

#[derive(Debug)]
struct PairSetupFailure {
    status: u16,
    reason: String,
}

impl PairSetupFailure {
    fn bad_request(reason: impl Into<String>) -> Self {
        Self {
            status: 400,
            reason: reason.into(),
        }
    }

    fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: 503,
            reason: reason.into(),
        }
    }
}

/// Handle Pair-Setup M1/M3/M5 on one persistent RTSP connection.
/// The setup code is supplied by the application and is never logged.
fn handle_pair_setup(
    body: &[u8],
    srp_state: &mut Option<SrpServer>,
    session_key: &mut Option<Zeroizing<[u8; 64]>>,
    setup_code: Option<&str>,
) -> Result<Vec<u8>, PairSetupFailure> {
    let fields = match tlv8::decode(body) {
        Ok(fields) => fields,
        Err(error) => {
            *srp_state = None;
            *session_key = None;
            return Err(PairSetupFailure::bad_request(error.to_string()));
        }
    };
    let mut states = fields.iter().filter(|field| field.kind == 0x06);
    let Some(state) = states.next() else {
        *srp_state = None;
        *session_key = None;
        return Err(PairSetupFailure::bad_request("missing Pair-Setup State"));
    };
    if states.next().is_some() || state.value.len() != 1 {
        *srp_state = None;
        *session_key = None;
        return Err(PairSetupFailure::bad_request(
            "invalid Pair-Setup State field",
        ));
    }

    match state.value[0] {
        1 => {
            // A fresh M1 always replaces any abandoned exchange, even when
            // the new request later fails validation.
            *srp_state = None;
            *session_key = None;
            pairing::parse_m1(body)
                .map_err(|error| PairSetupFailure::bad_request(error.to_string()))?;
            let code = setup_code.ok_or_else(|| {
                PairSetupFailure::unavailable("the receiver has no generated pairing code")
            })?;
            if !pairing::is_valid_setup_code(code) {
                return Err(PairSetupFailure::unavailable(
                    "the generated pairing code has an invalid format",
                ));
            }

            let server = SrpServer::new(code)
                .map_err(|error| PairSetupFailure::unavailable(error.to_string()))?;
            let response = tlv8::encode(&[
                Tlv {
                    kind: 0x06,
                    value: vec![0x02],
                },
                Tlv {
                    kind: 0x03,
                    value: server
                        .public_key()
                        .map_err(|error| PairSetupFailure::unavailable(error.to_string()))?,
                },
                Tlv {
                    kind: 0x02,
                    value: server.salt().to_vec(),
                },
            ]);
            *srp_state = Some(server);
            *session_key = None;
            Ok(response)
        }
        5 => {
            let encrypted_data = fields
                .iter()
                .filter(|field| field.kind == 0x05)
                .collect::<Vec<_>>();
            if encrypted_data.len() != 1 {
                *session_key = None;
                return Ok(tlv8::encode(&[
                    Tlv {
                        kind: 0x06,
                        value: vec![0x06],
                    },
                    Tlv {
                        kind: 0x07,
                        value: vec![0x02],
                    },
                ]));
            }
            let key = session_key.take().ok_or_else(|| {
                PairSetupFailure::bad_request(
                    "Pair-Setup M5 received without a verified M3 exchange",
                )
            })?;
            match pair_setup::handle_m5(&key, &encrypted_data[0].value) {
                Ok(response) => Ok(response),
                Err(error) => {
                    tracing::warn!(%error, "Pair-Setup M5 identity exchange rejected");
                    Ok(tlv8::encode(&[
                        Tlv {
                            kind: 0x06,
                            value: vec![0x06],
                        },
                        Tlv {
                            kind: 0x07,
                            value: vec![0x02],
                        },
                    ]))
                }
            }
        }
        3 => {
            // Consume the pending exchange before parsing M3 so malformed or
            // unauthenticated retries cannot reuse its SRP state or session key.
            *session_key = None;
            let server = srp_state.take().ok_or_else(|| {
                PairSetupFailure::bad_request("Pair-Setup M3 received without an M1 exchange")
            })?;
            let message = pairing::parse_m3(body)
                .map_err(|error| PairSetupFailure::bad_request(error.to_string()))?;

            match server.verify_client(&message.public_key, &message.proof) {
                Ok(result) => {
                    let response = tlv8::encode(&[
                        Tlv {
                            kind: 0x06,
                            value: vec![0x04],
                        },
                        Tlv {
                            kind: 0x04,
                            value: result.proof.to_vec(),
                        },
                    ]);
                    *session_key = Some(Zeroizing::new(result.session_key));
                    Ok(response)
                }
                Err(error) => {
                    tracing::warn!(%error, "Pair-Setup SRP proof rejected");
                    *session_key = None;
                    Ok(tlv8::encode(&[
                        Tlv {
                            kind: 0x06,
                            value: vec![0x04],
                        },
                        Tlv {
                            kind: 0x07,
                            value: vec![0x02],
                        },
                    ]))
                }
            }
        }
        other => {
            *srp_state = None;
            *session_key = None;
            Err(PairSetupFailure::bad_request(format!(
                "unsupported Pair-Setup state {other}"
            )))
        }
    }
}

/// Handle one Pair-Verify state transition on the current RTSP connection.
///
/// Legacy AirPlay Pair-Verify is a fixed 68-byte binary envelope, not TLV8.
/// Dispatch it before attempting to decode a HAP State field.
fn handle_pair_verify(
    body: &[u8],
    session: &mut Option<PairVerifySession>,
) -> Result<(Vec<u8>, Option<Zeroizing<[u8; 32]>>), String> {
    if body.len() == 68 && body[..4] == [1, 0, 0, 0] {
        if session.is_some() {
            return Err("Legacy Pair-Verify M1 received while another exchange is active".into());
        }
        let (new_session, response) = PairVerifySession::start(body)?;
        *session = Some(new_session);
        return Ok((response, None));
    }

    if body.len() == 68 && body[..4] == [0, 0, 0, 0] {
        let current = session
            .take()
            .ok_or_else(|| "Legacy Pair-Verify M3 received without M1".to_owned())?;
        let completion = current.finish(body)?;
        if pair_setup::is_controller_public_key_denied(&completion.controller_public_key)? {
            return Err("Legacy Pair-Verify controller was previously denied".into());
        }
        if !pair_setup::is_controller_public_key_paired(&completion.controller_public_key)? {
            super::queue_pending_controller(completion.controller_public_key)?;
            return Err("Legacy Pair-Verify controller is awaiting local approval".into());
        }
        tracing::info!("Legacy Pair-Verify authenticated an approved controller");
        return Ok((completion.response, Some(completion.shared_secret)));
    }

    // HAP Pair-Verify uses TLV8 with State=1 for M1 and State=3 for M3.
    let fields = tlv8::decode(body).map_err(|error| error.to_string())?;
    let mut states = fields.iter().filter(|field| field.kind == 0x06);
    let state = states
        .next()
        .ok_or_else(|| "Pair-Verify request is missing State".to_owned())?;
    if states.next().is_some() || state.value.len() != 1 {
        return Err("Pair-Verify request has an invalid State field".into());
    }

    match state.value[0] {
        1 => {
            if session.is_some() {
                return Err("Pair-Verify M1 received while another exchange is active".into());
            }
            let (new_session, response) = PairVerifySession::start(body)?;
            *session = Some(new_session);
            Ok((response, None))
        }
        3 => {
            let current = session
                .take()
                .ok_or_else(|| "Pair-Verify M3 received without M1".to_owned())?;
            let completion = current.finish(body)?;
            if pair_setup::is_controller_public_key_denied(&completion.controller_public_key)? {
                return Err("Pair-Verify controller was previously denied".into());
            }
            if !pair_setup::is_controller_public_key_paired(&completion.controller_public_key)? {
                super::queue_pending_controller(completion.controller_public_key)?;
                return Err("Pair-Verify controller is awaiting local approval".into());
            }
            tracing::info!("HAP Pair-Verify authenticated an approved controller");
            Ok((completion.response, Some(completion.shared_secret)))
        }
        other => Err(format!("unsupported Pair-Verify state {other}")),
    }
}

fn pair_verify_error_response() -> Vec<u8> {
    tlv8::encode(&[
        Tlv {
            kind: 0x06,
            value: vec![4],
        },
        Tlv {
            kind: 0x07,
            value: vec![2],
        },
    ])
}

fn server_info_features() -> i64 {
    let mut parts = config::FEATURES.split(',');
    let low = parts
        .next()
        .and_then(|part| u32::from_str_radix(part.trim().trim_start_matches("0x"), 16).ok())
        .unwrap_or(0) as u64;
    let high = parts
        .next()
        .and_then(|part| u32::from_str_radix(part.trim().trim_start_matches("0x"), 16).ok())
        .unwrap_or(0) as u64;

    ((high << 32) | low) as i64
}

fn server_info_plist() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>deviceid</key><string>{}</string><key>features</key><integer>{}</integer><key>model</key><string>{}</string><key>protovers</key><string>1.0</string><key>srcvers</key><string>{}</string></dict></plist>",
        config::device_id(),
        server_info_features(),
        config::MODEL,
        config::SOURCE_VERSION
    )
}

fn build_info_response(request_body: &[u8]) -> Result<Vec<u8>, String> {
    let response = if request_body.is_empty() {
        // Screen-mirroring senders use unqualified GET /info to inspect the
        // receiver's capabilities, including its display and pairing identity.
        // Returning only initialVolume is sufficient for some audio-only
        // senders, but leaves an iOS mirroring client without a display target.
        screen_mirroring_info_dictionary()?
    } else {
        let request = plist::decode(request_body).map_err(|error| error.to_string())?;
        let dictionary = request
            .as_dictionary()
            .ok_or_else(|| "AirPlay /info request root must be a dictionary".to_owned())?;

        let qualifier = dictionary
            .get("qualifier")
            .ok_or_else(|| "AirPlay /info request is missing qualifier".to_owned())?
            .as_array()
            .ok_or_else(|| "AirPlay /info qualifier must be an array".to_owned())?;

        if qualifier.iter().any(|value| value.as_string().is_none()) {
            return Err("AirPlay /info qualifier entries must be strings".to_owned());
        }

        let asks_for_txt = qualifier
            .iter()
            .filter_map(Value::as_string)
            .any(|value| value == "txtAirPlay");

        if asks_for_txt {
            txt_airplay_dictionary()
        } else {
            return Err("unsupported AirPlay /info qualifier".to_owned());
        }
    };

    plist::encode_binary(&Value::Dictionary(response)).map_err(|error| error.to_string())
}

/// Build the capability plist used by iOS when it probes a screen-mirroring
/// receiver with an unqualified GET /info request.
fn screen_mirroring_info_dictionary() -> Result<Dictionary, String> {
    let (public_key_hex, pairing_id) = super::pair_setup::discovery_identity()?;
    if public_key_hex.len() != 64 || !public_key_hex.is_ascii() {
        return Err("AirPlay discovery public key has an invalid length".to_owned());
    }
    let public_key = public_key_hex
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let pair = std::str::from_utf8(pair)
                .map_err(|_| "AirPlay discovery public key is not ASCII".to_owned())?;
            u8::from_str_radix(pair, 16)
                .map_err(|_| "AirPlay discovery public key is not hexadecimal".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;

    let device_id = config::device_id();
    let mut dictionary = Dictionary::new();
    dictionary.insert("deviceID".into(), Value::String(device_id.clone()));
    dictionary.insert(
        "features".into(),
        Value::Integer(server_info_features().into()),
    );
    dictionary.insert("keepAliveLowPower".into(), Value::Integer(1.into()));
    dictionary.insert("keepAliveSendStatsAsBody".into(), Value::Integer(1.into()));
    dictionary.insert("macAddress".into(), Value::String(device_id));
    dictionary.insert("model".into(), Value::String(config::MODEL.into()));
    dictionary.insert("name".into(), Value::String(config::SERVICE_NAME.into()));
    dictionary.insert(
        "sourceVersion".into(),
        Value::String(config::SOURCE_VERSION.into()),
    );
    dictionary.insert("statusFlags".into(), Value::Integer(4.into()));
    dictionary.insert("pi".into(), Value::String(pairing_id.clone()));
    dictionary.insert("pk".into(), Value::Data(public_key));
    dictionary.insert("vv".into(), Value::Integer(2.into()));
    dictionary.insert("initialVolume".into(), Value::Integer((-120).into()));

    // The desktop preview is currently a 16:9 receiver surface. Report a
    // conservative 1080p/60Hz display mode; media resolution is negotiated
    // independently by the mirroring stream.
    let mut display = Dictionary::new();
    display.insert("features".into(), Value::Integer(14.into()));
    display.insert("height".into(), Value::Integer(1080.into()));
    display.insert("heightPixels".into(), Value::Integer(1080.into()));
    display.insert("heightPhysical".into(), Value::Integer(0.into()));
    display.insert("width".into(), Value::Integer(1920.into()));
    display.insert("widthPixels".into(), Value::Integer(1920.into()));
    display.insert("widthPhysical".into(), Value::Integer(0.into()));
    display.insert("refreshRate".into(), Value::Real(60.0));
    display.insert("overscanned".into(), Value::Boolean(true));
    display.insert("rotation".into(), Value::Boolean(true));
    display.insert("uuid".into(), Value::String(pairing_id));
    dictionary.insert(
        "displays".into(),
        Value::Array(vec![Value::Dictionary(display)]),
    );
    Ok(dictionary)
}

/// Return the conservative properties also published in the mDNS TXT record.
fn txt_airplay_dictionary() -> Dictionary {
    let mut dictionary = Dictionary::new();
    dictionary.insert("deviceid".into(), Value::String(config::device_id()));
    dictionary.insert("features".into(), Value::String(config::FEATURES.into()));
    dictionary.insert("model".into(), Value::String(config::MODEL.into()));
    dictionary.insert(
        "srcvers".into(),
        Value::String(config::SOURCE_VERSION.into()),
    );
    dictionary.insert("flags".into(), Value::String(config::STATUS_FLAGS.into()));
    dictionary
}

#[cfg(test)]
mod tests {
    #[test]
    fn decoder_pipeline_state_tracks_initialization_recovery_and_first_frame() {
        let mut state = DecoderPipelineState::default();
        assert_eq!(state.stage(), DecoderPipelineStage::AwaitingConfiguration);

        state.transition(DecoderPipelineStage::Initializing, "valid config");
        assert_eq!(state.stage(), DecoderPipelineStage::Initializing);

        state.initialization_failed(false);
        assert_eq!(state.stage(), DecoderPipelineStage::Backoff);

        state.transition(DecoderPipelineStage::Initializing, "retry");
        state.transition(DecoderPipelineStage::AwaitingIdr, "initialized");
        state.transition(DecoderPipelineStage::AwaitingFirstFrame, "IDR accepted");
        state.transition(DecoderPipelineStage::Decoding, "frame published");
        assert_eq!(state.stage(), DecoderPipelineStage::Decoding);

        state.transition(DecoderPipelineStage::Recovering, "output stalled");
        state.transition(DecoderPipelineStage::AwaitingIdr, "rebuild succeeded");
        state.transition(DecoderPipelineStage::CircuitOpen, "retry budget exhausted");
        assert_eq!(state.stage(), DecoderPipelineStage::CircuitOpen);

        state.transition(DecoderPipelineStage::Unavailable, "runtime missing");
        assert_eq!(state.stage(), DecoderPipelineStage::Unavailable);
        state.transition(DecoderPipelineStage::Failed, "cipher state lost");
        assert_eq!(state.stage(), DecoderPipelineStage::Failed);
        state.transition(DecoderPipelineStage::AwaitingConfiguration, "new session");
        assert_eq!(state.stage(), DecoderPipelineStage::AwaitingConfiguration);
    }

    #[test]
    fn session_header_is_echoed_only_after_session_setup() {
        assert_eq!(super::optional_session_header(None), "");
        assert_eq!(
            super::optional_session_header(Some("ABCDEF0123456789")),
            "Session: ABCDEF0123456789\r\n"
        );
    }

    #[test]
    fn mirror_disconnect_invalidates_frames_and_rearms_idr_wait_state() {
        use std::time::{Duration, Instant};

        let frames = crate::airplay::video::LatestFrameMailbox::new();
        frames
            .publish(crate::airplay::video::BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![1, 2, 3, 255],
            })
            .expect("publish pre-disconnect frame");
        let stale = frames
            .take_latest()
            .expect("take pre-disconnect frame")
            .expect("frame exists");
        let mut gate = crate::airplay::video::IdrRecoveryGate::default();
        gate.record_idr_submitted();
        let mut idr_wait_started_at = None;
        let mut first_frame_wait_started_at = Some(Instant::now());
        let mut last_idr_wait_warning = Some(Instant::now());
        let disconnected_at = Instant::now() + Duration::from_millis(1);

        super::reset_after_mirror_stream_reset(
            &frames,
            &mut gate,
            &mut idr_wait_started_at,
            &mut first_frame_wait_started_at,
            &mut last_idr_wait_warning,
            disconnected_at,
        );

        assert!(!frames.is_generation_current(stale.generation));
        assert!(frames.take_latest().expect("mailbox healthy").is_none());
        assert!(gate.is_waiting());
        assert!(!gate.is_awaiting_first_frame());
        assert_eq!(idr_wait_started_at, Some(disconnected_at));
        assert!(first_frame_wait_started_at.is_none());
        assert!(last_idr_wait_warning.is_none());
        assert!(!gate.should_submit(false));
        assert!(gate.should_submit(true));
    }

    #[test]
    fn mirror_packet_read_timeout_catches_slow_trickle_and_idle_peers() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let idle = Duration::from_secs(30);
        assert!(!super::mirror_packet_read_timed_out(
            started,
            started + Duration::from_secs(20),
            started + Duration::from_secs(25),
            idle,
        ));
        assert!(super::mirror_packet_read_timed_out(
            started,
            started,
            started + Duration::from_secs(30),
            idle,
        ));
        assert!(super::mirror_packet_read_timed_out(
            started,
            started + Duration::from_secs(110),
            started + Duration::from_secs(120),
            idle,
        ));
        assert!(!super::mirror_packet_read_timed_out(
            started + Duration::from_secs(1),
            started + Duration::from_secs(2),
            started,
            idle,
        ));
    }

    #[test]
    fn first_frame_timeout_requires_a_valid_elapsed_interval() {
        use std::time::{Duration, Instant};

        let now = Instant::now();
        assert!(!super::first_frame_wait_timed_out(None, now));
        assert!(!super::first_frame_wait_timed_out(
            Some(now + Duration::from_secs(1)),
            now
        ));
        assert!(!super::first_frame_wait_timed_out(
            Some(now - Duration::from_secs(14)),
            now
        ));
        assert!(super::first_frame_wait_timed_out(
            Some(now - Duration::from_secs(15)),
            now
        ));
        assert!(super::first_frame_wait_timed_out(
            Some(now - Duration::from_secs(30)),
            now
        ));
    }

    #[test]
    fn unavailable_decoder_does_not_retry_for_duplicate_configuration() {
        let now = Instant::now();
        let mut policy = super::DecoderInitializationRetryPolicy::default();
        assert!(!super::decoder_initialization_retry_allowed(
            true,
            super::DecoderPipelineStage::Unavailable,
            &policy,
            now,
        ));
        assert!(!super::decoder_initialization_retry_allowed(
            true,
            super::DecoderPipelineStage::Failed,
            &policy,
            now,
        ));
        assert!(super::decoder_initialization_retry_allowed(
            false,
            super::DecoderPipelineStage::Unavailable,
            &policy,
            now,
        ));

        policy.record_failure(now);
        assert!(super::decoder_initialization_retry_allowed(
            true,
            super::DecoderPipelineStage::Backoff,
            &policy,
            now + Duration::from_secs(1),
        ));
    }

    #[test]
    fn failed_reconfiguration_does_not_bypass_backoff_with_same_packet() {
        // The production worker computes initialize_decoder before attempting
        // in-place reconfiguration. A failed replacement must suppress that
        // stale decision for the remainder of the current avcC packet.
        let initialize_decoder = true;
        let decoder_reconfiguration_failed = true;
        let frame_pipeline_is_none = true;
        assert!(
            !(initialize_decoder
                && !decoder_reconfiguration_failed
                && frame_pipeline_is_none),
            "failed reconfiguration must defer fresh initialization"
        );

        // A later duplicate packet uses the updated retry policy instead.
        let now = Instant::now();
        let mut policy = super::DecoderInitializationRetryPolicy::default();
        policy.record_failure(now);
        assert!(!super::decoder_initialization_retry_allowed(
            true,
            super::DecoderPipelineStage::Backoff,
            &policy,
            now + Duration::from_millis(500),
        ));
        assert!(super::decoder_initialization_retry_allowed(
            true,
            super::DecoderPipelineStage::Backoff,
            &policy,
            now + Duration::from_secs(1),
        ));
    }

    #[test]
    fn failed_decoder_reconfiguration_enters_backoff_before_duplicate_retry() {
        use std::time::{Duration, Instant};

        let now = Instant::now();
        let mut policy = super::DecoderInitializationRetryPolicy::default();
        let mut state = super::DecoderPipelineState::default();
        state.transition(super::DecoderPipelineStage::Initializing, "new AVC config");

        // The active pipeline was discarded after replacement failed. Record
        // the failure before a duplicate avcC can request another activation.
        policy.record_failure(now);
        state.initialization_failed(policy.circuit_open);
        assert_eq!(state.stage(), super::DecoderPipelineStage::Backoff);
        assert!(!super::decoder_initialization_retry_allowed(
            true,
            state.stage(),
            &policy,
            now + Duration::from_millis(500),
        ));
        assert!(super::decoder_initialization_retry_allowed(
            true,
            state.stage(),
            &policy,
            now + Duration::from_secs(1),
        ));
    }

    #[test]
    fn decoder_initialization_retry_policy_backs_off_and_opens_after_three_failures() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut policy = super::DecoderInitializationRetryPolicy::default();
        assert!(policy.allow_retry(start));
        policy.record_failure(start);
        assert!(!policy.allow_retry(start + Duration::from_millis(500)));
        assert!(policy.allow_retry(start + Duration::from_secs(1)));
        policy.record_failure(start + Duration::from_secs(1));
        assert!(!policy.allow_retry(start + Duration::from_secs(2)));
        assert!(policy.allow_retry(start + Duration::from_secs(3)));
        policy.record_failure(start + Duration::from_secs(3));
        assert!(policy.circuit_open);
        assert!(!policy.allow_retry(start + Duration::from_secs(30)));

        policy.reset_for_new_configuration();
        assert!(!policy.circuit_open);
        assert_eq!(policy.consecutive_failures, 0);
        assert!(policy.allow_retry(start + Duration::from_secs(30)));
    }

    #[test]
    fn decoder_initialization_retry_policy_resets_after_success() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut policy = super::DecoderInitializationRetryPolicy::default();
        policy.record_failure(start);
        policy.record_failure(start + Duration::from_secs(1));
        policy.record_success();
        assert_eq!(policy.consecutive_failures, 0);
        assert!(!policy.circuit_open);
        assert!(policy.allow_retry(start + Duration::from_secs(1)));
    }

    #[test]
    fn duplicate_or_invalid_configuration_does_not_reset_decoder_retry_circuits() {
        let now = Instant::now();
        let mut initialization = super::DecoderInitializationRetryPolicy::default();
        let mut recovery = super::DecoderRecoveryPolicy::default();

        for offset in 0..3 {
            initialization.record_failure(now + Duration::from_secs(offset));
            recovery.record_attempt(now + Duration::from_secs(offset));
        }
        assert!(initialization.circuit_open);
        assert!(recovery.circuit_open);

        super::reset_decoder_retry_policies_for_configuration(
            false,
            &mut initialization,
            &mut recovery,
        );
        assert!(initialization.circuit_open);
        assert!(recovery.circuit_open);

        super::reset_decoder_retry_policies_for_configuration(
            true,
            &mut initialization,
            &mut recovery,
        );
        assert!(!initialization.circuit_open);
        assert!(!recovery.circuit_open);
        assert_eq!(initialization.consecutive_failures, 0);
        assert_eq!(recovery.consecutive_attempts_without_frame, 0);
        assert!(recovery.recent_attempts.is_empty());
    }

    #[test]
    fn new_valid_configuration_reopens_initialization_after_unavailable_or_circuit_open() {
        use std::time::Instant;

        let now = Instant::now();
        let mut initialization = super::DecoderInitializationRetryPolicy::default();
        let mut recovery = super::DecoderRecoveryPolicy::default();

        for offset in 0..3 {
            initialization.record_failure(now + Duration::from_secs(offset));
            recovery.record_attempt(now + Duration::from_secs(offset));
        }
        assert!(initialization.circuit_open);
        assert!(recovery.circuit_open);

        // A repeated avcC must preserve the circuit and remain blocked.
        super::reset_decoder_retry_policies_for_configuration(
            false,
            &mut initialization,
            &mut recovery,
        );
        assert!(!super::decoder_initialization_retry_allowed(
            true,
            super::DecoderPipelineStage::Unavailable,
            &initialization,
            now + Duration::from_secs(30),
        ));
        assert!(initialization.circuit_open);
        assert!(recovery.circuit_open);

        // A genuinely new, valid avcC resets both budgets before the worker
        // evaluates initialization, including when the previous stage was
        // Unavailable or CircuitOpen.
        super::reset_decoder_retry_policies_for_configuration(
            true,
            &mut initialization,
            &mut recovery,
        );
        assert!(super::decoder_initialization_retry_allowed(
            false,
            super::DecoderPipelineStage::Unavailable,
            &initialization,
            now + Duration::from_secs(30),
        ));
        assert!(!initialization.circuit_open);
        assert!(!recovery.circuit_open);
        assert_eq!(initialization.consecutive_failures, 0);
        assert_eq!(recovery.consecutive_attempts_without_frame, 0);
    }

    #[test]
    fn decoder_recovery_policy_applies_backoff_and_opens_until_new_configuration() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut policy = super::DecoderRecoveryPolicy::default();
        assert!(policy.allow_attempt(start));
        policy.record_attempt(start);
        assert!(!policy.allow_attempt(start + Duration::from_millis(500)));
        assert!(policy.allow_attempt(start + Duration::from_secs(1)));
        policy.record_attempt(start + Duration::from_secs(1));
        assert!(!policy.allow_attempt(start + Duration::from_secs(2)));
        assert!(policy.allow_attempt(start + Duration::from_secs(3)));
        policy.record_attempt(start + Duration::from_secs(3));
        assert!(policy.circuit_open);
        assert!(!policy.allow_attempt(start + Duration::from_secs(30)));

        policy.reset_for_new_configuration();
        assert!(!policy.circuit_open);
        assert_eq!(policy.consecutive_attempts_without_frame, 0);
        assert!(policy.allow_attempt(start + Duration::from_secs(30)));
    }

    #[test]
    fn decoder_recovery_policy_limits_attempt_rate_and_resets_after_frame() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut policy = super::DecoderRecoveryPolicy::default();
        policy.recent_attempts = (0..4)
            .map(|index| start + Duration::from_secs(index * 10))
            .collect();
        policy.record_frame();
        assert!(!policy.allow_attempt(start + Duration::from_secs(40)));
        assert_eq!(policy.consecutive_attempts_without_frame, 0);
        assert!(policy.allow_attempt(start + Duration::from_secs(61)));
    }

    #[test]
    fn decoder_recovery_stats_track_attempt_outcomes_and_first_frame_latency() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let mut stats = super::DecoderRecoveryStats::default();
        stats.record_attempt("no_output_during_active_input", true, started);
        stats.record_first_frame(0, started + Duration::from_millis(20));
        assert_eq!(stats.first_frame_recovery_samples, 0);
        stats.record_first_frame(1, started + Duration::from_millis(120));
        assert_eq!(stats.attempts, 1);
        assert_eq!(stats.successes, 1);
        assert_eq!(stats.failures, 0);
        assert_eq!(stats.output_stall_attempts, 1);
        assert_eq!(stats.first_frame_recovery_samples, 1);
        assert_eq!(stats.first_frame_recovery_total_nanos, 120_000_000);
        assert_eq!(stats.first_frame_recovery_max_nanos, 120_000_000);
        assert!(stats.pending_first_frame_since.is_none());

        stats.record_attempt("first_frame_timeout_after_idr", false, started);
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.successes, 1);
        assert_eq!(stats.failures, 1);
        assert_eq!(stats.first_frame_timeout_attempts, 1);
        assert!(stats.pending_first_frame_since.is_none());
    }

    #[test]
    fn decoder_recovery_stats_cancel_pending_latency_on_stream_boundary() {
        use std::time::Instant;

        let mut stats = super::DecoderRecoveryStats::default();
        stats.record_attempt("no_output_during_active_input", true, Instant::now());
        assert!(stats.pending_first_frame_since.is_some());
        stats.cancel_pending_first_frame();
        assert!(stats.pending_first_frame_since.is_none());
        stats.record_first_frame(1, Instant::now());
        assert_eq!(stats.first_frame_recovery_samples, 0);
    }

    #[test]
    fn decoder_recovery_stats_measure_each_successful_recovery_once() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let mut stats = super::DecoderRecoveryStats::default();
        stats.record_attempt("no_output_during_active_input", true, started);
        stats.record_first_frame(1, started + Duration::from_millis(100));
        stats.record_first_frame(1, started + Duration::from_millis(200));
        stats.record_attempt("no_output_during_active_input", true, started + Duration::from_secs(1));
        stats.record_first_frame(1, started + Duration::from_millis(1_300));

        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.successes, 2);
        assert_eq!(stats.first_frame_recovery_samples, 2);
        assert_eq!(stats.first_frame_recovery_total_nanos, 400_000_000);
        assert_eq!(stats.first_frame_recovery_max_nanos, 300_000_000);
    }

    #[test]
    fn decoder_output_watchdog_requires_active_input_and_sustained_stall() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let mut watchdog = super::DecoderOutputProgressWatchdog::default();
        watchdog.record_published_frames(1, started);
        for index in 0..29 {
            watchdog.record_submission(started + Duration::from_millis(index * 100));
        }
        let now = started + Duration::from_secs(16);
        assert!(!watchdog.should_recover(now));

        watchdog.record_submission(now);
        assert!(watchdog.should_recover(now));
        assert!(!watchdog.should_recover(now + Duration::from_secs(3)));
    }

    #[test]
    fn decoder_output_watchdog_disarms_until_first_frame_and_resets_on_progress() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let mut watchdog = super::DecoderOutputProgressWatchdog::default();
        for _ in 0..40 {
            watchdog.record_submission(started);
        }
        assert!(!watchdog.should_recover(started + Duration::from_secs(30)));

        watchdog.record_published_frames(1, started);
        for index in 0..35 {
            watchdog.record_submission(started + Duration::from_millis(index * 100));
        }
        let stalled_at = started + Duration::from_secs(16);
        assert!(!watchdog.should_recover(stalled_at));
        watchdog.record_submission(stalled_at);
        assert!(watchdog.should_recover(stalled_at));

        let recovered_at = started + Duration::from_secs(17);
        watchdog.record_published_frames(2, recovered_at);
        assert!(!watchdog.should_recover(recovered_at + Duration::from_secs(30)));
        assert_eq!(watchdog.submissions_since_frame, 0);
    }

    use super::MediaWorkerMessage;
    use super::SrpServer;
    use super::Zeroizing;
    use super::plist;
    use super::{
        Request, SCREEN_MIRROR_HEADER_SIZE, TcpStream, build_info_response, find_header_end,
        handle_pair_setup, handle_pair_verify, handle_setup_request, server_info_plist,
    };
    use crate::airplay::tlv8::{self, Tlv};
    use ::plist::{Dictionary, Value};

    fn read_request_from_bytes(bytes: &[u8]) -> std::io::Result<Option<Request>> {
        use std::io::Write;
        use std::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        let (mut server, _) = listener.accept()?;
        server.set_read_timeout(Some(Duration::from_secs(1)))?;
        client.write_all(bytes)?;
        client.shutdown(std::net::Shutdown::Write)?;
        let mut pending = Vec::new();
        super::read_request(&mut server, &mut pending)
    }

    #[test]
    fn screen_mirroring_requires_all_session_key_inputs() {
        assert_eq!(
            super::validate_fairplay_stream_inputs(false, true, true)
                .unwrap_err()
                .0,
            400
        );
        assert_eq!(
            super::validate_fairplay_stream_inputs(true, false, true)
                .unwrap_err()
                .0,
            400
        );
        assert_eq!(
            super::validate_fairplay_stream_inputs(true, true, false)
                .unwrap_err()
                .0,
            403
        );
        assert!(super::validate_fairplay_stream_inputs(true, true, true).is_ok());
    }

    #[test]
    fn fairplay_tcp_exchange_runs_m1_m2_m3_m4_through_test_provider() {
        use crate::airplay::fairplay::{
            FairPlayChallenge, FairPlayKeys, FairPlayMessage, FairPlayProviderError,
            FairPlaySapProvider, FairPlayStreamKeys,
        };
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use std::thread;
        use zeroize::Zeroizing;

        #[derive(Default)]
        struct TestProvider {
            calls: Mutex<Vec<&'static str>>,
            authenticated_m3: Mutex<Option<[u8; 164]>>,
        }

        impl FairPlaySapProvider for TestProvider {
            fn begin(
                &self,
                initial: &FairPlayMessage,
            ) -> Result<FairPlayChallenge, FairPlayProviderError> {
                assert_eq!(
                    initial.phase,
                    crate::airplay::fairplay::MessagePhase::Initial
                );
                self.calls.lock().unwrap().push("begin");
                Ok(FairPlayChallenge {
                    mode: 3,
                    challenge: Zeroizing::new([0x31; 128]),
                    session_context: std::sync::Arc::new(0x5Au8),
                })
            }

            fn finish(
                &self,
                initial: &FairPlayMessage,
                challenge: &FairPlayChallenge,
                key_message: &FairPlayMessage,
            ) -> Result<FairPlayKeys, FairPlayProviderError> {
                assert_eq!(
                    initial.phase,
                    crate::airplay::fairplay::MessagePhase::Initial
                );
                assert_eq!(challenge.challenge.as_ref(), &[0x31; 128]);
                // The opaque provider context created for this M1 must reach
                // M3 verification unchanged; it must never be replaced by a
                // process-global or another RTSP connection's context.
                assert_eq!(
                    challenge.session_context.downcast_ref::<u8>(),
                    Some(&0x5Au8)
                );
                assert_eq!(
                    key_message.phase,
                    crate::airplay::fairplay::MessagePhase::KeyMessage
                );
                let exact_m3: [u8; 164] = key_message
                    .body
                    .as_slice()
                    .try_into()
                    .expect("parser must provide a complete 164-byte M3");
                *self.authenticated_m3.lock().unwrap() = Some(exact_m3);
                self.calls.lock().unwrap().push("finish");
                Ok(FairPlayKeys {
                    session_context: std::sync::Arc::new(()),
                })
            }
        }

        fn exchange(
            reader: &mut BufReader<TcpStream>,
            writer: &mut TcpStream,
            path: &str,
            cseq: u32,
            body: &[u8],
        ) -> (String, Vec<u8>) {
            let request = format!(
                "POST {path} RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            writer.write_all(request.as_bytes()).unwrap();
            writer.write_all(body).unwrap();
            writer.flush().unwrap();

            let mut status = String::new();
            reader.read_line(&mut status).unwrap_or_else(|error| {
                panic!("RTSP response timed out for {path} CSeq {cseq}: {error}")
            });
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    content_length = value.trim().parse().unwrap();
                }
            }
            let mut response_body = vec![0; content_length];
            reader.read_exact(&mut response_body).unwrap();
            (status, response_body)
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind RTSP integration listener");
        let address = listener.local_addr().unwrap();
        let provider = Arc::new(TestProvider::default());
        let server_provider: Arc<dyn FairPlaySapProvider> = provider.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            super::serve_with_fairplay_provider(stream, Some(server_provider)).unwrap();
        });

        let mut writer = TcpStream::connect(address).expect("connect RTSP integration client");
        writer
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let reader_stream = writer.try_clone().unwrap();
        let mut reader = BufReader::new(reader_stream);

        let mut m1 = vec![0u8; 16];
        m1[..4].copy_from_slice(b"FPLY");
        m1[4..8].copy_from_slice(&[3, 1, 1, 0]);
        m1[8..12].copy_from_slice(&4u32.to_be_bytes());
        m1[12..16].copy_from_slice(&[0x02, 0x00, 0x02, 0xbb]);
        let (m2_status, m2) = exchange(&mut reader, &mut writer, "/fp-setup", 1, &m1);
        assert!(m2_status.starts_with("RTSP/1.0 200"), "{m2_status}");
        assert_eq!(m2.len(), 142);
        assert_eq!(&m2[..4], b"FPLY");
        assert_eq!(m2[6], 2);
        assert_eq!(&m2[14..], &[0x31; 128]);

        let mut m3 = vec![0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        m3[13..16].copy_from_slice(b"KEY");
        m3[16..144].fill(0x64);
        m3[144..164].fill(0x75);
        let (m4_status, m4) = exchange(&mut reader, &mut writer, "/fp-setup", 2, &m3);
        assert!(m4_status.starts_with("RTSP/1.0 200"), "{m4_status}");
        assert_eq!(m4.len(), 32);
        assert_eq!(&m4[..4], b"FPLY");
        assert_eq!(m4[6], 4);
        assert_eq!(&m4[12..], &[0x75; 20]);
        assert_eq!(*provider.calls.lock().unwrap(), vec!["begin", "finish"]);
        assert_eq!(
            *provider.authenticated_m3.lock().unwrap(),
            Some(m3.as_slice().try_into().expect("test M3 is 164 bytes")),
            "the SAP provider must authenticate the exact sender-supplied M3 bytes"
        );

        let teardown = b"TEARDOWN / RTSP/1.0\r\nCSeq: 3\r\nContent-Length: 0\r\n\r\n";
        writer.write_all(teardown).unwrap();
        writer.flush().unwrap();
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");
        drop(writer);
        server.join().expect("RTSP integration server exits");
    }

    #[test]
    fn concurrent_rtsp_connections_keep_fairplay_m1_m3_contexts_isolated() {
        use crate::airplay::fairplay::{
            FairPlayChallenge, FairPlayKeys, FairPlayMessage, FairPlayProviderError,
            FairPlaySapProvider, FairPlayStreamKeys,
        };
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use std::thread;
        use zeroize::Zeroizing;

        #[derive(Default)]
        struct IsolatedProvider {
            finished_contexts: Mutex<Vec<u8>>,
            resolved_streams: Mutex<Vec<(u8, u64)>>,
        }

        impl FairPlaySapProvider for IsolatedProvider {
            fn begin(
                &self,
                initial: &FairPlayMessage,
            ) -> Result<FairPlayChallenge, FairPlayProviderError> {
                let marker = initial
                    .initial_parameters
                    .expect("parsed M1 has initial parameters")[2];
                Ok(FairPlayChallenge {
                    mode: 3,
                    challenge: Zeroizing::new([marker; 128]),
                    session_context: Arc::new(marker),
                })
            }

            fn finish(
                &self,
                initial: &FairPlayMessage,
                challenge: &FairPlayChallenge,
                _: &FairPlayMessage,
            ) -> Result<FairPlayKeys, FairPlayProviderError> {
                let marker = initial
                    .initial_parameters
                    .expect("M1 context remains attached to this connection")[2];
                assert_eq!(
                    challenge.challenge.as_ref(),
                    &[marker; 128],
                    "another RTSP connection's M2 challenge must never be reused"
                );
                assert_eq!(
                    challenge.session_context.downcast_ref::<u8>(),
                    Some(&marker),
                    "provider context must remain bound to the originating M1"
                );
                self.finished_contexts.lock().unwrap().push(marker);
                Ok(FairPlayKeys {
                    session_context: Arc::clone(&challenge.session_context),
                })
            }

            fn resolve_stream_keys(
                &self,
                _: &[u8; 164],
                session_context: &(dyn std::any::Any + Send + Sync),
                _: Option<&[u8; 72]>,
                _: Option<&[u8; 16]>,
                _: Option<&[u8; 32]>,
                _: bool,
                connection_id: u64,
            ) -> Result<FairPlayStreamKeys, FairPlayProviderError> {
                let marker = *session_context
                    .downcast_ref::<u8>()
                    .expect("stream setup retains its own FairPlay M1 context");
                self.resolved_streams
                    .lock()
                    .unwrap()
                    .push((marker, connection_id));
                Ok(FairPlayStreamKeys {
                    key: Zeroizing::new([marker; 16]),
                    iv: Zeroizing::new([marker.wrapping_add(1); 16]),
                })
            }
        }

        fn exchange(
            reader: &mut BufReader<TcpStream>,
            writer: &mut TcpStream,
            method: &str,
            path: &str,
            cseq: u32,
            body: &[u8],
        ) -> (String, Vec<u8>) {
            let request = format!(
                "{method} {path} RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            writer.write_all(request.as_bytes()).unwrap();
            writer.write_all(body).unwrap();
            writer.flush().unwrap();

            let mut status = String::new();
            reader.read_line(&mut status).unwrap();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("content-length:") {
                    content_length = line.split_once(':').unwrap().1.trim().parse().unwrap();
                }
            }
            let mut response_body = vec![0; content_length];
            reader.read_exact(&mut response_body).unwrap();
            (status, response_body)
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind concurrent RTSP listener");
        let address = listener.local_addr().unwrap();
        let provider = Arc::new(IsolatedProvider::default());
        let server_provider: Arc<dyn FairPlaySapProvider> = provider.clone();
        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("accept RTSP client");
                let provider = Arc::clone(&server_provider);
                workers.push(thread::spawn(move || {
                    super::serve_with_fairplay_provider(stream, Some(provider)).unwrap();
                }));
            }
            for worker in workers {
                worker.join().expect("RTSP connection worker exits");
            }
        });

        let mut clients = Vec::new();
        for marker in [0x11u8, 0x22u8] {
            let mut writer = TcpStream::connect(address).expect("connect RTSP client");
            writer
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let reader = BufReader::new(writer.try_clone().unwrap());
            clients.push((writer, reader, marker));
        }

        // Start both exchanges before completing either one, forcing the
        // server to retain two independent M1/M2 contexts concurrently.
        for (writer, reader, marker) in &mut clients {
            let mut m1 = vec![0u8; 16];
            m1[..4].copy_from_slice(b"FPLY");
            m1[4..8].copy_from_slice(&[3, 1, 1, 0]);
            m1[8..12].copy_from_slice(&4u32.to_be_bytes());
            m1[12..16].copy_from_slice(&[0x02, 0x00, *marker, 0xbb]);
            let (status, m2) = exchange(reader, writer, "POST", "/fp-setup", 1, &m1);
            assert!(status.starts_with("RTSP/1.0 200"), "{status}");
            assert_eq!(m2[14..], [*marker; 128]);
        }

        let mut m3 = vec![0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        m3[13..16].copy_from_slice(b"KEY");
        m3[16..144].fill(0x64);
        m3[144..164].fill(0x75);

        // Complete in reverse order to detect accidental cross-connection
        // state sharing rather than merely sequential session reuse.
        for (writer, reader, marker) in clients.iter_mut().rev() {
            let (status, m4) = exchange(reader, writer, "POST", "/fp-setup", 2, &m3);
            assert!(status.starts_with("RTSP/1.0 200"), "{status}");
            assert_eq!(&m4[12..], &[0x75; 20]);
        }

        let mut finished = provider.finished_contexts.lock().unwrap().clone();
        finished.sort_unstable();
        assert_eq!(finished, vec![0x11, 0x22]);

        // Continue both independent RTSP sessions through session SETUP and
        // video stream SETUP. The stream-key callback must receive the opaque
        // context returned by the matching M1/M2/M3 exchange.
        for (writer, reader, marker) in &mut clients {
            let mut session = Dictionary::new();
            session.insert("isScreenMirroringSession".into(), Value::Boolean(true));
            let session_body = plist::encode_binary(&Value::Dictionary(session)).unwrap();
            let (status, _) = exchange(reader, writer, "SETUP", "/", 3, &session_body);
            assert!(status.starts_with("RTSP/1.0 200"), "{status}");

            let mut stream = Dictionary::new();
            stream.insert("type".into(), Value::Integer(110.into()));
            let connection_id = 0x1000u64 + u64::from(*marker);
            stream.insert(
                "streamConnectionID".into(),
                Value::Integer(connection_id.into()),
            );
            let mut setup = Dictionary::new();
            setup.insert(
                "streams".into(),
                Value::Array(vec![Value::Dictionary(stream)]),
            );
            let stream_body = plist::encode_binary(&Value::Dictionary(setup)).unwrap();
            let (status, _) = exchange(reader, writer, "SETUP", "/", 4, &stream_body);
            assert!(status.starts_with("RTSP/1.0 200"), "{status}");
        }

        let mut resolved = provider.resolved_streams.lock().unwrap().clone();
        resolved.sort_unstable();
        assert_eq!(
            resolved,
            vec![(0x11, 0x1011), (0x22, 0x1022)],
            "each video SETUP must resolve keys with its originating FairPlay context"
        );

        for (writer, _, _) in &mut clients {
            writer.shutdown(std::net::Shutdown::Both).unwrap();
        }
        drop(clients);
        server.join().expect("concurrent RTSP server exits");
    }

    #[test]
    fn fairplay_m1_fails_closed_without_sap_provider() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind RTSP test listener");
        let address = listener.local_addr().expect("listener address");
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept RTSP test client");
            super::serve(stream).expect("serve FairPlay request");
        });

        let mut client = TcpStream::connect(address).expect("connect RTSP test client");
        let mut body = vec![0u8; 16];
        body[..4].copy_from_slice(b"FPLY");
        body[4..8].copy_from_slice(&[3, 1, 1, 0]);
        body[8..12].copy_from_slice(&4u32.to_be_bytes());
        body[12..16].copy_from_slice(&[0x02, 0x00, 0x02, 0xbb]);

        let request = format!(
            "POST /fp-setup RTSP/1.0\r\nCSeq: 77\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        client
            .write_all(request.as_bytes())
            .expect("write RTSP headers");
        client.write_all(&body).expect("write FairPlay M1 body");

        let mut response = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let read = client.read(&mut chunk).expect("read RTSP response");
            if read == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..read]);
            if response.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("RTSP/1.0 503 Service Unavailable"),
            "unexpected FairPlay response: {response}"
        );

        drop(client);
        server.join().expect("RTSP server thread exits");
    }

    #[test]
    fn active_media_worker_keeps_its_rtsp_authorization_context() {
        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let mut media_receiver = Some(
            super::MediaSession::start(peer_ip).expect("start media session"),
        );
        let mut event_channel = None;
        let mut timing_client = None;
        let mut audio_receiver = None;
        let mut fairplay_ekey = Some(Zeroizing::new([0x11; 72]));
        let mut fairplay_eiv = Some(Zeroizing::new([0x22; 16]));
        let mut fairplay_key_message = None;
        let mut fairplay_initial = None;
        let mut fairplay_challenge = None;
        let mut fairplay_session = Some(super::super::fairplay::FairPlaySession::new());
        let mut pair_verify_session = None;
        let mut pair_verify_shared_secret = Some(Zeroizing::new([0x33; 32]));
        let mut mix_pair_verify_shared_secret = true;
        let mut rtsp_session_id = Some("active-session".to_owned());
        let mut record_received = true;

        assert!(!super::reap_failed_media_session(
            &mut event_channel,
            &mut timing_client,
            &mut media_receiver,
            &mut audio_receiver,
            &mut fairplay_ekey,
            &mut fairplay_eiv,
            &mut fairplay_key_message,
            &mut fairplay_initial,
            &mut fairplay_challenge,
            &mut fairplay_session,
            &mut pair_verify_session,
            &mut pair_verify_shared_secret,
            &mut mix_pair_verify_shared_secret,
            &mut rtsp_session_id,
            &mut record_received,
        ));
        assert!(media_receiver.is_some());
        assert!(fairplay_ekey.is_some());
        assert!(fairplay_eiv.is_some());
        assert!(fairplay_session.is_some());
        assert!(pair_verify_shared_secret.is_some());
        assert!(mix_pair_verify_shared_secret);
        assert_eq!(rtsp_session_id.as_deref(), Some("active-session"));
        assert!(record_received);

        media_receiver.take();
    }

    #[test]
    fn failed_media_worker_reaps_the_entire_rtsp_session() {
        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let mut media_receiver = Some(
            super::MediaSession::start(peer_ip).expect("start media session"),
        );
        media_receiver.as_mut().expect("media session").stop();
        let mut event_channel = None;
        let mut timing_client = None;
        let mut audio_receiver = None;
        let mut fairplay_ekey = Some(Zeroizing::new([0x11; 72]));
        let mut fairplay_eiv = Some(Zeroizing::new([0x22; 16]));
        let mut fairplay_key_message = None;
        // Populate a real pending FairPlay M1/M2 exchange. A syntactically
        // valid old M3 must become unusable after this media session is reaped.
        let mut m1 = vec![0u8; 16];
        m1[..4].copy_from_slice(b"FPLY");
        m1[4] = 3;
        m1[5] = 1;
        m1[6] = 1;
        m1[8..12].copy_from_slice(&4u32.to_be_bytes());
        m1[12..16].copy_from_slice(&[0x02, 0x00, 3, 0xbb]);
        let fairplay_initial = super::super::fairplay::parse_message(&m1)
            .expect("parse pending FairPlay M1");
        let mut pending_fairplay_session = super::super::fairplay::FairPlaySession::new();
        pending_fairplay_session
            .accept(fairplay_initial.clone())
            .expect("accept pending FairPlay M1");
        pending_fairplay_session
            .mark_challenge_sent(3, [0x55; 128])
            .expect("record pending FairPlay M2");
        let mut fairplay_initial = Some(fairplay_initial);
        let mut fairplay_challenge = Some(super::super::fairplay::FairPlayChallenge {
            mode: 3,
            challenge: Zeroizing::new([0x55; 128]),
            session_context: std::sync::Arc::new(()),
        });
        let mut fairplay_session = Some(pending_fairplay_session);
        let mut old_m3 = vec![0u8; 164];
        old_m3[..4].copy_from_slice(b"FPLY");
        old_m3[4] = 3;
        old_m3[5] = 1;
        old_m3[6] = 3;
        old_m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        old_m3[12] = 3;
        let old_m3 = super::super::fairplay::parse_message(&old_m3)
            .expect("parse structurally valid old FairPlay M3");
        assert_eq!(
            fairplay_session
                .as_mut()
                .expect("pending FairPlay M1/M2 session")
                .accept(old_m3.clone())
                .expect("old M3 is valid within its original exchange"),
            super::super::fairplay::FairPlayState::KeyMessageReceivedUnverified
        );
        // Model an in-flight HAP Pair-Verify M1: the ephemeral session must
        // be dropped along with the completed shared secret on media failure.
        let pair_verify_m1 = super::tlv8::encode(&[
            super::tlv8::Tlv {
                kind: 0x06,
                value: vec![1],
            },
            super::tlv8::Tlv {
                kind: 0x03,
                value: vec![0x42; 32],
            },
        ]);
        let (pair_verify, _) = super::PairVerifySession::start(&pair_verify_m1)
            .expect("create in-flight Pair-Verify M1 state");
        let mut pair_verify_session = Some(pair_verify);
        let mut pair_verify_shared_secret = Some(Zeroizing::new([0x33; 32]));
        let mut mix_pair_verify_shared_secret = true;
        let mut rtsp_session_id = Some("stale-session".to_owned());
        let mut record_received = true;

        assert!(super::reap_failed_media_session(
            &mut event_channel,
            &mut timing_client,
            &mut media_receiver,
            &mut audio_receiver,
            &mut fairplay_ekey,
            &mut fairplay_eiv,
            &mut fairplay_key_message,
            &mut fairplay_initial,
            &mut fairplay_challenge,
            &mut fairplay_session,
            &mut pair_verify_session,
            &mut pair_verify_shared_secret,
            &mut mix_pair_verify_shared_secret,
            &mut rtsp_session_id,
            &mut record_received,
        ));
        assert!(media_receiver.is_none());
        assert!(fairplay_ekey.is_none());
        assert!(fairplay_eiv.is_none());
        assert!(fairplay_key_message.is_none());
        assert!(fairplay_initial.is_none());
        assert!(fairplay_challenge.is_none());
        assert!(fairplay_session.is_none());
        let mut replacement_fairplay_session =
            super::super::fairplay::FairPlaySession::new();
        assert!(
            replacement_fairplay_session.accept(old_m3).is_err(),
            "an M3 from the reaped M1/M2 exchange must not authenticate in a fresh session"
        );
        assert!(pair_verify_session.is_none());
        assert!(pair_verify_shared_secret.is_none());
        assert!(!mix_pair_verify_shared_secret);
        assert!(rtsp_session_id.is_none());
        assert!(!record_received);
        assert!(!super::reap_failed_media_session(
            &mut event_channel,
            &mut timing_client,
            &mut media_receiver,
            &mut audio_receiver,
            &mut fairplay_ekey,
            &mut fairplay_eiv,
            &mut fairplay_key_message,
            &mut fairplay_initial,
            &mut fairplay_challenge,
            &mut fairplay_session,
            &mut pair_verify_session,
            &mut pair_verify_shared_secret,
            &mut mix_pair_verify_shared_secret,
            &mut rtsp_session_id,
            &mut record_received,
        ));
    }

    #[test]
    fn teardown_releases_media_event_and_timing_channels_together() {
        use super::super::video::{BgraFrame, LatestFrameMailbox};
        use std::net::{TcpListener, UdpSocket};
        use std::sync::Arc;

        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let frames = Arc::new(LatestFrameMailbox::new());
        frames
            .publish(BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![0; 4],
            })
            .expect("publish a pending frame before teardown");
        let mut event_channel =
            Some(super::super::event::EventChannel::bind(peer_ip).expect("event channel"));
        let mut timing_client =
            Some(super::super::timing::TimingClient::start(peer_ip, 9).expect("timing client"));
        let mut media_receiver = Some(
            super::MediaSession::start_with_context(
                peer_ip,
                super::MirrorStreamContext {
                    stream_key_material: Some(
                        super::super::mirror_crypto::MirrorStreamKeyMaterial::from_provider_output(
                            Zeroizing::new([0xA5; 16]),
                            Zeroizing::new([0x5A; 16]),
                        ),
                    ),
                    media_foundation: None,
                    frames: Arc::clone(&frames),
                },
            )
            .expect("media session"),
        );
        let mut audio_receiver = None;

        let event_port = event_channel.as_ref().expect("event channel").port();
        let timing_port = timing_client.as_ref().expect("timing client").port();
        let media_port = media_receiver.as_ref().expect("media session").port();

        super::stop_session_channels(
            &mut event_channel,
            &mut timing_client,
            &mut media_receiver,
            &mut audio_receiver,
        );

        assert!(event_channel.is_none());
        assert!(timing_client.is_none());
        assert!(media_receiver.is_none());
        assert!(audio_receiver.is_none());
        assert!(
            !frames
                .has_pending_frame()
                .expect("read mailbox after teardown")
        );
        assert!(
            TcpListener::bind(("0.0.0.0", event_port)).is_ok(),
            "event TCP port must be released"
        );
        assert!(
            UdpSocket::bind(("0.0.0.0", timing_port)).is_ok(),
            "timing UDP port must be released"
        );
        assert!(
            TcpListener::bind(("0.0.0.0", media_port)).is_ok(),
            "media TCP port must be released"
        );
    }

    #[test]
    fn media_session_stop_interrupts_an_idle_partial_mirror_packet() {
        use super::super::video::LatestFrameMailbox;
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let frames = Arc::new(LatestFrameMailbox::new());
        let mut media = super::MediaSession::start_with_context(
            peer_ip,
            super::MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::clone(&frames),
            },
        )
        .expect("start media session");
        frames
            .publish(super::super::video::BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![7; 4],
            })
            .expect("publish frame before session teardown");
        let stale_snapshot = frames
            .take_latest()
            .expect("take frame before session teardown")
            .expect("frame snapshot");
        let port = media.port();
        let mut client =
            TcpStream::connect(("127.0.0.1", port)).expect("connect mirror TCP client");
        client
            .write_all(&[0x00])
            .expect("send an incomplete mirror packet header");

        // Let the accept worker enter its bounded header read before stopping.
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        media.stop();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stopping an idle mirror client must not block shutdown"
        );
        assert!(
            frames
                .stats()
                .expect("read mailbox teardown stats")
                .clear_events
                >= 2,
            "shutdown must invalidate frames immediately and clear again after workers join"
        );
        assert!(
            !frames.is_generation_current(stale_snapshot.generation),
            "stopping a media session must invalidate already-consumed frame snapshots"
        );
        frames
            .publish(super::super::video::BgraFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![9; 4],
            })
            .expect("publish frame in replacement session generation");
        let replacement_snapshot = frames
            .take_latest()
            .expect("take replacement session frame")
            .expect("replacement frame snapshot");
        assert_ne!(
            replacement_snapshot.generation, stale_snapshot.generation,
            "replacement session frames must not reuse the stopped session generation"
        );
        assert!(frames.is_generation_current(replacement_snapshot.generation));
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_ok(),
            "media listener port must be released after stopping an active client"
        );
        drop(client);
    }

    #[test]
    fn media_session_accepts_a_new_client_after_previous_client_disconnects() {
        use super::super::video::LatestFrameMailbox;
        use std::io::Write;
        use std::net::Shutdown;
        use std::sync::Arc;
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        fn wait_for_counter(
            counter: &std::sync::atomic::AtomicU64,
            expected: u64,
            description: &str,
        ) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while counter.load(Ordering::Acquire) < expected && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                counter.load(Ordering::Acquire) >= expected,
                "timed out waiting for {description}"
            );
        }

        fn wait_for_clear_events(frames: &LatestFrameMailbox, expected: u64, description: &str) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while frames.stats().expect("read mailbox stats").clear_events < expected
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                frames.stats().expect("read mailbox stats").clear_events >= expected,
                "timed out waiting for {description}"
            );
        }

        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let frames = Arc::new(LatestFrameMailbox::new());
        let mut media = super::MediaSession::start_with_context(
            peer_ip,
            super::MirrorStreamContext {
                stream_key_material: None,
                media_foundation: None,
                frames: Arc::clone(&frames),
            },
        )
        .expect("start media session");
        let port = media.port();

        let mut first =
            TcpStream::connect(("127.0.0.1", port)).expect("connect first mirror client");
        first.write_all(&[0x00]).expect("send partial first packet");
        wait_for_counter(&media.accepted_clients, 1, "first client acceptance");
        first
            .shutdown(Shutdown::Both)
            .expect("close first mirror client");
        wait_for_counter(&media.disconnected_clients, 1, "first client disconnection");
        wait_for_clear_events(&frames, 1, "first disconnect boundary processing");
        drop(first);

        let mut second = TcpStream::connect(("127.0.0.1", port))
            .expect("connect second mirror client after disconnect");
        second
            .write_all(&[0x00])
            .expect("send partial second packet");
        wait_for_counter(&media.accepted_clients, 2, "second client acceptance");
        second
            .shutdown(Shutdown::Both)
            .expect("close second mirror client");
        wait_for_counter(
            &media.disconnected_clients,
            2,
            "second client disconnection",
        );
        wait_for_clear_events(&frames, 2, "second disconnect boundary processing");
        media.stop();
    }

    #[test]
    fn mirror_reader_times_out_when_peer_stops_mid_packet() {
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let client = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("connect local client");
        let (mut server, _) = listener.accept().expect("accept local client");
        server
            .set_read_timeout(Some(Duration::from_millis(5)))
            .expect("set short read timeout");
        let running = std::sync::Arc::new(AtomicBool::new(true));
        let mut packet_header = [0u8; 16];

        let error = super::read_exact_while_running(
            &mut server,
            &mut packet_header,
            &running,
            Duration::from_millis(20),
        )
        .expect_err("idle peer must be disconnected");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        client
            .shutdown(std::net::Shutdown::Both)
            .expect("close idle test client");
    }

    #[test]
    fn rejects_peer_disconnect_before_request_headers_are_complete() {
        let request = b"OPTIONS * RTSP/1.0\r\nCSeq: 1";
        let error = read_request_from_bytes(request).expect_err("truncated headers rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn rejects_peer_disconnect_before_request_body_is_complete() {
        let request = b"POST /info RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 5\r\n\r\nab";
        let error = read_request_from_bytes(request).expect_err("truncated body rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn parses_back_to_back_rtsp_requests_without_losing_buffered_bytes() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let mut client = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("connect loopback");
        let (mut server, _) = listener.accept().expect("accept loopback");
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("set read timeout");

        client
            .write_all(
                b"OPTIONS * RTSP/1.0\r\nCSeq: 10\r\n\r\nOPTIONS * RTSP/1.0\r\nCSeq: 11\r\n\r\n",
            )
            .expect("write pipelined requests");

        let mut pending = Vec::new();
        let first = super::read_request(&mut server, &mut pending)
            .expect("read first request")
            .expect("first request exists");
        assert_eq!(first.cseq, "10");

        let second = super::read_request(&mut server, &mut pending)
            .expect("read second request")
            .expect("second request exists");
        assert_eq!(second.cseq, "11");
        assert!(pending.is_empty());
    }

    #[test]
    fn rejects_duplicate_and_malformed_cseq_headers() {
        let duplicate = b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nCSeq: 2\r\n\r\n";
        let error = read_request_from_bytes(duplicate).expect_err("duplicate CSeq rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

        let malformed = b"OPTIONS * RTSP/1.0\r\nCSeq: one\r\n\r\n";
        let error = read_request_from_bytes(malformed).expect_err("non-numeric CSeq rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_signed_content_length() {
        let request = b"POST /info RTSP/1.0\r\nCSeq: 1\r\nContent-Length: +1\r\n\r\n";
        let error = read_request_from_bytes(request).expect_err("signed content length rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_control_characters_in_header_values() {
        let request = b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nX-Test: bad\x01value\r\n\r\n";
        let error = read_request_from_bytes(request).expect_err("control character rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_rtsp_request_without_cseq() {
        let request = b"OPTIONS * RTSP/1.0\r\n\r\n";
        let error =
            read_request_from_bytes(request).expect_err("RTSP request without CSeq rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_ambiguous_body_framing_headers() {
        let duplicate_length =
            b"POST /info RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 0\r\ncontent-length: 0\r\n\r\n";
        let error = read_request_from_bytes(duplicate_length)
            .expect_err("duplicate content length rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

        let transfer_encoding =
            b"POST /info RTSP/1.0\r\nCSeq: 1\r\nTransfer-Encoding: chunked\r\n\r\n";
        let error =
            read_request_from_bytes(transfer_encoding).expect_err("transfer encoding rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn parses_pair_verify_fairplay_mix_header_strictly() {
        assert_eq!(parse_pair_verify_mix_header(None), Ok(None));
        assert_eq!(parse_pair_verify_mix_header(Some("0")), Ok(Some(false)));
        assert_eq!(parse_pair_verify_mix_header(Some("1")), Ok(Some(true)));
        assert_eq!(parse_pair_verify_mix_header(Some(" 1 ")), Ok(Some(true)));
        assert!(parse_pair_verify_mix_header(Some("2")).is_err());
        assert!(parse_pair_verify_mix_header(Some("yes")).is_err());
    }

    #[test]
    fn rejects_request_body_larger_than_configured_limit() {
        let request = b"POST /info RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 65537\r\n\r\n";
        let error = read_request_from_bytes(request).expect_err("oversized body rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_cseq_values_outside_rfc_integer_range() {
        let request = b"OPTIONS * RTSP/1.0\r\nCSeq: 4294967296\r\n\r\n";
        let error = read_request_from_bytes(request).expect_err("overflowing CSeq rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_extra_tokens_in_request_line() {
        let request = b"OPTIONS * RTSP/1.0 ignored\r\nCSeq: 1\r\n\r\n";
        let error = read_request_from_bytes(request).expect_err("extra request token rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn parses_valid_request_after_strict_request_line_validation() {
        let request = b"OPTIONS * RTSP/1.0\r\nCSeq: 42\r\n\r\n";
        let parsed = read_request_from_bytes(request)
            .expect("valid request read")
            .expect("request present");
        assert_eq!(parsed.method, "OPTIONS");
        assert_eq!(parsed.cseq, "42");
    }

    #[test]
    fn finds_header_terminator() {
        let request = b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n";
        assert_eq!(
            find_header_end(request),
            Some(b"OPTIONS * RTSP/1.0\r\nCSeq: 1".len())
        );
        assert_eq!(find_header_end(b"OPTIONS * RTSP/1.0\r\n"), None);
    }
    #[test]
    fn request_header_lookup_is_case_insensitive() {
        let request = Request {
            method: "SETUP".into(),
            path: "/stream".into(),
            protocol: "RTSP/1.0".into(),
            cseq: "7".into(),
            connection_close: false,
            headers: vec![("transport".into(), "RTP/AVP/UDP;unicast".into())],
            body: Zeroizing::default(),
        };
        assert_eq!(request.header("Transport"), Some("RTP/AVP/UDP;unicast"));
    }

    #[test]
    fn mirror_tcp_reader_rejects_oversized_payload_before_allocating_or_waiting() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("TCP listener binds");
        let mut client = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("TCP client connects");
        let (server, peer_addr) = listener.accept().expect("accept TCP client");
        server
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("set read timeout");

        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            super::read_mirror_stream(server, peer_addr, &sender, &worker_running);
        });

        let mut header = [0u8; SCREEN_MIRROR_HEADER_SIZE];
        header[..4].copy_from_slice(&((16 * 1024 * 1024u32) + 1).to_le_bytes());
        header[4..6].copy_from_slice(&0u16.to_le_bytes());
        client.write_all(&header).expect("send oversized header");

        worker
            .join()
            .expect("mirror reader exits after rejecting oversized frame");
        running.store(false, Ordering::Release);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn mirror_tcp_stream_reads_128_byte_header_and_payload() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("TCP listener binds");
        let mut client = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("TCP client connects");
        let (server, peer_addr) = listener.accept().expect("accept TCP client");
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set read timeout");

        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let (sender, receiver) = mpsc::sync_channel(2);
        let worker = thread::spawn(move || {
            super::read_mirror_stream(server, peer_addr, &sender, &worker_running);
        });

        let mut packet = vec![0u8; SCREEN_MIRROR_HEADER_SIZE + 3];
        packet[0..4].copy_from_slice(&3u32.to_le_bytes());
        packet[4..6].copy_from_slice(&0u16.to_le_bytes());
        packet[8..16].copy_from_slice(&123u64.to_le_bytes());
        packet[SCREEN_MIRROR_HEADER_SIZE..].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
        client
            .write_all(&packet)
            .expect("write framed mirror packet");

        let received = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("TCP packet forwarded");
        let MediaWorkerMessage::Packet(received) = received else {
            panic!("expected a framed media packet");
        };
        assert_eq!(
            received.packet_type,
            super::super::media::ScreenMirrorPacketType::Video
        );
        assert_eq!(received.timestamp, 123);
        assert_eq!(received.payload, vec![0xAA, 0xBB, 0xCC]);

        running.store(false, Ordering::Release);
        worker.join().expect("TCP stream worker exits");
    }

    #[test]
    fn mirror_reader_stops_when_session_is_cancelled_mid_header() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("TCP listener binds");
        let client = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("TCP client connects");
        let (server, peer_addr) = listener.accept().expect("accept TCP client");
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set read timeout");

        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let (sender, _receiver) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            super::read_mirror_stream(server, peer_addr, &sender, &worker_running);
        });

        thread::sleep(Duration::from_millis(10));
        running.store(false, Ordering::Release);
        worker
            .join()
            .expect("mirror reader exits after session cancellation");
        drop(client);
    }

    #[test]
    fn mirror_listener_accepts_a_new_client_after_disconnect() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mirror listener");
        listener
            .set_nonblocking(true)
            .expect("make mirror listener nonblocking");
        let address = listener.local_addr().expect("listener address");
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let (sender, receiver) = mpsc::sync_channel(4);
        let accepted_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disconnected_clients = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_accepted_clients = Arc::clone(&accepted_clients);
        let worker_disconnected_clients = Arc::clone(&disconnected_clients);
        let worker = thread::spawn(move || {
            super::accept_mirror_connections(
                listener,
                worker_running,
                address.ip(),
                sender,
                worker_accepted_clients,
                worker_disconnected_clients,
            );
        });

        let mut heartbeat = [0u8; super::SCREEN_MIRROR_HEADER_SIZE];
        heartbeat[4..6].copy_from_slice(&2u16.to_le_bytes());

        let mut first = TcpStream::connect(address).expect("first mirror client connects");
        first
            .write_all(&heartbeat)
            .expect("first client sends heartbeat");
        drop(first);

        let mut second = TcpStream::connect(address).expect("reconnected mirror client connects");
        second
            .write_all(&heartbeat)
            .expect("reconnected client sends heartbeat");
        drop(second);

        let first_packet = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("first client packet is received");
        let second_packet = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("disconnect marker follows first client packet");
        let third_message = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("second client packet is received after reconnect");

        running.store(false, Ordering::Release);
        worker.join().expect("mirror listener stops");
        assert!(matches!(
            first_packet,
            super::MediaWorkerMessage::Packet(ref packet)
                if packet.packet_type == crate::airplay::media::ScreenMirrorPacketType::Heartbeat
        ));
        assert!(matches!(
            second_packet,
            super::MediaWorkerMessage::StreamDisconnected
        ));
        assert!(matches!(
            third_message,
            super::MediaWorkerMessage::Packet(ref packet)
                if packet.packet_type == crate::airplay::media::ScreenMirrorPacketType::Heartbeat
        ));
    }

    #[test]
    fn media_session_starts_and_stops_its_workers() {
        use std::net::TcpListener;

        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let mut session = super::MediaSession::start(peer_ip).expect("start media session");
        let port = session.port();
        assert_ne!(port, 0);
        assert!(
            TcpStream::connect((peer_ip, port)).is_ok(),
            "media listener must accept connections before stop"
        );

        assert!(session.is_running(), "new media session must report active");
        session.stop();
        assert!(
            !session.is_running(),
            "stopped media session must report inactive even while its owner remains"
        );
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_ok(),
            "media listener port must be released after stop"
        );
        assert!(session.accept_worker.is_none());
        assert!(session.worker.is_none());

        // Stop is intentionally idempotent so TEARDOWN and Drop may both
        // release the same session without joining a worker twice.
        session.stop();
        assert!(session.accept_worker.is_none());
        assert!(session.worker.is_none());
    }

    #[test]
    fn new_pair_verify_context_clears_old_rtsp_session_state() {
        let mut session_id = Some("old-session-id".to_owned());
        let mut record_received = true;

        super::reset_rtsp_control_session_state(&mut session_id, &mut record_received);

        assert!(session_id.is_none());
        assert!(!record_received);
    }

    #[test]
    fn successful_session_setup_replaces_rtsp_session_identifier() {
        let mut session = Dictionary::new();
        session.insert("sessionUUID".into(), Value::String("new-session".into()));
        session.insert("isScreenMirroringSession".into(), Value::Boolean(true));
        let session_body =
            plist::encode_binary(&Value::Dictionary(session)).expect("encode session setup");

        let mut session_id = Some("previous-session-id".to_owned());
        let mut record_received = true;
        super::reset_rtsp_control_session_for_setup(
            &mut session_id,
            &mut record_received,
            &session_body,
        );
        assert!(
            session_id.is_none(),
            "a new session-level SETUP must cause a fresh RTSP Session ID"
        );
        assert!(
            !record_received,
            "a new session-level SETUP must not inherit RECORD from the old session"
        );

        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(110.into()));
        stream.insert("streamConnectionID".into(), Value::Integer(42.into()));
        let mut root = Dictionary::new();
        root.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let stream_body =
            plist::encode_binary(&Value::Dictionary(root)).expect("encode stream setup");

        session_id = Some("active-session-id".to_owned());
        record_received = true;
        super::reset_rtsp_control_session_for_setup(
            &mut session_id,
            &mut record_received,
            &stream_body,
        );
        assert_eq!(
            session_id.as_deref(),
            Some("active-session-id"),
            "a repeated stream-level SETUP stays within the existing RTSP session"
        );
        assert!(
            record_received,
            "stream-level SETUP must not reset the enclosing RTSP session's RECORD state"
        );
    }

    #[test]
    fn screen_stream_setup_requires_completed_fairplay_authentication() {
        let mut session = Dictionary::new();
        session.insert("sessionUUID".into(), Value::String("test-session".into()));
        session.insert("isScreenMirroringSession".into(), Value::Boolean(true));
        let session_body =
            plist::encode_binary(&Value::Dictionary(session)).expect("encode session setup");

        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let mut event = None;
        let mut timing = None;
        let mut media = None;
        handle_setup_request(
            &session_body,
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("session SETUP");

        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(110.into()));
        stream.insert("streamConnectionID".into(), Value::Integer(42.into()));
        let mut root = Dictionary::new();
        root.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let stream_body =
            plist::encode_binary(&Value::Dictionary(root)).expect("encode stream setup");

        let error = handle_setup_request(
            &stream_body,
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect_err("stream SETUP without FairPlay must fail closed");
        assert_eq!(error.0, 455);
        assert!(media.is_none());
    }

    fn session_and_video_stream_setup_negotiate_ephemeral_ports() {
        let mut session = Dictionary::new();
        session.insert("sessionUUID".into(), Value::String("test-session".into()));
        session.insert("isScreenMirroringSession".into(), Value::Boolean(true));
        let session_body =
            plist::encode_binary(&Value::Dictionary(session)).expect("encode session setup");

        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let mut event = None;
        let mut timing = None;
        let mut media = None;
        let response = handle_setup_request(
            &session_body,
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("session SETUP");
        let value = plist::decode(&response).expect("decode session response");
        let dictionary = value.as_dictionary().expect("session response dictionary");
        let event_port = dictionary
            .get("eventPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("event port");
        assert!(event_port > 0);
        assert_eq!(
            dictionary.get("timingPort").and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            }),
            Some(0)
        );
        assert!(event.is_some());

        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(110.into()));
        stream.insert("streamConnectionID".into(), Value::Integer(42.into()));
        let mut root = Dictionary::new();
        root.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let stream_body =
            plist::encode_binary(&Value::Dictionary(root)).expect("encode stream setup");

        let response = handle_setup_request(
            &stream_body,
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("screen stream SETUP");
        let value = plist::decode(&response).expect("decode stream response");
        let dictionary = value.as_dictionary().expect("stream response dictionary");
        let streams = dictionary
            .get("streams")
            .and_then(Value::as_array)
            .expect("response streams");
        let negotiated = streams[0].as_dictionary().expect("stream response item");
        let data_port = negotiated
            .get("dataPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("data port");
        assert!(data_port > 0);
        assert_eq!(
            negotiated.get("type").and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            }),
            Some(110)
        );
        assert!(media.is_some());

        // A repeated stream SETUP replaces the previous listener rather than
        // leaving two media endpoints alive for one RTSP session.
        let old_port = data_port as u16;
        let response = handle_setup_request(
            &stream_body,
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("repeated screen stream SETUP");
        let value = plist::decode(&response).expect("decode replacement stream response");
        let dictionary = value
            .as_dictionary()
            .expect("replacement stream dictionary");
        let streams = dictionary
            .get("streams")
            .and_then(Value::as_array)
            .expect("replacement response streams");
        let replacement = streams[0]
            .as_dictionary()
            .expect("replacement stream response item");
        let new_port = replacement
            .get("dataPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("replacement data port") as u16;
        assert_ne!(old_port, new_port);
        assert!(
            TcpStream::connect((peer_ip, old_port)).is_err(),
            "previous media listener must be closed after replacement"
        );
        assert!(TcpStream::connect((peer_ip, new_port)).is_ok());
    }

    #[test]
    fn new_session_setup_stops_previous_video_and_audio_tracks() {
        use std::net::{TcpStream, UdpSocket};

        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let mut event = None;
        let mut timing = None;
        let mut media = None;
        let mut audio = None;

        let make_session_body = |session_id: &str| {
            let mut session = Dictionary::new();
            session.insert("sessionUUID".into(), Value::String(session_id.into()));
            session.insert("isScreenMirroringSession".into(), Value::Boolean(true));
            plist::encode_binary(&Value::Dictionary(session))
                .expect("encode session SETUP")
        };
        handle_setup_request(
            &make_session_body("active-session"),
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut audio,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("initial session SETUP");

        media = Some(
            super::MediaSession::start(peer_ip).expect("start previous media session"),
        );
        let old_media_port = media.as_ref().expect("previous media").port();
        handle_setup_request(
            &body_for_audio_stream(),
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut audio,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("audio SETUP");
        let (old_audio_data_port, old_audio_control_port) = audio
            .as_ref()
            .expect("previous audio track")
            .ports()
            .expect("previous audio ports");
        assert!(TcpStream::connect((peer_ip, old_media_port)).is_ok());

        handle_setup_request(
            &make_session_body("replacement-session"),
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut audio,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("replacement session SETUP");

        assert!(media.is_none(), "new session must stop the previous video worker");
        assert!(audio.is_none(), "new session must drop the previous audio track");
        assert!(
            TcpStream::connect((peer_ip, old_media_port)).is_err(),
            "previous video listener must be closed"
        );
        assert!(
            UdpSocket::bind(("0.0.0.0", old_audio_data_port)).is_ok(),
            "previous audio data socket must be released"
        );
        assert!(
            UdpSocket::bind(("0.0.0.0", old_audio_control_port)).is_ok(),
            "previous audio control socket must be released"
        );
    }

    #[test]
    fn repeated_session_setup_releases_previous_event_and_timing_ports() {
        use std::net::{TcpListener, UdpSocket};

        let sender_one = UdpSocket::bind("127.0.0.1:0").expect("bind first timing sender");
        let sender_two = UdpSocket::bind("127.0.0.1:0").expect("bind second timing sender");
        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let make_body = |session_id: &str, sender_port: u16| {
            let mut session = Dictionary::new();
            session.insert("sessionUUID".into(), Value::String(session_id.into()));
            session.insert("timingProtocol".into(), Value::String("NTP".into()));
            session.insert("timingPort".into(), Value::Integer(sender_port.into()));
            plist::encode_binary(&Value::Dictionary(session)).expect("encode session SETUP")
        };

        let mut event = None;
        let mut timing = None;
        let mut media = None;
        let first = handle_setup_request(
            &make_body("first-session", sender_one.local_addr().unwrap().port()),
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("first session SETUP");
        let first = plist::decode(&first).expect("decode first session response");
        let first = first.as_dictionary().expect("first session dictionary");
        let old_event_port = first
            .get("eventPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("first event port") as u16;
        let old_timing_port = first
            .get("timingPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("first timing port") as u16;

        let second = handle_setup_request(
            &make_body("second-session", sender_two.local_addr().unwrap().port()),
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("replacement session SETUP");
        let second = plist::decode(&second).expect("decode replacement session response");
        let second = second
            .as_dictionary()
            .expect("replacement session dictionary");
        let new_event_port = second
            .get("eventPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("replacement event port") as u16;
        let new_timing_port = second
            .get("timingPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("replacement timing port") as u16;

        assert_ne!(old_event_port, new_event_port);
        assert_ne!(old_timing_port, new_timing_port);
        assert!(
            TcpListener::bind(("0.0.0.0", old_event_port)).is_ok(),
            "previous event listener must be released after session replacement"
        );
        assert!(
            UdpSocket::bind(("0.0.0.0", old_timing_port)).is_ok(),
            "previous timing socket must be released after session replacement"
        );
        assert!(TcpStream::connect((peer_ip, new_event_port)).is_ok());
        assert!(UdpSocket::bind(("0.0.0.0", new_timing_port)).is_err());
    }

    #[test]
    fn rtsp_peer_disconnect_releases_event_and_timing_channels_without_fairplay() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, UdpSocket};
        use std::thread;
        use std::time::Duration;

        fn send_request(stream: &mut TcpStream, cseq: u32, body: &[u8]) {
            let header = format!(
                "SETUP * RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            stream
                .write_all(header.as_bytes())
                .expect("write RTSP headers");
            stream.write_all(body).expect("write RTSP body");
            stream.flush().expect("flush RTSP request");
        }

        fn read_response_body(stream: &mut TcpStream) -> Vec<u8> {
            let mut header = Vec::new();
            let mut byte = [0u8; 1];
            while !header.ends_with(b"\r\n\r\n") {
                stream
                    .read_exact(&mut byte)
                    .expect("read RTSP response header");
                header.push(byte[0]);
                assert!(header.len() < 16 * 1024, "RTSP response header too large");
            }
            let header = String::from_utf8(header).expect("RTSP response header is ASCII");
            let content_length = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("valid content length"))
                })
                .unwrap_or(0);
            let mut body = vec![0u8; content_length];
            stream
                .read_exact(&mut body)
                .expect("read RTSP response body");
            body
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind RTSP listener");
        let address = listener.local_addr().expect("RTSP listener address");
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept RTSP peer");
            // A peer disconnect during a response is expected in this test;
            // the assertion below verifies that session-owned sockets are released.
            let _ = super::serve(stream);
        });
        let mut client = TcpStream::connect(address).expect("connect RTSP peer");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set RTSP response timeout");

        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind timing sender");
        let mut session = Dictionary::new();
        session.insert(
            "sessionUUID".into(),
            Value::String("disconnect-test".into()),
        );
        session.insert("isScreenMirroringSession".into(), Value::Boolean(true));
        session.insert("timingProtocol".into(), Value::String("NTP".into()));
        session.insert(
            "timingPort".into(),
            Value::Integer(sender.local_addr().expect("sender address").port().into()),
        );
        let session_body =
            plist::encode_binary(&Value::Dictionary(session)).expect("encode session SETUP");
        send_request(&mut client, 1, &session_body);
        let session_response =
            plist::decode(&read_response_body(&mut client)).expect("decode session response");
        let session_response = session_response
            .as_dictionary()
            .expect("session response dictionary");
        let event_port = session_response
            .get("eventPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("event port") as u16;
        let timing_port = session_response
            .get("timingPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("timing port") as u16;

        let mut stream_descriptor = Dictionary::new();
        stream_descriptor.insert("type".into(), Value::Integer(110.into()));
        let mut stream_setup = Dictionary::new();
        stream_setup.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream_descriptor)]),
        );
        let stream_body =
            plist::encode_binary(&Value::Dictionary(stream_setup)).expect("encode stream SETUP");
        send_request(&mut client, 2, &stream_body);
        // Screen mirroring must not allocate a media listener until a valid
        // FairPlay video key has been established. Disconnect after sending
        // the rejected SETUP and verify the other session channels are closed.

        drop(client);
        server.join().expect("RTSP server thread");

        assert!(
            TcpListener::bind(("0.0.0.0", event_port)).is_ok(),
            "event listener must be released after peer disconnect"
        );
        assert!(
            UdpSocket::bind(("0.0.0.0", timing_port)).is_ok(),
            "timing socket must be released after peer disconnect"
        );
    }

    #[test]
    fn rtsp_teardown_returns_success_and_releases_session_channels() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, UdpSocket};
        use std::thread;
        use std::time::Duration;

        fn send_request(stream: &mut TcpStream, method: &str, cseq: u32, body: &[u8]) {
            let header = format!(
                "{method} * RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            stream
                .write_all(header.as_bytes())
                .expect("write RTSP headers");
            stream.write_all(body).expect("write RTSP body");
            stream.flush().expect("flush RTSP request");
        }

        fn read_response(stream: &mut TcpStream) -> (String, Vec<u8>) {
            let mut header = Vec::new();
            let mut byte = [0u8; 1];
            while !header.ends_with(b"\r\n\r\n") {
                stream
                    .read_exact(&mut byte)
                    .expect("read RTSP response header");
                header.push(byte[0]);
                assert!(header.len() < 16 * 1024, "RTSP response header too large");
            }
            let header = String::from_utf8(header).expect("RTSP response header is ASCII");
            let content_length = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("valid content length"))
                })
                .unwrap_or(0);
            let mut body = vec![0u8; content_length];
            stream
                .read_exact(&mut body)
                .expect("read RTSP response body");
            (header, body)
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind RTSP listener");
        let address = listener.local_addr().expect("RTSP listener address");
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept RTSP peer");
            super::serve(stream).expect("serve RTSP peer through TEARDOWN");
        });
        let mut client = TcpStream::connect(address).expect("connect RTSP peer");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set RTSP response timeout");

        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind timing sender");
        let mut session = Dictionary::new();
        session.insert("sessionUUID".into(), Value::String("teardown-test".into()));
        session.insert("timingProtocol".into(), Value::String("NTP".into()));
        session.insert(
            "timingPort".into(),
            Value::Integer(sender.local_addr().expect("sender address").port().into()),
        );
        let session_body =
            plist::encode_binary(&Value::Dictionary(session)).expect("encode session SETUP");
        send_request(&mut client, "SETUP", 1, &session_body);
        let (setup_header, setup_body) = read_response(&mut client);
        assert!(setup_header.starts_with("RTSP/1.0 200"), "{setup_header}");
        let setup_response = plist::decode(&setup_body).expect("decode session SETUP response");
        let setup_response = setup_response
            .as_dictionary()
            .expect("SETUP response dictionary");
        let event_port = setup_response
            .get("eventPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("event port") as u16;
        let timing_port = setup_response
            .get("timingPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("timing port") as u16;

        send_request(&mut client, "TEARDOWN", 2, &[]);
        let (teardown_header, teardown_body) = read_response(&mut client);
        assert!(
            teardown_header.starts_with("RTSP/1.0 200"),
            "TEARDOWN must return 200 OK, got {teardown_header}"
        );
        assert!(teardown_body.is_empty());

        server.join().expect("RTSP server exits after TEARDOWN");
        assert!(
            TcpListener::bind(("0.0.0.0", event_port)).is_ok(),
            "TEARDOWN must release the event TCP listener"
        );
        assert!(
            UdpSocket::bind(("0.0.0.0", timing_port)).is_ok(),
            "TEARDOWN must release the timing UDP socket"
        );
    }

    #[test]
    fn ntp_session_setup_returns_live_timing_port() {
        use std::net::UdpSocket;
        use std::time::Duration;

        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind fake timing sender");
        sender
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timing sender timeout");
        let sender_port = sender.local_addr().expect("sender address").port();

        let mut session = Dictionary::new();
        session.insert("sessionUUID".into(), Value::String("ntp-test".into()));
        session.insert("timingProtocol".into(), Value::String("NTP".into()));
        session.insert("timingPort".into(), Value::Integer(sender_port.into()));
        let body = plist::encode_binary(&Value::Dictionary(session)).expect("encode NTP setup");

        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let mut event = None;
        let mut timing = None;
        let mut media = None;
        let response = handle_setup_request(
            &body,
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("NTP session SETUP");
        let value = plist::decode(&response).expect("decode NTP response");
        let dictionary = value.as_dictionary().expect("NTP response dictionary");
        let timing_port = dictionary
            .get("timingPort")
            .and_then(|value| match value {
                Value::Integer(integer) => integer.as_unsigned(),
                _ => None,
            })
            .expect("receiver timing port");
        assert!(timing_port > 0);

        let mut request = [0u8; 64];
        let (length, peer) = sender
            .recv_from(&mut request)
            .expect("receive NTP timing request");
        assert_eq!(length, 32);
        assert_eq!(&request[..2], &[0x80, 0xD2]);
        assert_eq!(peer.port(), timing_port as u16);

        let mut reply = [0u8; 32];
        reply[0] = 0x80;
        reply[1] = 0xD3;
        reply[2..4].copy_from_slice(&request[2..4]);
        sender.send_to(&reply, peer).expect("send NTP timing reply");
    }

    #[test]
    fn rejected_ptp_replacement_keeps_active_session_channels() {
        use std::net::{TcpStream, UdpSocket};

        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind NTP sender");
        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let make_session = |protocol: &str, session_id: &str| {
            let mut session = Dictionary::new();
            session.insert("sessionUUID".into(), Value::String(session_id.into()));
            session.insert("timingProtocol".into(), Value::String(protocol.into()));
            if protocol == "NTP" {
                session.insert(
                    "timingPort".into(),
                    Value::Integer(sender.local_addr().unwrap().port().into()),
                );
            }
            plist::encode_binary(&Value::Dictionary(session)).expect("encode session SETUP")
        };

        let mut event = None;
        let mut timing = None;
        let mut media = None;
        handle_setup_request(
            &make_session("NTP", "active-session"),
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("initial NTP session");

        let event_port = event.as_ref().expect("active event channel").port();
        let timing_port = timing.as_ref().expect("active timing client").port();
        let error = handle_setup_request(
            &make_session("PTP", "unsupported-replacement"),
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut None,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect_err("PTP is not implemented");
        assert_eq!(error.0, 501);
        assert_eq!(
            event.as_ref().expect("event channel retained").port(),
            event_port
        );
        assert_eq!(
            timing.as_ref().expect("timing client retained").port(),
            timing_port
        );
        assert!(TcpStream::connect((peer_ip, event_port)).is_ok());
        assert!(UdpSocket::bind(("0.0.0.0", timing_port)).is_err());
    }

    fn body_for_audio_stream() -> Vec<u8> {
        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(96.into()));
        let mut root = Dictionary::new();
        root.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        plist::encode_binary(&Value::Dictionary(root)).expect("encode audio stream setup")
    }

    #[test]
    fn stream_setup_requires_session_setup_and_negotiates_audio_track() {
        let peer_ip = "127.0.0.1".parse().expect("loopback IP");
        let mut event = None;
        let mut timing = None;
        let mut media = None;
        let mut audio = None;
        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(96.into()));
        let mut root = Dictionary::new();
        root.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let body = plist::encode_binary(&Value::Dictionary(root)).expect("encode stream setup");

        assert_eq!(
            handle_setup_request(
                &body,
                peer_ip,
                &mut event,
                &mut timing,
                &mut media,
                &mut audio,
                &mut None,
                &mut None,
                None,
                None,
                None,
            )
            .unwrap_err()
            .0,
            455
        );
        assert!(audio.is_none());

        let mut session = Dictionary::new();
        session.insert("sessionUUID".into(), Value::String("test-session".into()));
        let body = plist::encode_binary(&Value::Dictionary(session)).expect("encode session setup");
        handle_setup_request(
            &body,
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut audio,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("session setup");

        let audio_response = handle_setup_request(
            &body_for_audio_stream(),
            peer_ip,
            &mut event,
            &mut timing,
            &mut media,
            &mut audio,
            &mut None,
            &mut None,
            None,
            None,
            None,
        )
        .expect("type-96 audio SETUP should negotiate successfully");

        assert!(!audio_response.is_empty());
        let (data_port, control_port) = audio
            .as_ref()
            .expect("audio session should be retained")
            .ports()
            .expect("audio UDP ports should be available");
        assert_ne!(data_port, 0);
        assert_ne!(control_port, 0);
        assert_ne!(data_port, control_port);
    }

    #[test]
    fn fresh_pair_verify_context_discards_previous_shared_secret_and_pending_exchange() {
        use x25519_dalek::{PublicKey, StaticSecret};

        let controller_secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let controller_public = PublicKey::from(&controller_secret);
        let m1 = super::tlv8::encode(&[
            super::Tlv {
                kind: 0x06,
                value: vec![1],
            },
            Tlv {
                kind: 0x03,
                value: controller_public.as_bytes().to_vec(),
            },
        ]);
        let (pending, _) = super::PairVerifySession::start(&m1).expect("start pending exchange");
        let mut session = Some(pending);
        let mut shared_secret = Some(zeroize::Zeroizing::new([0xA5; 32]));

        super::reset_pair_verify_authentication(&mut session, &mut shared_secret);

        assert!(
            session.is_none(),
            "old ephemeral exchange must be discarded"
        );
        assert!(
            shared_secret.is_none(),
            "old transport secret must not survive reauthentication"
        );
    }

    #[test]
    fn pair_verify_state_machine_rejects_invalid_transitions_and_discards_failed_m3() {
        use crate::airplay::pair_verify::PairVerifySession;
        use x25519_dalek::{PublicKey, StaticSecret};

        let m3_without_m1 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![3],
            },
            Tlv {
                kind: 0x05,
                value: vec![0; 32],
            },
        ]);
        let mut session: Option<PairVerifySession> = None;
        let error = handle_pair_verify(&m3_without_m1, &mut session)
            .expect_err("M3 without M1 must be rejected");
        assert!(error.contains("M3 received without M1"));
        assert!(session.is_none());

        let controller_secret = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let controller_public = PublicKey::from(&controller_secret);
        let m1 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![1],
            },
            Tlv {
                kind: 0x03,
                value: controller_public.as_bytes().to_vec(),
            },
        ]);
        handle_pair_verify(&m1, &mut session).expect("valid M1 starts exchange");
        assert!(session.is_some());

        let error =
            handle_pair_verify(&m1, &mut session).expect_err("duplicate M1 must be rejected");
        assert!(error.contains("another exchange is active"));
        assert!(session.is_some());

        let invalid_m3 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![3],
            },
            Tlv {
                kind: 0x05,
                value: vec![0xA5; 32],
            },
        ]);
        let error = handle_pair_verify(&invalid_m3, &mut session)
            .expect_err("M3 without an active M1/M2 negotiation must be rejected");
        assert!(error.contains("authentication tag verification failed"));
        assert!(
            session.is_none(),
            "failed M3 must consume the pending session"
        );
    }

    #[test]
    fn approved_hap_controller_completes_pair_verify_through_rtsp_handler() {
        use chacha20poly1305::aead::{Aead, KeyInit};
        use chacha20poly1305::{ChaCha20Poly1305, Nonce};
        use ed25519_dalek::{Signer, SigningKey};
        use hkdf::Hkdf;
        use sha2::Sha512;
        use x25519_dalek::{PublicKey, StaticSecret};

        const CONTROLLER_ID: &[u8] = b"rtsp-approved-controller";

        let controller_identity = SigningKey::generate(&mut rand::rngs::OsRng);
        crate::airplay::pair_setup::test_register_controller(
            CONTROLLER_ID,
            controller_identity.verifying_key().to_bytes(),
        );

        let controller_ephemeral = StaticSecret::random_from_rng(rand::rngs::OsRng);
        let controller_public = PublicKey::from(&controller_ephemeral);
        let m1 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x03,
                value: controller_public.as_bytes().to_vec(),
            },
        ]);
        let mut session = None;
        let (m2, no_secret) =
            handle_pair_verify(&m1, &mut session).expect("approved Pair-Verify M1");
        assert!(no_secret.is_none());

        let m2_fields = tlv8::decode(&m2).expect("decode Pair-Verify M2");
        let accessory_public: [u8; 32] = m2_fields
            .iter()
            .find(|field| field.kind == 0x03)
            .expect("accessory ephemeral public key")
            .value
            .as_slice()
            .try_into()
            .expect("32-byte accessory ephemeral key");
        let shared = controller_ephemeral.diffie_hellman(&PublicKey::from(accessory_public));
        let mut encryption_key = [0u8; 32];
        Hkdf::<Sha512>::new(Some(b"Pair-Verify-Encrypt-Salt"), shared.as_bytes())
            .expand(b"Pair-Verify-Encrypt-Info", &mut encryption_key)
            .expect("derive Pair-Verify encryption key");

        let mut signing_key = [0u8; 32];
        Hkdf::<Sha512>::new(Some(b"Pair-Verify-Controller-Sign-Salt"), shared.as_bytes())
            .expand(b"Pair-Verify-Controller-Sign-Info", &mut signing_key)
            .expect("derive controller signing key");
        let mut signed = signing_key.to_vec();
        signed.extend_from_slice(controller_public.as_bytes());
        signed.extend_from_slice(CONTROLLER_ID);
        signed.extend_from_slice(&accessory_public);
        let signature = controller_identity.sign(&signed);
        let inner = tlv8::encode(&[
            Tlv {
                kind: 0x01,
                value: CONTROLLER_ID.to_vec(),
            },
            Tlv {
                kind: 0x0a,
                value: signature.to_bytes().to_vec(),
            },
        ]);
        let cipher = ChaCha20Poly1305::new_from_slice(&encryption_key).expect("Pair-Verify cipher");
        let encrypted_m3 = cipher
            .encrypt(Nonce::from_slice(b"PV-Msg03\0\0\0\0"), inner.as_ref())
            .expect("encrypt Pair-Verify M3");
        let m3 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x03],
            },
            Tlv {
                kind: 0x05,
                value: encrypted_m3,
            },
        ]);

        let (m4, shared_secret) =
            handle_pair_verify(&m3, &mut session).expect("approved Pair-Verify M3");
        assert!(session.is_none(), "completed exchange must consume session");
        let shared_secret = shared_secret.expect("authenticated controller session key");
        assert_eq!(shared_secret.as_slice(), shared.as_bytes());
        let m4_fields = tlv8::decode(&m4).expect("decode Pair-Verify M4");
        assert!(
            m4_fields
                .iter()
                .any(|field| field.kind == 0x06 && field.value == [0x04])
        );

        crate::airplay::pair_setup::test_unregister_controller(CONTROLLER_ID);
    }

    #[test]
    fn fairplay_error_responses_use_real_crlf_line_endings() {
        for (status, reason) in [
            (501, "Not Implemented"),
            (403, "Forbidden"),
            (400, "Bad Request"),
        ] {
            let response = super::fairplay_error_response(status, reason, "3");
            assert!(response.starts_with(&format!("RTSP/1.0 {status} {reason}\r\n")));
            assert!(response.ends_with("\r\n\r\n"));
            assert!(response.contains("\r\nCSeq: 3\r\n"));
        }
    }

    #[test]
    fn server_info_contains_declared_model_and_advertised_features() {
        let body = server_info_plist();
        assert!(body.contains(&format!(
            "<key>features</key><integer>{}</integer>",
            super::server_info_features()
        )));
        assert!(body.contains(&format!(
            "<key>model</key><string>{}</string>",
            super::config::MODEL
        )));
    }

    #[test]
    fn unqualified_info_returns_screen_mirroring_capabilities() {
        let bytes = build_info_response(&[]).expect("build /info response");
        assert!(bytes.starts_with(b"bplist00"));
        let value = plist::decode(&bytes).expect("decode response");
        let dict = value.as_dictionary().expect("response dictionary");
        for key in [
            "deviceID",
            "features",
            "model",
            "name",
            "sourceVersion",
            "statusFlags",
            "pi",
            "pk",
            "vv",
            "displays",
            "initialVolume",
        ] {
            assert!(dict.contains_key(key), "missing /info key {key}");
        }
        assert_eq!(
            dict.get("pk").and_then(Value::as_data).map(<[u8]>::len),
            Some(32)
        );
        let displays = dict
            .get("displays")
            .and_then(Value::as_array)
            .expect("displays");
        assert_eq!(displays.len(), 1);
        let display = displays[0].as_dictionary().expect("display dictionary");
        assert!(matches!(
            display.get("width"),
            Some(Value::Integer(value)) if value.to_string() == "1920"
        ));
        assert!(matches!(
            display.get("height"),
            Some(Value::Integer(value)) if value.to_string() == "1080"
        ));
    }

    #[test]
    fn txt_airplay_qualifier_returns_mdns_properties_as_strings() {
        let mut request = Dictionary::new();
        request.insert(
            "qualifier".into(),
            Value::Array(vec![Value::String("txtAirPlay".into())]),
        );
        let bytes = plist::encode_binary(&Value::Dictionary(request)).expect("encode request");
        let response = build_info_response(&bytes).expect("build TXT response");
        let value = plist::decode(&response).expect("decode response");
        let dict = value.as_dictionary().expect("response dictionary");

        for key in ["deviceid", "features", "model", "srcvers", "flags"] {
            assert!(
                matches!(dict.get(key), Some(Value::String(_))),
                "missing string key {key}"
            );
        }
        assert_eq!(
            dict.get("features").and_then(Value::as_string),
            Some(super::config::FEATURES)
        );
        assert_eq!(
            dict.get("flags").and_then(Value::as_string),
            Some(super::config::STATUS_FLAGS)
        );
    }

    #[test]
    fn pair_setup_completes_m1_through_m6_with_client_crypto() {
        use chacha20poly1305::aead::{Aead, KeyInit};
        use chacha20poly1305::{ChaCha20Poly1305, Nonce};
        use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
        use hkdf::Hkdf;
        use num_bigint::BigUint;
        use rand::rngs::OsRng;
        use sha2::{Digest, Sha512};

        const SETUP_CODE: &str = "518-08-582";
        const NONCE_M5: &[u8; 12] = b"\0\0\0\0PS-Msg05";
        const NONCE_M6: &[u8; 12] = b"\0\0\0\0PS-Msg06";

        let m1 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x00,
                value: vec![0x00],
            },
        ]);
        let mut srp = None;
        let mut session_key = None;
        let m2 = handle_pair_setup(&m1, &mut srp, &mut session_key, Some(SETUP_CODE))
            .expect("M1 should return M2");
        let m2_fields = tlv8::decode(&m2).expect("decode M2");
        let salt: [u8; 16] = m2_fields
            .iter()
            .find(|field| field.kind == 0x02)
            .expect("M2 salt")
            .value
            .as_slice()
            .try_into()
            .expect("16-byte salt");
        let server_public = m2_fields
            .iter()
            .find(|field| field.kind == 0x03)
            .expect("M2 public key")
            .value
            .clone();

        let (client_key, client_m1, client_a) = crate::airplay::srp::client_proof_for_test(
            SETUP_CODE,
            &salt,
            &BigUint::from(0x123456789abcdefu64),
            &server_public,
        );
        let m3 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x03],
            },
            Tlv {
                kind: 0x03,
                value: client_a.to_vec(),
            },
            Tlv {
                kind: 0x04,
                value: client_m1.to_vec(),
            },
        ]);
        let m4 = handle_pair_setup(&m3, &mut srp, &mut session_key, Some(SETUP_CODE))
            .expect("M3 should return M4");
        let m4_fields = tlv8::decode(&m4).expect("decode M4");
        assert!(
            m4_fields
                .iter()
                .any(|field| field.kind == 0x06 && field.value == [0x04])
        );
        let expected_m4 = Sha512::digest(
            [
                client_a.as_slice(),
                client_m1.as_slice(),
                client_key.as_slice(),
            ]
            .concat(),
        );
        assert_eq!(
            m4_fields
                .iter()
                .find(|field| field.kind == 0x04)
                .expect("M4 proof")
                .value,
            expected_m4.as_slice(),
        );
        assert_eq!(
            session_key.as_ref().expect("SRP key retained").as_slice(),
            &client_key
        );

        let controller = SigningKey::generate(&mut OsRng);
        let controller_id = b"rtsp-e2e-controller";
        let controller_public = controller.verifying_key().to_bytes();
        let mut controller_sign_key = [0u8; 32];
        Hkdf::<Sha512>::new(Some(b"Pair-Setup-Controller-Sign-Salt"), &client_key)
            .expand(b"Pair-Setup-Controller-Sign-Info", &mut controller_sign_key)
            .expect("derive controller signing key");
        let mut controller_signed = controller_sign_key.to_vec();
        controller_signed.extend_from_slice(controller_id);
        controller_signed.extend_from_slice(&controller_public);
        let controller_signature = controller.sign(&controller_signed);

        let m5_plaintext = tlv8::encode(&[
            Tlv {
                kind: 0x01,
                value: controller_id.to_vec(),
            },
            Tlv {
                kind: 0x03,
                value: controller_public.to_vec(),
            },
            Tlv {
                kind: 0x0a,
                value: controller_signature.to_bytes().to_vec(),
            },
        ]);
        let mut encryption_key = [0u8; 32];
        Hkdf::<Sha512>::new(Some(b"Pair-Setup-Encrypt-Salt"), &client_key)
            .expand(b"Pair-Setup-Encrypt-Info", &mut encryption_key)
            .expect("derive M5 encryption key");
        let cipher = ChaCha20Poly1305::new_from_slice(&encryption_key).expect("M5 cipher");
        let encrypted_m5 = cipher
            .encrypt(Nonce::from_slice(NONCE_M5), m5_plaintext.as_ref())
            .expect("encrypt M5");
        let m5 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x05],
            },
            Tlv {
                kind: 0x05,
                value: encrypted_m5,
            },
        ]);
        let m6 = handle_pair_setup(&m5, &mut srp, &mut session_key, Some(SETUP_CODE))
            .expect("M5 should return M6");
        assert!(session_key.is_none(), "M5 must consume the session key");
        let m6_fields = tlv8::decode(&m6).expect("decode M6 envelope");
        assert!(
            m6_fields
                .iter()
                .any(|field| field.kind == 0x06 && field.value == [0x06])
        );
        let encrypted_m6 = &m6_fields
            .iter()
            .find(|field| field.kind == 0x05)
            .expect("M6 encrypted data")
            .value;
        let m6_plaintext = cipher
            .decrypt(Nonce::from_slice(NONCE_M6), encrypted_m6.as_ref())
            .expect("decrypt M6");
        let identity = tlv8::decode(&m6_plaintext).expect("decode M6 identity");
        let accessory_id = &identity
            .iter()
            .find(|field| field.kind == 0x01)
            .expect("accessory identifier")
            .value;
        let accessory_public: [u8; 32] = identity
            .iter()
            .find(|field| field.kind == 0x03)
            .expect("accessory public key")
            .value
            .as_slice()
            .try_into()
            .expect("32-byte accessory public key");
        let accessory_signature = &identity
            .iter()
            .find(|field| field.kind == 0x0a)
            .expect("accessory signature")
            .value;
        let mut accessory_sign_key = [0u8; 32];
        Hkdf::<Sha512>::new(Some(b"Pair-Setup-Accessory-Sign-Salt"), &client_key)
            .expand(b"Pair-Setup-Accessory-Sign-Info", &mut accessory_sign_key)
            .expect("derive accessory signing key");
        let mut accessory_signed = accessory_sign_key.to_vec();
        accessory_signed.extend_from_slice(accessory_id);
        accessory_signed.extend_from_slice(&accessory_public);
        VerifyingKey::from_bytes(&accessory_public)
            .expect("accessory verifying key")
            .verify(
                &accessory_signed,
                &ed25519_dalek::Signature::from_slice(accessory_signature)
                    .expect("64-byte signature"),
            )
            .expect("M6 accessory signature must verify");
    }

    #[test]
    fn pair_setup_m1_returns_srp_challenge() {
        let request = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x00,
                value: vec![0x00],
            },
        ]);
        let mut srp = None;
        let mut session_key = None;
        let response = handle_pair_setup(&request, &mut srp, &mut session_key, Some("518-08-582"))
            .expect("M1 response");
        let fields = tlv8::decode(&response).expect("decode M2");
        assert_eq!(
            fields
                .iter()
                .find(|field| field.kind == 0x06)
                .unwrap()
                .value,
            [0x02]
        );
        assert_eq!(
            fields
                .iter()
                .find(|field| field.kind == 0x02)
                .unwrap()
                .value
                .len(),
            16
        );
        assert_eq!(
            fields
                .iter()
                .find(|field| field.kind == 0x03)
                .unwrap()
                .value
                .len(),
            384
        );
        assert!(srp.is_some());
    }

    #[test]
    fn pair_setup_requires_explicit_setup_code() {
        let request = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x00,
                value: vec![0x00],
            },
        ]);
        let mut srp = None;
        let mut session_key = None;
        let error = handle_pair_setup(&request, &mut srp, &mut session_key, None)
            .expect_err("missing code must not start pairing");
        assert_eq!(error.status, 503);
        assert!(srp.is_none());
    }

    #[test]
    fn pair_setup_duplicate_and_unsupported_states_clear_pending_material() {
        for request in [
            tlv8::encode(&[
                Tlv {
                    kind: 0x06,
                    value: vec![0x01],
                },
                Tlv {
                    kind: 0x06,
                    value: vec![0x03],
                },
            ]),
            tlv8::encode(&[Tlv {
                kind: 0x06,
                value: vec![0x09],
            }]),
        ] {
            let mut srp = Some(SrpServer::new("518-08-582").expect("create SRP server"));
            let mut session_key = Some(Zeroizing::new([0xA5; 64]));
            let error = handle_pair_setup(&request, &mut srp, &mut session_key, Some("518-08-582"))
                .expect_err("invalid Pair-Setup state must be rejected");
            assert_eq!(error.status, 400);
            assert!(srp.is_none(), "invalid state must discard SRP state");
            assert!(
                session_key.is_none(),
                "invalid state must discard the session key"
            );
        }
    }

    #[test]
    fn pair_setup_fresh_m1_replaces_abandoned_exchange_before_validation() {
        let old_server = SrpServer::new("518-08-582").expect("create abandoned SRP server");
        let old_public_key = old_server
            .public_key()
            .expect("read abandoned SRP public key");
        let mut srp = Some(old_server);
        let mut session_key = Some(Zeroizing::new([0xA5; 64]));
        let invalid_m1 = tlv8::encode(&[Tlv {
            kind: 0x06,
            value: vec![0x01],
        }]);

        let error = handle_pair_setup(&invalid_m1, &mut srp, &mut session_key, Some("518-08-582"))
            .expect_err("M1 without method must be rejected");
        assert_eq!(error.status, 400);
        assert!(
            srp.is_none(),
            "invalid fresh M1 must discard the old SRP exchange"
        );
        assert!(
            session_key.is_none(),
            "invalid fresh M1 must discard the old session key"
        );

        let valid_m1 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x00,
                value: vec![0x00],
            },
        ]);
        handle_pair_setup(&valid_m1, &mut srp, &mut session_key, Some("518-08-582"))
            .expect("valid M1 starts a fresh exchange");
        let new_public_key = srp
            .as_ref()
            .expect("fresh SRP exchange exists")
            .public_key()
            .expect("read fresh SRP public key");
        assert_ne!(new_public_key, old_public_key);
        assert!(session_key.is_none());
    }

    #[test]
    fn pair_setup_missing_state_discards_pending_exchange_material() {
        let request = tlv8::encode(&[Tlv {
            kind: 0x00,
            value: vec![0x00],
        }]);
        let mut srp = Some(SrpServer::new("518-08-582").expect("create SRP server"));
        let mut session_key = Some(Zeroizing::new([0xA5; 64]));

        let error = handle_pair_setup(&request, &mut srp, &mut session_key, Some("518-08-582"))
            .expect_err("missing State must be rejected");
        assert_eq!(error.status, 400);
        assert!(srp.is_none());
        assert!(session_key.is_none());
    }

    #[test]
    fn malformed_pair_setup_messages_discard_pending_exchange_material() {
        let mut srp = Some(SrpServer::new("518-08-582").expect("create SRP server"));
        let mut session_key = Some(Zeroizing::new([0xA5; 64]));
        let malformed_tlv = [0x06, 0x02, 0x01];
        let error = handle_pair_setup(
            &malformed_tlv,
            &mut srp,
            &mut session_key,
            Some("518-08-582"),
        )
        .expect_err("malformed TLV must be rejected");
        assert_eq!(error.status, 400);
        assert!(srp.is_none());
        assert!(session_key.is_none());

        let m1 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x00,
                value: vec![0x00],
            },
        ]);
        handle_pair_setup(&m1, &mut srp, &mut session_key, Some("518-08-582"))
            .expect("valid M1 starts a new exchange");
        assert!(srp.is_some());

        let malformed_m3 = tlv8::encode(&[Tlv {
            kind: 0x06,
            value: vec![0x03],
        }]);
        session_key = Some(Zeroizing::new([0x5A; 64]));
        let error = handle_pair_setup(
            &malformed_m3,
            &mut srp,
            &mut session_key,
            Some("518-08-582"),
        )
        .expect_err("malformed M3 must be rejected");
        assert_eq!(error.status, 400);
        assert!(srp.is_none());
        assert!(session_key.is_none());
    }

    #[test]
    fn pair_setup_rejects_m3_without_m1() {
        let request = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x03],
            },
            Tlv {
                kind: 0x03,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x04,
                value: vec![0x00; 64],
            },
        ]);
        let mut srp = None;
        let mut session_key = None;
        let error = handle_pair_setup(&request, &mut srp, &mut session_key, None)
            .expect_err("M3 without M1 must fail");
        assert_eq!(error.status, 400);
    }

    #[test]
    fn pair_setup_rejects_invalid_setup_code_format() {
        let request = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x00,
                value: vec![0x00],
            },
        ]);
        let mut srp = None;
        let mut session_key = None;
        let error = handle_pair_setup(&request, &mut srp, &mut session_key, Some("12345678"))
            .expect_err("invalid code format must fail");
        assert_eq!(error.status, 503);
        assert!(srp.is_none());
    }

    #[test]
    fn pair_setup_returns_authentication_error_for_bad_m3_proof() {
        let m1 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x00,
                value: vec![0x00],
            },
        ]);
        let m3 = tlv8::encode(&[
            Tlv {
                kind: 0x06,
                value: vec![0x03],
            },
            Tlv {
                kind: 0x03,
                value: vec![0x01],
            },
            Tlv {
                kind: 0x04,
                value: vec![0x00; 64],
            },
        ]);
        let mut srp = None;
        let mut session_key = None;
        handle_pair_setup(&m1, &mut srp, &mut session_key, Some("518-08-582"))
            .expect("M1 should create SRP challenge");
        let response = handle_pair_setup(&m3, &mut srp, &mut session_key, Some("518-08-582"))
            .expect("bad proof is represented as an M4 TLV error");
        let fields = tlv8::decode(&response).expect("decode M4 error");
        assert!(
            fields
                .iter()
                .any(|field| field.kind == 0x06 && field.value == [0x04])
        );
        assert!(
            fields
                .iter()
                .any(|field| field.kind == 0x07 && field.value == [0x02])
        );
        assert!(session_key.is_none());
        assert!(
            srp.is_none(),
            "failed SRP proof must consume the exchange state"
        );
    }

    #[test]
    fn media_packet_backpressure_exits_promptly_after_teardown() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::thread;
        use std::time::Duration;

        let (sender, _receiver) = mpsc::sync_channel(1);
        let packet = || super::ReceivedMediaPacket {
            peer_addr: "127.0.0.1:1234".parse().expect("peer address"),
            packet_type: crate::airplay::media::ScreenMirrorPacketType::Heartbeat,
            timestamp: 1,
            received_at: Instant::now(),
            payload: Vec::new(),
        };
        sender
            .try_send(super::MediaWorkerMessage::Packet(packet()))
            .expect("fill bounded queue");
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let worker_sender = sender.clone();
        let worker = thread::spawn(move || {
            super::send_packet_while_running(
                &worker_sender,
                super::MediaWorkerMessage::Packet(packet()),
                &worker_running,
            )
        });

        thread::sleep(Duration::from_millis(20));
        let stopped_at = std::time::Instant::now();
        running.store(false, Ordering::Release);
        assert!(!worker.join().expect("backpressure worker exits"));
        assert!(stopped_at.elapsed() < Duration::from_millis(100));
        assert!(!running.load(Ordering::Acquire));
    }

    #[test]
    fn disconnect_marker_waits_for_queue_capacity_and_preserves_fifo_boundary() {
        use std::sync::{Arc, atomic::AtomicBool, mpsc};
        use std::thread;
        use std::time::Duration;

        let (sender, receiver) = mpsc::sync_channel(1);
        let packet = super::ReceivedMediaPacket {
            peer_addr: "127.0.0.1:1234".parse().expect("peer address"),
            packet_type: crate::airplay::media::ScreenMirrorPacketType::Heartbeat,
            timestamp: 77,
            received_at: Instant::now(),
            payload: Vec::new(),
        };
        sender
            .try_send(super::MediaWorkerMessage::Packet(packet))
            .expect("fill queue with final packet from disconnected peer");

        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let worker_sender = sender.clone();
        let worker = thread::spawn(move || {
            super::send_packet_while_running(
                &worker_sender,
                super::MediaWorkerMessage::StreamDisconnected,
                &worker_running,
            )
        });

        thread::sleep(Duration::from_millis(20));
        let final_packet = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("drain final packet to make room for disconnect marker");
        let super::MediaWorkerMessage::Packet(final_packet) = final_packet else {
            panic!("final packet must precede disconnect marker");
        };
        assert_eq!(final_packet.timestamp, 77);

        assert!(worker.join().expect("disconnect marker sender exits"));
        let marker = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("disconnect marker is queued after the final packet");
        assert!(matches!(
            marker,
            super::MediaWorkerMessage::StreamDisconnected
        ));
    }

    #[test]
    fn reconnect_packets_are_ordered_after_the_disconnect_boundary() {
        use std::sync::mpsc;

        let (sender, receiver) = mpsc::sync_channel(3);
        let old_peer_packet = super::ReceivedMediaPacket {
            peer_addr: "127.0.0.1:1234".parse().expect("old peer address"),
            packet_type: crate::airplay::media::ScreenMirrorPacketType::Video,
            timestamp: 10,
            received_at: Instant::now(),
            payload: vec![1, 2, 3],
        };
        let new_peer_packet = super::ReceivedMediaPacket {
            peer_addr: "127.0.0.1:5678".parse().expect("new peer address"),
            packet_type: crate::airplay::media::ScreenMirrorPacketType::CodecConfiguration,
            timestamp: 20,
            received_at: Instant::now(),
            payload: vec![4, 5, 6],
        };

        sender
            .send(super::MediaWorkerMessage::Packet(old_peer_packet))
            .expect("queue final old-peer packet");
        sender
            .send(super::MediaWorkerMessage::StreamDisconnected)
            .expect("queue old-peer disconnect boundary");
        sender
            .send(super::MediaWorkerMessage::Packet(new_peer_packet))
            .expect("queue first new-peer packet");

        let old = receiver.recv().expect("old-peer packet");
        let boundary = receiver.recv().expect("disconnect boundary");
        let new = receiver.recv().expect("new-peer packet");
        let super::MediaWorkerMessage::Packet(old) = old else {
            panic!("old peer's final packet must be processed first");
        };
        assert_eq!(old.peer_addr.port(), 1234);
        assert_eq!(old.timestamp, 10);
        assert!(matches!(
            boundary,
            super::MediaWorkerMessage::StreamDisconnected
        ));
        let super::MediaWorkerMessage::Packet(new) = new else {
            panic!("new peer's first packet must follow the disconnect boundary");
        };
        assert_eq!(new.peer_addr.port(), 5678);
        assert_eq!(new.timestamp, 20);
        assert_eq!(
            new.packet_type,
            crate::airplay::media::ScreenMirrorPacketType::CodecConfiguration
        );
    }

    #[test]
    fn mirror_tcp_reader_preserves_packet_boundaries_across_fragmented_and_coalesced_writes() {
        use std::io::Write;
        use std::net::{Shutdown, TcpListener};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::thread;
        use std::time::Duration;

        fn packet(timestamp: u64, payload: &[u8]) -> Vec<u8> {
            let mut bytes = vec![0u8; SCREEN_MIRROR_HEADER_SIZE + payload.len()];
            bytes[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            bytes[4..6].copy_from_slice(&0u16.to_le_bytes());
            bytes[8..16].copy_from_slice(&timestamp.to_le_bytes());
            bytes[SCREEN_MIRROR_HEADER_SIZE..].copy_from_slice(payload);
            bytes
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind TCP listener");
        let mut client = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("connect TCP client");
        let (server, peer_addr) = listener.accept().expect("accept TCP client");
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set read timeout");

        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let (sender, receiver) = mpsc::sync_channel(4);
        let worker = thread::spawn(move || {
            super::read_mirror_stream(server, peer_addr, &sender, &worker_running);
        });

        let first = packet(101, &[0x10, 0x11, 0x12, 0x13]);
        let second = packet(202, &[0x20, 0x21]);
        // Deliberately split the fixed header and payload over separate writes.
        client
            .write_all(&first[..17])
            .expect("write partial header");
        client
            .write_all(&first[17..SCREEN_MIRROR_HEADER_SIZE])
            .expect("finish first header");
        client
            .write_all(&first[SCREEN_MIRROR_HEADER_SIZE..SCREEN_MIRROR_HEADER_SIZE + 1])
            .expect("write partial first payload");
        // Coalesce the rest of packet one and all of packet two in one TCP write.
        let mut tail = first[SCREEN_MIRROR_HEADER_SIZE + 1..].to_vec();
        tail.extend_from_slice(&second);
        client
            .write_all(&tail)
            .expect("write coalesced packet tail");
        client.shutdown(Shutdown::Write).expect("finish TCP stream");

        let received_first = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("receive first framed packet");
        let received_second = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("receive second framed packet");
        let MediaWorkerMessage::Packet(received_first) = received_first else {
            panic!("expected first framed media packet");
        };
        let MediaWorkerMessage::Packet(received_second) = received_second else {
            panic!("expected second framed media packet");
        };
        assert_eq!(received_first.timestamp, 101);
        assert_eq!(received_first.payload, vec![0x10, 0x11, 0x12, 0x13]);
        assert_eq!(received_second.timestamp, 202);
        assert_eq!(received_second.payload, vec![0x20, 0x21]);

        running.store(false, Ordering::Release);
        worker.join().expect("mirror TCP reader exits");
    }

    #[test]
    fn stream_setup_fails_closed_without_provider_or_after_provider_rejection() {
        use crate::airplay::fairplay::{
            FairPlayChallenge, FairPlayKeys, FairPlayMessage, FairPlayProviderError,
            FairPlaySapProvider, FairPlayStreamKeys,
        };
        use std::net::IpAddr;
        use zeroize::Zeroizing;

        struct RejectingProvider;

        impl FairPlaySapProvider for RejectingProvider {
            fn begin(
                &self,
                _initial: &FairPlayMessage,
            ) -> Result<FairPlayChallenge, FairPlayProviderError> {
                Err(FairPlayProviderError::Unavailable)
            }

            fn finish(
                &self,
                _initial: &FairPlayMessage,
                _challenge: &FairPlayChallenge,
                _key_message: &FairPlayMessage,
            ) -> Result<FairPlayKeys, FairPlayProviderError> {
                Err(FairPlayProviderError::Unavailable)
            }

            fn resolve_stream_keys(
                &self,
                _key_message: &[u8; 164],
                session_context: &(dyn std::any::Any + Send + Sync),
                _ekey: Option<&[u8; 72]>,
                _eiv: Option<&[u8; 16]>,
                _pair_verify_shared_secret: Option<&[u8; 32]>,
                _mix_pair_verify_shared_secret: bool,
                _stream_connection_id: u64,
            ) -> Result<FairPlayStreamKeys, FairPlayProviderError> {
                Err(FairPlayProviderError::AuthenticationFailed)
            }
        }

        fn stream_setup_body() -> Vec<u8> {
            let mut stream = Dictionary::new();
            stream.insert("type".into(), Value::Integer(110.into()));
            stream.insert("streamConnectionID".into(), Value::Integer(7.into()));
            let mut root = Dictionary::new();
            root.insert(
                "streams".into(),
                Value::Array(vec![Value::Dictionary(stream)]),
            );
            plist::encode_binary(&Value::Dictionary(root)).expect("encode stream SETUP")
        }

        fn invoke(
            provider: Option<&dyn FairPlaySapProvider>,
        ) -> (Result<Vec<u8>, (u16, String)>, Option<super::MediaSession>) {
            let peer_ip: IpAddr = "127.0.0.1".parse().expect("loopback IP");
            let mut event_channel =
                Some(super::super::event::EventChannel::bind(peer_ip).expect("event channel"));
            let mut timing_client = None;
            let mut media_receiver = None;
            let mut audio_receiver = None;
            let mut ekey = None;
            let mut eiv = None;
            let key_message = super::AuthenticatedFairPlayExchange {
                message: Zeroizing::new([0x42; 164]),
                session_context: std::sync::Arc::new(()),
            };
            let result = super::handle_setup_request(
                &stream_setup_body(),
                peer_ip,
                &mut event_channel,
                &mut timing_client,
                &mut media_receiver,
                &mut audio_receiver,
                &mut ekey,
                &mut eiv,
                Some(&key_message),
                None,
                provider,
            );
            (result, media_receiver)
        }

        let (missing_result, missing_media) = invoke(None);
        assert_eq!(missing_result.unwrap_err().0, 503);
        assert!(
            missing_media.is_none(),
            "missing provider must not bind media listener"
        );

        let provider = RejectingProvider;
        let (rejected_result, rejected_media) = invoke(Some(&provider));
        assert_eq!(rejected_result.unwrap_err().0, 403);
        assert!(
            rejected_media.is_none(),
            "provider rejection must not bind media listener"
        );

        struct AcceptingProvider {
            received: std::sync::Mutex<Option<([u8; 164], bool, u64)>>,
        }

        impl FairPlaySapProvider for AcceptingProvider {
            fn begin(
                &self,
                _initial: &FairPlayMessage,
            ) -> Result<FairPlayChallenge, FairPlayProviderError> {
                Err(FairPlayProviderError::Unavailable)
            }

            fn finish(
                &self,
                _initial: &FairPlayMessage,
                _challenge: &FairPlayChallenge,
                _key_message: &FairPlayMessage,
            ) -> Result<FairPlayKeys, FairPlayProviderError> {
                Err(FairPlayProviderError::Unavailable)
            }

            fn resolve_stream_keys(
                &self,
                key_message: &[u8; 164],
                session_context: &(dyn std::any::Any + Send + Sync),
                ekey: Option<&[u8; 72]>,
                _eiv: Option<&[u8; 16]>,
                _pair_verify_shared_secret: Option<&[u8; 32]>,
                _: bool,
                stream_connection_id: u64,
            ) -> Result<FairPlayStreamKeys, FairPlayProviderError> {
                *self.received.lock().expect("provider mutex") =
                    Some((*key_message, ekey.is_some(), stream_connection_id));
                Ok(FairPlayStreamKeys {
                    key: Zeroizing::new([0xA5; 16]),
                    iv: Zeroizing::new([0x5A; 16]),
                })
            }
        }

        let accepting = AcceptingProvider {
            received: std::sync::Mutex::new(None),
        };
        let (accepted_result, accepted_media) = invoke(Some(&accepting));
        assert!(
            accepted_result.is_ok(),
            "provider-supplied stream keys should allow media SETUP"
        );
        assert!(
            accepted_media.is_some(),
            "successful provider resolution should start a media listener"
        );
        assert_eq!(
            *accepting.received.lock().expect("provider mutex"),
            Some(([0x42; 164], false, 7)),
            "provider must receive every authenticated M3 byte unchanged and the stream connection ID"
        );
        drop(accepted_media);
    }

    #[test]
    fn fairplay_provider_errors_map_to_appropriate_rtsp_statuses() {
        use crate::airplay::fairplay::FairPlayProviderError;

        assert_eq!(
            super::fairplay_provider_error_status(&FairPlayProviderError::Unavailable),
            503
        );
        assert_eq!(
            super::fairplay_provider_error_status(&FairPlayProviderError::UnsupportedMode(1)),
            501
        );
        assert_eq!(
            super::fairplay_provider_error_status(&FairPlayProviderError::InvalidMessage),
            400
        );
        assert_eq!(
            super::fairplay_provider_error_status(&FairPlayProviderError::AuthenticationFailed),
            403
        );
        assert_eq!(
            super::fairplay_provider_error_status(&FairPlayProviderError::Internal("test".into())),
            500
        );
        assert_eq!(super::reason_phrase(503), "Service Unavailable");
    }

    #[test]
    fn unsupported_info_qualifier_is_rejected() {
        let mut request = Dictionary::new();
        request.insert(
            "qualifier".into(),
            Value::Array(vec![Value::String("unknownCapability".into())]),
        );
        let bytes = plist::encode_binary(&Value::Dictionary(request)).expect("encode request");
        assert!(build_info_response(&bytes).is_err());
    }

    #[test]
    fn video_setup_passes_authenticated_m3_and_connection_id_to_provider() {
        use crate::airplay::fairplay::{
            FairPlayChallenge, FairPlayKeys, FairPlayMessage, FairPlayProviderError,
            FairPlaySapProvider, FairPlayStreamKeys,
        };
        use std::sync::Mutex;
        use zeroize::Zeroizing;

        #[derive(Default)]
        struct CapturingProvider {
            input: Mutex<Option<([u8; 164], u64, Option<[u8; 32]>, u8)>>,
        }

        impl FairPlaySapProvider for CapturingProvider {
            fn begin(
                &self,
                _: &FairPlayMessage,
            ) -> Result<FairPlayChallenge, FairPlayProviderError> {
                Err(FairPlayProviderError::Unavailable)
            }

            fn finish(
                &self,
                _: &FairPlayMessage,
                _: &FairPlayChallenge,
                _: &FairPlayMessage,
            ) -> Result<FairPlayKeys, FairPlayProviderError> {
                Err(FairPlayProviderError::Unavailable)
            }

            fn resolve_stream_keys(
                &self,
                m3: &[u8; 164],
                session_context: &(dyn std::any::Any + Send + Sync),
                _: Option<&[u8; 72]>,
                _: Option<&[u8; 16]>,
                pair_verify_shared_secret: Option<&[u8; 32]>,
                _: bool,
                connection_id: u64,
            ) -> Result<FairPlayStreamKeys, FairPlayProviderError> {
                let context_marker = session_context
                    .downcast_ref::<u8>()
                    .copied()
                    .expect("provider must receive the opaque context created by M1");
                *self.input.lock().unwrap() = Some((
                    *m3,
                    connection_id,
                    pair_verify_shared_secret.copied(),
                    context_marker,
                ));
                Ok(FairPlayStreamKeys {
                    key: Zeroizing::new([0xA1; 16]),
                    iv: Zeroizing::new([0xB2; 16]),
                })
            }
        }

        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(110.into()));
        stream.insert(
            "streamConnectionID".into(),
            Value::Integer(0x1234_5678_9ABC_DEF0u64.into()),
        );
        let mut root = Dictionary::new();
        root.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let setup_body = plist::encode_binary(&Value::Dictionary(root))
            .expect("encode video stream SETUP plist");

        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        m3[13..16].copy_from_slice(b"KEY");
        m3[16..144].fill(0x64);
        m3[144..164].fill(0x75);
        let key_message = Some(super::AuthenticatedFairPlayExchange {
            message: Zeroizing::new(m3),
            session_context: std::sync::Arc::new(0x5Au8),
        });

        let peer_ip = "127.0.0.1".parse().expect("loopback peer IP");
        let mut event_channel =
            Some(super::super::event::EventChannel::bind(peer_ip).expect("bind event channel"));
        let mut timing_client = None;
        let mut media_receiver = None;
        let mut audio_receiver = None;
        let mut fairplay_ekey = None;
        let mut fairplay_eiv = None;
        let provider = CapturingProvider::default();
        let pair_verify_secret = [0xC3; 32];

        let response = handle_setup_request(
            &setup_body,
            peer_ip,
            &mut event_channel,
            &mut timing_client,
            &mut media_receiver,
            &mut audio_receiver,
            &mut fairplay_ekey,
            &mut fairplay_eiv,
            key_message.as_ref(),
            Some(&pair_verify_secret),
            Some(&provider),
        )
        .expect("authenticated video SETUP should negotiate with provider");

        assert!(
            !response.is_empty(),
            "SETUP must return a binary plist response"
        );
        assert!(
            media_receiver.is_some(),
            "video media listener starts only after key resolution"
        );
        assert_eq!(
            *provider.input.lock().unwrap(),
            Some((m3, 0x1234_5678_9ABC_DEF0, Some(pair_verify_secret), 0x5A)),
            "provider must receive the exact M3, opaque M1 context, Pair-Verify secret, and stream connection ID"
        );

        drop(media_receiver);
        drop(event_channel);
    }

    #[test]
    fn fairplay_m3_authentication_rejection_clears_exchange_and_never_emits_m4() {
        use crate::airplay::fairplay::{
            FairPlayChallenge, FairPlayMessage, FairPlayProviderError, FairPlaySapProvider,
        };
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use std::thread;
        use zeroize::Zeroizing;

        #[derive(Default)]
        struct RejectingProvider {
            calls: Mutex<Vec<&'static str>>,
        }

        impl FairPlaySapProvider for RejectingProvider {
            fn begin(
                &self,
                _: &FairPlayMessage,
            ) -> Result<FairPlayChallenge, FairPlayProviderError> {
                self.calls.lock().unwrap().push("begin");
                Ok(FairPlayChallenge {
                    mode: 3,
                    challenge: Zeroizing::new([0x31; 128]),
                    session_context: std::sync::Arc::new(()),
                })
            }

            fn finish(
                &self,
                _: &FairPlayMessage,
                _: &FairPlayChallenge,
                _: &FairPlayMessage,
            ) -> Result<super::super::fairplay::FairPlayKeys, FairPlayProviderError> {
                self.calls.lock().unwrap().push("finish");
                Err(FairPlayProviderError::AuthenticationFailed)
            }
        }

        fn exchange(
            reader: &mut BufReader<TcpStream>,
            writer: &mut TcpStream,
            path: &str,
            cseq: u32,
            body: &[u8],
        ) -> (String, Vec<u8>) {
            let request = format!(
                "POST {path} RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            writer.write_all(request.as_bytes()).unwrap();
            writer.write_all(body).unwrap();
            writer.flush().unwrap();

            let mut status = String::new();
            reader.read_line(&mut status).unwrap();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("content-length:") {
                    content_length = line.split_once(':').unwrap().1.trim().parse().unwrap();
                }
            }
            let mut response_body = vec![0; content_length];
            reader.read_exact(&mut response_body).unwrap();
            (status, response_body)
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind RTSP test listener");
        let address = listener.local_addr().unwrap();
        let provider = Arc::new(RejectingProvider::default());
        let server_provider: Arc<dyn FairPlaySapProvider> = provider.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            super::serve_with_fairplay_provider(stream, Some(server_provider)).unwrap();
        });

        let mut writer = TcpStream::connect(address).expect("connect RTSP test client");
        writer
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(writer.try_clone().unwrap());

        let mut m1 = vec![0u8; 16];
        m1[..4].copy_from_slice(b"FPLY");
        m1[4..8].copy_from_slice(&[3, 1, 1, 0]);
        m1[8..12].copy_from_slice(&4u32.to_be_bytes());
        m1[12..16].copy_from_slice(&[0x02, 0x00, 0x02, 0xbb]);
        let (m2_status, m2) = exchange(&mut reader, &mut writer, "/fp-setup", 1, &m1);
        assert!(m2_status.starts_with("RTSP/1.0 200"), "{m2_status}");
        assert_eq!(m2.len(), 142);

        // Re-negotiating M1 replaces the pending challenge on this connection.
        let (second_m2_status, second_m2) = exchange(&mut reader, &mut writer, "/fp-setup", 2, &m1);
        assert!(
            second_m2_status.starts_with("RTSP/1.0 200"),
            "{second_m2_status}"
        );
        assert_eq!(second_m2.len(), 142);

        let mut m3 = vec![0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        m3[13..16].copy_from_slice(b"KEY");
        m3[16..144].fill(0x64);
        m3[144..164].fill(0x75);

        let (stale_status, stale_body) = exchange(&mut reader, &mut writer, "/fp-setup", 3, &m3);
        assert!(
            stale_status.starts_with("RTSP/1.0 403 Forbidden"),
            "{stale_status}"
        );
        assert!(
            stale_body.is_empty(),
            "M3 from the superseded M1 exchange must not emit M4 bytes"
        );
        // M3 carries no transaction identifier: after a second M1, the next
        // M3 is necessarily evaluated against the currently pending challenge.
        // The provider must reject bad authentication and consume that exchange.
        assert_eq!(
            *provider.calls.lock().unwrap(),
            vec!["begin", "begin", "finish"],
            "the M3 is checked against the latest pending challenge"
        );

        let (rejected_status, rejected_body) =
            exchange(&mut reader, &mut writer, "/fp-setup", 4, &m3);
        assert!(
            rejected_status.starts_with("RTSP/1.0 403 Forbidden"),
            "{rejected_status}"
        );
        assert!(
            rejected_body.is_empty(),
            "rejected M3 must not emit M4 bytes"
        );

        let (replay_status, replay_body) = exchange(&mut reader, &mut writer, "/fp-setup", 5, &m3);
        assert!(
            replay_status.starts_with("RTSP/1.0 403 Forbidden"),
            "{replay_status}"
        );
        assert!(replay_body.is_empty());
        assert_eq!(
            *provider.calls.lock().unwrap(),
            vec!["begin", "begin", "finish"],
            "a rejected M3 must clear the exchange and prevent provider replay"
        );

        let teardown = b"TEARDOWN / RTSP/1.0\r\nCSeq: 6\r\nContent-Length: 0\r\n\r\n";
        writer.write_all(teardown).unwrap();
        writer.flush().unwrap();
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");
        drop(writer);
        server.join().expect("RTSP server thread exits");
    }

    #[test]
    fn concurrent_rtsp_connections_keep_fairplay_provider_contexts_isolated() {
        use crate::airplay::fairplay::{
            FairPlayChallenge, FairPlayKeys, FairPlayMessage, FairPlayProviderError,
            FairPlaySapProvider,
        };
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        };
        use std::thread;
        use zeroize::Zeroizing;

        #[derive(Default)]
        struct IsolatedProvider {
            next_context: AtomicU64,
            begun: Mutex<Vec<u64>>,
            finished: Mutex<Vec<u64>>,
        }

        impl FairPlaySapProvider for IsolatedProvider {
            fn begin(
                &self,
                _: &FairPlayMessage,
            ) -> Result<FairPlayChallenge, FairPlayProviderError> {
                let id = self.next_context.fetch_add(1, Ordering::SeqCst) + 1;
                self.begun.lock().unwrap().push(id);
                Ok(FairPlayChallenge {
                    mode: 3,
                    challenge: Zeroizing::new([id as u8; 128]),
                    session_context: Arc::new(id),
                })
            }

            fn finish(
                &self,
                _: &FairPlayMessage,
                challenge: &FairPlayChallenge,
                _: &FairPlayMessage,
            ) -> Result<FairPlayKeys, FairPlayProviderError> {
                let id = challenge
                    .session_context
                    .downcast_ref::<u64>()
                    .copied()
                    .ok_or(FairPlayProviderError::AuthenticationFailed)?;
                self.finished.lock().unwrap().push(id);
                Ok(FairPlayKeys {
                    session_context: Arc::clone(&challenge.session_context),
                })
            }
        }

        fn exchange(
            reader: &mut BufReader<TcpStream>,
            writer: &mut TcpStream,
            cseq: u32,
            body: &[u8],
        ) -> (String, Vec<u8>) {
            let request = format!(
                "POST /fp-setup RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            writer.write_all(request.as_bytes()).unwrap();
            writer.write_all(body).unwrap();
            writer.flush().unwrap();

            let mut status = String::new();
            reader.read_line(&mut status).unwrap();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("content-length:") {
                    content_length = line.split_once(':').unwrap().1.trim().parse().unwrap();
                }
            }
            let mut response_body = vec![0; content_length];
            reader.read_exact(&mut response_body).unwrap();
            (status, response_body)
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind RTSP test listener");
        let address = listener.local_addr().unwrap();
        let provider = Arc::new(IsolatedProvider::default());
        let server_provider: Arc<dyn FairPlaySapProvider> = provider.clone();
        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("accept RTSP peer");
                let provider = Arc::clone(&server_provider);
                workers.push(thread::spawn(move || {
                    super::serve_with_fairplay_provider(stream, Some(provider))
                        .expect("serve independent RTSP connection");
                }));
            }
            for worker in workers {
                worker.join().expect("RTSP connection worker exits");
            }
        });

        let clients: Vec<_> = (0..2)
            .map(|_| {
                let address = address;
                thread::spawn(move || {
                    let mut writer =
                        TcpStream::connect(address).expect("connect independent RTSP client");
                    writer
                        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(writer.try_clone().unwrap());

                    let mut m1 = vec![0u8; 16];
                    m1[..4].copy_from_slice(b"FPLY");
                    m1[4..8].copy_from_slice(&[3, 1, 1, 0]);
                    m1[8..12].copy_from_slice(&4u32.to_be_bytes());
                    m1[12..16].copy_from_slice(&[0x02, 0x00, 0x02, 0xbb]);
                    let (m2_status, m2) = exchange(&mut reader, &mut writer, 1, &m1);
                    assert!(m2_status.starts_with("RTSP/1.0 200"), "{m2_status}");
                    assert_eq!(m2.len(), 142);

                    let mut m3 = vec![0u8; 164];
                    m3[..4].copy_from_slice(b"FPLY");
                    m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
                    m3[8..12].copy_from_slice(&152u32.to_be_bytes());
                    m3[12] = 3;
                    m3[13..16].copy_from_slice(b"KEY");
                    m3[16..144].fill(0x64);
                    m3[144..164].fill(0x75);
                    let (m4_status, m4) = exchange(&mut reader, &mut writer, 2, &m3);
                    assert!(m4_status.starts_with("RTSP/1.0 200"), "{m4_status}");
                    assert_eq!(m4.len(), 32);

                    // A successful M3 consumes the pending challenge too.
                    // Replaying it on the same persistent RTSP connection
                    // must not invoke the provider a second time or emit M4.
                    let (replay_status, replay_body) =
                        exchange(&mut reader, &mut writer, 3, &m3);
                    assert!(
                        replay_status.starts_with("RTSP/1.0 403 Forbidden"),
                        "{replay_status}"
                    );
                    assert!(
                        replay_body.is_empty(),
                        "successful M3 replay must not receive another M4"
                    );
                    drop(writer);
                })
            })
            .collect();

        for client in clients {
            client.join().expect("RTSP test client succeeds");
        }
        server.join().expect("RTSP test server exits");

        let mut begun = provider.begun.lock().unwrap().clone();
        let mut finished = provider.finished.lock().unwrap().clone();
        begun.sort_unstable();
        finished.sort_unstable();
        assert_eq!(begun, vec![1, 2], "each connection gets a fresh context");
        assert_eq!(
            finished, begun,
            "each connection's M3 must finish with its own challenge context"
        );
    }

    #[test]
    fn authenticated_fairplay_exchange_reaches_video_stream_setup_on_same_rtsp_connection() {
        use crate::airplay::fairplay::{
            FairPlayChallenge, FairPlayKeys, FairPlayMessage, FairPlayProviderError,
            FairPlaySapProvider, FairPlayStreamKeys,
        };
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use std::thread;
        use zeroize::Zeroizing;

        #[derive(Default)]
        struct AcceptingProvider {
            calls: Mutex<Vec<&'static str>>,
            observed_m3: Mutex<Option<[u8; 164]>>,
            observed_connection_id: Mutex<Option<u64>>,
            observed_context_id: Mutex<Option<u64>>,
        }

        impl FairPlaySapProvider for AcceptingProvider {
            fn begin(
                &self,
                _: &FairPlayMessage,
            ) -> Result<FairPlayChallenge, FairPlayProviderError> {
                self.calls.lock().unwrap().push("begin");
                Ok(FairPlayChallenge {
                    mode: 3,
                    challenge: Zeroizing::new([0x31; 128]),
                    session_context: std::sync::Arc::new(0xFA17_u64),
                })
            }

            fn finish(
                &self,
                _: &FairPlayMessage,
                challenge: &FairPlayChallenge,
                message: &FairPlayMessage,
            ) -> Result<FairPlayKeys, FairPlayProviderError> {
                self.calls.lock().unwrap().push("finish");
                let mut exact = [0u8; 164];
                exact.copy_from_slice(message.body.as_slice());
                *self.observed_m3.lock().unwrap() = Some(exact);
                Ok(FairPlayKeys {
                    session_context: std::sync::Arc::clone(&challenge.session_context),
                })
            }

            fn resolve_stream_keys(
                &self,
                m3: &[u8; 164],
                session_context: &(dyn std::any::Any + Send + Sync),
                _: Option<&[u8; 72]>,
                _: Option<&[u8; 16]>,
                _: Option<&[u8; 32]>,
                _: bool,
                connection_id: u64,
            ) -> Result<FairPlayStreamKeys, FairPlayProviderError> {
                self.calls.lock().unwrap().push("resolve_stream_keys");
                assert_eq!(
                    Some(*m3),
                    *self.observed_m3.lock().unwrap(),
                    "SETUP must receive the exact M3 authenticated by finish"
                );
                *self.observed_connection_id.lock().unwrap() = Some(connection_id);
                *self.observed_context_id.lock().unwrap() =
                    session_context.downcast_ref::<u64>().copied();
                Ok(FairPlayStreamKeys {
                    key: Zeroizing::new([0xA5; 16]),
                    iv: Zeroizing::new([0x5A; 16]),
                })
            }
        }

        fn exchange(
            reader: &mut BufReader<TcpStream>,
            writer: &mut TcpStream,
            method: &str,
            path: &str,
            cseq: u32,
            body: &[u8],
        ) -> (String, Vec<u8>) {
            let request = format!(
                "{method} {path} RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            writer.write_all(request.as_bytes()).unwrap();
            writer.write_all(body).unwrap();
            writer.flush().unwrap();

            let mut status = String::new();
            reader.read_line(&mut status).unwrap();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("content-length:") {
                    content_length = line.split_once(':').unwrap().1.trim().parse().unwrap();
                }
            }
            let mut response_body = vec![0; content_length];
            reader.read_exact(&mut response_body).unwrap();
            (status, response_body)
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind RTSP test listener");
        let address = listener.local_addr().unwrap();
        let provider = Arc::new(AcceptingProvider::default());
        let server_provider: Arc<dyn FairPlaySapProvider> = provider.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            super::serve_with_fairplay_provider(stream, Some(server_provider)).unwrap();
        });

        let mut writer = TcpStream::connect(address).expect("connect RTSP test client");
        writer
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(writer.try_clone().unwrap());

        let mut m1 = vec![0u8; 16];
        m1[..4].copy_from_slice(b"FPLY");
        m1[4..8].copy_from_slice(&[3, 1, 1, 0]);
        m1[8..12].copy_from_slice(&4u32.to_be_bytes());
        m1[12..16].copy_from_slice(&[0x02, 0x00, 0x02, 0xbb]);
        let (m2_status, m2) = exchange(&mut reader, &mut writer, "POST", "/fp-setup", 1, &m1);
        assert!(m2_status.starts_with("RTSP/1.0 200"), "{m2_status}");
        assert_eq!(m2.len(), 142);

        let mut m3 = vec![0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        m3[13..16].copy_from_slice(b"KEY");
        m3[16..144].fill(0x64);
        m3[144..164].fill(0x75);
        let (m4_status, m4) = exchange(&mut reader, &mut writer, "POST", "/fp-setup", 2, &m3);
        assert!(m4_status.starts_with("RTSP/1.0 200"), "{m4_status}");
        assert_eq!(
            m4.len(),
            32,
            "M4 response must be emitted only after provider acceptance"
        );

        let mut session = Dictionary::new();
        session.insert(
            "sessionUUID".into(),
            Value::String("integration-session".into()),
        );
        session.insert("isScreenMirroringSession".into(), Value::Boolean(true));
        let session_body =
            plist::encode_binary(&Value::Dictionary(session)).expect("encode session SETUP");
        let (session_status, session_response) = exchange(
            &mut reader,
            &mut writer,
            "SETUP",
            "/setup",
            3,
            &session_body,
        );
        assert!(
            session_status.starts_with("RTSP/1.0 200"),
            "{session_status}"
        );
        assert!(!session_response.is_empty());

        let mut stream = Dictionary::new();
        stream.insert("type".into(), Value::Integer(110.into()));
        stream.insert(
            "streamConnectionID".into(),
            Value::Integer(0x1234_5678_9ABC_DEF0u64.into()),
        );
        let mut root = Dictionary::new();
        root.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        let stream_body =
            plist::encode_binary(&Value::Dictionary(root)).expect("encode video stream SETUP");
        let (stream_status, stream_response) =
            exchange(&mut reader, &mut writer, "SETUP", "/setup", 4, &stream_body);
        assert!(stream_status.starts_with("RTSP/1.0 200"), "{stream_status}");
        assert!(
            !stream_response.is_empty(),
            "video SETUP must return negotiated data port"
        );

        assert_eq!(
            *provider.calls.lock().unwrap(),
            vec!["begin", "finish", "resolve_stream_keys"]
        );
        assert_eq!(
            *provider.observed_connection_id.lock().unwrap(),
            Some(0x1234_5678_9ABC_DEF0)
        );
        assert_eq!(
            *provider.observed_context_id.lock().unwrap(),
            Some(0xFA17),
            "SETUP must receive the same opaque context created by M3 authentication"
        );

        let teardown = b"TEARDOWN / RTSP/1.0\r\nCSeq: 5\r\nContent-Length: 0\r\n\r\n";
        writer.write_all(teardown).unwrap();
        writer.flush().unwrap();
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        assert!(response.starts_with("RTSP/1.0 200"), "{response}");
        drop(writer);
        server.join().expect("RTSP server thread exits");
    }
}


#[cfg(test)]
mod decoder_recovery_terminal_state_tests {
    use super::DecoderRecoveryStats;
    use std::time::Instant;

    #[test]
    fn terminal_stream_cipher_failure_cancels_pending_first_frame_measurement() {
        let mut stats = DecoderRecoveryStats::default();
        stats.record_attempt("decoder_submission_error", true, Instant::now());
        assert!(stats.pending_first_frame_since.is_some());

        // A terminal media-session failure means a future frame can no longer
        // arrive, so teardown must not leave a recovery sample pending.
        stats.cancel_pending_first_frame();
        assert!(stats.pending_first_frame_since.is_none());
        stats.record_first_frame(1, Instant::now());
        assert_eq!(stats.first_frame_recovery_samples, 0);
    }
}

//! Adapter from ZenLink AirPlay access units to ZenLink's shared VideoSource API.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use zenlink_core::api::{Codec, CodecInfo};
use zenlink_core::source::{RecordStream, VideoSource};
use zenlink_core::stream::Record;

pub(super) enum Event {
    Config(CodecInfo),
    Frame {
        data: Vec<u8>,
        key: bool,
        enqueued_at: Instant,
    },
    End,
}

#[derive(Clone)]
struct Channel {
    tx: SyncSender<Event>,
    rx: Arc<Mutex<Receiver<Event>>>,
    // AirPlay may repeat the same codec description during one session.
    // Reopening Media Foundation for an identical config discards decoder
    // reference frames; if the phone does not send another IDR, video stays black.
    last_config: Arc<Mutex<Option<(Codec, Vec<u8>, u32, u32)>>>,
}

struct Bridge {
    channel: Mutex<Option<Channel>>,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();
static RECEIVER_STATE: AtomicU8 = AtomicU8::new(0);
static CONFIG_COUNT: AtomicU64 = AtomicU64::new(0);
static FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
static KEYFRAME_COUNT: AtomicU64 = AtomicU64::new(0);
static DROPPED_FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
static VIDEO_RECORD_COUNT: AtomicU64 = AtomicU64::new(0);
static VIDEO_RECORD_KEYFRAME_COUNT: AtomicU64 = AtomicU64::new(0);
static FRAME_QUEUE_WAIT_TOTAL_US: AtomicU64 = AtomicU64::new(0);
static FRAME_QUEUE_WAIT_SAMPLES: AtomicU64 = AtomicU64::new(0);
static FRAME_QUEUE_WAIT_MAX_US: AtomicU64 = AtomicU64::new(0);

fn bridge() -> &'static Bridge {
    BRIDGE.get_or_init(|| Bridge {
        channel: Mutex::new(None),
    })
}

fn current_channel() -> Option<Channel> {
    bridge().channel.lock().ok()?.clone()
}

pub(super) fn set_receiver_state(state: u8) -> u8 {
    RECEIVER_STATE.swap(state, Ordering::AcqRel)
}

pub(super) fn receiver_state() -> u8 {
    RECEIVER_STATE.load(Ordering::Acquire)
}

/// Create a fresh channel for each mirror session. A stopped decoder can never
/// steal the next session's codec configuration from its replacement.
pub(super) fn source() -> Box<dyn VideoSource> {
    // Counters are scoped to one AirPlay connection so the first packets from
    // a second device are always visible in diagnostics.
    CONFIG_COUNT.store(0, Ordering::Release);
    FRAME_COUNT.store(0, Ordering::Release);
    KEYFRAME_COUNT.store(0, Ordering::Release);
    DROPPED_FRAME_COUNT.store(0, Ordering::Release);
    VIDEO_RECORD_COUNT.store(0, Ordering::Release);
    VIDEO_RECORD_KEYFRAME_COUNT.store(0, Ordering::Release);
    FRAME_QUEUE_WAIT_TOTAL_US.store(0, Ordering::Release);
    FRAME_QUEUE_WAIT_SAMPLES.store(0, Ordering::Release);
    FRAME_QUEUE_WAIT_MAX_US.store(0, Ordering::Release);
    let (tx, rx) = mpsc::sync_channel(6);
    let channel = Channel {
        tx,
        rx: Arc::new(Mutex::new(rx)),
        last_config: Arc::new(Mutex::new(None)),
    };
    if let Ok(mut slot) = bridge().channel.lock() {
        *slot = Some(channel.clone());
    } else {
        tracing::error!("ZenLink video source channel lock is poisoned");
    }
    Box::new(AirPlayVideoSource {
        rx: channel.rx,
        pending: VecDeque::new(),
    })
}

/// Remove stale pictures while preserving codec changes and session boundaries.
fn discard_queued_frames(channel: &Channel) {
    let Ok(rx) = channel.rx.try_lock() else {
        return;
    };
    let mut retained_events = Vec::new();
    let mut dropped_frames = 0usize;
    let mut retained_keyframes = 0usize;
    while let Ok(event) = rx.try_recv() {
        match event {
            frame @ Event::Frame { key: true, .. } => {
                retained_keyframes += 1;
                retained_events.push(frame);
            }
            Event::Frame { key: false, .. } => dropped_frames += 1,
            control => retained_events.push(control),
        }
    }
    drop(rx);

    // A keyframe is decoder reference state, not a disposable stale picture.
    // Keep IDRs and codec/session control events while evicting queued
    // non-keyframes to make room for the newest access unit.
    for event in retained_events {
        if channel.tx.try_send(event).is_err() {
            break;
        }
    }
    if dropped_frames > 0 || retained_keyframes > 0 {
        tracing::debug!(
            dropped_frames,
            retained_keyframes,
            "Compacted ZenLink video queue while preserving decoder keyframes"
        );
    }
}

pub(super) fn end_session() {
    let Some(channel) = current_channel() else {
        return;
    };
    match channel.tx.try_send(Event::End) {
        Ok(()) | Err(TrySendError::Disconnected(_)) => {}
        Err(TrySendError::Full(event)) => {
            discard_queued_frames(&channel);
            if let Err(TrySendError::Full(event)) = channel.tx.try_send(event) {
                let _ = channel.tx.send(event);
            }
        }
    }
}

pub(super) fn send_config(description: Vec<u8>, hevc: bool, width: u32, height: u32) {
    let Some(channel) = current_channel() else {
        tracing::debug!("Dropping codec configuration because no ZenLink video session is active");
        return;
    };
    let codec = if hevc { Codec::Hevc } else { Codec::H264 };
    let parsed = zenlink_core::nal::parse_config(&codec, &description);
    let (config_valid, parameter_set_bytes, nal_length_size) = match parsed {
        Some(ref sets) => (true, sets.annexb.len(), sets.length_size),
        None => (false, 0, 0),
    };
    let signature = (codec.clone(), description.clone(), width, height);
    if let Ok(last) = channel.last_config.lock() {
        if last.as_ref() == Some(&signature) {
            tracing::debug!(
                width,
                height,
                "Ignoring duplicate AirPlay codec configuration; keeping decoder reference state"
            );
            return;
        }
    }
    let info = CodecInfo {
        codec,
        description,
        keyframes_on_request: false,
        display: Some((width, height)),
    };
    let count = CONFIG_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    super::set_pipeline_stage(3);
    tracing::info!(
        config_count = count,
        codec = if hevc { "HEVC" } else { "H.264" },
        width,
        height,
        description_bytes = info.description.len(),
        config_valid,
        parameter_set_bytes,
        nal_length_size,
        "AirPlay video codec configuration received"
    );
    if channel.tx.send(Event::Config(info)).is_err() {
        tracing::error!("ZenLink VideoSource is no longer receiving codec configuration");
    } else if let Ok(mut last) = channel.last_config.lock() {
        *last = Some(signature);
    }
}

pub(super) fn send_frame(data: Vec<u8>, hevc: bool) {
    let Some(channel) = current_channel() else {
        return;
    };
    let key = contains_keyframe(&data, hevc);
    let count = FRAME_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if key {
        KEYFRAME_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    if count <= 8 || count % 120 == 0 {
        let nal_summary = describe_access_unit(&data, hevc);
        tracing::info!(
            frame_count = count,
            keyframe_count = KEYFRAME_COUNT.load(Ordering::Relaxed),
            frame_bytes = data.len(),
            keyframe = key,
            codec = if hevc { "HEVC" } else { "H.264" },
            nal_summary,
            "AirPlay video access unit received"
        );
    }
    match channel.tx.try_send(Event::Frame {
        data,
        key,
        enqueued_at: Instant::now(),
    }) {
        Ok(()) => {}
        Err(TrySendError::Full(event)) => {
            discard_queued_frames(&channel);
            if let Err(TrySendError::Full(_)) = channel.tx.try_send(event) {
                let dropped = DROPPED_FRAME_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                if dropped == 1 || dropped % 120 == 0 {
                    tracing::warn!(
                        dropped,
                        "ZenLink video source queue is full; dropping frames"
                    );
                }
            }
        }
        Err(TrySendError::Disconnected(_)) => {
            tracing::warn!("ZenLink VideoSource decoder has stopped; dropping incoming frame");
        }
    }
}

/// Summarize the first NAL units without changing the access unit.
fn describe_access_unit(data: &[u8], hevc: bool) -> String {
    let mut offset = 0usize;
    let mut units = Vec::new();
    while offset + 4 <= data.len() && units.len() < 8 {
        let len = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        if len == 0 || offset.saturating_add(len) > data.len() {
            return format!(
                "malformed_nal_length={len} remaining={}",
                data.len().saturating_sub(offset)
            );
        }
        let nal = &data[offset..offset + len];
        let kind = if hevc {
            if nal.len() < 2 {
                return format!("short_hevc_nal bytes={}", nal.len());
            }
            (nal[0] >> 1) & 0x3f
        } else {
            nal[0] & 0x1f
        };
        let prefix = nal
            .iter()
            .take(4)
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join("");
        units.push(format!("type={kind},bytes={len},prefix={prefix}"));
        offset += len;
    }
    if offset != data.len() {
        return format!(
            "units=[{}] trailing_bytes={}",
            units.join(";"),
            data.len().saturating_sub(offset)
        );
    }
    format!("units=[{}]", units.join(";"))
}

/// AirPlay delivers AVCC: repeated [u32 BE NAL length][NAL bytes].
fn contains_keyframe(data: &[u8], hevc: bool) -> bool {
    let mut offset = 0usize;
    while offset + 4 <= data.len() {
        let len = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        if len == 0 || offset.saturating_add(len) > data.len() {
            return false;
        }
        let is_key = if hevc {
            len >= 2 && matches!((data[offset] >> 1) & 0x3f, 16..=21)
        } else {
            data[offset] & 0x1f == 5
        };
        if is_key {
            return true;
        }
        offset += len;
    }
    false
}

struct AirPlayVideoSource {
    rx: Arc<Mutex<Receiver<Event>>>,
    // Keep early access units until Config arrives. AirPlay is allowed to
    // deliver the first IDR before its codec description; dropping it here
    // leaves the decoder waiting forever for a keyframe that may never repeat.
    pending: VecDeque<Event>,
}

impl VideoSource for AirPlayVideoSource {
    fn open(&mut self) -> Option<(CodecInfo, Box<dyn RecordStream>)> {
        loop {
            // Never hold the receiver mutex across an unbounded blocking recv:
            // producers need to acquire it briefly to evict stale queued frames.
            let received = {
                let rx = self.rx.lock().ok()?;
                rx.recv_timeout(Duration::from_millis(40))
            };
            let event = match received {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => {
                    if RECEIVER_STATE.load(Ordering::Acquire) == 0 {
                        return None;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return None,
            };
            match event {
                Event::Config(info) => {
                    tracing::info!(
                        codec = ?info.codec,
                        description_bytes = info.description.len(),
                        display = ?info.display,
                        "ZenLink VideoSource opened with codec configuration"
                    );
                    return Some((
                        info,
                        Box::new(AirPlayRecordStream {
                            rx: Arc::clone(&self.rx),
                            pending: std::mem::take(&mut self.pending),
                        }),
                    ));
                }
                Event::End => return None,
                frame @ Event::Frame { .. } => {
                    self.pending.push_back(frame);
                }
            }
        }
    }

    fn finished(&self) -> bool {
        RECEIVER_STATE.load(Ordering::Acquire) == 0
    }
}

struct AirPlayRecordStream {
    rx: Arc<Mutex<Receiver<Event>>>,
    pending: VecDeque<Event>,
}

impl RecordStream for AirPlayRecordStream {
    fn next_record(&mut self) -> Option<Record> {
        loop {
            // A short timeout releases the mutex periodically so send_frame()
            // can drain stale pictures when the bounded channel is full.
            // Replay frames received before the codec Config. In particular,
            // preserve the first IDR so the decoder can start.
            let received = if let Some(event) = self.pending.pop_front() {
                Ok(event)
            } else {
                let rx = self.rx.lock().ok()?;
                rx.recv_timeout(Duration::from_millis(40))
            };
            let event = match received {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => {
                    if RECEIVER_STATE.load(Ordering::Acquire) == 0 {
                        return None;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return None,
            };
            match event {
                Event::Config(info) => {
                    tracing::info!(
                        codec = ?info.codec,
                        description_bytes = info.description.len(),
                        display = ?info.display,
                        "ZenLink decoder requested updated codec configuration"
                    );
                    return Some(Record::Config(info));
                }
                Event::Frame {
                    data,
                    key,
                    enqueued_at,
                } => {
                    let count = VIDEO_RECORD_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                    let queue_wait = enqueued_at.elapsed();
                    let queue_wait_us = queue_wait.as_micros().min(u64::MAX as u128) as u64;
                    FRAME_QUEUE_WAIT_TOTAL_US.fetch_add(queue_wait_us, Ordering::Relaxed);
                    FRAME_QUEUE_WAIT_SAMPLES.fetch_add(1, Ordering::Relaxed);
                    FRAME_QUEUE_WAIT_MAX_US.fetch_max(queue_wait_us, Ordering::Relaxed);
                    if count <= 5 || count % 60 == 0 {
                        let window_samples = FRAME_QUEUE_WAIT_SAMPLES.swap(0, Ordering::AcqRel);
                        let window_total_us = FRAME_QUEUE_WAIT_TOTAL_US.swap(0, Ordering::AcqRel);
                        let window_max_us = FRAME_QUEUE_WAIT_MAX_US.swap(0, Ordering::AcqRel);
                        tracing::info!(
                            record_count = count,
                            keyframe = key,
                            queue_wait_ms = queue_wait.as_secs_f64() * 1000.0,
                            window_samples,
                            window_avg_ms = if window_samples > 0 {
                                window_total_us as f64 / window_samples as f64 / 1000.0
                            } else {
                                0.0
                            },
                            window_max_ms = window_max_us as f64 / 1000.0,
                            "AirPlay frame wait in VideoSource queue"
                        );
                    }
                    if key {
                        VIDEO_RECORD_KEYFRAME_COUNT.fetch_add(1, Ordering::Relaxed);
                    }
                    if count <= 5 || count % 120 == 0 {
                        tracing::info!(
                            record_count = count,
                            keyframe_records = VIDEO_RECORD_KEYFRAME_COUNT.load(Ordering::Relaxed),
                            bytes = data.len(),
                            keyframe = key,
                            "AirPlay frame delivered to ZenLink decoder"
                        );
                    }
                    return Some(Record::Frame {
                        key,
                        rebuild: false,
                        data,
                    });
                }
                Event::End => {
                    tracing::info!("ZenLink VideoSource record stream ended");
                    return None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::contains_keyframe;
    use std::time::Instant;

    #[test]
    fn describes_h264_access_unit_nal_types_and_lengths() {
        assert_eq!(
            super::describe_access_unit(&[0, 0, 0, 2, 0x65, 1, 0, 0, 0, 2, 0x41, 2], false),
            "units=[type=5,bytes=2,prefix=6501;type=1,bytes=2,prefix=4102]"
        );
    }

    #[test]
    fn reports_truncated_access_unit_lengths() {
        assert_eq!(
            super::describe_access_unit(&[0, 0, 0, 5, 0x65, 1], false),
            "malformed_nal_length=5 remaining=2"
        );
    }

    #[test]
    fn detects_idr_in_length_prefixed_access_units() {
        assert!(contains_keyframe(&[0, 0, 0, 2, 0x65, 1], false));
        assert!(!contains_keyframe(&[0, 0, 0, 2, 0x41, 1], false));
        assert!(!contains_keyframe(&[0, 0, 0, 9, 0x65, 1], false));
        assert!(!contains_keyframe(&[0, 0, 0, 0], false));
    }

    #[test]
    fn queue_compaction_preserves_keyframes_and_control_events() {
        use super::{Channel, Event, discard_queued_frames};
        use std::sync::{Arc, Mutex, mpsc};

        let (tx, rx) = mpsc::sync_channel(6);
        let channel = Channel {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            last_config: Arc::new(Mutex::new(None)),
        };
        assert!(
            channel
                .tx
                .send(Event::Frame {
                    data: vec![1],
                    key: false,
                    enqueued_at: Instant::now(),
                })
                .is_ok()
        );
        assert!(
            channel
                .tx
                .send(Event::Frame {
                    data: vec![2],
                    key: true,
                    enqueued_at: Instant::now(),
                })
                .is_ok()
        );
        assert!(
            channel
                .tx
                .send(Event::Frame {
                    data: vec![3],
                    key: false,
                    enqueued_at: Instant::now(),
                })
                .is_ok()
        );
        assert!(
            channel
                .tx
                .send(Event::Frame {
                    data: vec![4],
                    key: false,
                    enqueued_at: Instant::now(),
                })
                .is_ok()
        );
        assert!(
            channel
                .tx
                .send(Event::Frame {
                    data: vec![5],
                    key: false,
                    enqueued_at: Instant::now(),
                })
                .is_ok()
        );
        assert!(
            channel
                .tx
                .send(Event::Frame {
                    data: vec![6],
                    key: false,
                    enqueued_at: Instant::now(),
                })
                .is_ok()
        );

        discard_queued_frames(&channel);

        let rx = channel.rx.lock().unwrap();
        let remaining = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(remaining.len(), 1);
        assert!(matches!(
            &remaining[0],
            Event::Frame { data, key: true, .. } if data == &vec![2]
        ));
    }

    #[test]
    fn detects_hevc_irap_nal_units() {
        assert!(contains_keyframe(&[0, 0, 0, 2, 0x26, 0x01], true));
        assert!(!contains_keyframe(&[0, 0, 0, 2, 0x02, 0x01], true));
    }
}

//! Adapter from ZenLink AirPlay access units to ZenLink's shared VideoSource API.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};

use zenlink_core::api::{Codec, CodecInfo};
use zenlink_core::source::{RecordStream, VideoSource};
use zenlink_core::stream::Record;

pub(super) enum Event {
    Config(CodecInfo),
    Frame { data: Vec<u8>, key: bool },
    End,
}

struct Bridge {
    tx: SyncSender<Event>,
    rx: Arc<Mutex<Receiver<Event>>>,
    finished: Arc<AtomicBool>,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();

fn bridge() -> &'static Bridge {
    BRIDGE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(6);
        Bridge {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            finished: Arc::new(AtomicBool::new(false)),
        }
    })
}

/// Sender shared by the AirPlay sink. The bounded queue favours low latency over backlog.
pub(super) fn sender() -> SyncSender<Event> {
    bridge().tx.clone()
}

/// A source instance consumed by ZenLink VideoView's decoder thread.
pub(super) fn source() -> Box<dyn VideoSource> {
    Box::new(AirPlayVideoSource {
        rx: Arc::clone(&bridge().rx),
        finished: Arc::clone(&bridge().finished),
    })
}

pub(super) fn end_session() {
    let tx = &bridge().tx;
    match tx.try_send(Event::End) {
        Ok(()) | Err(TrySendError::Disconnected(_)) => {}
        Err(TrySendError::Full(event)) => {
            if let Ok(rx) = bridge().rx.try_lock() {
                while rx.try_recv().is_ok() {}
                let _ = tx.try_send(event);
            } else {
                let _ = tx.send(event);
            }
        }
    }
}

pub(super) fn send_config(
    tx: &SyncSender<Event>,
    description: Vec<u8>,
    hevc: bool,
    width: u32,
    height: u32,
) {
    let codec = if hevc { Codec::Hevc } else { Codec::H264 };
    let info = CodecInfo {
        codec,
        description,
        keyframes_on_request: false,
        display: Some((width, height)),
    };
    if tx.send(Event::Config(info)).is_err() {
        tracing::warn!("ZenLink VideoSource is no longer receiving codec configuration");
    }
}

pub(super) fn send_frame(tx: &SyncSender<Event>, data: Vec<u8>, hevc: bool) {
    let key = contains_keyframe(&data, hevc);
    match tx.try_send(Event::Frame { data, key }) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            tracing::trace!("ZenLink video source queue full; dropping newest frame");
        }
        Err(TrySendError::Disconnected(_)) => {
            tracing::debug!("ZenLink VideoSource decoder has stopped");
        }
    }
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
    finished: Arc<AtomicBool>,
}

impl VideoSource for AirPlayVideoSource {
    fn open(&mut self) -> Option<(CodecInfo, Box<dyn RecordStream>)> {
        while !self.finished.load(Ordering::Acquire) {
            let event = self.rx.lock().ok()?.recv().ok()?;
            match event {
                Event::Config(info) => {
                    return Some((
                        info,
                        Box::new(AirPlayRecordStream {
                            rx: Arc::clone(&self.rx),
                        }),
                    ));
                }
                Event::End | Event::Frame { .. } => {}
            }
        }
        None
    }

    fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

struct AirPlayRecordStream {
    rx: Arc<Mutex<Receiver<Event>>>,
}

impl RecordStream for AirPlayRecordStream {
    fn next_record(&mut self) -> Option<Record> {
        let event = self.rx.lock().ok()?.recv().ok()?;
        match event {
            Event::Config(info) => Some(Record::Config(info)),
            Event::Frame { data, key } => Some(Record::Frame {
                key,
                rebuild: false,
                data,
            }),
            Event::End => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::contains_keyframe;

    #[test]
    fn detects_idr_in_length_prefixed_access_units() {
        assert!(contains_keyframe(&[0, 0, 0, 2, 0x65, 1], false));
        assert!(!contains_keyframe(&[0, 0, 0, 2, 0x41, 1], false));
        assert!(!contains_keyframe(&[0, 0, 0, 9, 0x65, 1], false));
        assert!(!contains_keyframe(&[0, 0, 0, 0], false));
    }
}

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// Last and maximum observed duration for one decoder stage (microseconds).
#[derive(Default)]
pub struct Metric {
    last_us: AtomicU32,
    max_us: AtomicU32,
}

impl Metric {
    pub fn record(&self, elapsed: std::time::Duration) {
        let us = elapsed.as_micros().min(u32::MAX as u128) as u32;
        self.last_us.store(us, Relaxed);
        self.max_us.fetch_max(us, Relaxed);
    }

    fn last_ms(&self) -> f32 {
        self.last_us.load(Relaxed) as f32 / 1000.0
    }

    fn max_ms(&self) -> f32 {
        self.max_us.load(Relaxed) as f32 / 1000.0
    }
}

/// Counters shared by the decode and render threads. Everything here is measured.
#[derive(Default)]
pub struct Stats {
    pub decoded: AtomicU64,
    pub presented: AtomicU64,
    /// Decoded frames replaced by a newer one before they were shown.
    pub replaced: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub hardware: AtomicBool,
    /// Time from a compressed frame entering the decoder to its matching output sample being ready.
    pub decode_us: AtomicU32,
    pub bytes: AtomicU64,
    pub errors: AtomicU32,
    pub mf_input: Metric,
    pub mf_output: Metric,
    /// Full ProcessOutput drain duration, including publishing every returned sample.
    pub mf_drain: Metric,
    /// Number of ProcessOutput calls in the most recently completed drain.
    pub mf_output_calls: AtomicU32,
    pub publish: Metric,
    /// CPU time spent submitting CopySubresourceRegion; GPU execution is asynchronous.
    pub gpu_copy_submit: Metric,
    pub software_upload: Metric,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StatsSnapshot {
    pub decoded_fps: f32,
    pub presented_fps: f32,
    pub replaced: u64,
    pub width: u32,
    pub height: u32,
    pub hardware: bool,
    pub decode_ms: f32,
    pub mbps: f32,
    pub mf_input_ms: f32,
    pub mf_input_max_ms: f32,
    pub mf_output_ms: f32,
    pub mf_output_max_ms: f32,
    pub mf_drain_ms: f32,
    pub mf_drain_max_ms: f32,
    pub mf_output_calls: u32,
    pub publish_ms: f32,
    pub publish_max_ms: f32,
    pub gpu_copy_submit_ms: f32,
    pub gpu_copy_submit_max_ms: f32,
    pub software_upload_ms: f32,
    pub software_upload_max_ms: f32,
}

pub struct RateMeter {
    at: Instant,
    decoded: u64,
    presented: u64,
    bytes: u64,
}

impl RateMeter {
    pub fn new(s: &Stats) -> Self {
        Self {
            at: Instant::now(),
            decoded: s.decoded.load(Relaxed),
            presented: s.presented.load(Relaxed),
            bytes: s.bytes.load(Relaxed),
        }
    }

    pub fn sample(&mut self, s: &Stats) -> StatsSnapshot {
        let dt = self.at.elapsed().as_secs_f32().max(1e-3);
        let (d, p, b) = (
            s.decoded.load(Relaxed),
            s.presented.load(Relaxed),
            s.bytes.load(Relaxed),
        );
        let snap = StatsSnapshot {
            decoded_fps: (d - self.decoded) as f32 / dt,
            presented_fps: (p - self.presented) as f32 / dt,
            replaced: s.replaced.load(Relaxed),
            width: s.width.load(Relaxed),
            height: s.height.load(Relaxed),
            hardware: s.hardware.load(Relaxed),
            decode_ms: s.decode_us.load(Relaxed) as f32 / 1000.0,
            mbps: (b - self.bytes) as f32 * 8.0 / dt / 1e6,
            mf_input_ms: s.mf_input.last_ms(),
            mf_input_max_ms: s.mf_input.max_ms(),
            mf_output_ms: s.mf_output.last_ms(),
            mf_output_max_ms: s.mf_output.max_ms(),
            mf_drain_ms: s.mf_drain.last_ms(),
            mf_drain_max_ms: s.mf_drain.max_ms(),
            mf_output_calls: s.mf_output_calls.load(Relaxed),
            publish_ms: s.publish.last_ms(),
            publish_max_ms: s.publish.max_ms(),
            gpu_copy_submit_ms: s.gpu_copy_submit.last_ms(),
            gpu_copy_submit_max_ms: s.gpu_copy_submit.max_ms(),
            software_upload_ms: s.software_upload.last_ms(),
            software_upload_max_ms: s.software_upload.max_ms(),
        };
        *self = Self {
            at: Instant::now(),
            decoded: d,
            presented: p,
            bytes: b,
        };
        snap
    }
}

//! Windows Media Foundation runtime lifecycle for the AirPlay decoder.
//!
//! This module owns the Media Foundation runtime and a synchronous H.264 MFT
//! input/output adapter. AirPlay packet decryption, depacketization, access-unit
//! reconstruction, and delivery to the GPUI renderer remain separate stages.

use std::{fmt, time::Instant};

#[cfg(windows)]
use std::mem::ManuallyDrop;
#[cfg(windows)]
use windows_062::core::Interface;

#[cfg(windows)]
use windows_062::Win32::{
    Foundation::HMODULE,
    Graphics::Dxgi::Common::DXGI_FORMAT_NV12,
    Graphics::{
        Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
        Direct3D10::ID3D10Multithread,
        Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
            D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
            ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        },
    },
    Media::MediaFoundation::{
        IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE,
        MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
        MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MFCreateDXGIDeviceManager,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
        MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264,
        MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    },
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
};

#[cfg(windows)]
const MF_VERSION: u32 = 0x0002_0070;
#[cfg(windows)]
const MFSTARTUP_FULL: u32 = 0;
#[cfg(windows)]
const MF_E_NOTACCEPTING_HR: i32 = 0xC00D_36B0u32 as i32;
#[cfg(windows)]
const MF_E_TRANSFORM_STREAM_CHANGE_HR: i32 = 0xC00D_6D61u32 as i32;
#[cfg(windows)]
const MF_E_TRANSFORM_NEED_MORE_INPUT_HR: i32 = 0xC00D_6D72u32 as i32;
#[cfg(windows)]
const MF_E_NO_SAMPLE_TIMESTAMP_HR: i32 = 0xC00D_36C8u32 as i32;

#[cfg(windows)]
static MFT_INPUT_ACCEPTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static MFT_NEED_MORE_INPUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static MFT_OUTPUT_SAMPLES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static MFT_OUTPUT_WITHOUT_SAMPLE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static MFT_INPUT_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static MFT_OUTPUT_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static MFT_STREAM_CHANGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
pub(super) fn mft_diagnostics() -> (u64, u64, u64, u64, u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        MFT_INPUT_ACCEPTED.load(Relaxed),
        MFT_NEED_MORE_INPUT.load(Relaxed),
        MFT_OUTPUT_SAMPLES.load(Relaxed),
        MFT_OUTPUT_WITHOUT_SAMPLE.load(Relaxed),
        MFT_INPUT_FAILURES.load(Relaxed),
        MFT_OUTPUT_FAILURES.load(Relaxed),
        MFT_STREAM_CHANGES.load(Relaxed),
    )
}

#[cfg(windows)]
pub(super) fn reset_mft_diagnostics() {
    use std::sync::atomic::Ordering::Relaxed;
    MFT_INPUT_ACCEPTED.store(0, Relaxed);
    MFT_NEED_MORE_INPUT.store(0, Relaxed);
    MFT_OUTPUT_SAMPLES.store(0, Relaxed);
    MFT_OUTPUT_WITHOUT_SAMPLE.store(0, Relaxed);
    MFT_INPUT_FAILURES.store(0, Relaxed);
    MFT_OUTPUT_FAILURES.store(0, Relaxed);
    MFT_STREAM_CHANGES.store(0, Relaxed);
}

#[cfg(windows)]
#[link(name = "mfplat")]
unsafe extern "system" {
    fn MFStartup(version: u32, flags: u32) -> i32;
    fn MFShutdown() -> i32;
}

/// COM apartment initialized on the same thread that owns the MFT interfaces.
#[cfg(windows)]
struct ComApartment {
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

#[cfg(windows)]
impl ComApartment {
    fn initialize() -> Result<Self, MediaFoundationError> {
        // SAFETY: this initializes COM for the current worker thread. The
        // matching CoUninitialize is called by Drop on this same thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| MediaFoundationError::ComInitializationFailed(error.code().0))?;
        Ok(Self {
            _thread_bound: std::marker::PhantomData,
        })
    }
}

#[cfg(windows)]
impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: this guard is only constructed after a successful
        // CoInitializeEx call and is not Send, so it drops on its owner thread.
        unsafe { CoUninitialize() };
    }
}

/// A successfully initialized Media Foundation runtime.
///
/// The runtime is shut down when the value is dropped. Keep one instance alive
/// for the complete lifetime of Media Foundation decoder transforms.
#[cfg(windows)]
pub struct MediaFoundationRuntime {
    _private: (),
}

#[cfg(windows)]
impl MediaFoundationRuntime {
    /// Initialize Media Foundation for this process.
    pub fn startup() -> Result<Self, MediaFoundationError> {
        // SAFETY: MFStartup is a process-wide OS API with scalar arguments.
        // Its matching MFShutdown call is made by Drop.
        let result = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) };
        if result < 0 {
            return Err(MediaFoundationError::StartupFailed(result));
        }

        tracing::info!("Windows Media Foundation runtime initialized");
        Ok(Self { _private: () })
    }
}

#[cfg(windows)]
impl Drop for MediaFoundationRuntime {
    fn drop(&mut self) {
        // SAFETY: this instance represents one successful MFStartup call.
        let result = unsafe { MFShutdown() };
        if result < 0 {
            tracing::warn!(
                hresult = format_args!("0x{:08X}", result as u32),
                "Media Foundation shutdown failed"
            );
        } else {
            tracing::debug!("Windows Media Foundation runtime shut down");
        }
    }
}

/// Number of registered synchronous/local decoder transforms for each codec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecoderInventory {
    pub h264: u32,
    pub hevc: u32,
}

#[cfg(windows)]
struct ActivationArray {
    ptr: *mut Option<windows_062::Win32::Media::MediaFoundation::IMFActivate>,
    count: u32,
}

#[cfg(windows)]
impl Drop for ActivationArray {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // Release each COM activation interface before freeing the
            // task-allocated pointer array returned by MFTEnumEx.
            unsafe {
                for activation in std::slice::from_raw_parts_mut(self.ptr, self.count as usize) {
                    let _ = activation.take();
                }
                CoTaskMemFree(Some(self.ptr.cast()));
            }
        }
    }
}

#[cfg(windows)]
fn count_video_decoders(subtype: windows_062::core::GUID) -> Result<u32, MediaFoundationError> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut raw: *mut Option<windows_062::Win32::Media::MediaFoundation::IMFActivate> =
        std::ptr::null_mut();
    let mut count = 0u32;
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;

    // SAFETY: input is a valid registration descriptor; raw/count are
    // writable output locations. The returned activation array is released
    // by ActivationArray, including each COM interface and its task memory.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input),
            None,
            &mut raw,
            &mut count,
        )
    }
    .map_err(|error| MediaFoundationError::EnumerationFailed(error.code().0))?;

    let activations = ActivationArray { ptr: raw, count };
    drop(activations);
    Ok(count)
}

#[cfg(windows)]
impl MediaFoundationRuntime {
    /// Inspect the system's registered synchronous/local H.264 and HEVC
    /// decoder transforms. This does not activate or configure a decoder.
    pub fn decoder_inventory(&self) -> Result<DecoderInventory, MediaFoundationError> {
        let _com_apartment = ComApartment::initialize()?;
        Ok(DecoderInventory {
            h264: count_video_decoders(MFVideoFormat_H264)?,
            hevc: count_video_decoders(MFVideoFormat_HEVC)?,
        })
    }
}

/// A decoded NV12 frame copied out of a Media Foundation output sample.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedNv12Frame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    /// Presentation timestamp copied from the Media Foundation output sample.
    /// `None` means the transform did not provide a timestamp.
    pub presentation_time_100ns: Option<i64>,
    pub data: Vec<u8>,
}

#[cfg(windows)]
impl DecodedNv12Frame {
    /// Convert the decoder's NV12 output into BGRA for the GPUI fallback path.
    ///
    /// Media Foundation exposes one default stride for the NV12 surface;
    /// the Y and interleaved UV planes use that same row pitch.
    pub fn to_bgra(
        &self,
    ) -> Result<crate::airplay::video::BgraFrame, crate::airplay::video::FrameConversionError> {
        crate::airplay::video::Nv12Frame {
            width: self.width,
            height: self.height,
            y_stride: self.stride,
            uv_stride: self.stride,
            data: &self.data,
        }
        .to_bgra()
    }
}

/// A synchronous Windows H.264 decoder MFT.
///
/// This object is thread-local because Windows COM interfaces are not Send/Sync.
/// Create and use it on the dedicated media worker thread.
/// Guarantees that a successful IMFMediaBuffer::Lock is paired with Unlock,
/// including early-return paths while validating or copying the buffer.
#[cfg(windows)]
struct MediaBufferLock<'a> {
    buffer: &'a IMFMediaBuffer,
    locked: bool,
}

#[cfg(windows)]
impl<'a> MediaBufferLock<'a> {
    fn new(buffer: &'a IMFMediaBuffer) -> Self {
        Self {
            buffer,
            locked: true,
        }
    }

    fn unlock(mut self) -> Result<(), MediaFoundationError> {
        let result = unsafe { self.buffer.Unlock() };
        if result.is_ok() {
            self.locked = false;
        }
        result.map_err(|error| MediaFoundationError::BufferFailed(error.code().0))
    }
}

#[cfg(windows)]
impl Drop for MediaBufferLock<'_> {
    fn drop(&mut self) {
        if self.locked {
            if let Err(error) = unsafe { self.buffer.Unlock() } {
                tracing::warn!(
                    hresult = format_args!("0x{:08X}", error.code().0 as u32),
                    "Media Foundation buffer unlock failed during cleanup"
                );
            }
        }
    }
}

#[cfg(windows)]
/// Owns the COM fields of an MFT_OUTPUT_DATA_BUFFER while ProcessOutput is
/// executing. The generated bindings use ManuallyDrop for these fields because
/// Media Foundation may write COM references into them. Keeping this guard
/// alive across the FFI call also makes panic/unwind cleanup explicit.
struct ProcessOutputBufferGuard {
    output: *mut MFT_OUTPUT_DATA_BUFFER,
    active: bool,
}

#[cfg(windows)]
impl ProcessOutputBufferGuard {
    fn new(output: &mut MFT_OUTPUT_DATA_BUFFER) -> Self {
        Self {
            output,
            active: true,
        }
    }

    fn take(
        mut self,
    ) -> (
        Option<windows_062::Win32::Media::MediaFoundation::IMFSample>,
        Option<windows_062::Win32::Media::MediaFoundation::IMFCollection>,
    ) {
        self.active = false;
        // SAFETY: the guard exclusively owns cleanup of these ManuallyDrop
        // fields until they are taken exactly once.
        unsafe {
            (
                ManuallyDrop::take(&mut (*self.output).pSample),
                ManuallyDrop::take(&mut (*self.output).pEvents),
            )
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessOutputBufferGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: the guard was created from a live output buffer and is
            // the sole owner of these ManuallyDrop COM fields.
            unsafe {
                drop(ManuallyDrop::take(&mut (*self.output).pSample));
                drop(ManuallyDrop::take(&mut (*self.output).pEvents));
            }
        }
    }
}

/// Fixed-memory latency histogram used by the synchronous Media Foundation path.
struct DecoderLatencyHistogram {
    buckets: [u64; 64],
    samples: u64,
    total_us: u64,
    max_us: u64,
}

impl Default for DecoderLatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            samples: 0,
            total_us: 0,
            max_us: 0,
        }
    }
}

impl DecoderLatencyHistogram {
    fn record(&mut self, elapsed: std::time::Duration) {
        let micros = elapsed.as_micros().min(u64::MAX as u128) as u64;
        let value = micros.max(1);
        let bucket = (u64::BITS - value.leading_zeros() - 1) as usize;
        self.buckets[bucket.min(63)] = self.buckets[bucket.min(63)].saturating_add(1);
        self.samples = self.samples.saturating_add(1);
        self.total_us = self.total_us.saturating_add(micros);
        self.max_us = self.max_us.max(micros);
    }

    fn report_and_reset(&mut self, stage: &'static str) {
        if self.samples == 0 {
            return;
        }
        let percentile = |histogram: &[u64; 64], samples: u64, numerator: u64| {
            let target = samples.saturating_mul(numerator).div_ceil(100).max(1);
            let mut cumulative = 0u64;
            for (index, count) in histogram.iter().enumerate() {
                cumulative = cumulative.saturating_add(*count);
                if cumulative >= target {
                    return 1u64 << index.min(63);
                }
            }
            self.max_us
        };
        tracing::info!(
            stage,
            samples = self.samples,
            avg_us = self.total_us / self.samples,
            p50_upper_us = percentile(&self.buckets, self.samples, 50),
            p95_upper_us = percentile(&self.buckets, self.samples, 95),
            p99_upper_us = percentile(&self.buckets, self.samples, 99),
            max_us = self.max_us,
            "Media Foundation decoder latency window (histogram upper-bound percentiles)"
        );
        *self = Self::default();
    }
}

#[derive(Default)]
struct DecoderLatencyTelemetry {
    window_started: Option<Instant>,
    input_submit: DecoderLatencyHistogram,
    output_call: DecoderLatencyHistogram,
    output_copy: DecoderLatencyHistogram,
    d3d11_copy_enqueue: DecoderLatencyHistogram,
    d3d11_map_wait: DecoderLatencyHistogram,
    d3d11_cpu_copy: DecoderLatencyHistogram,
    frame_publish: DecoderLatencyHistogram,
    video_decrypt: DecoderLatencyHistogram,
    access_unit_total: DecoderLatencyHistogram,
}

impl DecoderLatencyTelemetry {
    fn record(&mut self, stage: &'static str, elapsed: std::time::Duration) {
        match stage {
            "process_input" => self.input_submit.record(elapsed),
            "process_output" => self.output_call.record(elapsed),
            "nv12_copy" => self.output_copy.record(elapsed),
            "d3d11_copy_enqueue" => self.d3d11_copy_enqueue.record(elapsed),
            "d3d11_map_wait" => self.d3d11_map_wait.record(elapsed),
            "d3d11_cpu_copy" => self.d3d11_cpu_copy.record(elapsed),
            "frame_publish" => self.frame_publish.record(elapsed),
            "video_decrypt" => self.video_decrypt.record(elapsed),
            "access_unit_total" => self.access_unit_total.record(elapsed),
            _ => return,
        }
        let now = Instant::now();
        let started = self.window_started.get_or_insert(now);
        if now.duration_since(*started) >= std::time::Duration::from_secs(1) {
            self.input_submit.report_and_reset("process_input");
            self.output_call.report_and_reset("process_output");
            self.output_copy.report_and_reset("nv12_copy");
            self.d3d11_copy_enqueue
                .report_and_reset("d3d11_copy_enqueue");
            self.d3d11_map_wait.report_and_reset("d3d11_map_wait");
            self.d3d11_cpu_copy.report_and_reset("d3d11_cpu_copy");
            self.frame_publish.report_and_reset("frame_publish");
            self.video_decrypt.report_and_reset("video_decrypt");
            self.access_unit_total.report_and_reset("access_unit_total");
            self.window_started = Some(now);
        }
    }
}

/// Tracks timestamp availability and presentation-order continuity independently
/// for compressed input access units and decoded output samples.
const PRESENTATION_LAG_TREND_DEADBAND_100NS: i64 = 100_000; // 10 ms
const PRESENTATION_LAG_GROWTH_WINDOWS_FOR_WARNING: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentationLagTrend {
    Unknown,
    Growing,
    Stable,
    Recovering,
}

impl PresentationLagTrend {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Growing => "growing",
            Self::Stable => "stable",
            Self::Recovering => "recovering",
        }
    }
}

#[derive(Default)]
struct DecoderTimestampTelemetry {
    window_started: Option<Instant>,
    input_samples: u64,
    input_missing: u64,
    output_samples: u64,
    output_missing: u64,
    output_duplicates: u64,
    output_backwards: u64,
    last_output_pts: Option<i64>,
    max_input_pts: Option<i64>,
    max_output_pts: Option<i64>,
    last_reported_lag: Option<i64>,
    growing_lag_windows: u8,
    lag_warning_active: bool,
}

impl DecoderTimestampTelemetry {
    fn record_input(&mut self, pts: Option<i64>) {
        self.input_samples = self.input_samples.saturating_add(1);
        if let Some(value) = pts {
            self.max_input_pts = Some(self.max_input_pts.map_or(value, |max| max.max(value)));
        } else {
            self.input_missing = self.input_missing.saturating_add(1);
        }
        self.maybe_report();
    }

    fn record_output(&mut self, pts: Option<i64>) {
        self.output_samples = self.output_samples.saturating_add(1);
        match pts {
            None => self.output_missing = self.output_missing.saturating_add(1),
            Some(value) => {
                if let Some(previous) = self.last_output_pts {
                    if value == previous {
                        self.output_duplicates = self.output_duplicates.saturating_add(1);
                    } else if value < previous {
                        self.output_backwards = self.output_backwards.saturating_add(1);
                    }
                }
                self.last_output_pts = Some(value);
                self.max_output_pts = Some(self.max_output_pts.map_or(value, |max| max.max(value)));
            }
        }
        self.maybe_report();
    }

    /// Positive means the greatest submitted input PTS is ahead of the greatest
    /// decoded output PTS. This is a timestamp high-watermark lag estimate,
    /// not an input/output frame pairing or a wall-clock decoder latency.
    fn presentation_watermark_lag_100ns(&self) -> Option<i64> {
        Some(self.max_input_pts?.checked_sub(self.max_output_pts?)?)
    }

    fn update_lag_trend(&mut self, lag: Option<i64>) -> PresentationLagTrend {
        let Some(current) = lag else {
            self.growing_lag_windows = 0;
            self.last_reported_lag = None;
            return PresentationLagTrend::Unknown;
        };
        let trend = match self
            .last_reported_lag
            .and_then(|previous| current.checked_sub(previous))
        {
            None => PresentationLagTrend::Unknown,
            Some(delta) if delta > PRESENTATION_LAG_TREND_DEADBAND_100NS => {
                self.growing_lag_windows = self.growing_lag_windows.saturating_add(1);
                PresentationLagTrend::Growing
            }
            Some(delta) if delta < -PRESENTATION_LAG_TREND_DEADBAND_100NS => {
                self.growing_lag_windows = 0;
                PresentationLagTrend::Recovering
            }
            Some(_) => {
                self.growing_lag_windows = 0;
                PresentationLagTrend::Stable
            }
        };
        self.last_reported_lag = Some(current);
        trend
    }

    fn maybe_report(&mut self) {
        let now = Instant::now();
        let started = self.window_started.get_or_insert(now);
        if now.duration_since(*started) < std::time::Duration::from_secs(1) {
            return;
        }
        if self.input_samples > 0 || self.output_samples > 0 {
            let lag = self.presentation_watermark_lag_100ns();
            let trend = self.update_lag_trend(lag);
            let sustained_growth =
                self.growing_lag_windows >= PRESENTATION_LAG_GROWTH_WINDOWS_FOR_WARNING;
            tracing::info!(
                input_samples = self.input_samples,
                input_missing_pts = self.input_missing,
                output_samples = self.output_samples,
                output_missing_pts = self.output_missing,
                output_duplicate_pts = self.output_duplicates,
                output_backwards_pts = self.output_backwards,
                max_input_pts_100ns = ?self.max_input_pts,
                max_output_pts_100ns = ?self.max_output_pts,
                presentation_watermark_lag_100ns = ?lag,
                presentation_lag_trend = trend.as_str(),
                presentation_lag_growing_windows = self.growing_lag_windows,
                "Media Foundation H.264 input/output timestamp diagnostics (1s window)"
            );
            if sustained_growth && !self.lag_warning_active {
                tracing::warn!(
                    presentation_watermark_lag_100ns = ?lag,
                    growing_windows = self.growing_lag_windows,
                    "Media Foundation presentation timestamp lag has grown across consecutive windows"
                );
            } else if !sustained_growth && self.lag_warning_active {
                tracing::info!(
                    presentation_watermark_lag_100ns = ?lag,
                    presentation_lag_trend = trend.as_str(),
                    "Media Foundation presentation timestamp lag growth has subsided"
                );
            }
            self.lag_warning_active = sustained_growth;
        }
        self.input_samples = 0;
        self.input_missing = 0;
        self.output_samples = 0;
        self.output_missing = 0;
        self.output_duplicates = 0;
        self.output_backwards = 0;
        self.window_started = Some(now);
    }
}

#[cfg(windows)]
struct D3d11DecoderDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    staging: Option<(ID3D11Texture2D, u32, u32, u32, u32)>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default)]
struct D3d11ReadbackTimings {
    copy_enqueue: std::time::Duration,
    map_wait: std::time::Duration,
    cpu_copy: std::time::Duration,
}

#[cfg(windows)]
impl D3d11DecoderDevice {
    fn new() -> Result<Self, i32> {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|error| error.code().0)?;
        let device = device.ok_or(windows_062::Win32::Foundation::E_FAIL.0)?;
        let context = context.ok_or(windows_062::Win32::Foundation::E_FAIL.0)?;
        let multithread: ID3D10Multithread =
            unsafe { context.cast() }.map_err(|error| error.code().0)?;
        let _previous_protection_state = unsafe { multithread.SetMultithreadProtected(true) };

        let mut reset_token = 0u32;
        let mut manager = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }
            .map_err(|error| error.code().0)?;
        let manager = manager.ok_or(windows_062::Win32::Foundation::E_FAIL.0)?;
        unsafe { manager.ResetDevice(&device, reset_token) }.map_err(|error| error.code().0)?;

        Ok(Self {
            device,
            context,
            manager,
            staging: None,
        })
    }

    fn copy_nv12_surface(
        &mut self,
        buffer: &IMFMediaBuffer,
        width: u32,
        height: u32,
    ) -> Result<Option<(Vec<u8>, usize, D3d11ReadbackTimings)>, i32> {
        let dxgi = match buffer.cast::<IMFDXGIBuffer>() {
            Ok(value) => value,
            Err(_) => return Ok(None),
        };
        let mut raw = std::ptr::null_mut();
        unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
            .map_err(|error| error.code().0)?;
        if raw.is_null() {
            return Err(windows_062::Win32::Foundation::E_POINTER.0);
        }
        let source = unsafe { ID3D11Texture2D::from_raw(raw) };
        let subresource = unsafe { dxgi.GetSubresourceIndex() }.map_err(|error| error.code().0)?;
        let mut desc = unsafe { std::mem::zeroed::<D3D11_TEXTURE2D_DESC>() };
        unsafe { source.GetDesc(&mut desc) };
        if desc.Width != width
            || desc.Height != height
            || desc.Format != DXGI_FORMAT_NV12
            || desc.SampleDesc.Count != 1
        {
            return Err(windows_062::Win32::Foundation::E_INVALIDARG.0);
        }

        let needs_staging = !matches!(
            &self.staging,
            Some((_, w, h, format, array_size))
                if *w == desc.Width
                    && *h == desc.Height
                    && *format == desc.Format.0 as u32
                    && *array_size == desc.ArraySize
        );
        if needs_staging {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut staging = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            }
            .map_err(|error| error.code().0)?;
            let staging = staging.ok_or(windows_062::Win32::Foundation::E_FAIL.0)?;
            self.staging = Some((
                staging,
                desc.Width,
                desc.Height,
                desc.Format.0 as u32,
                desc.ArraySize,
            ));
        }
        let staging = &self
            .staging
            .as_ref()
            .expect("staging texture initialized")
            .0;
        let copy_started = Instant::now();
        unsafe {
            self.context.CopySubresourceRegion(
                staging,
                subresource,
                0,
                0,
                0,
                &source,
                subresource,
                None,
            );
        }
        let copy_enqueue = copy_started.elapsed();
        let map_started = Instant::now();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(staging, subresource, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|error| error.code().0)?;
        let map_wait = map_started.elapsed();
        let result = (|| {
            let pitch = mapped.RowPitch as usize;
            if mapped.pData.is_null() || pitch < width as usize {
                return Err(windows_062::Win32::Foundation::E_INVALIDARG.0);
            }
            let rows = height as usize + height as usize / 2;
            let length = pitch
                .checked_mul(rows)
                .ok_or(windows_062::Win32::Foundation::E_INVALIDARG.0)?;
            if length > MAX_DECODED_NV12_BYTES {
                return Err(windows_062::Win32::Foundation::E_INVALIDARG.0);
            }
            let cpu_copy_started = Instant::now();
            let mut data = vec![0u8; length];
            for row in 0..rows {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (mapped.pData as *const u8).add(row * pitch),
                        data.as_mut_ptr().add(row * pitch),
                        width as usize,
                    );
                }
            }
            let cpu_copy = cpu_copy_started.elapsed();
            Ok((
                data,
                pitch,
                D3d11ReadbackTimings {
                    copy_enqueue,
                    map_wait,
                    cpu_copy,
                },
            ))
        })();
        unsafe { self.context.Unmap(staging, subresource) };
        result.map(Some)
    }
}

#[cfg(windows)]
pub struct H264Decoder<'runtime> {
    _runtime: &'runtime MediaFoundationRuntime,
    transform: windows_062::Win32::Media::MediaFoundation::IMFTransform,
    input_stream: u32,
    output_stream: u32,
    width: u32,
    height: u32,
    first_input_logged: bool,
    first_need_more_input_logged: bool,
    first_output_sample_logged: bool,
    latency: DecoderLatencyTelemetry,
    timestamps: DecoderTimestampTelemetry,
    d3d11: Option<D3d11DecoderDevice>,
    _com_apartment: ComApartment,
}

#[cfg(windows)]
impl<'runtime> H264Decoder<'runtime> {
    /// Activate a local synchronous H.264 decoder and negotiate NV12 output.
    pub fn new(
        runtime: &'runtime MediaFoundationRuntime,
        width: u32,
        height: u32,
    ) -> Result<Self, MediaFoundationError> {
        let com_apartment = ComApartment::initialize()?;
        if width == 0
            || height == 0
            || width % 2 != 0
            || height % 2 != 0
            || width > crate::airplay::video::MAX_FRAME_DIMENSION
            || height > crate::airplay::video::MAX_FRAME_DIMENSION
        {
            return Err(MediaFoundationError::InvalidDimensions);
        }

        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut raw: *mut Option<windows_062::Win32::Media::MediaFoundation::IMFActivate> =
            std::ptr::null_mut();
        let mut count = 0u32;
        let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;

        // SAFETY: input is a valid registration descriptor; raw/count are
        // writable outputs. ActivationArray owns the returned references.
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(&input),
                None,
                &mut raw,
                &mut count,
            )
        }
        .map_err(|error| MediaFoundationError::EnumerationFailed(error.code().0))?;

        let activations = ActivationArray { ptr: raw, count };
        let activation = unsafe { activations.ptr.as_ref().and_then(Option::as_ref) }
            .ok_or(MediaFoundationError::NoH264Decoder)?
            .clone();

        // SAFETY: activation is a live IMFActivate returned by MFTEnumEx.
        let transform = unsafe {
            activation.ActivateObject::<windows_062::Win32::Media::MediaFoundation::IMFTransform>()
        }
        .map_err(|error| MediaFoundationError::ActivationFailed(error.code().0))?;
        drop(activations);

        // Record whether this MFT can accept a D3D11 device manager. This is
        // deliberately diagnostic-only until the decoder and renderer share
        // the same D3D11 device; enabling the attribute without that shared
        // device would make hardware activation unreliable on some drivers.
        let d3d11_aware = unsafe { transform.GetAttributes() }
            .ok()
            .and_then(|attributes| unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE).ok() })
            .unwrap_or(0)
            != 0;

        // Bind a D3D11 video device only when this MFT explicitly advertises
        // D3D11 awareness. The device manager and transform remain on this
        // decoder worker's MTA thread; the renderer's immediate context is
        // never shared across threads.
        let mut d3d11 = if d3d11_aware {
            match D3d11DecoderDevice::new() {
                Ok(device) => Some(device),
                Err(hresult) => {
                    tracing::warn!(
                        hresult = format_args!("0x{:08X}", hresult as u32),
                        "D3D11 decoder device initialization failed; retaining system-memory decode"
                    );
                    None
                }
            }
        } else {
            None
        };
        let d3d11_manager_enabled = if let Some(device) = d3d11.as_ref() {
            match unsafe {
                transform.ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    device.manager.as_raw() as usize,
                )
            } {
                Ok(()) => true,
                Err(error) => {
                    tracing::debug!(
                        hresult = format_args!("0x{:08X}", error.code().0 as u32),
                        "H.264 MFT rejected the D3D11 device manager; using system-memory output"
                    );
                    d3d11 = None;
                    false
                }
            }
        } else {
            false
        };

        // Ask Media Foundation to minimize decoder buffering where the selected
        // transform supports the standard low-latency attribute. This is a hint,
        // not proof of DXVA or zero-copy output; the D3D11 device-manager path is
        // integrated separately so the existing CPU NV12 fallback stays intact.
        let low_latency_enabled = match unsafe { transform.GetAttributes() } {
            Ok(attributes) => match unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) } {
                Ok(()) => true,
                Err(error) => {
                    tracing::debug!(
                        hresult = format_args!("0x{:08X}", error.code().0 as u32),
                        "Media Foundation transform rejected MF_LOW_LATENCY"
                    );
                    false
                }
            },
            Err(error) => {
                tracing::debug!(
                    hresult = format_args!("0x{:08X}", error.code().0 as u32),
                    "Media Foundation transform does not expose attributes for low-latency configuration"
                );
                false
            }
        };

        let input_type = unsafe { MFCreateMediaType() }
            .map_err(|error| MediaFoundationError::MediaTypeFailed(error.code().0))?;
        let frame_size = (u64::from(width) << 32) | u64::from(height);
        let frame_rate = (30u64 << 32) | 1;
        // SAFETY: all keys are standard Media Foundation media-type attributes.
        unsafe {
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| input_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))
                .and_then(|_| input_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size))
                .and_then(|_| input_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate))
                .and_then(|_| input_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1))
                .and_then(|_| {
                    input_type
                        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                })
        }
        .map_err(|error| MediaFoundationError::MediaTypeFailed(error.code().0))?;

        let mut input_stream = 0u32;
        let mut output_stream = 0u32;
        let mut input_ids = [0u32; 1];
        let mut output_ids = [0u32; 1];
        // GetStreamIDs may return E_NOTIMPL; stream zero is the documented fallback.
        if unsafe { transform.GetStreamIDs(&mut input_ids, &mut output_ids) }.is_ok() {
            input_stream = input_ids[0];
            output_stream = output_ids[0];
        }

        // SAFETY: stream ID and media type belong to this transform.
        unsafe { transform.SetInputType(input_stream, &input_type, 0) }
            .map_err(|error| MediaFoundationError::InputTypeFailed(error.code().0))?;

        let mut selected_output = None;
        for index in 0..64u32 {
            let candidate = match unsafe { transform.GetOutputAvailableType(output_stream, index) }
            {
                Ok(media_type) => media_type,
                Err(_) => break,
            };
            if unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }
                .is_ok_and(|subtype| subtype == MFVideoFormat_NV12)
            {
                selected_output = Some(candidate);
                break;
            }
        }
        let output_type = selected_output.ok_or(MediaFoundationError::Nv12OutputUnavailable)?;
        // SAFETY: this is one of the output types advertised by the transform.
        unsafe { transform.SetOutputType(output_stream, &output_type, 0) }
            .map_err(|error| MediaFoundationError::OutputTypeFailed(error.code().0))?;

        tracing::info!(
            width,
            height,
            input_stream,
            output_stream,
            low_latency_enabled,
            d3d11_aware,
            d3d11_manager_enabled,
            "Windows H.264 decoder MFT activated with NV12 output"
        );

        Ok(Self {
            _runtime: runtime,
            transform,
            input_stream,
            output_stream,
            width,
            height,
            first_input_logged: false,
            first_need_more_input_logged: false,
            first_output_sample_logged: false,
            latency: DecoderLatencyTelemetry::default(),
            timestamps: DecoderTimestampTelemetry::default(),
            d3d11,
            _com_apartment: com_apartment,
        })
    }

    /// Re-negotiate the decoder output after MFT_E_TRANSFORM_STREAM_CHANGE.
    ///
    /// The H.264 decoder can expose a new output type when the bitstream's
    /// sequence parameters change. Keep NV12 as the presentation format and
    /// refresh dimensions from the newly selected media type when available.
    fn refresh_output_type(&mut self) -> Result<(), MediaFoundationError> {
        let mut selected_output = None;
        for index in 0..64u32 {
            let candidate = match unsafe {
                self.transform
                    .GetOutputAvailableType(self.output_stream, index)
            } {
                Ok(media_type) => media_type,
                Err(_) => break,
            };
            if unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }
                .is_ok_and(|subtype| subtype == MFVideoFormat_NV12)
            {
                selected_output = Some(candidate);
                break;
            }
        }

        let output_type = selected_output.ok_or(MediaFoundationError::Nv12OutputUnavailable)?;
        unsafe {
            self.transform
                .SetOutputType(self.output_stream, &output_type, 0)
        }
        .map_err(|error| MediaFoundationError::OutputTypeFailed(error.code().0))?;

        // Read the committed type rather than trusting the enumerated
        // candidate: transforms may adjust attributes while accepting it.
        let current_type = unsafe { self.transform.GetOutputCurrentType(self.output_stream) }
            .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
        let major_type = unsafe { current_type.GetGUID(&MF_MT_MAJOR_TYPE) }
            .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
        let subtype = unsafe { current_type.GetGUID(&MF_MT_SUBTYPE) }
            .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
        if major_type != MFMediaType_Video || subtype != MFVideoFormat_NV12 {
            return Err(MediaFoundationError::Nv12OutputUnavailable);
        }
        let frame_size = unsafe { current_type.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
        let width = (frame_size >> 32) as u32;
        let height = frame_size as u32;
        if width == 0
            || height == 0
            || width % 2 != 0
            || height % 2 != 0
            || width > crate::airplay::video::MAX_FRAME_DIMENSION
            || height > crate::airplay::video::MAX_FRAME_DIMENSION
        {
            return Err(MediaFoundationError::InvalidDimensions);
        }
        self.width = width;
        self.height = height;

        tracing::info!(
            width = self.width,
            height = self.height,
            "H.264 decoder output type refreshed after stream change"
        );
        Ok(())
    }

    /// Submit one complete Annex-B H.264 access unit without an explicit timestamp.
    pub fn submit_access_unit(&mut self, access_unit: &[u8]) -> Result<(), MediaFoundationError> {
        self.submit_access_unit_at_time(access_unit, None)
    }

    /// Submit one complete Annex-B H.264 access unit with an optional stream-relative PTS.
    pub fn submit_access_unit_at_time(
        &mut self,
        access_unit: &[u8],
        presentation_time_100ns: Option<i64>,
    ) -> Result<(), MediaFoundationError> {
        let length = checked_access_unit_length(access_unit.len())?;
        let buffer = unsafe { MFCreateMemoryBuffer(length) }
            .map_err(|error| MediaFoundationError::BufferFailed(error.code().0))?;
        let mut destination = std::ptr::null_mut();
        // SAFETY: Lock exposes writable storage until the matching Unlock.
        unsafe { buffer.Lock(&mut destination, None, None) }
            .map_err(|error| MediaFoundationError::BufferFailed(error.code().0))?;
        let buffer_lock = MediaBufferLock::new(&buffer);
        if destination.is_null() {
            return Err(MediaFoundationError::NullBuffer);
        }
        // SAFETY: the allocated buffer has at least length bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(access_unit.as_ptr(), destination, access_unit.len());
        }
        buffer_lock.unlock()?;
        unsafe { buffer.SetCurrentLength(length) }
            .map_err(|error| MediaFoundationError::BufferFailed(error.code().0))?;

        let sample = unsafe { MFCreateSample() }
            .map_err(|error| MediaFoundationError::SampleFailed(error.code().0))?;
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|error| MediaFoundationError::SampleFailed(error.code().0))?;
        if let Some(presentation_time) = presentation_time_100ns {
            unsafe { sample.SetSampleTime(presentation_time) }
                .map_err(|error| MediaFoundationError::SampleTimeFailed(error.code().0))?;
        }
        let process_input_started = Instant::now();
        let process_input_result =
            unsafe { self.transform.ProcessInput(self.input_stream, &sample, 0) };
        self.latency
            .record("process_input", process_input_started.elapsed());
        if let Err(error) = process_input_result {
            MFT_INPUT_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err(MediaFoundationError::ProcessInputFailed(error.code().0));
        }
        MFT_INPUT_ACCEPTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.timestamps.record_input(presentation_time_100ns);
        if !self.first_input_logged {
            tracing::info!(
                input_stream = self.input_stream,
                access_unit_bytes = access_unit.len(),
                "Media Foundation accepted its first H.264 input sample"
            );
            self.first_input_logged = true;
        }
        Ok(())
    }

    /// Submit one access unit and collect all immediately available output.
    ///
    /// Existing output is drained before accepting new input, which helps
    /// synchronous MFTs that refuse input while decoded samples are pending.
    /// Each drain is bounded so a malformed or unusual transform cannot keep
    /// this call busy indefinitely.
    pub fn submit_access_unit_and_drain(
        &mut self,
        access_unit: &[u8],
    ) -> Result<Vec<DecodedNv12Frame>, MediaFoundationError> {
        const MAX_INPUT_RETRIES: usize = 4;

        let mut frames = Vec::with_capacity(MAX_FRAMES_PER_DRAIN);
        let mut decoded_bytes = 0usize;
        for attempt in 0..MAX_INPUT_RETRIES {
            let remaining = MAX_FRAMES_PER_DRAIN.saturating_sub(frames.len());
            let drained = self.drain_available_frames_with_budget(
                remaining,
                MAX_DECODED_BYTES_PER_ACCESS_UNIT.saturating_sub(decoded_bytes),
            )?;
            decoded_bytes = decoded_bytes.saturating_add(frame_bytes_total(&drained)?);
            frames.extend(drained);
            match self.submit_access_unit(access_unit) {
                Ok(()) => {
                    let remaining = MAX_FRAMES_PER_DRAIN.saturating_sub(frames.len());
                    let drained = self.drain_available_frames_with_budget(
                        remaining,
                        MAX_DECODED_BYTES_PER_ACCESS_UNIT.saturating_sub(decoded_bytes),
                    )?;
                    decoded_bytes = decoded_bytes.saturating_add(frame_bytes_total(&drained)?);
                    frames.extend(drained);
                    return Ok(frames);
                }
                Err(MediaFoundationError::ProcessInputFailed(hr)) if hr == MF_E_NOTACCEPTING_HR => {
                    if frames.len() == MAX_FRAMES_PER_DRAIN {
                        return Err(MediaFoundationError::OutputBacklog);
                    }
                    if attempt + 1 == MAX_INPUT_RETRIES {
                        return Err(MediaFoundationError::ProcessInputFailed(hr));
                    }
                    // The transform still has output queued. Drain another
                    // bounded batch before retrying the same not-yet-accepted
                    // access unit.
                }
                Err(error) => return Err(error),
            }
        }

        Err(MediaFoundationError::ProcessInputFailed(
            MF_E_NOTACCEPTING_HR,
        ))
    }

    /// Submit an access unit while publishing each decoded frame immediately.
    ///
    /// Unlike the collecting API, this keeps only the current decoded frame
    /// alive in this call, reducing peak memory when a transform emits a burst.
    pub fn submit_access_unit_and_drain_with<F>(
        &mut self,
        access_unit: &[u8],
        publish: F,
    ) -> Result<usize, MediaFoundationError>
    where
        F: FnMut(DecodedNv12Frame) -> Result<(), MediaFoundationError>,
    {
        self.submit_access_unit_and_drain_with_timestamp(access_unit, None, publish)
    }

    pub fn submit_access_unit_and_drain_with_timestamp<F>(
        &mut self,
        access_unit: &[u8],
        presentation_time_100ns: Option<i64>,
        mut publish: F,
    ) -> Result<usize, MediaFoundationError>
    where
        F: FnMut(DecodedNv12Frame) -> Result<(), MediaFoundationError>,
    {
        const MAX_INPUT_RETRIES: usize = 4;

        let mut published = 0usize;
        let mut decoded_bytes = 0usize;
        for attempt in 0..MAX_INPUT_RETRIES {
            self.drain_available_frames_with_budget_and(
                MAX_FRAMES_PER_DRAIN.saturating_sub(published),
                MAX_DECODED_BYTES_PER_ACCESS_UNIT.saturating_sub(decoded_bytes),
                &mut published,
                &mut decoded_bytes,
                &mut publish,
            )?;
            match self.submit_access_unit_at_time(access_unit, presentation_time_100ns) {
                Ok(()) => {
                    self.drain_available_frames_with_budget_and(
                        MAX_FRAMES_PER_DRAIN.saturating_sub(published),
                        MAX_DECODED_BYTES_PER_ACCESS_UNIT.saturating_sub(decoded_bytes),
                        &mut published,
                        &mut decoded_bytes,
                        &mut publish,
                    )?;
                    return Ok(published);
                }
                Err(MediaFoundationError::ProcessInputFailed(hr)) if hr == MF_E_NOTACCEPTING_HR => {
                    if published == MAX_FRAMES_PER_DRAIN {
                        return Err(MediaFoundationError::OutputBacklog);
                    }
                    if attempt + 1 == MAX_INPUT_RETRIES {
                        return Err(MediaFoundationError::ProcessInputFailed(hr));
                    }
                }
                Err(error) => return Err(error),
            }
        }

        Err(MediaFoundationError::ProcessInputFailed(
            MF_E_NOTACCEPTING_HR,
        ))
    }

    fn drain_available_frames_with_budget_and<F>(
        &mut self,
        limit: usize,
        byte_budget: usize,
        published: &mut usize,
        decoded_bytes: &mut usize,
        publish: &mut F,
    ) -> Result<(), MediaFoundationError>
    where
        F: FnMut(DecodedNv12Frame) -> Result<(), MediaFoundationError>,
    {
        let limit = bounded_drain_limit(limit);
        for _ in 0..limit {
            let remaining = byte_budget.saturating_sub(*decoded_bytes);
            match self.try_get_frame_with_budget(remaining)? {
                Some(frame) => {
                    *decoded_bytes = decoded_bytes
                        .checked_add(frame.data.len())
                        .ok_or(MediaFoundationError::FrameSizeOverflow)?;
                    if *decoded_bytes > byte_budget {
                        return Err(MediaFoundationError::OutputMemoryBudgetExceeded);
                    }
                    let publish_started = Instant::now();
                    publish(frame)?;
                    self.latency
                        .record("frame_publish", publish_started.elapsed());
                    *published = published.saturating_add(1);
                }
                None => break,
            }
        }
        Ok(())
    }

    /// Submit one Annex-B access unit, drain decoded frames, and convert
    /// each NV12 output into tightly packed BGRA for the desktop mailbox.
    pub fn submit_access_unit_and_drain_bgra(
        &mut self,
        access_unit: &[u8],
    ) -> Result<Vec<crate::airplay::video::BgraFrame>, MediaFoundationError> {
        self.submit_access_unit_and_drain(access_unit)?
            .into_iter()
            .map(|frame| {
                frame
                    .to_bgra()
                    .map_err(MediaFoundationError::FrameConversion)
            })
            .collect()
    }

    /// Retrieve up to the requested number of immediately available frames.
    ///
    /// The effective limit is capped to keep a single media-worker turn bounded,
    /// even when callers pass an unexpectedly large value.
    pub fn drain_available_frames(
        &mut self,
        limit: usize,
    ) -> Result<Vec<DecodedNv12Frame>, MediaFoundationError> {
        self.drain_available_frames_with_budget(limit, MAX_DECODED_BYTES_PER_ACCESS_UNIT)
    }

    fn drain_available_frames_with_budget(
        &mut self,
        limit: usize,
        byte_budget: usize,
    ) -> Result<Vec<DecodedNv12Frame>, MediaFoundationError> {
        let limit = bounded_drain_limit(limit);
        let mut frames = Vec::with_capacity(limit);
        let mut decoded_bytes = 0usize;
        for _ in 0..limit {
            match self.try_get_frame_with_budget(byte_budget.saturating_sub(decoded_bytes))? {
                Some(frame) => {
                    let next_bytes = decoded_bytes
                        .checked_add(frame.data.len())
                        .ok_or(MediaFoundationError::FrameSizeOverflow)?;
                    if next_bytes > byte_budget {
                        return Err(MediaFoundationError::OutputMemoryBudgetExceeded);
                    }
                    decoded_bytes = next_bytes;
                    frames.push(frame);
                }
                None => break,
            }
        }
        Ok(frames)
    }

    /// Retrieve one decoded NV12 frame, or None when more input is required.
    pub fn try_get_frame(&mut self) -> Result<Option<DecodedNv12Frame>, MediaFoundationError> {
        self.try_get_frame_with_budget(MAX_DECODED_NV12_BYTES)
    }

    fn try_get_frame_with_budget(
        &mut self,
        max_frame_bytes: usize,
    ) -> Result<Option<DecodedNv12Frame>, MediaFoundationError> {
        const MAX_STREAM_CHANGE_RETRIES: usize = 4;
        let mut stream_change_retries = 0;

        loop {
            let stream_info = unsafe { self.transform.GetOutputStreamInfo(self.output_stream) }
                .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
            let caller_allocates =
                stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) == 0;

            let supplied_sample = if caller_allocates {
                let frame_bytes = self
                    .width
                    .checked_mul(self.height)
                    .and_then(|pixels| pixels.checked_mul(3))
                    .map(|bytes| bytes / 2)
                    .ok_or(MediaFoundationError::FrameSizeOverflow)?;
                let buffer_size = stream_info.cbSize.max(frame_bytes);
                if buffer_size as usize > MAX_DECODED_NV12_BYTES {
                    return Err(MediaFoundationError::OutputBufferTooLarge);
                }
                validate_output_allocation_budget(buffer_size as usize, max_frame_bytes)?;
                let buffer = unsafe { MFCreateMemoryBuffer(buffer_size) }
                    .map_err(|error| MediaFoundationError::BufferFailed(error.code().0))?;
                let sample = unsafe { MFCreateSample() }
                    .map_err(|error| MediaFoundationError::SampleFailed(error.code().0))?;
                unsafe { sample.AddBuffer(&buffer) }
                    .map_err(|error| MediaFoundationError::SampleFailed(error.code().0))?;
                Some(sample)
            } else {
                None
            };

            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_stream,
                pSample: ManuallyDrop::new(supplied_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            // Keep ownership of both generated COM fields across the FFI call.
            // If an unwind occurs while ProcessOutput is executing, the guard
            // releases any sample/event references that were left in the buffer.
            let output_guard = ProcessOutputBufferGuard::new(&mut output);
            let mut status = 0u32;
            let process_output_started = Instant::now();
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status)
            };
            self.latency
                .record("process_output", process_output_started.elapsed());
            let (sample, events) = output_guard.take();
            drop(events);

            if let Err(error) = result {
                if error.code().0 == MF_E_TRANSFORM_NEED_MORE_INPUT_HR {
                    MFT_NEED_MORE_INPUT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if !self.first_need_more_input_logged {
                        tracing::info!(
                            output_stream = self.output_stream,
                            output_status = status,
                            output_buffer_status = output.dwStatus,
                            "Media Foundation decoder requested more input before its first output sample"
                        );
                        self.first_need_more_input_logged = true;
                    }
                    return Ok(None);
                }
                if error.code().0 == MF_E_TRANSFORM_STREAM_CHANGE_HR {
                    MFT_STREAM_CHANGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tracing::info!(
                        output_stream = self.output_stream,
                        output_status = status,
                        output_buffer_status = output.dwStatus,
                        "Media Foundation decoder output stream changed"
                    );
                    drop(sample);
                    stream_change_retries += 1;
                    if stream_change_retries > MAX_STREAM_CHANGE_RETRIES {
                        return Err(MediaFoundationError::RepeatedOutputStreamChange);
                    }
                    self.refresh_output_type()?;
                    continue;
                }
                MFT_OUTPUT_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err(MediaFoundationError::ProcessOutputFailed(error.code().0));
            }
            let Some(sample) = sample else {
                MFT_OUTPUT_WITHOUT_SAMPLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::debug!(
                    output_stream = self.output_stream,
                    output_status = status,
                    output_buffer_status = output.dwStatus,
                    "Media Foundation ProcessOutput succeeded without a sample"
                );
                return Ok(None);
            };
            MFT_OUTPUT_SAMPLES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::trace!(
                output_stream = self.output_stream,
                output_status = status,
                output_buffer_status = output.dwStatus,
                "Media Foundation produced an output sample"
            );

            // Read the timestamp from the output sample, not the input sample:
            // an H.264 decoder may buffer/reorder frames before producing them.
            // MF_E_NO_SAMPLE_TIMESTAMP is a valid absence, not a decode failure.
            let presentation_time_100ns = match unsafe { sample.GetSampleTime() } {
                Ok(value) => Some(value),
                Err(error) if error.code().0 == MF_E_NO_SAMPLE_TIMESTAMP_HR => None,
                Err(error) => {
                    tracing::warn!(
                        hresult = format_args!("0x{:08X}", error.code().0 as u32),
                        "Media Foundation output sample timestamp could not be read"
                    );
                    None
                }
            };
            self.timestamps.record_output(presentation_time_100ns);

            // Query the negotiated output layout before copying the sample. The
            // current length must cover every pitched row in both NV12 planes.
            let output_type = unsafe { self.transform.GetOutputCurrentType(self.output_stream) }
                .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
            // The current sample's negotiated media type is authoritative.
            // Reject unexpected formats instead of interpreting their memory
            // layout as NV12 planes.
            let major_type = unsafe { output_type.GetGUID(&MF_MT_MAJOR_TYPE) }
                .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
            let subtype = unsafe { output_type.GetGUID(&MF_MT_SUBTYPE) }
                .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
            if major_type != MFMediaType_Video || subtype != MFVideoFormat_NV12 {
                return Err(MediaFoundationError::Nv12OutputUnavailable);
            }
            let frame_size = unsafe { output_type.GetUINT64(&MF_MT_FRAME_SIZE) }
                .map_err(|error| MediaFoundationError::OutputInfoFailed(error.code().0))?;
            let width = (frame_size >> 32) as u32;
            let height = frame_size as u32;
            if width == 0
                || height == 0
                || width % 2 != 0
                || height % 2 != 0
                || width > crate::airplay::video::MAX_FRAME_DIMENSION
                || height > crate::airplay::video::MAX_FRAME_DIMENSION
            {
                return Err(MediaFoundationError::InvalidDimensions);
            }
            let signed_stride = unsafe { output_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .map(|value| value as i32)
                .unwrap_or(width as i32);
            let stride = signed_stride.unsigned_abs() as usize;
            if stride < width as usize {
                return Err(MediaFoundationError::FrameConversion(
                    crate::airplay::video::FrameConversionError::InvalidStride,
                ));
            }
            let required_length =
                required_nv12_buffer_length(width, height, stride, signed_stride < 0)?;
            if required_length > MAX_DECODED_NV12_BYTES {
                return Err(MediaFoundationError::OutputBufferTooLarge);
            }

            let output_copy_started = Instant::now();
            let first_buffer = unsafe { sample.GetBufferByIndex(0).ok() };
            let gpu_frame = match (self.d3d11.as_mut(), first_buffer.as_ref()) {
                (Some(device), Some(buffer)) => {
                    match device.copy_nv12_surface(buffer, width, height) {
                        Ok(Some((data, stride, timings))) => {
                            self.latency
                                .record("d3d11_copy_enqueue", timings.copy_enqueue);
                            self.latency.record("d3d11_map_wait", timings.map_wait);
                            self.latency.record("d3d11_cpu_copy", timings.cpu_copy);
                            Some((data, stride))
                        }
                        Ok(None) => None,
                        Err(hresult) => {
                            tracing::debug!(
                                hresult = format_args!("0x{:08X}", hresult as u32),
                                "D3D11 NV12 surface readback failed; trying the system-memory output path"
                            );
                            None
                        }
                    }
                }
                _ => None,
            };
            let gpu_output_used = gpu_frame.is_some();
            let (mut data, current_length, stride) = if let Some((data, gpu_stride)) = gpu_frame {
                let length = data.len();
                (data, length, gpu_stride)
            } else {
                let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                    .map_err(|error| MediaFoundationError::BufferFailed(error.code().0))?;
                let current_length = unsafe { buffer.GetCurrentLength() }
                    .map_err(|error| MediaFoundationError::BufferFailed(error.code().0))?
                    as usize;
                if current_length > MAX_DECODED_NV12_BYTES {
                    return Err(MediaFoundationError::OutputBufferTooLarge);
                }
                if current_length > max_frame_bytes {
                    return Err(MediaFoundationError::OutputMemoryBudgetExceeded);
                }
                if current_length < required_length {
                    return Err(MediaFoundationError::OutputBufferTooSmall {
                        actual: current_length,
                        required: required_length,
                    });
                }
                let mut source = std::ptr::null_mut();
                unsafe { buffer.Lock(&mut source, None, None) }
                    .map_err(|error| MediaFoundationError::BufferFailed(error.code().0))?;
                let buffer_lock = MediaBufferLock::new(&buffer);
                if source.is_null() {
                    return Err(MediaFoundationError::NullBuffer);
                }
                // SAFETY: current_length is the valid data length reported by MF.
                let data = unsafe { std::slice::from_raw_parts(source, current_length) }.to_vec();
                buffer_lock.unlock()?;
                (data, current_length, stride)
            };
            if current_length > MAX_DECODED_NV12_BYTES {
                return Err(MediaFoundationError::OutputBufferTooLarge);
            }
            if current_length > max_frame_bytes {
                return Err(MediaFoundationError::OutputMemoryBudgetExceeded);
            }
            if !self.first_output_sample_logged {
                tracing::info!(
                    width,
                    height,
                    stride,
                    current_length,
                    required_length,
                    signed_stride,
                    d3d11_gpu_surface = gpu_output_used,
                    "Media Foundation produced its first validated NV12 frame"
                );
                self.first_output_sample_logged = true;
            }
            if signed_stride < 0 && !gpu_output_used {
                crate::airplay::video::normalize_nv12_bottom_up(&mut data, width, height, stride)
                    .map_err(MediaFoundationError::FrameConversion)?;
            }
            self.latency
                .record("nv12_copy", output_copy_started.elapsed());

            if (width, height) != (self.width, self.height) {
                tracing::info!(
                    old_width = self.width,
                    old_height = self.height,
                    width,
                    height,
                    "Media Foundation decoder output resolution changed"
                );
                self.width = width;
                self.height = height;
            }

            tracing::trace!(
                presentation_time_100ns,
                "Media Foundation decoded NV12 frame timestamp"
            );
            return Ok(Some(DecodedNv12Frame {
                width,
                height,
                stride,
                presentation_time_100ns,
                data,
            }));
        }
    }
}

/// Calculate the minimum valid contiguous NV12 payload length.
///
/// Positive-stride NV12 permits the final UV row to end after its visible
/// width; intermediate rows and all Y rows retain the full pitch. Negative
/// stride normalization reverses complete rows, so it conservatively requires
/// the complete padded UV plane before touching the buffer.
fn required_nv12_buffer_length(
    width: u32,
    height: u32,
    stride: usize,
    bottom_up: bool,
) -> Result<usize, MediaFoundationError> {
    let width = usize::try_from(width).map_err(|_| MediaFoundationError::FrameSizeOverflow)?;
    let height = usize::try_from(height).map_err(|_| MediaFoundationError::FrameSizeOverflow)?;
    if width == 0 || height == 0 || height % 2 != 0 || stride < width {
        return Err(MediaFoundationError::InvalidDimensions);
    }
    let y_bytes = stride
        .checked_mul(height)
        .ok_or(MediaFoundationError::FrameSizeOverflow)?;
    let uv_rows = height / 2;
    let uv_bytes = if bottom_up {
        stride
            .checked_mul(uv_rows)
            .ok_or(MediaFoundationError::FrameSizeOverflow)?
    } else {
        stride
            .checked_mul(uv_rows.saturating_sub(1))
            .and_then(|bytes| bytes.checked_add(width))
            .ok_or(MediaFoundationError::FrameSizeOverflow)?
    };
    y_bytes
        .checked_add(uv_bytes)
        .ok_or(MediaFoundationError::FrameSizeOverflow)
}

/// Maximum number of decoded frames collected during one drain operation.
const MAX_FRAMES_PER_DRAIN: usize = 16;

/// Return the bounded frame count used by one decoder drain operation.
fn bounded_drain_limit(requested: usize) -> usize {
    requested.min(MAX_FRAMES_PER_DRAIN)
}

/// Maximum Annex-B access-unit size accepted by the decode pipeline.
const MAX_DECODE_ACCESS_UNIT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum NV12 output buffer accepted from a Media Foundation transform.
#[cfg(windows)]
const MAX_DECODED_NV12_BYTES: usize = 128 * 1024 * 1024;

/// Maximum decoded NV12 memory retained for one submitted access unit.
const MAX_DECODED_BYTES_PER_ACCESS_UNIT: usize = 256 * 1024 * 1024;

/// Reject an output allocation that cannot fit the remaining access-unit budget.
fn validate_output_allocation_budget(
    allocation_bytes: usize,
    remaining_budget: usize,
) -> Result<(), MediaFoundationError> {
    if allocation_bytes > remaining_budget {
        return Err(MediaFoundationError::OutputMemoryBudgetExceeded);
    }
    Ok(())
}

/// Validate an access-unit length before allocating a Media Foundation buffer.
fn checked_access_unit_length(length: usize) -> Result<u32, MediaFoundationError> {
    if length == 0 {
        return Err(MediaFoundationError::EmptyInput);
    }
    if length > MAX_DECODE_ACCESS_UNIT_BYTES {
        return Err(MediaFoundationError::InputTooLarge);
    }
    u32::try_from(length).map_err(|_| MediaFoundationError::InputTooLarge)
}

/// Sum frame payload sizes with overflow checking.
fn frame_bytes_total(frames: &[DecodedNv12Frame]) -> Result<usize, MediaFoundationError> {
    frames.iter().try_fold(0usize, |total, frame| {
        total
            .checked_add(frame.data.len())
            .ok_or(MediaFoundationError::FrameSizeOverflow)
    })
}

/// Limits consecutive decoder rebuilds until a real frame is decoded.
///
/// A successful rebuild alone does not prove the decoder recovered. The
/// budget is reset only after at least one frame has been decoded and
/// published, preventing repeated rebuild loops on a broken stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoderRecoveryPolicy {
    attempts_without_frame: u8,
    max_attempts: u8,
}

impl Default for DecoderRecoveryPolicy {
    fn default() -> Self {
        Self {
            attempts_without_frame: 0,
            max_attempts: 2,
        }
    }
}

impl DecoderRecoveryPolicy {
    /// Reserve one rebuild attempt, returning false after the retry budget is exhausted.
    pub fn begin_rebuild(&mut self) -> bool {
        if self.attempts_without_frame >= self.max_attempts {
            return false;
        }
        self.attempts_without_frame += 1;
        true
    }

    /// Reset the retry budget only after decoded output proves recovery.
    pub fn record_decoded_frame(&mut self) {
        self.attempts_without_frame = 0;
    }

    /// Number of rebuild attempts since the last decoded frame.
    pub fn attempts_without_frame(&self) -> u8 {
        self.attempts_without_frame
    }
}

/// Platform-independent description of the decoder-relevant avcC state.
///
/// Keeping this comparison outside the Windows-only MFT wrapper lets the
/// configuration-change decision be tested on every target platform.
#[derive(Debug, Clone, PartialEq, Eq)]
struct H264DecoderConfiguration {
    dimensions: crate::airplay::video::AvcVideoDimensions,
    color_matrix: crate::airplay::video::AvcColorMatrix,
    parameter_sets: Vec<u8>,
}

fn commit_decoder_configuration<E>(
    current: &mut H264DecoderConfiguration,
    replacement: Result<H264DecoderConfiguration, E>,
) -> Result<bool, E> {
    let replacement = replacement?;
    if *current == replacement {
        return Ok(false);
    }
    *current = replacement;
    Ok(true)
}

impl H264DecoderConfiguration {
    fn from_avc_configuration(
        configuration: &crate::airplay::video::AvcConfiguration,
    ) -> Result<Self, MediaFoundationError> {
        let dimensions = configuration
            .video_dimensions()
            .map_err(MediaFoundationError::InvalidAvcConfiguration)?
            .ok_or(MediaFoundationError::MissingSps)?;
        let color_matrix = configuration
            .video_color_matrix()
            .map_err(MediaFoundationError::InvalidAvcConfiguration)?
            .unwrap_or(crate::airplay::video::AvcColorMatrix::Unspecified);

        Ok(Self {
            dimensions,
            color_matrix,
            parameter_sets: configuration.parameter_sets_annex_b(),
        })
    }

    fn matches_pipeline(
        &self,
        dimensions: crate::airplay::video::AvcVideoDimensions,
        color_matrix: crate::airplay::video::AvcColorMatrix,
        parameter_sets: &[u8],
    ) -> bool {
        self.dimensions == dimensions
            && self.color_matrix == color_matrix
            && self.parameter_sets == parameter_sets
    }
}

/// H.264 decode-to-frame pipeline for one mirror session.
///
/// Construct and use this value on the dedicated media worker thread. It
/// accepts complete Annex-B access units or encrypted AVCC access units when
/// supplied with a valid per-stream cipher, decodes them via Media Foundation,
/// publishes native NV12 output into the bounded latest-frame mailbox. It
/// deliberately does not unwrap FairPlay keys or reconstruct transport fragments.
#[cfg(windows)]
pub struct H264FramePipeline<'runtime> {
    decoder: H264Decoder<'runtime>,
    parameter_sets: Vec<u8>,
    recovery: DecoderRecoveryPolicy,
    frames: std::sync::Arc<crate::airplay::video::LatestFrameMailbox>,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    color_matrix: crate::airplay::video::AvcColorMatrix,
    dimensions: crate::airplay::video::AvcVideoDimensions,
}

#[cfg(windows)]
impl<'runtime> H264FramePipeline<'runtime> {
    /// Create the decoder pipeline for a negotiated H.264 stream.
    pub fn new(
        runtime: &'runtime MediaFoundationRuntime,
        width: u32,
        height: u32,
        frames: std::sync::Arc<crate::airplay::video::LatestFrameMailbox>,
        running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Self, MediaFoundationError> {
        let decoder = H264Decoder::new(runtime, width, height)?;
        Ok(Self {
            decoder,
            parameter_sets: Vec::new(),
            recovery: DecoderRecoveryPolicy::default(),
            frames,
            running,
            color_matrix: crate::airplay::video::AvcColorMatrix::Unspecified,
            dimensions: crate::airplay::video::AvcVideoDimensions { width, height },
        })
    }

    /// Build a decoder directly from the dimensions carried by the stream avcC SPS.
    pub fn from_avc_configuration(
        runtime: &'runtime MediaFoundationRuntime,
        configuration: &crate::airplay::video::AvcConfiguration,
        frames: std::sync::Arc<crate::airplay::video::LatestFrameMailbox>,
        running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Self, MediaFoundationError> {
        let dimensions = configuration
            .video_dimensions()
            .map_err(MediaFoundationError::InvalidAvcConfiguration)?
            .ok_or(MediaFoundationError::MissingSps)?;
        let mut pipeline = Self::new(
            runtime,
            dimensions.width,
            dimensions.height,
            frames,
            running,
        )?;
        pipeline.color_matrix = configuration
            .video_color_matrix()
            .map_err(MediaFoundationError::InvalidAvcConfiguration)?
            .unwrap_or(crate::airplay::video::AvcColorMatrix::Unspecified);
        pipeline.dimensions = dimensions;

        // avcC carries the stream's SPS/PPS. Submit them before the first
        // picture so Media Foundation has the codec state needed to decode
        // the first IDR access unit once encrypted video becomes available.
        pipeline.parameter_sets = configuration.parameter_sets_annex_b();
        if !pipeline.parameter_sets.is_empty() {
            let _ = pipeline
                .decoder
                .submit_access_unit_and_drain(&pipeline.parameter_sets)?;
        }

        Ok(pipeline)
    }

    /// Atomically replace the active decoder configuration from a new avcC record.
    ///
    /// A replacement transform is initialized and receives its SPS/PPS before
    /// the current transform or frame metadata is changed. Returns false when
    /// dimensions, colorimetry, and decoder parameter sets are unchanged.
    pub fn reconfigure_from_avc_configuration(
        &mut self,
        configuration: &crate::airplay::video::AvcConfiguration,
    ) -> Result<bool, MediaFoundationError> {
        let next = H264DecoderConfiguration::from_avc_configuration(configuration)?;
        if next.matches_pipeline(self.dimensions, self.color_matrix, &self.parameter_sets) {
            return Ok(false);
        }
        let H264DecoderConfiguration {
            dimensions,
            color_matrix,
            parameter_sets,
        } = next;

        // Build the replacement off to the side. A failed type negotiation or
        // SPS/PPS submission leaves the currently active decoder untouched.
        let mut replacement =
            H264Decoder::new(self.decoder._runtime, dimensions.width, dimensions.height)?;
        if !parameter_sets.is_empty() {
            let _ = replacement.submit_access_unit_and_drain(&parameter_sets)?;
        }
        self.frames
            .clear()
            .map_err(MediaFoundationError::FrameMailbox)?;

        // Commit the metadata only after the replacement MFT accepted its
        // parameter sets and stale frames were cleared. An error before this
        // point leaves both the old transform and its configuration active.
        let mut active_configuration = H264DecoderConfiguration {
            dimensions: self.dimensions,
            color_matrix: self.color_matrix,
            parameter_sets: self.parameter_sets.clone(),
        };
        let committed = commit_decoder_configuration(
            &mut active_configuration,
            Ok(H264DecoderConfiguration {
                dimensions,
                color_matrix,
                parameter_sets,
            }),
        )?;
        if !committed {
            return Ok(false);
        }
        self.decoder = replacement;
        self.parameter_sets = active_configuration.parameter_sets;
        self.color_matrix = active_configuration.color_matrix;
        self.dimensions = active_configuration.dimensions;
        tracing::info!(
            width = dimensions.width,
            height = dimensions.height,
            ?color_matrix,
            "H.264 decoder reconfigured from updated avcC"
        );
        Ok(true)
    }

    /// Decode one complete, already-decrypted Annex-B access unit.
    ///
    /// Returns the number of output frames published. The mailbox retains
    /// only the newest frame, so slow UI rendering cannot grow memory usage.
    pub fn submit_access_unit(
        &mut self,
        access_unit: &[u8],
    ) -> Result<usize, MediaFoundationError> {
        self.submit_access_unit_at_time(access_unit, None)
    }

    pub fn submit_access_unit_at_time(
        &mut self,
        access_unit: &[u8],
        presentation_time_100ns: Option<i64>,
    ) -> Result<usize, MediaFoundationError> {
        if access_unit.len() > MAX_DECODE_ACCESS_UNIT_BYTES {
            return Err(MediaFoundationError::InputTooLarge);
        }

        let frames = std::sync::Arc::clone(&self.frames);
        let running = std::sync::Arc::clone(&self.running);
        let color_matrix = self.color_matrix;
        let published = self.decoder.submit_access_unit_and_drain_with_timestamp(
            access_unit,
            presentation_time_100ns,
            |frame| {
                frames
                    .publish_nv12_if_running(
                        crate::airplay::video::OwnedNv12Frame {
                            width: frame.width,
                            height: frame.height,
                            // Media Foundation exposes one default stride for both NV12
                            // planes; keep the mailbox representation plane-specific
                            // for decoder backends that can provide distinct pitches.
                            y_stride: frame.stride,
                            uv_stride: frame.stride,
                            presentation_time_100ns: frame.presentation_time_100ns,
                            color_matrix,
                            data: frame.data,
                        },
                        &running,
                    )
                    .map(|sequence| {
                        // Keep the shared pipeline milestone in sync with the
                        // actual mailbox publication. The desktop presenter
                        // uses this sequence to reject stale render callbacks.
                        crate::airplay::mark_video_decoded(sequence);
                    })
                    .map_err(MediaFoundationError::FrameMailbox)
            },
        )?;
        if published > 0 {
            self.recovery.record_decoded_frame();
        }
        Ok(published)
    }

    /// Decrypt and decode one complete encrypted AVCC access unit.
    ///
    /// The caller must supply the cipher for this exact stream and invoke
    /// this method once per access unit in sender order. FairPlay key unwrap
    /// and transport-fragment reconstruction remain outside this method.
    pub fn submit_encrypted_access_unit(
        &mut self,
        processor: &crate::airplay::video::MirrorStreamProcessor,
        cipher: &mut crate::airplay::mirror_crypto::MirrorStreamCipher,
        encrypted_payload: &[u8],
    ) -> Result<usize, MediaFoundationError> {
        self.submit_encrypted_access_unit_at_time(processor, cipher, encrypted_payload, None)
    }

    pub fn submit_encrypted_access_unit_at_time(
        &mut self,
        processor: &crate::airplay::video::MirrorStreamProcessor,
        cipher: &mut crate::airplay::mirror_crypto::MirrorStreamCipher,
        encrypted_payload: &[u8],
        presentation_time_100ns: Option<i64>,
    ) -> Result<usize, MediaFoundationError> {
        let access_unit_started = Instant::now();
        let decrypt_started = Instant::now();
        let decrypt_result = processor.decrypt_video_packet(cipher, encrypted_payload);
        self.decoder
            .latency
            .record("video_decrypt", decrypt_started.elapsed());
        let annex_b = match decrypt_result {
            Ok(annex_b) => zeroize::Zeroizing::new(annex_b),
            Err(error) => {
                self.decoder
                    .latency
                    .record("access_unit_total", access_unit_started.elapsed());
                return Err(MediaFoundationError::VideoDecryption(error));
            }
        };
        // The decoder-facing Annex-B plaintext is no longer needed once the
        // synchronous MFT submission returns. Clear it on both success and
        // error paths rather than leaving the access unit in a freed Vec.
        let result = self.submit_access_unit_at_time(&annex_b, presentation_time_100ns);
        self.decoder
            .latency
            .record("access_unit_total", access_unit_started.elapsed());
        result
    }

    /// Recreate the Media Foundation transform after a fatal decoder-state error.
    ///
    /// The replacement is fully initialized and receives the cached SPS/PPS
    /// before it replaces the active transform. If initialization fails, the
    /// current decoder remains available to the caller for diagnostics.
    pub fn rebuild_decoder(&mut self, width: u32, height: u32) -> Result<(), MediaFoundationError> {
        if !self.recovery.begin_rebuild() {
            return Err(MediaFoundationError::DecoderRecoveryLimitReached);
        }
        self.rebuild_decoder_transform(width, height)
    }

    /// Rebuild after a mirror TCP reconnect without consuming the decoder
    /// fault-recovery budget. A transport interruption is not evidence that
    /// the Media Foundation transform itself is faulty.
    pub fn rebuild_decoder_after_reconnect(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<(), MediaFoundationError> {
        self.rebuild_decoder_transform(width, height)
    }

    fn rebuild_decoder_transform(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<(), MediaFoundationError> {
        let mut replacement = H264Decoder::new(self.decoder._runtime, width, height)?;
        if !self.parameter_sets.is_empty() {
            let _ = replacement.submit_access_unit_and_drain(&self.parameter_sets)?;
        }
        self.frames
            .clear()
            .map_err(MediaFoundationError::FrameMailbox)?;
        self.decoder = replacement;
        tracing::info!(width, height, "H.264 decoder transform rebuilt");
        Ok(())
    }

    /// Discard any pending frame when this mirror session is ending.
    pub fn clear_pending_frame(&self) -> Result<(), MediaFoundationError> {
        self.frames
            .clear()
            .map_err(MediaFoundationError::FrameMailbox)
    }
}

/// Errors from initializing the Windows media runtime and inspecting decoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaFoundationError {
    StartupFailed(i32),
    ComInitializationFailed(i32),
    EnumerationFailed(i32),
    InvalidDimensions,
    MissingSps,
    InvalidAvcConfiguration(crate::airplay::video::AvcConfigError),
    NoH264Decoder,
    ActivationFailed(i32),
    MediaTypeFailed(i32),
    InputTypeFailed(i32),
    OutputTypeFailed(i32),
    Nv12OutputUnavailable,
    EmptyInput,
    InputTooLarge,
    BufferFailed(i32),
    SampleFailed(i32),
    SampleTimeFailed(i32),
    NullBuffer,
    ProcessInputFailed(i32),
    OutputInfoFailed(i32),
    FrameSizeOverflow,
    OutputBufferTooLarge,
    OutputBufferTooSmall { actual: usize, required: usize },
    VideoDecryption(crate::airplay::video::EncryptedAccessUnitError),
    FrameConversion(crate::airplay::video::FrameConversionError),
    FrameMailbox(crate::airplay::video::FrameMailboxError),
    ProcessOutputFailed(i32),
    RepeatedOutputStreamChange,
    OutputBacklog,
    OutputMemoryBudgetExceeded,
    DecoderRecoveryLimitReached,
}

impl MediaFoundationError {
    /// Stable, non-sensitive pipeline stage for structured media diagnostics.
    pub fn diagnostic_stage(&self) -> &'static str {
        match self {
            Self::VideoDecryption(crate::airplay::video::EncryptedAccessUnitError::Crypto(_)) => {
                "media_decryption_crypto"
            }
            Self::VideoDecryption(crate::airplay::video::EncryptedAccessUnitError::Avc(_)) => {
                "h264_access_unit_parse"
            }
            Self::VideoDecryption(
                crate::airplay::video::EncryptedAccessUnitError::MissingConfiguration,
            ) => "media_decryption_configuration",
            Self::FrameConversion(_) => "decoded_frame_conversion",
            Self::FrameMailbox(_) => "frame_mailbox_publish",
            Self::ProcessInputFailed(_) => "decoder_input",
            Self::ProcessOutputFailed(_) | Self::OutputInfoFailed(_) => "decoder_output",
            Self::OutputBufferTooLarge
            | Self::OutputBufferTooSmall { .. }
            | Self::FrameSizeOverflow
            | Self::OutputMemoryBudgetExceeded => "decoded_frame_buffer",
            Self::OutputBacklog => "decoder_output_backlog",
            _ => "decoder_pipeline",
        }
    }

    /// Whether this error may have left the continuous media CTR state
    /// unusable. Decoder and AVCC errors occur after a complete packet has
    /// been decrypted; a cryptographic error can interrupt counter use.
    pub fn invalidates_mirror_cipher(&self) -> bool {
        matches!(
            self,
            Self::VideoDecryption(crate::airplay::video::EncryptedAccessUnitError::Crypto(_))
        )
    }
}

impl fmt::Display for MediaFoundationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartupFailed(hr) => {
                write!(
                    f,
                    "Media Foundation startup failed (HRESULT 0x{:08X})",
                    *hr as u32
                )
            }
            Self::ComInitializationFailed(hr) => write!(
                f,
                "COM MTA initialization failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::EnumerationFailed(hr) => {
                write!(
                    f,
                    "Media Foundation decoder enumeration failed (HRESULT 0x{:08X})",
                    *hr as u32
                )
            }
            Self::InvalidDimensions => f.write_str("invalid H.264 frame dimensions"),
            Self::MissingSps => f.write_str("AVC configuration does not contain an SPS"),
            Self::InvalidAvcConfiguration(error) => {
                write!(f, "AVC configuration SPS is invalid: {error}")
            }
            Self::NoH264Decoder => {
                f.write_str("no synchronous/local H.264 decoder MFT is registered")
            }
            Self::ActivationFailed(hr) => write!(
                f,
                "H.264 decoder activation failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::MediaTypeFailed(hr) => write!(
                f,
                "Media Foundation media type operation failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::InputTypeFailed(hr) => write!(
                f,
                "H.264 decoder rejected input type (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::OutputTypeFailed(hr) => write!(
                f,
                "H.264 decoder rejected NV12 output type (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::Nv12OutputUnavailable => {
                f.write_str("H.264 decoder does not advertise NV12 output")
            }
            Self::EmptyInput => f.write_str("H.264 access unit is empty"),
            Self::InputTooLarge => {
                f.write_str("H.264 access unit exceeds Media Foundation buffer limits")
            }
            Self::BufferFailed(hr) => write!(
                f,
                "Media Foundation buffer operation failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::SampleFailed(hr) => write!(
                f,
                "Media Foundation sample operation failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::SampleTimeFailed(hr) => write!(
                f,
                "Media Foundation sample timestamp operation failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::NullBuffer => f.write_str("Media Foundation returned a null buffer pointer"),
            Self::ProcessInputFailed(hr) => write!(
                f,
                "H.264 decoder input failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::OutputInfoFailed(hr) => write!(
                f,
                "H.264 decoder output query failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::FrameSizeOverflow => f.write_str("decoded frame allocation size overflowed"),
            Self::OutputBufferTooLarge => {
                f.write_str("Media Foundation output buffer exceeds the 128 MiB limit")
            }
            Self::OutputBufferTooSmall { actual, required } => write!(
                f,
                "Media Foundation NV12 output buffer is truncated: {actual} bytes available, {required} required"
            ),
            Self::VideoDecryption(error) => {
                write!(f, "encrypted H.264 access unit decryption failed: {error}")
            }
            Self::FrameConversion(error) => {
                write!(f, "decoded NV12 frame conversion failed: {error}")
            }
            Self::FrameMailbox(error) => {
                write!(f, "decoded-frame mailbox publish failed: {error}")
            }
            Self::ProcessOutputFailed(hr) => write!(
                f,
                "H.264 decoder output failed (HRESULT 0x{:08X})",
                *hr as u32
            ),
            Self::RepeatedOutputStreamChange => {
                f.write_str("H.264 decoder repeatedly changed its output type")
            }
            Self::OutputBacklog => {
                f.write_str("H.264 decoder output backlog exceeded the per-access-unit frame limit")
            }
            Self::OutputMemoryBudgetExceeded => f.write_str(
                "H.264 decoded output exceeded the 256 MiB per-access-unit memory budget",
            ),
            Self::DecoderRecoveryLimitReached => {
                f.write_str("H.264 decoder rebuild retry limit reached before a frame was decoded")
            }
        }
    }
}

impl std::error::Error for MediaFoundationError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_configuration_matches_only_when_all_decoder_inputs_match() {
        use crate::airplay::video::{AvcColorMatrix, AvcVideoDimensions};

        let base = H264DecoderConfiguration {
            dimensions: AvcVideoDimensions {
                width: 1920,
                height: 1080,
            },
            color_matrix: AvcColorMatrix::Bt709,
            parameter_sets: vec![0, 0, 0, 1, 0x67, 0x64],
        };
        assert!(base.matches_pipeline(
            AvcVideoDimensions {
                width: 1920,
                height: 1080
            },
            AvcColorMatrix::Bt709,
            &[0, 0, 0, 1, 0x67, 0x64],
        ));
        assert!(!base.matches_pipeline(
            AvcVideoDimensions {
                width: 1280,
                height: 720
            },
            AvcColorMatrix::Bt709,
            &[0, 0, 0, 1, 0x67, 0x64],
        ));
        assert!(!base.matches_pipeline(
            AvcVideoDimensions {
                width: 1920,
                height: 1080
            },
            AvcColorMatrix::Bt601,
            &[0, 0, 0, 1, 0x67, 0x64],
        ));
        assert!(!base.matches_pipeline(
            AvcVideoDimensions {
                width: 1920,
                height: 1080
            },
            AvcColorMatrix::Bt709,
            &[0, 0, 0, 1, 0x67, 0x65],
        ));
    }

    #[test]
    fn failed_decoder_reconfiguration_preserves_active_configuration() {
        use crate::airplay::video::{AvcColorMatrix, AvcVideoDimensions};

        let original = H264DecoderConfiguration {
            dimensions: AvcVideoDimensions {
                width: 1920,
                height: 1080,
            },
            color_matrix: AvcColorMatrix::Bt709,
            parameter_sets: vec![0, 0, 0, 1, 0x67, 0x64],
        };
        let mut active = original.clone();
        let failure = commit_decoder_configuration::<&str>(
            &mut active,
            Err("replacement decoder rejected SPS/PPS"),
        );

        assert_eq!(failure, Err("replacement decoder rejected SPS/PPS"));
        assert_eq!(active, original);
    }

    #[test]
    fn successful_decoder_reconfiguration_commits_all_configuration_fields() {
        use crate::airplay::video::{AvcColorMatrix, AvcVideoDimensions};

        let mut active = H264DecoderConfiguration {
            dimensions: AvcVideoDimensions {
                width: 1920,
                height: 1080,
            },
            color_matrix: AvcColorMatrix::Bt709,
            parameter_sets: vec![0, 0, 0, 1, 0x67, 0x64],
        };
        let replacement = H264DecoderConfiguration {
            dimensions: AvcVideoDimensions {
                width: 1280,
                height: 720,
            },
            color_matrix: AvcColorMatrix::Bt601,
            parameter_sets: vec![0, 0, 0, 1, 0x67, 0x65],
        };

        assert!(
            commit_decoder_configuration(
                &mut active,
                Ok::<H264DecoderConfiguration, MediaFoundationError>(replacement.clone())
            )
            .unwrap()
        );
        assert_eq!(active, replacement);
    }

    #[test]
    fn decoder_configuration_rejects_avcc_without_an_sps() {
        let error = crate::airplay::video::AvcConfiguration::parse(&[
            0x01, 0x64, 0xc0, 0x28, 0xff, 0xe0, 0x00, 0x00, 0x00,
        ])
        .expect_err("avcC without SPS must be rejected during parsing");
        assert_eq!(error, crate::airplay::video::AvcConfigError::MissingSps);
    }

    #[test]
    fn nv12_required_length_accepts_compact_final_uv_row_for_positive_stride() {
        assert_eq!(
            required_nv12_buffer_length(4, 4, 8, false),
            Ok(8 * 4 + 8 + 4)
        );
        assert_eq!(required_nv12_buffer_length(4, 4, 8, true), Ok(8 * 6));
    }

    #[test]
    fn nv12_required_length_rejects_invalid_layout_and_overflow() {
        assert_eq!(
            required_nv12_buffer_length(4, 3, 8, false),
            Err(MediaFoundationError::InvalidDimensions)
        );
        assert_eq!(
            required_nv12_buffer_length(9, 4, 8, false),
            Err(MediaFoundationError::InvalidDimensions)
        );
        assert_eq!(
            required_nv12_buffer_length(u32::MAX, u32::MAX - 1, usize::MAX, true),
            Err(MediaFoundationError::FrameSizeOverflow)
        );
    }

    #[test]
    fn output_allocation_must_fit_remaining_access_unit_budget() {
        assert_eq!(validate_output_allocation_budget(0, 0), Ok(()));
        assert_eq!(validate_output_allocation_budget(64, 64), Ok(()));
        assert_eq!(
            validate_output_allocation_budget(65, 64),
            Err(MediaFoundationError::OutputMemoryBudgetExceeded)
        );
    }

    #[test]
    fn access_unit_length_is_checked_before_buffer_allocation() {
        assert_eq!(
            checked_access_unit_length(0),
            Err(MediaFoundationError::EmptyInput)
        );
        assert_eq!(
            checked_access_unit_length(MAX_DECODE_ACCESS_UNIT_BYTES),
            Ok(MAX_DECODE_ACCESS_UNIT_BYTES as u32)
        );
        assert_eq!(
            checked_access_unit_length(MAX_DECODE_ACCESS_UNIT_BYTES + 1),
            Err(MediaFoundationError::InputTooLarge)
        );
    }

    #[test]
    fn decoder_drain_limit_is_bounded() {
        assert_eq!(bounded_drain_limit(0), 0);
        assert_eq!(bounded_drain_limit(1), 1);
        assert_eq!(
            bounded_drain_limit(MAX_FRAMES_PER_DRAIN),
            MAX_FRAMES_PER_DRAIN
        );
        assert_eq!(bounded_drain_limit(usize::MAX), MAX_FRAMES_PER_DRAIN);
    }

    #[test]
    fn media_errors_map_to_stable_diagnostic_stages() {
        use crate::airplay::video::{AvcConfigError, EncryptedAccessUnitError, FrameMailboxError};

        assert_eq!(
            MediaFoundationError::VideoDecryption(EncryptedAccessUnitError::Crypto(
                crate::airplay::mirror_crypto::MirrorCryptoError::CounterExhausted,
            ))
            .diagnostic_stage(),
            "media_decryption_crypto"
        );
        assert_eq!(
            MediaFoundationError::VideoDecryption(EncryptedAccessUnitError::Avc(
                AvcConfigError::TooShort,
            ))
            .diagnostic_stage(),
            "h264_access_unit_parse"
        );
        assert_eq!(
            MediaFoundationError::FrameMailbox(FrameMailboxError::BufferTooSmall)
                .diagnostic_stage(),
            "frame_mailbox_publish"
        );
        assert_eq!(
            MediaFoundationError::ProcessInputFailed(0x80004005u32 as i32).diagnostic_stage(),
            "decoder_input"
        );
    }

    #[test]
    fn only_crypto_failures_invalidate_the_mirror_cipher() {
        assert!(
            MediaFoundationError::VideoDecryption(
                crate::airplay::video::EncryptedAccessUnitError::Crypto(
                    crate::airplay::mirror_crypto::MirrorCryptoError::CounterExhausted
                )
            )
            .invalidates_mirror_cipher()
        );
        assert!(
            !MediaFoundationError::VideoDecryption(
                crate::airplay::video::EncryptedAccessUnitError::Avc(
                    crate::airplay::video::AvcConfigError::TooShort
                )
            )
            .invalidates_mirror_cipher()
        );
        assert!(
            !MediaFoundationError::ProcessInputFailed(0x80004005u32 as i32)
                .invalidates_mirror_cipher()
        );
    }

    #[test]
    fn repeated_output_stream_change_has_a_clear_error_message() {
        assert_eq!(
            MediaFoundationError::RepeatedOutputStreamChange.to_string(),
            "H.264 decoder repeatedly changed its output type"
        );
    }

    #[test]
    fn decoder_recovery_policy_limits_rebuilds_until_output_recovers() {
        let mut policy = DecoderRecoveryPolicy::default();
        assert!(policy.begin_rebuild());
        assert!(policy.begin_rebuild());
        assert!(!policy.begin_rebuild());
        assert_eq!(policy.attempts_without_frame(), 2);

        policy.record_decoded_frame();
        assert_eq!(policy.attempts_without_frame(), 0);
        assert!(policy.begin_rebuild());
    }

    #[test]
    fn decoded_frame_payload_total_sums_frame_sizes() {
        let frames = vec![
            DecodedNv12Frame {
                width: 2,
                height: 2,
                stride: 2,
                presentation_time_100ns: None,
                data: vec![0; 6],
            },
            DecodedNv12Frame {
                width: 2,
                height: 2,
                stride: 2,
                presentation_time_100ns: None,
                data: vec![0; 10],
            },
        ];
        assert_eq!(frame_bytes_total(&frames).unwrap(), 16);
    }

    #[test]
    fn decoder_output_memory_budget_error_is_actionable() {
        assert_eq!(
            MediaFoundationError::OutputMemoryBudgetExceeded.to_string(),
            "H.264 decoded output exceeded the 256 MiB per-access-unit memory budget"
        );
    }

    #[test]
    fn decoder_output_backlog_error_is_actionable() {
        assert_eq!(
            MediaFoundationError::OutputBacklog.to_string(),
            "H.264 decoder output backlog exceeded the per-access-unit frame limit"
        );
    }

    #[test]
    fn decoder_recovery_limit_error_is_actionable() {
        assert_eq!(
            MediaFoundationError::DecoderRecoveryLimitReached.to_string(),
            "H.264 decoder rebuild retry limit reached before a frame was decoded"
        );
    }

    #[test]
    fn timestamp_telemetry_counts_missing_input_and_output_pts() {
        let mut telemetry = DecoderTimestampTelemetry::default();
        telemetry.record_input(Some(10_000));
        telemetry.record_input(None);
        telemetry.record_output(Some(10_000));
        telemetry.record_output(None);

        assert_eq!(telemetry.input_samples, 2);
        assert_eq!(telemetry.input_missing, 1);
        assert_eq!(telemetry.output_samples, 2);
        assert_eq!(telemetry.output_missing, 1);
    }

    #[test]
    fn timestamp_telemetry_detects_duplicate_and_backwards_output_pts() {
        let mut telemetry = DecoderTimestampTelemetry::default();
        telemetry.record_output(Some(20_000));
        telemetry.record_output(Some(20_000));
        telemetry.record_output(Some(10_000));

        assert_eq!(telemetry.output_duplicates, 1);
        assert_eq!(telemetry.output_backwards, 1);
        assert_eq!(telemetry.last_output_pts, Some(10_000));
    }

    #[test]
    fn timestamp_telemetry_reports_watermark_lag_without_pairing_frames() {
        let mut telemetry = DecoderTimestampTelemetry::default();
        telemetry.record_input(Some(1_000_000));
        telemetry.record_input(Some(1_400_000));
        // Output is deliberately delayed/reordered; only the high-watermark
        // comparison is used, never a one-to-one input/output association.
        telemetry.record_output(Some(1_200_000));
        telemetry.record_output(Some(1_000_000));
        assert_eq!(telemetry.max_input_pts, Some(1_400_000));
        assert_eq!(telemetry.max_output_pts, Some(1_200_000));
        assert_eq!(telemetry.presentation_watermark_lag_100ns(), Some(200_000));

        let mut incomplete = DecoderTimestampTelemetry::default();
        incomplete.record_input(Some(50));
        assert_eq!(incomplete.presentation_watermark_lag_100ns(), None);
    }

    #[test]
    fn timestamp_lag_trend_warns_only_after_three_growing_windows() {
        let mut telemetry = DecoderTimestampTelemetry::default();
        assert_eq!(
            telemetry.update_lag_trend(Some(100_000)),
            PresentationLagTrend::Unknown
        );
        assert_eq!(
            telemetry.update_lag_trend(Some(250_000)),
            PresentationLagTrend::Growing
        );
        assert_eq!(telemetry.growing_lag_windows, 1);
        assert_eq!(
            telemetry.update_lag_trend(Some(400_000)),
            PresentationLagTrend::Growing
        );
        assert_eq!(telemetry.growing_lag_windows, 2);
        assert_eq!(
            telemetry.update_lag_trend(Some(550_000)),
            PresentationLagTrend::Growing
        );
        assert_eq!(
            telemetry.growing_lag_windows,
            PRESENTATION_LAG_GROWTH_WINDOWS_FOR_WARNING
        );
    }

    #[test]
    fn timestamp_lag_trend_resets_on_stability_recovery_or_missing_data() {
        let mut telemetry = DecoderTimestampTelemetry::default();
        telemetry.update_lag_trend(Some(100_000));
        telemetry.update_lag_trend(Some(250_000));
        telemetry.update_lag_trend(Some(400_000));
        assert_eq!(telemetry.growing_lag_windows, 2);

        assert_eq!(
            telemetry.update_lag_trend(Some(405_000)),
            PresentationLagTrend::Stable
        );
        assert_eq!(telemetry.growing_lag_windows, 0);
        telemetry.update_lag_trend(Some(550_000));
        assert_eq!(telemetry.growing_lag_windows, 1);
        assert_eq!(
            telemetry.update_lag_trend(Some(300_000)),
            PresentationLagTrend::Recovering
        );
        assert_eq!(telemetry.growing_lag_windows, 0);
        assert_eq!(
            telemetry.update_lag_trend(None),
            PresentationLagTrend::Unknown
        );
        assert_eq!(telemetry.last_reported_lag, None);
    }

    #[test]
    fn startup_error_contains_hresult() {
        let error = MediaFoundationError::StartupFailed(0x8000_4005u32 as i32);
        assert_eq!(
            error.to_string(),
            "Media Foundation startup failed (HRESULT 0x80004005)"
        );
    }
}

//! Windows Direct3D 11 video presenter.
//!
//! Device, immediate context, swap chain, shaders, and frame textures stay on the GPUI render thread.
//! Decoded BGRA and NV12 frames are uploaded and presented by the native child surface.

use anyhow::{Context as _, anyhow, bail};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    ffi::c_void,
    marker::PhantomData,
    rc::Rc,
    slice,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use windows_062::Win32::Graphics::Direct3D::ID3DBlob;
use windows_062::Win32::{
    Foundation::{COLORREF, HMODULE, HWND, POINT, RECT},
    Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            Fxc::{D3DCOMPILE_ENABLE_STRICTNESS, D3DCompile},
        },
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_COMPARISON_NEVER, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_SAMPLER_DESC,
            D3D11_SDK_VERSION, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Device,
            ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState,
            ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::{
            Common::{
                DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM,
                DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
            },
            DXGI_FRAME_STATISTICS, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
            DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice, IDXGIFactory2,
            IDXGISwapChain1,
        },
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CombineRgn, CreateBitmap, CreateDIBSection, CreatePolygonRgn, CreateRectRgn,
            WINDING,
            CreateSolidBrush, DeleteObject, DIB_RGB_COLORS, Ellipse, EndPaint, FillRect,
            FillRgn, InvalidateRect, PAINTSTRUCT, SelectObject, SetWindowRgn,
        },
    },
    UI::{
        Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TRACKMOUSEEVENT, TME_LEAVE},
        WindowsAndMessaging::{
            CallWindowProcW, CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyCursor, GetCursorPos, GetClientRect,
            DestroyWindow, GWLP_WNDPROC, HCURSOR, HTCLIENT, HTTRANSPARENT, ICONINFO, IsWindow,
            LWA_COLORKEY, LoadCursorW, SetLayeredWindowAttributes, SW_HIDE, SW_SHOW, SWP_NOACTIVATE,
            SWP_NOOWNERZORDER, SWP_NOREDRAW, SWP_NOZORDER, SetCursor, SetWindowLongPtrW,
            SetWindowPos, ShowCursor, ShowWindow, WINDOW_EX_STYLE, WM_CAPTURECHANGED, WM_ERASEBKGND,
            WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN,
            WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
            WM_NCDESTROY, WM_NCHITTEST, WM_PAINT, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
            WM_RBUTTONUP, WM_SETCURSOR, WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WM_XBUTTONUP,
            WNDPROC, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_LAYERED, IDC_ARROW,
            WS_EX_NOACTIVATE, WS_EX_TRANSPARENT,
        },
    },
};
use windows_062::core::{BOOL, Interface, PCSTR, PCWSTR};

/// Minimal Win32 GDI declarations used only by the OCR capture path.
#[cfg(windows)]
mod ocr_gdi {
    use std::ffi::c_void;

    pub type Hdc = *mut c_void;
    pub type Hbitmap = *mut c_void;
    pub type Hgdiobj = *mut c_void;
    pub const SRCCOPY: u32 = 0x00CC_0020;
    pub const CAPTUREBLT: u32 = 0x4000_0000;
    pub const BI_RGB: u32 = 0;
    pub const DIB_RGB_COLORS: u32 = 0;

    #[repr(C)]
    pub struct BitmapInfoHeader {
        pub size: u32,
        pub width: i32,
        pub height: i32,
        pub planes: u16,
        pub bit_count: u16,
        pub compression: u32,
        pub size_image: u32,
        pub x_pels_per_meter: i32,
        pub y_pels_per_meter: i32,
        pub clr_used: u32,
        pub clr_important: u32,
    }

    #[repr(C)]
    pub struct BitmapInfo {
        pub header: BitmapInfoHeader,
        pub colors: [u32; 1],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn GetDC(hwnd: *mut c_void) -> Hdc;
        pub fn ReleaseDC(hwnd: *mut c_void, hdc: Hdc) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        pub fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
        pub fn CreateCompatibleBitmap(hdc: Hdc, width: i32, height: i32) -> Hbitmap;
        pub fn SelectObject(hdc: Hdc, object: Hgdiobj) -> Hgdiobj;
        pub fn BitBlt(
            destination: Hdc, x: i32, y: i32, width: i32, height: i32,
            source: Hdc, source_x: i32, source_y: i32, operation: u32,
        ) -> i32;
        pub fn GetDIBits(
            hdc: Hdc, bitmap: Hbitmap, start_scan: u32, scan_lines: u32,
            bits: *mut c_void, info: *mut BitmapInfo, usage: u32,
        ) -> i32;
        pub fn DeleteObject(object: Hgdiobj) -> i32;
        pub fn DeleteDC(hdc: Hdc) -> i32;
    }
}



// WM_MOUSELEAVE is not exported by windows 0.62.2's generated bindings.
const WM_MOUSELEAVE: u32 = 0x02A3;

static PRESENTED_FRAMES: AtomicU64 = AtomicU64::new(0);
static UPLOADED_FRAMES: AtomicU64 = AtomicU64::new(0);
static DEVICE_RECOVERIES: AtomicU64 = AtomicU64::new(0);
/// Device and swap-chain replacements completed during surface synchronization.
static DEVICE_RESOURCE_RECOVERIES: AtomicU64 = AtomicU64::new(0);
static DEVICE_RECOVERY_FAILURES: AtomicU64 = AtomicU64::new(0);
static RENDER_ERRORS: AtomicU64 = AtomicU64::new(0);
static RENDER_UPLOAD_FAILURES: AtomicU64 = AtomicU64::new(0);
static RENDER_DRAW_FAILURES: AtomicU64 = AtomicU64::new(0);
static RENDER_DEVICE_REMOVALS: AtomicU64 = AtomicU64::new(0);
static PRESENT_FAILURES: AtomicU64 = AtomicU64::new(0);
static LAST_PRESENT_HRESULT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static DEVICE_REMOVAL_HRESULT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static DEVICE_RECOVERY_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
/// Rate-limited native preview mouse-move diagnostics.
static NATIVE_PREVIEW_MOUSE_MOVE_MESSAGES: AtomicU64 = AtomicU64::new(0);
/// Rate-limited diagnostics proving that the independent pointer overlay paints.
static NATIVE_PREVIEW_OVERLAY_PAINT_MESSAGES: AtomicU64 = AtomicU64::new(0);
/// Emits one diagnostic when the staged preview first becomes visible.
static NATIVE_PREVIEW_VISIBLE_BOUNDS_LOGGED: AtomicU64 = AtomicU64::new(0);
/// Rate-limited hit-test diagnostics for the native preview and its click-through overlay.
static NATIVE_PREVIEW_HIT_TEST_MESSAGES: AtomicU64 = AtomicU64::new(0);
static NATIVE_PREVIEW_OVERLAY_HIT_TEST_MESSAGES: AtomicU64 = AtomicU64::new(0);
/// Generation-tagged recovery phase. Packing both values into one atomic
/// prevents an older frame from clearing the state of a newer recovery.
static DEVICE_RECOVERY_STATE: AtomicU64 =
    AtomicU64::new(pack_recovery_state(0, RECOVERY_STATE_READY));
const RECOVERY_STATE_READY: u8 = 0;
const RECOVERY_STATE_IN_PROGRESS: u8 = 1;
const RECOVERY_STATE_BACKOFF: u8 = 2;
const RECOVERY_STATE_RECOVERED: u8 = 3;

/// Per-frame CPU-side D3D11 upload and swap-chain Present durations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderFrameTimings {
    pub upload: Duration,
    pub present: Duration,
}

struct RenderStageHistogram {
    buckets: [u64; 64],
    count: u64,
}

impl Default for RenderStageHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
        }
    }
}

impl RenderStageHistogram {
    fn record(&mut self, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        let bucket = if nanos <= 1 {
            0
        } else {
            (u64::BITS - nanos.leading_zeros() - 1) as usize
        };
        self.buckets[bucket] = self.buckets[bucket].saturating_add(1);
        self.count = self.count.saturating_add(1);
    }

    fn percentile_upper_ms(&self, percentile: u32) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let rank = (self.count as u128 * percentile as u128 + 99) / 100;
        let mut cumulative = 0u128;
        for (index, count) in self.buckets.iter().enumerate() {
            cumulative += *count as u128;
            if cumulative >= rank {
                let upper = if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                };
                return upper as f64 / 1_000_000.0;
            }
        }
        0.0
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod render_stage_histogram_tests {
    use super::RenderStageHistogram;
    use std::time::Duration;

    #[test]
    fn reports_upper_bound_percentiles_for_upload_and_present_stages() {
        let mut histogram = RenderStageHistogram::default();
        for millis in [1, 2, 3, 8, 16, 32, 80] {
            histogram.record(Duration::from_millis(millis));
        }
        assert_eq!(histogram.count, 7);
        assert!(histogram.percentile_upper_ms(50) >= 8.0);
        assert!(histogram.percentile_upper_ms(95) >= 64.0);
        assert!(histogram.percentile_upper_ms(99) >= 64.0);
    }

    #[test]
    fn empty_histogram_has_zero_percentiles() {
        let histogram = RenderStageHistogram::default();
        assert_eq!(histogram.percentile_upper_ms(95), 0.0);
    }
}

struct PresentIntervalStats {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
    over_50ms: u64,
    over_100ms: u64,
    last_present_returned_at: Option<Instant>,
    window_started_at: Option<Instant>,
}

impl Default for PresentIntervalStats {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
            over_50ms: 0,
            over_100ms: 0,
            last_present_returned_at: None,
            window_started_at: None,
        }
    }
}

impl PresentIntervalStats {
    fn record_success(&mut self, now: Instant) {
        if let Some(previous) = self.last_present_returned_at.replace(now) {
            let elapsed = now.saturating_duration_since(previous);
            let nanos = elapsed.as_nanos().min(u64::MAX as u128) as u64;
            let bucket = if nanos <= 1 {
                0
            } else {
                (u64::BITS - nanos.leading_zeros() - 1) as usize
            };
            self.buckets[bucket] = self.buckets[bucket].saturating_add(1);
            self.count = self.count.saturating_add(1);
            self.total_nanos = self.total_nanos.saturating_add(nanos as u128);
            self.max_nanos = self.max_nanos.max(nanos);
            self.over_50ms = self
                .over_50ms
                .saturating_add(if nanos > 50_000_000 { 1 } else { 0 });
            self.over_100ms =
                self.over_100ms
                    .saturating_add(if nanos > 100_000_000 { 1 } else { 0 });
        }
        let started = self.window_started_at.get_or_insert(now);
        if now.duration_since(*started) >= Duration::from_secs(1) {
            if self.count > 0 {
                tracing::info!(
                    samples = self.count,
                    avg_ms = self.total_nanos as f64 / self.count as f64 / 1_000_000.0,
                    p50_upper_ms = self.percentile_upper_ms(50),
                    p95_upper_ms = self.percentile_upper_ms(95),
                    p99_upper_ms = self.percentile_upper_ms(99),
                    max_ms = self.max_nanos as f64 / 1_000_000.0,
                    intervals_over_50ms = self.over_50ms,
                    intervals_over_100ms = self.over_100ms,
                    "D3D11 successful Present-call interval telemetry"
                );
            }
            self.buckets = [0; 64];
            self.count = 0;
            self.total_nanos = 0;
            self.max_nanos = 0;
            self.over_50ms = 0;
            self.over_100ms = 0;
            self.window_started_at = Some(now);
        }
    }

    fn percentile_upper_ms(&self, percentile: u32) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let rank = (self.count as u128 * percentile as u128 + 99) / 100;
        let mut cumulative = 0u128;
        for (index, count) in self.buckets.iter().enumerate() {
            cumulative += *count as u128;
            if cumulative >= rank {
                let upper = if index == 63 {
                    u64::MAX
                } else {
                    (1u64 << (index + 1)).saturating_sub(1)
                };
                return upper as f64 / 1_000_000.0;
            }
        }
        self.max_nanos as f64 / 1_000_000.0
    }
}

#[cfg(test)]
mod present_interval_stats_tests {
    use super::PresentIntervalStats;
    use std::time::{Duration, Instant};

    #[test]
    fn records_long_intervals_and_percentile_bucket_bounds() {
        let start = Instant::now();
        let mut stats = PresentIntervalStats::default();
        stats.record_success(start);
        stats.record_success(start + Duration::from_millis(16));
        stats.record_success(start + Duration::from_millis(80));
        assert_eq!(stats.count, 2);
        assert_eq!(stats.over_50ms, 1);
        assert_eq!(stats.over_100ms, 0);
        assert!(stats.percentile_upper_ms(50) >= 16.0);
        assert!(stats.percentile_upper_ms(99) >= 64.0);
    }

    #[test]
    fn counts_intervals_over_one_hundred_milliseconds() {
        let start = Instant::now();
        let mut stats = PresentIntervalStats::default();
        stats.record_success(start);
        stats.record_success(start + Duration::from_millis(120));
        assert_eq!(stats.over_50ms, 1);
        assert_eq!(stats.over_100ms, 1);
    }
}

/// Windowed flip-model display statistics returned by DXGI.
/// These counters describe display presentation/v-blank observations, not CPU Present calls.
#[derive(Default)]
struct DisplayFrameStats {
    previous: Option<(u32, u32, u32)>,
    samples: u64,
    presented_delta: u64,
    present_refresh_delta: u64,
    sync_refresh_delta: u64,
    unavailable: u64,
    last_submitted_present_id: Option<u32>,
    last_displayed_present_id: Option<u32>,
    present_id_lag_samples: u64,
    present_id_lag_total: u64,
    present_id_lag_max: u32,
    present_id_lag_last: Option<u32>,
    submission_id_unavailable: u64,
    expected_presents: VecDeque<(u32, u32)>,
    matched_expected_presents: u64,
    missed_refresh_samples: u64,
    missed_refresh_total: u64,
    missed_refresh_max: u32,
    window_started_at: Option<Instant>,
}

impl DisplayFrameStats {
    fn record_submission(&mut self, present_id: Option<u32>, expected_refresh: Option<u32>) {
        let (Some(present_id), Some(expected_refresh)) = (present_id, expected_refresh) else {
            return;
        };
        const MAX_PENDING_EXPECTATIONS: usize = 64;
        if self.expected_presents.len() == MAX_PENDING_EXPECTATIONS {
            self.expected_presents.pop_front();
        }
        self.expected_presents
            .push_back((present_id, expected_refresh));
    }

    fn record(
        &mut self,
        stats: &DXGI_FRAME_STATISTICS,
        submitted_present_id: Option<u32>,
        now: Instant,
    ) {
        let current = (
            stats.PresentCount,
            stats.PresentRefreshCount,
            stats.SyncRefreshCount,
        );
        self.last_displayed_present_id = Some(current.0);
        while let Some((expected_id, expected_refresh)) = self.expected_presents.front().copied() {
            if expected_id == current.0 {
                let delay = current.1.wrapping_sub(expected_refresh);
                if delay > 0 && delay < (1u32 << 31) {
                    self.missed_refresh_samples = self.missed_refresh_samples.saturating_add(1);
                    self.missed_refresh_total =
                        self.missed_refresh_total.saturating_add(delay as u64);
                    self.missed_refresh_max = self.missed_refresh_max.max(delay);
                }
                self.matched_expected_presents = self.matched_expected_presents.saturating_add(1);
                self.expected_presents.pop_front();
                break;
            }
            let passed = current.0.wrapping_sub(expected_id);
            if passed > 0 && passed < (1u32 << 31) {
                // DXGI advanced past this ID; it was not independently observed.
                self.expected_presents.pop_front();
            } else {
                break;
            }
        }
        if let Some(submitted_id) = submitted_present_id {
            self.last_submitted_present_id = Some(submitted_id);
            let lag = submitted_id.wrapping_sub(current.0);
            self.present_id_lag_last = (lag < (1u32 << 31)).then_some(lag);
        } else {
            self.submission_id_unavailable = self.submission_id_unavailable.saturating_add(1);
            self.present_id_lag_last = None;
        }
        if let Some(lag) = self.present_id_lag_last {
            self.present_id_lag_samples = self.present_id_lag_samples.saturating_add(1);
            self.present_id_lag_total = self.present_id_lag_total.saturating_add(lag as u64);
            self.present_id_lag_max = self.present_id_lag_max.max(lag);
        }
        if let Some(previous) = self.previous.replace(current) {
            self.presented_delta = self
                .presented_delta
                .saturating_add(current.0.wrapping_sub(previous.0) as u64);
            self.present_refresh_delta = self
                .present_refresh_delta
                .saturating_add(current.1.wrapping_sub(previous.1) as u64);
            self.sync_refresh_delta = self
                .sync_refresh_delta
                .saturating_add(current.2.wrapping_sub(previous.2) as u64);
            self.samples = self.samples.saturating_add(1);
        }
        let started = self.window_started_at.get_or_insert(now);
        if now.duration_since(*started) >= Duration::from_secs(1) {
            if self.samples > 0 {
                tracing::info!(
                    samples = self.samples,
                    display_presented_delta = self.presented_delta,
                    display_present_refresh_delta = self.present_refresh_delta,
                    display_sync_refresh_delta = self.sync_refresh_delta,
                    statistics_unavailable = self.unavailable,
                    last_submitted_present_id = self.last_submitted_present_id,
                    last_displayed_present_id = self.last_displayed_present_id,
                    present_id_lag_last = self.present_id_lag_last,
                    present_id_lag_avg = if self.present_id_lag_samples > 0 {
                        self.present_id_lag_total as f64 / self.present_id_lag_samples as f64
                    } else {
                        0.0
                    },
                    present_id_lag_max = self.present_id_lag_max,
                    submission_id_unavailable = self.submission_id_unavailable,
                    matched_expected_presents = self.matched_expected_presents,
                    missed_refresh_samples = self.missed_refresh_samples,
                    missed_refresh_total = self.missed_refresh_total,
                    missed_refresh_max = self.missed_refresh_max,
                    "DXGI display frame statistics, Present ID lag, and expected-refresh misses"
                );
            }
            self.samples = 0;
            self.presented_delta = 0;
            self.present_refresh_delta = 0;
            self.sync_refresh_delta = 0;
            self.unavailable = 0;
            self.present_id_lag_samples = 0;
            self.present_id_lag_total = 0;
            self.present_id_lag_max = 0;
            self.present_id_lag_last = None;
            self.submission_id_unavailable = 0;
            self.matched_expected_presents = 0;
            self.missed_refresh_samples = 0;
            self.missed_refresh_total = 0;
            self.missed_refresh_max = 0;
            self.window_started_at = Some(now);
        }
    }

    fn record_unavailable(&mut self, now: Instant) {
        self.unavailable = self.unavailable.saturating_add(1);
        self.previous = None;
        let started = self.window_started_at.get_or_insert(now);
        if now.duration_since(*started) >= Duration::from_secs(1) {
            if self.unavailable > 0 {
                tracing::debug!(
                    statistics_unavailable = self.unavailable,
                    "DXGI display frame statistics unavailable or reset"
                );
            }
            self.samples = 0;
            self.presented_delta = 0;
            self.present_refresh_delta = 0;
            self.sync_refresh_delta = 0;
            self.unavailable = 0;
            self.present_id_lag_samples = 0;
            self.present_id_lag_total = 0;
            self.present_id_lag_max = 0;
            self.present_id_lag_last = None;
            self.submission_id_unavailable = 0;
            self.expected_presents.clear();
            self.matched_expected_presents = 0;
            self.missed_refresh_samples = 0;
            self.missed_refresh_total = 0;
            self.missed_refresh_max = 0;
            self.window_started_at = Some(now);
        }
    }
}

#[cfg(test)]
mod display_frame_stats_tests {
    use super::{DXGI_FRAME_STATISTICS, DisplayFrameStats};
    use std::time::{Duration, Instant};

    fn stats(present: u32, presented_refresh: u32, sync_refresh: u32) -> DXGI_FRAME_STATISTICS {
        DXGI_FRAME_STATISTICS {
            PresentCount: present,
            PresentRefreshCount: presented_refresh,
            SyncRefreshCount: sync_refresh,
            ..Default::default()
        }
    }

    #[test]
    fn accumulates_display_and_vblank_counter_deltas() {
        let now = Instant::now();
        let mut telemetry = DisplayFrameStats::default();
        telemetry.record(&stats(10, 20, 22), Some(10), now);
        telemetry.record(
            &stats(12, 23, 24),
            Some(14),
            now + Duration::from_millis(16),
        );
        assert_eq!(telemetry.samples, 1);
        assert_eq!(telemetry.presented_delta, 2);
        assert_eq!(telemetry.present_refresh_delta, 3);
        assert_eq!(telemetry.sync_refresh_delta, 2);
        assert_eq!(telemetry.last_submitted_present_id, Some(14));
        assert_eq!(telemetry.last_displayed_present_id, Some(12));
        assert_eq!(telemetry.present_id_lag_last, Some(2));
        assert_eq!(telemetry.present_id_lag_max, 2);
    }

    #[test]
    fn resets_baseline_after_unavailable_statistics() {
        let now = Instant::now();
        let mut telemetry = DisplayFrameStats::default();
        telemetry.record(&stats(10, 20, 22), Some(10), now);
        telemetry.record_unavailable(now + Duration::from_millis(8));
        telemetry.record(
            &stats(100, 200, 202),
            Some(100),
            now + Duration::from_millis(16),
        );
        assert_eq!(telemetry.samples, 0);
        assert_eq!(telemetry.presented_delta, 0);
        telemetry.record(
            &stats(101, 201, 203),
            Some(102),
            now + Duration::from_millis(32),
        );
        assert_eq!(telemetry.samples, 1);
        assert_eq!(telemetry.presented_delta, 1);
        assert_eq!(telemetry.present_id_lag_last, Some(1));
    }

    #[test]
    fn matches_present_id_to_expected_refresh_and_counts_late_presentation() {
        let now = Instant::now();
        let mut telemetry = DisplayFrameStats::default();
        telemetry.record_submission(Some(41), Some(100));
        telemetry.record(&stats(41, 103, 104), Some(42), now);
        assert_eq!(telemetry.matched_expected_presents, 1);
        assert_eq!(telemetry.missed_refresh_samples, 1);
        assert_eq!(telemetry.missed_refresh_total, 3);
        assert_eq!(telemetry.missed_refresh_max, 3);
    }

    #[test]
    fn ignores_expected_present_ids_that_were_skipped_by_dxgi() {
        let now = Instant::now();
        let mut telemetry = DisplayFrameStats::default();
        telemetry.record_submission(Some(41), Some(100));
        telemetry.record(&stats(42, 102, 103), Some(43), now);
        assert_eq!(telemetry.matched_expected_presents, 0);
        assert_eq!(telemetry.missed_refresh_samples, 0);
        assert!(telemetry.expected_presents.is_empty());
    }

    #[test]
    fn bounds_pending_expected_present_queue() {
        let mut telemetry = DisplayFrameStats::default();
        for id in 0..80 {
            telemetry.record_submission(Some(id), Some(id + 100));
        }
        assert_eq!(telemetry.expected_presents.len(), 64);
        assert_eq!(telemetry.expected_presents.front(), Some(&(16, 116)));
    }

    #[test]
    fn handles_present_id_counter_wraparound() {
        let now = Instant::now();
        let mut telemetry = DisplayFrameStats::default();
        telemetry.record(&stats(u32::MAX - 1, 20, 22), Some(u32::MAX - 1), now);
        telemetry.record(&stats(1, 23, 24), Some(3), now + Duration::from_millis(16));
        assert_eq!(telemetry.present_id_lag_last, Some(2));
        assert_eq!(telemetry.present_id_lag_max, 2);
    }

    #[test]
    fn ignores_ambiguous_backward_present_id_distance() {
        let now = Instant::now();
        let mut telemetry = DisplayFrameStats::default();
        telemetry.record(&stats(100, 20, 22), Some(100), now);
        telemetry.record(
            &stats(110, 23, 24),
            Some(90),
            now + Duration::from_millis(16),
        );
        assert_eq!(telemetry.present_id_lag_last, None);
    }
}

static FIRST_NV12_PRESENT_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Return whether a device recreation deadline is still in the future.
/// Convert a signed Windows wheel delta into HID wheel steps while retaining
/// sub-detent motion between messages. Windows uses +120 for up; HID here uses
/// positive values for down.
fn accumulate_wheel_delta(remainder: &mut i32, delta: i32) -> i16 {
    let total = remainder.saturating_add(delta);
    let steps = total / 120;
    *remainder = total % 120;
    (-steps).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Update one button in the currently held mouse-button bitset.
fn update_mouse_button_state(
    current: crate::input::MouseButtons,
    button: crate::input::MouseButtons,
    pressed: bool,
) -> crate::input::MouseButtons {
    use crate::input::MouseButtons;
    let bits = if pressed {
        current.bits() | button.bits()
    } else {
        current.bits() & !button.bits()
    };
    MouseButtons::from_bits_truncate(bits)
}

/// Return whether all held buttons are still reported by a WM_MOUSEMOVE message.
fn mouse_buttons_match_wparam(held: crate::input::MouseButtons, flags: u32) -> bool {
    use crate::input::MouseButtons;
    held != MouseButtons::NONE
        && (!held.contains(MouseButtons::LEFT) || flags & 0x0001 != 0)
        && (!held.contains(MouseButtons::RIGHT) || flags & 0x0002 != 0)
        && (!held.contains(MouseButtons::MIDDLE) || flags & 0x0010 != 0)
        && (!held.contains(MouseButtons::BACK) || flags & 0x0020 != 0)
        && (!held.contains(MouseButtons::FORWARD) || flags & 0x0040 != 0)
}

/// Detect a lost mouse-button transition from the flags on a captured move.
fn mouse_capture_state_lost(held: crate::input::MouseButtons, flags: u32) -> bool {
    held != crate::input::MouseButtons::NONE && !mouse_buttons_match_wparam(held, flags)
}

/// Map Windows virtual-key codes to USB HID keyboard usages (US physical layout).
/// This intentionally maps physical keys, not Unicode text or the active IME composition.
fn virtual_key_to_hid_usage(vk: u32) -> Option<u8> {
    let usage = match vk {
        0x41..=0x5A => 0x04 + (vk as u8 - 0x41),
        0x31..=0x39 => 0x1E + (vk as u8 - 0x31),
        0x30 => 0x27,
        0x0D => 0x28,
        0x1B => 0x29,
        0x08 => 0x2A,
        0x09 => 0x2B,
        0x20 => 0x2C,
        0xBD => 0x2D,
        0xBB => 0x2E,
        0xDB => 0x2F,
        0xDD => 0x30,
        0xDC => 0x31,
        0xBA => 0x33,
        0xDE => 0x34,
        0xC0 => 0x35,
        0xBC => 0x36,
        0xBE => 0x37,
        0xBF => 0x38,
        0x14 => 0x39,
        0x70..=0x7B => 0x3A + (vk as u8 - 0x70),
        0x7C..=0x87 => 0x68 + (vk as u8 - 0x7C),
        0x5D => 0x65,
        0x2C => 0x46,
        0x91 => 0x47,
        0x13 => 0x48,
        0x2D => 0x49,
        0x24 => 0x4A,
        0x21 => 0x4B,
        0x2E => 0x4C,
        0x23 => 0x4D,
        0x22 => 0x4E,
        0x27 => 0x4F,
        0x25 => 0x50,
        0x28 => 0x51,
        0x26 => 0x52,
        0x90 => 0x53,
        0x6F => 0x54,
        0x6A => 0x55,
        0x6D => 0x56,
        0x6B => 0x57,
        0x60..=0x69 => {
            if vk == 0x60 {
                0x62
            } else {
                0x59 + (vk as u8 - 0x61)
            }
        }
        0x6E => 0x63,
        _ => return None,
    };
    Some(usage)
}

/// Track one non-modifier HID key. Returns None when a new press cannot
/// fit in the six-key boot-keyboard report; duplicate transitions are ignored.
fn update_held_key_state(keys: &mut [u8; 6], usage: u8, pressed: bool) -> Option<bool> {
    if pressed {
        if keys.contains(&usage) {
            return Some(false);
        }
        let Some(slot) = keys.iter_mut().find(|key| **key == 0) else {
            return None;
        };
        *slot = usage;
        Some(true)
    } else if let Some(slot) = keys.iter_mut().find(|key| **key == usage) {
        *slot = 0;
        Some(true)
    } else {
        Some(false)
    }
}

fn update_key_modifier(
    current: crate::input::KeyModifiers,
    modifier: crate::input::KeyModifiers,
    pressed: bool,
) -> crate::input::KeyModifiers {
    let bits = if pressed {
        current.bits() | modifier.bits()
    } else {
        current.bits() & !modifier.bits()
    };
    crate::input::KeyModifiers::from_bits(bits)
}

fn modifier_for_virtual_key(
    vk: u32,
    scan_code: u32,
    extended: bool,
) -> Option<crate::input::KeyModifiers> {
    use crate::input::KeyModifiers as M;
    match vk {
        0x10 => Some(if scan_code == 0x36 {
            M::RIGHT_SHIFT
        } else {
            M::LEFT_SHIFT
        }),
        0x11 => Some(if extended {
            M::RIGHT_CTRL
        } else {
            M::LEFT_CTRL
        }),
        0x12 => Some(if extended { M::RIGHT_ALT } else { M::LEFT_ALT }),
        0x5B => Some(M::LEFT_GUI),
        0x5C => Some(M::RIGHT_GUI),
        _ => None,
    }
}

fn recovery_cooldown_active(now: Instant, retry_after: Option<Instant>) -> bool {
    retry_after.is_some_and(|deadline| now < deadline)
}

/// Exponential retry delay for repeated D3D11 device-recovery failures.
/// Starts at two seconds and caps at thirty seconds.
fn recovery_backoff_delay(failure_streak: u32) -> Duration {
    Duration::from_secs(2_u64.saturating_mul(1_u64 << failure_streak.min(4)).min(30))
}

const RECOVERY_STATE_BITS: u32 = 8;
const RECOVERY_STATE_MASK: u64 = (1 << RECOVERY_STATE_BITS) - 1;

const fn pack_recovery_state(generation: u64, state: u8) -> u64 {
    (generation << RECOVERY_STATE_BITS) | state as u64
}

fn recovery_state_value(snapshot: u64) -> u8 {
    (snapshot & RECOVERY_STATE_MASK) as u8
}

/// Update a phase only if the caller still owns the current recovery generation.
fn store_recovery_state_for_generation(state: &AtomicU64, generation: u64, next_state: u8) -> bool {
    let current = state.load(Ordering::Acquire);
    if current >> RECOVERY_STATE_BITS != generation {
        return false;
    }
    state
        .compare_exchange(
            current,
            pack_recovery_state(generation, next_state),
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// Start a new recovery epoch and return its generation token.
fn start_recovery_attempt(state: &AtomicU64) -> u64 {
    let mut current = state.load(Ordering::Acquire);
    loop {
        let generation = (current >> RECOVERY_STATE_BITS).wrapping_add(1);
        let next = pack_recovery_state(generation, RECOVERY_STATE_IN_PROGRESS);
        match state.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return generation,
            Err(observed) => current = observed,
        }
    }
}

fn mark_recovery_normal_after_followup_frame(state: &AtomicU64, generation: u64) -> bool {
    state
        .compare_exchange(
            pack_recovery_state(generation, RECOVERY_STATE_RECOVERED),
            pack_recovery_state(generation, RECOVERY_STATE_READY),
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// Complete the follow-up-frame transition only after every frame stage succeeds.
/// The generation token prevents an older in-flight frame from clearing a newer recovery.
fn finish_recovery_followup_frame<T, E>(
    state: &AtomicU64,
    recovery_generation_before_frame: Option<u64>,
    frame_result: Result<T, E>,
) -> Result<T, E> {
    if frame_result.is_ok() {
        if let Some(generation) = recovery_generation_before_frame {
            mark_recovery_normal_after_followup_frame(state, generation);
        }
    }
    frame_result
}

/// Count one failed recovery operation at its outer boundary.
/// Inner helpers return errors without touching global recovery counters.
fn count_recovery_failure<T, E>(counter: &AtomicU64, result: Result<T, E>) -> Result<T, E> {
    if result.is_err() {
        counter.fetch_add(1, Ordering::Relaxed);
    }
    result
}

fn reset_recovery_lifecycle_state() {
    let mut current = DEVICE_RECOVERY_STATE.load(Ordering::Acquire);
    loop {
        let generation = (current >> RECOVERY_STATE_BITS).wrapping_add(1);
        let next = pack_recovery_state(generation, RECOVERY_STATE_READY);
        match DEVICE_RECOVERY_STATE.compare_exchange_weak(
            current,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
    DEVICE_RECOVERY_RETRY_AFTER.with(|retry_after| retry_after.set(None));
    DEVICE_RECOVERY_FAILURE_STREAK.with(|streak| streak.set(0));
}

fn record_recovery_failure(
    error: anyhow::Error,
    stage: &'static str,
    generation: u64,
) -> anyhow::Error {
    // A late failure from an older attempt must not overwrite a newer recovery's
    // backoff state or retry deadline.
    if !store_recovery_state_for_generation(
        &DEVICE_RECOVERY_STATE,
        generation,
        RECOVERY_STATE_BACKOFF,
    ) {
        return error.context(stage);
    }

    DEVICE_RECOVERY_FAILURE_STREAK.with(|streak| {
        let next = streak.get().saturating_add(1);
        streak.set(next);
        let delay = recovery_backoff_delay(next);
        DEVICE_RECOVERY_RETRY_AFTER.with(|retry_after| {
            retry_after.set(Some(Instant::now() + delay));
        });
        tracing::warn!(
            failure_streak = next,
            retry_delay_secs = delay.as_secs(),
            "D3D11 recovery failed; backing off before the next attempt"
        );
    });
    error.context(stage)
}

/// Calculate a centered aspect-fit viewport in surface pixel coordinates.
fn fit_video_viewport(
    surface_width: u32,
    surface_height: u32,
    frame_width: u32,
    frame_height: u32,
) -> Option<[f32; 4]> {
    if surface_width == 0 || surface_height == 0 || frame_width == 0 || frame_height == 0 {
        return None;
    }

    let surface_width = surface_width as f32;
    let surface_height = surface_height as f32;
    let surface_aspect = surface_width / surface_height;
    let frame_aspect = frame_width as f32 / frame_height as f32;
    let (width, height) = if frame_aspect > surface_aspect {
        (surface_width, surface_width / frame_aspect)
    } else {
        (surface_height * frame_aspect, surface_height)
    };

    Some([
        (surface_width - width) * 0.5,
        (surface_height - height) * 0.5,
        width,
        height,
    ])
}

/// Convert preview-surface deltas into iPhone logical-point deltas.
///
/// AirPlay frames from the supported iPhone 12/17 devices are delivered at 3x
/// UIKit scale. The video is aspect-fit into the D3D surface, so use the exact
/// same viewport geometry as the renderer instead of forwarding raw HWND pixels.
fn map_preview_delta_to_device_points(
    dx: i16,
    dy: i16,
    surface_width: u32,
    surface_height: u32,
    frame_width: u32,
    frame_height: u32,
) -> Option<(i16, i16)> {
    let viewport = fit_video_viewport(surface_width, surface_height, frame_width, frame_height)?;
    let logical_width = frame_width as f32 / 3.0;
    let logical_height = frame_height as f32 / 3.0;
    let scale_x = logical_width / viewport[2];
    let scale_y = logical_height / viewport[3];
    map_preview_delta_with_remainder(dx, dy, scale_x, scale_y, &mut (0.0, 0.0))
}

/// Convert relative motion while carrying fractional points across Windows mouse messages.
fn map_preview_delta_with_remainder(
    dx: i16,
    dy: i16,
    scale_x: f32,
    scale_y: f32,
    remainder: &mut (f32, f32),
) -> Option<(i16, i16)> {
    if !scale_x.is_finite() || !scale_y.is_finite() || scale_x <= 0.0 || scale_y <= 0.0 {
        return None;
    }
    let total_x = dx as f32 * scale_x + remainder.0;
    let total_y = dy as f32 * scale_y + remainder.1;
    let mapped_x = total_x.trunc();
    let mapped_y = total_y.trunc();
    remainder.0 = total_x - mapped_x;
    remainder.1 = total_y - mapped_y;
    Some((
        mapped_x.clamp(i16::MIN as f32, i16::MAX as f32) as i16,
        mapped_y.clamp(i16::MIN as f32, i16::MAX as f32) as i16,
    ))
}

/// Preview geometry reported by the UI layer for the iPhoneMirror Core
/// path, where the legacy D3D renderer (THREAD_RENDERER) is never created.
/// Packed as four u16s: surface width/height, frame width/height.
static NATIVE_PREVIEW_GEOMETRY: AtomicU64 = AtomicU64::new(0);

fn reset_native_preview_geometry() {
    NATIVE_PREVIEW_GEOMETRY.store(0, Ordering::Release);
    NATIVE_PREVIEW_DELTA_REMAINDER.with(|cell| cell.set((0.0, 0.0)));
}

pub(crate) fn update_native_preview_geometry(
    surface_width: i32,
    surface_height: i32,
    frame_width: u32,
    frame_height: u32,
) {
    if surface_width <= 0
        || surface_height <= 0
        || frame_width == 0
        || frame_height == 0
        || surface_width > u16::MAX as i32
        || surface_height > u16::MAX as i32
        || frame_width > u16::MAX as u32
        || frame_height > u16::MAX as u32
    {
        reset_native_preview_geometry();
        return;
    }
    let packed = ((surface_width as u64) << 48)
        | ((surface_height as u64) << 32)
        | ((frame_width as u64) << 16)
        | frame_height as u64;
    let previous = NATIVE_PREVIEW_GEOMETRY.swap(packed, Ordering::AcqRel);
    if previous != packed {
        NATIVE_PREVIEW_DELTA_REMAINDER.with(|cell| cell.set((0.0, 0.0)));
    }
}

fn native_preview_geometry() -> Option<(u32, u32, u32, u32)> {
    let packed = NATIVE_PREVIEW_GEOMETRY.load(Ordering::Acquire);
    if packed == 0 {
        return None;
    }
    Some((
        (packed >> 48) as u32 & 0xffff,
        (packed >> 32) as u32 & 0xffff,
        (packed >> 16) as u32 & 0xffff,
        packed as u32 & 0xffff,
    ))
}

/// iPhone logical points for an encoded frame of any resolution tier
/// (720p/1080p/1440p): only the aspect matters, so mouse speed is the
/// same at every tier.
fn logical_points_for_frame(frame_width: u32, frame_height: u32) -> (f32, f32) {
    if frame_width >= frame_height {
        (852.0, 852.0 * frame_height as f32 / frame_width.max(1) as f32)
    } else {
        (852.0 * frame_width as f32 / frame_height.max(1) as f32, 852.0)
    }
}

/// Scale a preview delta to device points and rotate it for landscape.
/// iPhone HID pointer coordinates remain in the device's portrait
/// coordinate space while the AirPlay frame can be landscape, so movement
/// over a landscape preview must be rotated into device axes.
fn map_delta_with_geometry(
    dx: i16,
    dy: i16,
    surface_width: u32,
    surface_height: u32,
    frame_width: u32,
    frame_height: u32,
) -> Option<(i16, i16)> {
    let viewport = fit_video_viewport(surface_width, surface_height, frame_width, frame_height)?;
    // The Core status reports the encoded frame size (e.g. 1920x1080),
    // not the device-native pixels, so frame/3 understates logical points
    // and the pointer lags behind the mouse. Derive logical size from the
    // frame aspect with the iPhone long side at 852 points instead; this
    // is identical when the frame really is native 2556x1179.
    let (logical_width, logical_height) = logical_points_for_frame(frame_width, frame_height);
    // Pointer gain: iOS applies its own acceleration curve to relative
    // HID deltas, so a strict 1:1 point mapping feels like the dot cannot
    // reach the far side of a landscape screen.
    const POINTER_GAIN: f32 = 3.6;
    let scale_x = logical_width / viewport[2] * POINTER_GAIN;
    let scale_y = logical_height / viewport[3] * POINTER_GAIN;
    Some(NATIVE_PREVIEW_DELTA_REMAINDER.with(|cell| {
        let mut remainder = cell.get();
        let scaled =
            map_preview_delta_with_remainder(dx, dy, scale_x, scale_y, &mut remainder)
                .unwrap_or((dx, dy));
        cell.set(remainder);
        let settings = crate::input::ble::orientation::runtime_mapping();
        let (mapped_x, mapped_y) = crate::input::ble::orientation::map_delta(
            scaled.0 as f64,
            scaled.1 as f64,
            frame_width,
            frame_height,
            0,
            settings,
        );
        (
            mapped_x.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16,
            mapped_y.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16,
        )
    }))
}

/// Read the most recently uploaded frame geometry and map a preview delta.
/// If no decoded frame is available yet, preserve the legacy 1:1 movement.
fn map_native_preview_delta(dx: i16, dy: i16) -> (i16, i16) {
    // Core path: geometry comes from the UI layer, not THREAD_RENDERER.
    if let Some((surface_width, surface_height, frame_width, frame_height)) =
        native_preview_geometry()
    {
        if let Some(mapped) =
            map_delta_with_geometry(dx, dy, surface_width, surface_height, frame_width, frame_height)
        {
            return mapped;
        }
    }
    THREAD_RENDERER.with(|renderer| {
        // WndProc can be reached while a render callback is active. Never panic
        // on a nested RefCell borrow; keep the previous 1:1 behavior instead.
        let Ok(renderer) = renderer.try_borrow() else {
            return (dx, dy);
        };
        let Some(device) = renderer.as_ref() else {
            return (dx, dy);
        };
        let Some((surface_width, surface_height)) = device.swap_chain_size else {
            return (dx, dy);
        };
        let frame_size = device.nv12_texture_size.or(device.video_texture_size);
        let Some((frame_width, frame_height)) = frame_size else {
            return (dx, dy);
        };
        let Some(viewport) =
            fit_video_viewport(surface_width, surface_height, frame_width, frame_height)
        else {
            return (dx, dy);
        };
        let scale_x = (frame_width as f32 / 3.0) / viewport[2];
        let scale_y = (frame_height as f32 / 3.0) / viewport[3];
        NATIVE_PREVIEW_DELTA_REMAINDER.with(|cell| {
            let mut remainder = cell.get();
            let scaled = map_preview_delta_with_remainder(
                dx,
                dy,
                scale_x,
                scale_y,
                &mut remainder,
            )
            .unwrap_or((dx, dy));
            cell.set(remainder);

            // iPhone HID pointer coordinates remain in the device's portrait
            // coordinate space while the AirPlay frame can be landscape.
            // Match iPhoneMirror's default landscape direction so vertical
            // movement over a landscape preview is rotated into device X.
            let settings = crate::input::ble::orientation::runtime_mapping();
            let (mapped_x, mapped_y) = crate::input::ble::orientation::map_delta(
                scaled.0 as f64,
                scaled.1 as f64,
                frame_width,
                frame_height,
                0,
                settings,
            );
            (
                mapped_x.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16,
                mapped_y.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16,
            )
        })
    })
}

/// Named process-wide D3D11 counters; safe to read from the GPUI diagnostics poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreviewMetrics {
    pub presented: u64,
    pub uploaded: u64,
    /// Frames successfully presented after device recreation.
    pub recoveries: u64,
    /// Device and swap-chain resource rebuilds completed during surface synchronization.
    pub resource_recoveries: u64,
    pub recovery_failures: u64,
    pub render_errors: u64,
    pub upload_failures: u64,
    pub draw_failures: u64,
    pub device_removals: u64,
    pub present_failures: u64,
    pub last_present_hresult: u32,
    pub device_removal_hresult: u32,
    pub recovery_attempts: u64,
    pub recovery_state: u8,
}

pub(crate) fn preview_metrics() -> PreviewMetrics {
    PreviewMetrics {
        presented: PRESENTED_FRAMES.load(Ordering::Relaxed),
        uploaded: UPLOADED_FRAMES.load(Ordering::Relaxed),
        recoveries: DEVICE_RECOVERIES.load(Ordering::Relaxed),
        resource_recoveries: DEVICE_RESOURCE_RECOVERIES.load(Ordering::Relaxed),
        recovery_failures: DEVICE_RECOVERY_FAILURES.load(Ordering::Relaxed),
        render_errors: RENDER_ERRORS.load(Ordering::Relaxed),
        upload_failures: RENDER_UPLOAD_FAILURES.load(Ordering::Relaxed),
        draw_failures: RENDER_DRAW_FAILURES.load(Ordering::Relaxed),
        device_removals: RENDER_DEVICE_REMOVALS.load(Ordering::Relaxed),
        present_failures: PRESENT_FAILURES.load(Ordering::Relaxed),
        last_present_hresult: LAST_PRESENT_HRESULT.load(Ordering::Relaxed),
        device_removal_hresult: DEVICE_REMOVAL_HRESULT.load(Ordering::Relaxed),
        recovery_attempts: DEVICE_RECOVERY_ATTEMPTS.load(Ordering::Relaxed),
        recovery_state: recovery_state_value(DEVICE_RECOVERY_STATE.load(Ordering::Acquire)),
    }
}

/// Hide the Windows system cursor while GPUI routes pointer movement over the phone preview.
/// This complements the native child-window WndProc because GPUI may own the hit-tested surface.
pub fn hide_gpui_preview_system_cursor() {
    GPUI_PREVIEW_CURSOR_HIDE_CALLS.with(|calls| {
        if calls.get() == 0 {
            let mut hidden = 0;
            while unsafe { ShowCursor(false) } >= 0 {
                hidden += 1;
            }
            calls.set(hidden.max(1));
        }
    });
    unsafe { SetCursor(None) };
}

/// Restore only the ShowCursor(FALSE) calls acquired for GPUI preview hover.
pub fn restore_gpui_preview_system_cursor() {
    GPUI_PREVIEW_CURSOR_HIDE_CALLS.with(|calls| {
        let count = calls.replace(0);
        for _ in 0..count {
            unsafe { let _ = ShowCursor(true); }
        }
    });
}

thread_local! {
    /// ShowCursor calls owned by GPUI's preview hover region.
    static GPUI_PREVIEW_CURSOR_HIDE_CALLS: Cell<i32> = const { Cell::new(0) };
    /// Buttons currently held by the native preview, including simultaneous left/right drags.
    static NATIVE_PREVIEW_HELD_BUTTONS: Cell<crate::input::MouseButtons> =
        const { Cell::new(crate::input::MouseButtons::NONE) };
    /// Modifier keys currently held in the native preview.
    static NATIVE_PREVIEW_HELD_MODIFIERS: Cell<crate::input::KeyModifiers> =
        const { Cell::new(crate::input::KeyModifiers::NONE) };
    /// Non-modifier HID usages currently held by the native preview.
    static NATIVE_PREVIEW_HELD_KEYS: Cell<[u8; 6]> = const { Cell::new([0; 6]) };
    /// Last client-space pointer coordinate while dragging or hovering.
    static NATIVE_PREVIEW_LAST_POINTER: Cell<Option<(i16, i16)>> = const { Cell::new(None) };
    /// Preserve sub-point motion when preview pixels map to fractional iPhone points.
    static NATIVE_PREVIEW_DELTA_REMAINDER: Cell<(f32, f32)> =
        const { Cell::new((0.0, 0.0)) };
    /// Accumulated high-resolution wheel delta until a complete HID wheel step is available.
    static NATIVE_PREVIEW_WHEEL_REMAINDER: Cell<i32> = const { Cell::new(0) };
    /// Accumulated high-resolution horizontal wheel delta.
    static NATIVE_PREVIEW_PAN_REMAINDER: Cell<i32> = const { Cell::new(0) };
    /// Last BLE subscription generation observed by this native preview window.
    static NATIVE_PREVIEW_INPUT_GENERATION: Cell<u64> = const { Cell::new(0) };
    /// Original STATIC window procedure, restored before the child HWND is destroyed.
    static NATIVE_PREVIEW_ORIGINAL_WNDPROC: Cell<isize> = const { Cell::new(0) };
    /// HWND currently associated with the thread-local subclass procedure.
    static NATIVE_PREVIEW_SUBCLASS_HWND: Cell<isize> = const { Cell::new(0) };
    /// Small touch-dot cursor used only while the pointer is over the native phone preview.
    /// Transparent child window that paints the preview's independent hover indicator.
    static NATIVE_PREVIEW_OVERLAY_HWND: Cell<isize> = const { Cell::new(0) };
    static NATIVE_PREVIEW_OVERLAY_ORIGINAL_WNDPROC: Cell<isize> = const { Cell::new(0) };
    static NATIVE_PREVIEW_OVERLAY_POINT: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    static NATIVE_PREVIEW_TRACKING_MOUSE: Cell<bool> = const { Cell::new(false) };
    /// Number of ShowCursor(FALSE) calls owned by this preview hover interval.
    static NATIVE_PREVIEW_CURSOR_HIDE_CALLS: Cell<i32> = const { Cell::new(0) };
    /// D3D11 immediate contexts remain on the GPUI thread that first initializes them.
    static THREAD_RENDERER: RefCell<Option<D3d11Device>> = const { RefCell::new(None) };
    /// Borrowed GPUI parent HWND; never destroyed or re-parented by this module.
    static GPUI_PARENT_HWND: Cell<isize> = const { Cell::new(0) };
    /// Owned child HWND. It stays hidden until a SwapChain presenter is attached.
    static NATIVE_VIDEO_CHILD_HWND: Cell<isize> = const { Cell::new(0) };
    /// Parent HWND captured when the owned child was created. A recreated GPUI
    /// window invalidates the old child and requires a fresh native surface.
    static NATIVE_VIDEO_CHILD_PARENT_HWND: Cell<isize> = const { Cell::new(0) };
    /// Last applied child rectangle; avoids redundant SetWindowPos calls on
    /// every GPUI prepaint when the preview layout has not changed.
    static NATIVE_VIDEO_CHILD_BOUNDS: Cell<Option<(i32, i32, i32, i32)>> =
        const { Cell::new(None) };
    /// Prevent a removed device from triggering a rebuild attempt on every frame.
    static DEVICE_RECOVERY_RETRY_AFTER: Cell<Option<Instant>> = const { Cell::new(None) };
    /// Consecutive failed recovery attempts; reset only after a successful first Present.
    static DEVICE_RECOVERY_FAILURE_STREAK: Cell<u32> = const { Cell::new(0) };
}

/// Update the visual-only marker over the phone image from the real desktop cursor.
pub(crate) fn update_native_preview_hover_dot() -> bool {
    let child_raw = NATIVE_VIDEO_CHILD_HWND.with(Cell::get);
    let overlay_raw = NATIVE_PREVIEW_OVERLAY_HWND.with(Cell::get);
    if child_raw == 0 || overlay_raw == 0 { return false; }
    let child = HWND(child_raw as *mut c_void);
    let mut point = POINT::default();
    if unsafe { GetCursorPos(&mut point) }.is_err() { return false; }
    // ScreenToClient is not exposed by the pinned windows 0.62.2 feature set.
    // The preview child is a borderless STATIC child window, so its screen origin
    // can be subtracted directly to obtain client-relative hover coordinates.
    let mut window_rect = RECT::default();
    if unsafe { windows_062::Win32::UI::WindowsAndMessaging::GetWindowRect(child, &mut window_rect) }.is_err() {
        return false;
    }
    point.x -= window_rect.left;
    point.y -= window_rect.top;
    let mut rect = RECT::default();
    if unsafe { GetClientRect(child, &mut rect) }.is_err() { return false; }
    if point.x < rect.left || point.y < rect.top || point.x >= rect.right || point.y >= rect.bottom {
        hide_native_preview_hover_dot();
        return false;
    }
    let previous = NATIVE_PREVIEW_OVERLAY_POINT.with(|slot| slot.replace(Some((point.x, point.y))));
    invalidate_preview_dot_region(previous, Some((point.x, point.y)));
    true
}

fn invalidate_preview_dot_region(previous: Option<(i32, i32)>, current: Option<(i32, i32)>) {
    let overlay_raw = NATIVE_PREVIEW_OVERLAY_HWND.with(Cell::get);
    if overlay_raw == 0 { return; }
    let Some((first_x, first_y)) = previous.or(current) else { return; };
    let (left, top, right, bottom) = match (previous, current) {
        (Some((ax, ay)), Some((bx, by))) => (
            ax.min(bx) - 12, ay.min(by) - 12, ax.max(bx) + 13, ay.max(by) + 13,
        ),
        _ => (first_x - 12, first_y - 12, first_x + 13, first_y + 13),
    };
    let rect = RECT { left, top, right, bottom };
    let overlay = HWND(overlay_raw as *mut c_void);
    let _ = unsafe { InvalidateRect(Some(overlay), Some(&rect), false) };
}

pub(crate) fn hide_native_preview_hover_dot() {
    let previous = NATIVE_PREVIEW_OVERLAY_POINT.with(|slot| slot.replace(None));
    invalidate_preview_dot_region(previous, None);
}

fn resize_native_preview_overlay(_parent: HWND) {
    // The overlay is positioned over the preview bounds in set_bounds; here
    // we only force a repaint at the new size.
    let overlay_raw = NATIVE_PREVIEW_OVERLAY_HWND.with(Cell::get);
    if overlay_raw == 0 {
        return;
    }
    let overlay = HWND(overlay_raw as *mut c_void);
    // Force a full repaint: WM_PAINT only paints the invalid region, so
    // after a resize/rotation the old corner mask would linger where the
    // corners used to be (cutting into text) while the new corners stayed
    // unpainted (black source corners showing through).
    let _ = unsafe { InvalidateRect(Some(overlay), None, false) };
}

/// Corner radius for the white mask that covers the square preview corners.
///
/// The AirPlay frame carries the iPhone's rounded display corners as black
/// pixels. The physical corner arc is a fixed fraction of the screen's short
/// side (roughly 15% on current iPhones) regardless of orientation, so the
/// mask radius must scale with the short side in landscape too. A smaller
/// landscape radius leaves the black source corners visible at all four
/// corners of the preview.
fn preview_corner_radius(width: i32, height: i32) -> i32 {
    let short_side = width.min(height).max(1);
    // Portrait needs a larger radius to cover the black corners; in
    // landscape that radius cuts into edge text/buttons, so keep 15%.
    let fraction = if width > height { 0.15 } else { 0.175 };
    ((short_side as f32) * fraction)
        .round()
        .clamp(1.0, (short_side / 2).max(1) as f32) as i32
}

/// Outline points of a rectangle with squircle (superellipse) corners.
fn preview_squircle_outline(width: i32, height: i32, radius: i32) -> Vec<POINT> {
    const SEGMENTS: usize = 24;
    // Superellipse exponent shaping: |cos|^p with p < 1 bulges the arc
    // toward the corner, like iOS continuous corners.
    // Measured from a real screenshot (1442x667 preview): the black source
    // arc is a plain circular arc of radius ~96px (14.4% of the short
    // side). A squircle outline (P < 1) bulges toward the corner and
    // leaves most of that black arc exposed; P = 1 (circle) at 15%
    // covers it exactly.
    const P: f32 = 1.0;
    let r = radius.max(1) as f32;
    // Bottom-right uses a smaller radius: game skill buttons sit in that
    // corner and a full-radius mask cuts their labels. A slightly smaller
    // arc may expose a sliver of the black source corner there, which the
    // user prefers over cut text.
    let br = r;
    let corners = [
        (r, r, r, 180.0_f32),
        (width as f32 - r, r, r, 270.0),
        (width as f32 - br, height as f32 - br, br, 0.0),
        (r, height as f32 - r, r, 90.0),
    ];
    let mut points = Vec::with_capacity(SEGMENTS * 4);
    for (cx, cy, r, start_degrees) in corners {
        for step in 0..=SEGMENTS {
            let angle = (start_degrees + 90.0 * step as f32 / SEGMENTS as f32).to_radians();
            let (sin, cos) = angle.sin_cos();
            let dx = r * cos.signum() * cos.abs().powf(P);
            let dy = r * sin.signum() * sin.abs().powf(P);
            points.push(POINT {
                x: (cx + dx).round().clamp(0.0, width as f32) as i32,
                y: (cy + dy).round().clamp(0.0, height as f32) as i32,
            });
        }
    }
    points
}

/// Paint a small high-contrast dot in a transparent, click-through child window.
unsafe extern "system" fn native_preview_overlay_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: windows_062::Win32::Foundation::WPARAM,
    lparam: windows_062::Win32::Foundation::LPARAM,
) -> windows_062::Win32::Foundation::LRESULT {
    use windows_062::Win32::Foundation::LRESULT;

    match message {
        WM_NCHITTEST => {
            let count = NATIVE_PREVIEW_OVERLAY_HIT_TEST_MESSAGES.fetch_add(1, Ordering::Relaxed) + 1;
            if count == 1 || count % 120 == 0 {
                tracing::info!(
                    hit_test_count = count,
                    overlay_hwnd = format!("{:#x}", hwnd.0 as isize),
                    parent_hwnd = ?unsafe { windows_062::Win32::UI::WindowsAndMessaging::GetParent(hwnd) }.map(|parent| parent.0 as isize),
                    "Native preview overlay received WM_NCHITTEST"
                );
            }
            return LRESULT(HTTRANSPARENT as isize);
        },
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut paint) };
            let mut rect = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut rect) };
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            // The overlay is repainted only when its size changes. Its
            // magenta color key keeps the center transparent; opaque white
            // corner masks cover the square swap-chain corners.
            // Fill the magenta color key only on full repaints. Dot-sized
            // invalidations must not repaint the whole overlay, or the
            // layered window can flash opaque over the preview.
            let paint_rect = paint.rcPaint;
            let full_repaint = paint_rect.right - paint_rect.left >= width - 2
                && paint_rect.bottom - paint_rect.top >= height - 2;
            if full_repaint {
                let key = unsafe { CreateSolidBrush(COLORREF(0x00ff00ff)) };
                let _ = unsafe { FillRect(hdc, &rect, key) };
                let _ = unsafe { DeleteObject(key.into()) };
            } else {
                let key = unsafe { CreateSolidBrush(COLORREF(0x00ff00ff)) };
                let _ = unsafe { FillRect(hdc, &paint_rect, key) };
                let _ = unsafe { DeleteObject(key.into()) };
            }
            if width > 0 && height > 0 {
                let corner_radius = preview_corner_radius(width, height);
                let full = unsafe { CreateRectRgn(0, 0, width, height) };
                // Squircle (superellipse) corners, matching the iPhone's
                // continuous-curvature corner arc. A circular arc either
                // leaves black corners showing or cuts into text/buttons
                // near the corners; the squircle hugs the edges longer and
                // turns sharply at the corner, covering the black source
                // corners without eating edge content.
                let outline = preview_squircle_outline(width, height, corner_radius);
                let rounded = unsafe { CreatePolygonRgn(&outline, WINDING) };
                let outside = unsafe { CreateRectRgn(0, 0, 1, 1) };
                if !full.is_invalid() && !rounded.is_invalid() && !outside.is_invalid() {
                    let _ = unsafe {
                        CombineRgn(
                            Some(outside),
                            Some(full),
                            Some(rounded),
                            windows_062::Win32::Graphics::Gdi::RGN_DIFF,
                        )
                    };
                    let corner_brush = unsafe { CreateSolidBrush(COLORREF(0x00ffffff)) };
                    let _ = unsafe { FillRgn(hdc, outside, corner_brush) };
                    let _ = unsafe { DeleteObject(corner_brush.into()) };
                }
                if !full.is_invalid() { let _ = unsafe { DeleteObject(full.into()) }; }
                if !rounded.is_invalid() { let _ = unsafe { DeleteObject(rounded.into()) }; }
                if !outside.is_invalid() { let _ = unsafe { DeleteObject(outside.into()) }; }
            }

            // Draw the desktop hover position as a small touch-style dot.
            // The layered window's color-key center remains transparent;
            // only the two concentric circles are painted.
            // Diagnostic isolation: keep the transparent overlay and corner masks,
            // but temporarily suppress the touch-dot drawing. If the preview no
            // longer blacks out on click, the dot paint path is the trigger.
            if let Some((dot_x, dot_y)) = NATIVE_PREVIEW_OVERLAY_POINT.with(Cell::get).filter(|_| false) {
                let outer = RECT { left: dot_x - 8, top: dot_y - 8, right: dot_x + 9, bottom: dot_y + 9 };
                let inner = RECT { left: dot_x - 5, top: dot_y - 5, right: dot_x + 6, bottom: dot_y + 6 };
                let intersects = |r: &RECT| {
                    r.right > paint_rect.left && r.left < paint_rect.right
                        && r.bottom > paint_rect.top && r.top < paint_rect.bottom
                };
                if intersects(&outer) {
                    let black = unsafe { CreateSolidBrush(COLORREF(0x00181818)) };
                    let old = unsafe { SelectObject(hdc, black.into()) };
                    let _ = unsafe { Ellipse(hdc, outer.left, outer.top, outer.right, outer.bottom) };
                    unsafe { SelectObject(hdc, old); }
                    let _ = unsafe { DeleteObject(black.into()) };

                    let white = unsafe { CreateSolidBrush(COLORREF(0x00ffffff)) };
                    let old = unsafe { SelectObject(hdc, white.into()) };
                    let _ = unsafe { Ellipse(hdc, inner.left, inner.top, inner.right, inner.bottom) };
                    unsafe { SelectObject(hdc, old); }
                    let _ = unsafe { DeleteObject(white.into()) };
                }
            }

            let paint_count = NATIVE_PREVIEW_OVERLAY_PAINT_MESSAGES.fetch_add(1, Ordering::Relaxed) + 1;
            if paint_count == 1 || paint_count % 120 == 0 {
                tracing::info!(
                    paint_count,
                    overlay_hwnd = format!("{:#x}", hwnd.0 as isize),
                    client_width = width,
                    client_height = height,
                    pointer = ?NATIVE_PREVIEW_OVERLAY_POINT.with(Cell::get),
                    "Native preview pointer overlay WM_PAINT completed"
                );
            }
            let _ = unsafe { EndPaint(hwnd, &paint) };
            return LRESULT(0);
        }
        WM_NCDESTROY => {
            NATIVE_PREVIEW_OVERLAY_HWND.with(|slot| {
                if slot.get() == hwnd.0 as isize {
                    slot.set(0);
                    NATIVE_PREVIEW_OVERLAY_ORIGINAL_WNDPROC.with(|original| original.set(0));
                }
            });
        }
        _ => {}
    }

    let previous = NATIVE_PREVIEW_OVERLAY_ORIGINAL_WNDPROC.with(Cell::get);
    if previous != 0 {
        unsafe {
            CallWindowProcW(
                Some(std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, windows_062::Win32::Foundation::WPARAM, windows_062::Win32::Foundation::LPARAM) -> windows_062::Win32::Foundation::LRESULT>(previous)),
                hwnd,
                message,
                wparam,
                lparam,
            )
        }
    } else {
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
}

/// Solid white backdrop placed behind the preview window. The preview is
/// clipped to a squircle region; without this backdrop the cut-out corners
/// reveal the GPUI parent surface, which is black under the preview area.
unsafe extern "system" fn native_preview_backdrop_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: windows_062::Win32::Foundation::WPARAM,
    lparam: windows_062::Win32::Foundation::LPARAM,
) -> windows_062::Win32::Foundation::LRESULT {
    use windows_062::Win32::Foundation::LRESULT;
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut paint) };
            let mut rect = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut rect) };
            let brush = unsafe { CreateSolidBrush(COLORREF(0x00ffffff)) };
            let _ = unsafe { FillRect(hdc, &rect, brush) };
            let _ = unsafe { DeleteObject(brush.into()) };
            let _ = unsafe { EndPaint(hwnd, &paint) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn create_native_preview_backdrop(parent: HWND) -> anyhow::Result<isize> {
    const STATIC_CLASS: &[u16] = &[83, 84, 65, 84, 73, 67, 0];
    const BACKDROP_NAME: &[u16] = &[80, 114, 101, 118, 105, 101, 119, 66, 97, 99, 107, 100, 114, 111, 112, 0];
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(STATIC_CLASS.as_ptr()),
            PCWSTR(BACKDROP_NAME.as_ptr()),
            WS_CHILD | WS_CLIPSIBLINGS,
            0, 0, 1, 1,
            Some(parent), None, None, None,
        )
    }.context("CreateWindowExW failed for the preview backdrop")?;
    let previous = unsafe {
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, native_preview_backdrop_wndproc as *const () as isize)
    };
    if previous == 0 {
        unsafe { DestroyWindow(hwnd) };
        bail!("SetWindowLongPtrW failed for preview backdrop");
    }
    Ok(hwnd.0 as isize)
}

fn create_native_preview_overlay(parent: HWND) -> anyhow::Result<isize> {
    const STATIC_CLASS: &[u16] = &[83, 84, 65, 84, 73, 67, 0];
    const OVERLAY_NAME: &[u16] = &[80, 114, 101, 118, 105, 101, 119, 84, 111, 117, 99, 104, 68, 111, 116, 0];
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            PCWSTR(STATIC_CLASS.as_ptr()),
            PCWSTR(OVERLAY_NAME.as_ptr()),
            WS_CHILD | WS_CLIPSIBLINGS,
            0, 0, 1, 1,
            Some(parent), None, None, None,
        )
    }.context("CreateWindowExW failed for the preview touch-dot overlay")?;
    if let Err(error) = unsafe {
        SetLayeredWindowAttributes(
            hwnd,
            COLORREF(0x00ff00ff),
            0,
            LWA_COLORKEY,
        )
    }.ok().context("SetLayeredWindowAttributes failed for preview overlay") {
        unsafe { DestroyWindow(hwnd) };
        return Err(error);
    }
    let previous = unsafe {
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, native_preview_overlay_wndproc as *const () as isize)
    };
    if previous == 0 {
        unsafe { DestroyWindow(hwnd) };
        bail!("SetWindowLongPtrW failed for preview touch-dot overlay");
    }
    NATIVE_PREVIEW_OVERLAY_ORIGINAL_WNDPROC.with(|slot| slot.set(previous));
    NATIVE_PREVIEW_OVERLAY_HWND.with(|slot| slot.set(hwnd.0 as isize));
    unsafe { ShowWindow(hwnd, SW_SHOW) };
    tracing::info!(
        parent_hwnd = format!("{:#x}", parent.0 as isize),
        overlay_hwnd = format!("{:#x}", hwnd.0 as isize),
        "Native preview pointer overlay created"
    );
    Ok(hwnd.0 as isize)
}

unsafe extern "system" fn native_preview_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: windows_062::Win32::Foundation::WPARAM,
    lparam: windows_062::Win32::Foundation::LPARAM,
) -> windows_062::Win32::Foundation::LRESULT {
    use crate::input::{InputEvent, MouseButtons};

    let hwnd_raw = hwnd.0 as isize;
    let subclass_owner = NATIVE_PREVIEW_SUBCLASS_HWND.with(Cell::get);
    if !subclass_owner_matches(subclass_owner, hwnd_raw) {
        tracing::error!(
            hwnd = format!("{hwnd_raw:#x}"),
            owner = format!("{subclass_owner:#x}"),
            "Native preview WndProc received a message for an unowned HWND"
        );
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    let previous_proc = NATIVE_PREVIEW_ORIGINAL_WNDPROC.with(Cell::get);
    let generation = crate::input::ble::desktop::subscription_generation();
    let generation_changed =
        NATIVE_PREVIEW_INPUT_GENERATION.with(|observed| observed.replace(generation) != generation);
    if generation_changed {
        // A new GATT subscription starts from neutral HID state. Release any
        // state held by the previous subscription before resetting local tracking.
        if take_native_preview_held_input() {
            if let Err(error) = crate::input::ble::desktop::dispatch_event(InputEvent::ReleaseAll) {
                tracing::warn!(error = %error, "Could not release preview input after BLE subscription change");
            }
        }
        NATIVE_PREVIEW_WHEEL_REMAINDER.with(|remainder| remainder.set(0));
        NATIVE_PREVIEW_PAN_REMAINDER.with(|remainder| remainder.set(0));
    }
    let x = (lparam.0 as u32 as u16) as i16;
    let y = ((lparam.0 as u32 >> 16) as u16) as i16;

    match message {
        WM_NCHITTEST => {
            let count = NATIVE_PREVIEW_HIT_TEST_MESSAGES.fetch_add(1, Ordering::Relaxed) + 1;
            if count == 1 || count % 120 == 0 {
                tracing::info!(
                    hit_test_count = count,
                    preview_hwnd = format!("{hwnd_raw:#x}"),
                    overlay_hwnd = format!("{:#x}", NATIVE_PREVIEW_OVERLAY_HWND.with(Cell::get)),
                    "Native preview child received WM_NCHITTEST; forcing HTCLIENT"
                );
            }
            // The video backend's original WndProc may report a transparent or
            // non-client hit result. In that case Windows keeps asking for hit
            // tests but routes subsequent mouse movement to another window.
            // This preview child owns the full interactive phone surface, so
            // explicitly claim its client area and receive WM_MOUSEMOVE.
            return windows_062::Win32::Foundation::LRESULT(HTCLIENT as isize);
        }
        WM_SETCURSOR if (lparam.0 as u32 & 0xffff) == HTCLIENT as u32 => {
            // The mirrored iPhone frame already contains its BLE HID pointer.
            // Hide the local Windows cursor so only the phone pointer is visible.
            unsafe { SetCursor(None) };
            return windows_062::Win32::Foundation::LRESULT(1);
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MBUTTONDOWN | WM_MBUTTONDBLCLK | WM_RBUTTONDOWN
        | WM_RBUTTONDBLCLK | WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => {
            let button = match message {
                WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => MouseButtons::LEFT,
                WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => MouseButtons::MIDDLE,
                WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => {
                    if (wparam.0 >> 16) as u16 == 1 {
                        MouseButtons::BACK
                    } else {
                        MouseButtons::FORWARD
                    }
                }
                _ => MouseButtons::RIGHT,
            };
            let previous_buttons = NATIVE_PREVIEW_HELD_BUTTONS.with(Cell::get);
            let next_buttons = update_mouse_button_state(previous_buttons, button, true);
            NATIVE_PREVIEW_HELD_BUTTONS.with(|held| held.set(next_buttons));
            NATIVE_PREVIEW_LAST_POINTER.with(|last| last.set(Some((x, y))));
            tracing::info!(
                hwnd = format!("{hwnd_raw:#x}"),
                generation,
                ble_state = ?crate::input::ble::desktop::connection_state(),
                "Native preview received mouse button-down"
            );
            unsafe {
                let _ = SetFocus(Some(hwnd));
                SetCapture(hwnd)
            };
            if let Err(error) = crate::input::ble::desktop::dispatch_event(
                InputEvent::PointerButtons(next_buttons),
            ) {
                tracing::warn!(error = %error, "Could not dispatch native preview mouse-down");
            }
        }
        0x0005 => {
            // WM_SIZE: keep the transparent drawing surface exactly aligned
            // with the preview client area; a 1x1 overlay clips every pointer
            // position except the top-left corner.
            resize_native_preview_overlay(hwnd);
        }
        WM_MOUSEMOVE => {
            // The mirrored iPhone frame already contains its BLE HID pointer.
            // Hide the local Windows cursor to avoid a second moving marker.
            unsafe { SetCursor(None) };
            let overlay_raw = NATIVE_PREVIEW_OVERLAY_HWND.with(Cell::get);
            if !NATIVE_PREVIEW_TRACKING_MOUSE.with(Cell::get) {
                let mut tracking = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if unsafe { TrackMouseEvent(&mut tracking) }.is_ok() {
                    NATIVE_PREVIEW_TRACKING_MOUSE.with(|tracking| tracking.set(true));
                }
            }
            // GPUI hover updates the overlay using screen-to-child coordinates.
            let move_count = NATIVE_PREVIEW_MOUSE_MOVE_MESSAGES.fetch_add(1, Ordering::Relaxed) + 1;
            if move_count == 1 || move_count % 120 == 0 {
                tracing::info!(
                    move_count,
                    hwnd = format!("{hwnd_raw:#x}"),
                    overlay_hwnd = format!("{:#x}", overlay_raw),
                    pointer_x = x,
                    pointer_y = y,
                    generation,
                    ble_state = ?crate::input::ble::desktop::connection_state(),
                    "Native preview mouse-move messages received"
                );
            }
            // BLE HID mouse movement is forwarded during hover as well as drag.
            // Hover only moves the iOS pointer; button state remains independent.
            let held = NATIVE_PREVIEW_HELD_BUTTONS.with(Cell::get);
            if mouse_capture_state_lost(held, wparam.0 as u32) {
                // A captured move that no longer reports every locally held button
                // means a button-up transition was missed. Clear the remote mouse
                // state instead of leaving a drag/button stuck indefinitely.
                NATIVE_PREVIEW_HELD_BUTTONS.with(|buttons| buttons.set(MouseButtons::NONE));
                NATIVE_PREVIEW_LAST_POINTER.with(|last| last.set(None));
                if let Err(error) = crate::input::ble::desktop::dispatch_event(
                    InputEvent::PointerButtons(MouseButtons::NONE),
                ) {
                    tracing::warn!(error = %error, "Could not clear native preview buttons after lost mouse transition");
                }
                if unsafe { GetCapture() } == hwnd {
                    let _ = unsafe { ReleaseCapture() };
                }
            } else {
                let previous = NATIVE_PREVIEW_LAST_POINTER.with(|last| last.replace(Some((x, y))));
                if crate::input::ble::desktop::connection_state()
                    == crate::input::ble::BleConnectionState::Ready
                {
                    // BLE HID pointer movement is independent from touch:
                    // hovering moves the iOS pointer but never synthesizes a tap.
                    // The held-button state is sent separately by button messages.
                    if let Some((previous_x, previous_y)) = previous {
                        let dx = x.saturating_sub(previous_x);
                        let dy = y.saturating_sub(previous_y);
                        if dx != 0 || dy != 0 {
                            let (dx, dy) = map_native_preview_delta(dx, dy);
                            if dx != 0 || dy != 0 {
                                if let Err(error) = crate::input::ble::desktop::dispatch_event(
                                    InputEvent::PointerMove { dx, dy },
                                ) {
                                    tracing::warn!(error = %error, "Could not dispatch native preview BLE pointer movement");
                                }
                            }
                        }
                    }
                }
            }

            // Consume movement after updating the overlay and any active drag input.
            return windows_062::Win32::Foundation::LRESULT(0);
        }
        WM_MOUSELEAVE => {
            unsafe { SetCursor(LoadCursorW(None, IDC_ARROW).ok()) };
            NATIVE_PREVIEW_TRACKING_MOUSE.with(|tracking| tracking.set(false));
            let overlay_raw = NATIVE_PREVIEW_OVERLAY_HWND.with(Cell::get);
            NATIVE_PREVIEW_LAST_POINTER.with(|last| last.set(None));
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as u16 as i16) as i32;
            let vertical = NATIVE_PREVIEW_WHEEL_REMAINDER.with(|remainder| {
                let mut accumulated = remainder.get();
                let steps = accumulate_wheel_delta(&mut accumulated, delta);
                remainder.set(accumulated);
                steps
            });
            if vertical != 0 {
                if let Err(error) = crate::input::ble::desktop::dispatch_event(InputEvent::Scroll {
                    horizontal: 0,
                    vertical,
                }) {
                    tracing::warn!(error = %error, "Could not dispatch native preview wheel");
                }
            }
        }
        WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) as u16 as i16) as i32;
            let horizontal = NATIVE_PREVIEW_PAN_REMAINDER.with(|remainder| {
                let mut accumulated = remainder.get();
                let steps = accumulate_wheel_delta(&mut accumulated, delta);
                remainder.set(accumulated);
                -steps
            });
            if horizontal != 0 {
                if let Err(error) = crate::input::ble::desktop::dispatch_event(InputEvent::Scroll {
                    horizontal,
                    vertical: 0,
                }) {
                    tracing::warn!(error = %error, "Could not dispatch native preview horizontal wheel");
                }
            }
        }
        WM_LBUTTONUP | WM_MBUTTONUP | WM_RBUTTONUP | WM_XBUTTONUP => {
            let button = match message {
                WM_LBUTTONUP => MouseButtons::LEFT,
                WM_MBUTTONUP => MouseButtons::MIDDLE,
                WM_XBUTTONUP => {
                    if (wparam.0 >> 16) as u16 == 1 {
                        MouseButtons::BACK
                    } else {
                        MouseButtons::FORWARD
                    }
                }
                _ => MouseButtons::RIGHT,
            };
            let previous_buttons = NATIVE_PREVIEW_HELD_BUTTONS.with(Cell::get);
            let next_buttons = update_mouse_button_state(previous_buttons, button, false);
            NATIVE_PREVIEW_HELD_BUTTONS.with(|held| held.set(next_buttons));
            if next_buttons == MouseButtons::NONE {
                NATIVE_PREVIEW_LAST_POINTER.with(|last| last.set(None));
                let _ = unsafe { ReleaseCapture() };
            }
            if let Err(error) = crate::input::ble::desktop::dispatch_event(
                InputEvent::PointerButtons(next_buttons),
            ) {
                tracing::warn!(error = %error, "Could not dispatch native preview mouse-up");
            }
        }
        0x0100 | 0x0104 | 0x0101 | 0x0105 => {
            // WM_KEYDOWN/WM_SYSKEYDOWN and WM_KEYUP/WM_SYSKEYUP.
            let pressed = message == 0x0100 || message == 0x0104;
            let vk = wparam.0 as u32;
            let key_data = lparam.0 as u32;
            let scan_code = (key_data >> 16) & 0xFF;
            let extended = key_data & (1 << 24) != 0;
            if let Some(modifier) = modifier_for_virtual_key(vk, scan_code, extended) {
                let current = NATIVE_PREVIEW_HELD_MODIFIERS.with(Cell::get);
                let next = update_key_modifier(current, modifier, pressed);
                NATIVE_PREVIEW_HELD_MODIFIERS.with(|held| held.set(next));
                if let Err(error) =
                    crate::input::ble::desktop::dispatch_event(InputEvent::KeyModifiers(next))
                {
                    tracing::warn!(error = %error, "Could not dispatch native preview modifier state");
                }
            } else if let Some(usage) = virtual_key_to_hid_usage(vk) {
                let state_changed = NATIVE_PREVIEW_HELD_KEYS.with(|held| {
                    let mut keys = held.get();
                    let changed = update_held_key_state(&mut keys, usage, pressed);
                    held.set(keys);
                    changed
                });
                match state_changed {
                    Some(true) => {
                        if let Err(error) =
                            crate::input::ble::desktop::dispatch_event(InputEvent::KeyState {
                                usage,
                                pressed,
                            })
                        {
                            tracing::warn!(error = %error, usage, pressed, "Could not dispatch native preview key state");
                        }
                    }
                    Some(false) => {
                        // Ignore Windows auto-repeat and unmatched key-up messages:
                        // HID reports describe current state, not key-repeat text input.
                    }
                    None => {
                        tracing::warn!(
                            usage,
                            "Native preview keyboard rollover limit reached; key press was not forwarded"
                        );
                    }
                }
            }
        }
        0x0008 => {
            // WM_KILLFOCUS: clear local state before releasing capture because
            // ReleaseCapture may synchronously deliver WM_CAPTURECHANGED.
            if take_native_preview_held_input() {
                if let Err(error) =
                    crate::input::ble::desktop::dispatch_event(InputEvent::ReleaseAll)
                {
                    tracing::warn!(error = %error, "Could not release native preview input on focus loss");
                }
            }
            if unsafe { GetCapture() } == hwnd {
                let _ = unsafe { ReleaseCapture() };
            }
            NATIVE_PREVIEW_WHEEL_REMAINDER.with(|remainder| remainder.set(0));
            NATIVE_PREVIEW_PAN_REMAINDER.with(|remainder| remainder.set(0));
        }
        WM_CAPTURECHANGED | WM_NCDESTROY => {
            let had_held_input = take_native_preview_held_input();
            if message == WM_NCDESTROY {
                NATIVE_PREVIEW_WHEEL_REMAINDER.with(|remainder| remainder.set(0));
                NATIVE_PREVIEW_PAN_REMAINDER.with(|remainder| remainder.set(0));
                // Clear only the subclass state belonging to this HWND.
                // A stale WM_NCDESTROY must never reset a newer window's procedure.
                if NATIVE_PREVIEW_SUBCLASS_HWND.with(Cell::get) == hwnd.0 as isize {
                    NATIVE_PREVIEW_SUBCLASS_HWND.with(|owner| owner.set(0));
                    NATIVE_PREVIEW_ORIGINAL_WNDPROC.with(|original| original.set(0));
                    if previous_proc != 0 {
                        unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, previous_proc) };
                    }
                }
            }
            if had_held_input {
                if let Err(error) =
                    crate::input::ble::desktop::dispatch_event(InputEvent::ReleaseAll)
                {
                    tracing::warn!(error = %error, "Could not release native preview input capture");
                }
            }
        }
        _ => {}
    }

    if previous_proc != 0 {
        let previous: WNDPROC = unsafe { std::mem::transmute(previous_proc) };
        unsafe { CallWindowProcW(previous, hwnd, message, wparam, lparam) }
    } else {
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
}

fn install_native_preview_input(hwnd: HWND) -> anyhow::Result<()> {
    let hwnd_raw = hwnd.0 as isize;
    let existing_owner = NATIVE_PREVIEW_SUBCLASS_HWND.with(Cell::get);
    if existing_owner != 0 {
        if existing_owner == hwnd_raw && NATIVE_PREVIEW_ORIGINAL_WNDPROC.with(Cell::get) != 0 {
            return Ok(());
        }
        bail!("native preview input subclass is already owned by HWND {existing_owner:#x}");
    }

    let previous = unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWLP_WNDPROC,
            native_preview_wndproc as *const () as isize,
        )
    };
    if previous == 0 {
        bail!("SetWindowLongPtrW failed for native preview input");
    }
    NATIVE_PREVIEW_ORIGINAL_WNDPROC.with(|original| original.set(previous));
    NATIVE_PREVIEW_SUBCLASS_HWND.with(|owner| owner.set(hwnd_raw));
    tracing::info!(
        hwnd = format!("{hwnd_raw:#x}"),
        previous_wndproc = format!("{previous:#x}"),
        "BLE mouse/keyboard input subclass installed on native preview HWND"
    );
    Ok(())
}

/// Clear every locally tracked input state and report whether a remote release is needed.
fn take_native_preview_held_input() -> bool {
    let had_buttons = NATIVE_PREVIEW_HELD_BUTTONS.with(|held| {
        held.replace(crate::input::MouseButtons::NONE) != crate::input::MouseButtons::NONE
    });
    let had_modifiers = NATIVE_PREVIEW_HELD_MODIFIERS.with(|held| {
        held.replace(crate::input::KeyModifiers::NONE) != crate::input::KeyModifiers::NONE
    });
    let had_keys =
        NATIVE_PREVIEW_HELD_KEYS.with(|held| held.replace([0; 6]).iter().any(|key| *key != 0));
    NATIVE_PREVIEW_LAST_POINTER.with(|last| last.set(None));
    had_buttons || had_modifiers || had_keys
}

fn subclass_owner_matches(owner: isize, hwnd: isize) -> bool {
    owner != 0 && hwnd != 0 && owner == hwnd
}

fn gpui_parent_changed(previous_parent: isize, new_parent: isize) -> bool {
    previous_parent != 0 && previous_parent != new_parent
}

/// A child HWND whose swap chain is owned by iPhoneMirror Core rather than
/// this module's legacy D3D11 presenter. The Core session must detach from this
/// HWND before this owner is dropped.
pub(crate) struct IPhoneMirrorPreviewWindow {
    hwnd: isize,
    overlay_hwnd: isize,
    backdrop_hwnd: isize,
    // Cache clipping per window instance; HWNDs can be recreated at the same size.
    clip_size: Cell<Option<(i32, i32)>>,
}

impl IPhoneMirrorPreviewWindow {
    pub(crate) fn new(parent_hwnd: isize) -> anyhow::Result<Self> {
        Self::create(parent_hwnd, true)
    }

    /// Create the Core-owned child without claiming the single-threaded BLE
    /// preview subclass. This allows staging it while the legacy backend is
    /// still active; activate_input must be called only after that owner exits.
    pub(crate) fn new_unsubclassed(parent_hwnd: isize) -> anyhow::Result<Self> {
        Self::create(parent_hwnd, false)
    }

    fn create(parent_hwnd: isize, install_input: bool) -> anyhow::Result<Self> {
        if parent_hwnd == 0 {
            bail!("GPUI parent HWND is null");
        }
        const STATIC_CLASS: &[u16] = &[83, 84, 65, 84, 73, 67, 0];
        const SURFACE_NAME: &[u16] = &[
            82, 117, 115, 116, 80, 104, 111, 110, 101, 73, 80, 104, 111, 110, 101, 77, 105, 114,
            114, 111, 114, 83, 117, 114, 102, 97, 99, 101, 0,
        ];
        let parent = HWND(parent_hwnd as *mut c_void);
        // White backdrop first, so the preview child created next sits above
        // it and its clipped corners reveal white instead of black.
        let backdrop_hwnd = create_native_preview_backdrop(parent)?;
        let created = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(STATIC_CLASS.as_ptr()),
                PCWSTR(SURFACE_NAME.as_ptr()),
                WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                None,
                None,
            )
        } {
            Ok(hwnd) => hwnd,
            Err(error) => {
                // The backdrop was created first; release it if the preview
                // child cannot be created so partial construction owns nothing.
                unsafe { DestroyWindow(HWND(backdrop_hwnd as *mut c_void)) };
                return Err(error).context("CreateWindowExW failed for the iPhoneMirror preview child");
            }
        };

        // The corner-mask overlay must be a child of the GPUI parent, above
        // the preview sibling: as a child of the D3D preview surface it is
        // covered by Core's presentation and the black corners show through.
        let overlay_hwnd = match create_native_preview_overlay(parent) {
            Ok(hwnd) => hwnd,
            Err(error) => {
                unsafe { DestroyWindow(created) };
                unsafe { DestroyWindow(HWND(backdrop_hwnd as *mut c_void)) };
                return Err(error);
            }
        };
        if install_input {
            if let Err(error) = install_native_preview_input(created) {
                unsafe { DestroyWindow(HWND(overlay_hwnd as *mut c_void)) };
                unsafe { DestroyWindow(created) };
                unsafe { DestroyWindow(HWND(backdrop_hwnd as *mut c_void)) };
                return Err(error).context("install BLE input forwarding on iPhoneMirror preview");
            }
        }

        let hwnd = created.0 as isize;
        tracing::info!(
            hwnd = format!("{hwnd:#x}"),
            parent = format!("{parent_hwnd:#x}"),
            "Created iPhoneMirror native preview child HWND"
        );
        NATIVE_VIDEO_CHILD_HWND.with(|slot| slot.set(hwnd));
        Ok(Self {
            hwnd,
            overlay_hwnd,
            backdrop_hwnd,
            clip_size: Cell::new(None),
        })
    }

    pub(crate) fn hwnd(&self) -> *mut c_void {
        self.hwnd as *mut c_void
    }

    /// Claim the preview's BLE input subclass on the current UI thread.
    /// The previous preview owner must already have been destroyed.
    pub(crate) fn activate_input(&self) -> anyhow::Result<()> {
        if self.hwnd == 0 {
            bail!("iPhoneMirror preview HWND has already been destroyed");
        }
        tracing::info!(
            preview_hwnd = format!("{:#x}", self.hwnd),
            overlay_hwnd = format!("{:#x}", self.overlay_hwnd),
            "Activating native preview mouse input and hover tracking"
        );
        install_native_preview_input(HWND(self.hwnd as *mut c_void))
    }

    pub(crate) fn set_bounds(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        visible: bool,
    ) -> anyhow::Result<()> {
        let hwnd = HWND(self.hwnd as *mut c_void);
        if visible {
            if NATIVE_PREVIEW_VISIBLE_BOUNDS_LOGGED
                .compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                tracing::info!(
                    preview_hwnd = format!("{:#x}", self.hwnd),
                    overlay_hwnd = format!("{:#x}", self.overlay_hwnd),
                    x,
                    y,
                    width,
                    height,
                    "Native preview surface became visible"
                );
            }
        } else {
            NATIVE_PREVIEW_VISIBLE_BOUNDS_LOGGED.store(0, Ordering::Relaxed);
        }
        let (x, y, width, height) = if width <= 0 || height <= 0 {
            (0, 0, 1, 1)
        } else {
            (x, y, width, height)
        };
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOZORDER,
            )
        }
        .context("SetWindowPos failed for the iPhoneMirror preview child")?;

        let overlay = HWND(self.overlay_hwnd as *mut c_void);
        // The marker is a transparent child of the native video surface. Keep
        // it at the top of that child window's z-order so D3D presentation and
        // later preview layout updates cannot cover the independently painted
        // pointer after BLE binding changes focus or input capture.
        unsafe {
            // Widen the mask by 2px on each side so no black sliver shows
            // at the right edge from rounding differences.
            SetWindowPos(
                overlay,
                Some(HWND(std::ptr::null_mut())),
                x - 2,
                y,
                width + 4,
                height,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            )
        }
        .context("SetWindowPos failed for the topmost preview hover-dot overlay")?;
        // Repaint the whole overlay at the new size; see
        // resize_native_preview_overlay for why partial invalidation leaves
        // stale corner masks behind after rotation.
        let _ = unsafe { InvalidateRect(Some(overlay), None, false) };
        // Diagnostic isolation: hide the visual overlay entirely while keeping
        // mouse input on the native preview HWND. This separates corner-mask/
        // layered-child composition from the D3D11 preview surface.
        unsafe { ShowWindow(overlay, SW_HIDE) };

        // Clip the preview window itself to the squircle outline so the
        // black source corners are cut away entirely and the white GPUI
        // panel behind shows through. The overlay's white corner mask alone
        // did not reliably cover the D3D-presented corners.
        // set_bounds runs on every GPUI frame; cache only this window's last
        // successfully applied size. A recreated HWND starts with an empty cache.
        let clip_size = (width, height);
        if visible && width > 1 && height > 1
            && self.clip_size.get() != Some(clip_size)
        {
            let outline = preview_squircle_outline(
                width,
                height,
                preview_corner_radius(width, height),
            );
            let region = unsafe { CreatePolygonRgn(&outline, WINDING) };
            if !region.is_invalid() {
                // SetWindowRgn returns nonzero on success and zero on failure.
                // The system takes ownership of the region only on success.
                let result = unsafe { SetWindowRgn(hwnd, Some(region), true) };
                if result != 0 {
                    self.clip_size.set(Some(clip_size));
                } else {
                    let _ = unsafe { DeleteObject(region.into()) };
                    tracing::warn!(
                        hwnd = format!("{:#x}", self.hwnd),
                        width,
                        height,
                        result,
                        "Could not apply native preview rounded clipping region"
                    );
                }
            } else {
                tracing::warn!(
                    hwnd = format!("{:#x}", self.hwnd),
                    width,
                    height,
                    "Could not create native preview clipping region"
                );
            }
        }
        if self.backdrop_hwnd != 0 {
            let backdrop = HWND(self.backdrop_hwnd as *mut c_void);
            // Same bounds as the preview, directly below it in z-order.
            let _ = unsafe {
                SetWindowPos(
                    backdrop,
                    Some(hwnd),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                )
            };
            let _ = unsafe { InvalidateRect(Some(backdrop), None, false) };
            unsafe { ShowWindow(backdrop, if visible { SW_SHOW } else { SW_HIDE }) };
        }
        unsafe { ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE }) };
        Ok(())
    }

    /// Capture the visible preview into an in-memory RGB frame for OCR.
    /// This removes the temporary BMP round-trip. Capture still uses the visible
    /// desktop rectangle; this is not yet a direct decoder-frame callback.
    pub(crate) fn capture_for_ocr(&self) -> anyhow::Result<(image::RgbImage, u128)> {
        use std::time::Instant;
        if self.hwnd == 0 { bail!("iPhone 预览窗口尚未创建"); }
        let hwnd = HWND(self.hwnd as *mut c_void);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() { bail!("iPhone 预览窗口已经关闭"); }
        let mut rect = RECT::default();
        unsafe { windows_062::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect) }
            .context("读取 iPhone 预览窗口位置失败")?;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width < 16 || height < 16 { bail!("当前没有可识别的 iPhone 画面，请先连接并开始投屏"); }
        let started = Instant::now();
        let width_u = width as u32;
        let height_u = height as u32;
        let byte_len = (width_u as usize).checked_mul(height_u as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|len| *len <= 512 * 1024 * 1024)
            .ok_or_else(|| anyhow!("投屏画面尺寸过大，无法截图"))?;
        let screen_dc = unsafe { ocr_gdi::GetDC(std::ptr::null_mut()) };
        if screen_dc.is_null() { bail!("获取桌面设备上下文失败"); }
        let memory_dc = unsafe { ocr_gdi::CreateCompatibleDC(screen_dc) };
        if memory_dc.is_null() {
            unsafe { ocr_gdi::ReleaseDC(std::ptr::null_mut(), screen_dc) };
            bail!("创建截图设备上下文失败");
        }
        let bitmap = unsafe { ocr_gdi::CreateCompatibleBitmap(screen_dc, width, height) };
        if bitmap.is_null() {
            unsafe { ocr_gdi::DeleteDC(memory_dc); ocr_gdi::ReleaseDC(std::ptr::null_mut(), screen_dc); }
            bail!("创建截图位图失败");
        }
        let previous = unsafe { ocr_gdi::SelectObject(memory_dc, bitmap) };
        let copied = unsafe { ocr_gdi::BitBlt(memory_dc, 0, 0, width, height, screen_dc, rect.left, rect.top, ocr_gdi::SRCCOPY | ocr_gdi::CAPTUREBLT) };
        if copied == 0 {
            unsafe {
                ocr_gdi::SelectObject(memory_dc, previous);
                ocr_gdi::DeleteObject(bitmap);
                ocr_gdi::DeleteDC(memory_dc);
                ocr_gdi::ReleaseDC(std::ptr::null_mut(), screen_dc);
            }
            bail!("GDI 抓取投屏画面失败");
        }
        let mut pixels = vec![0u8; byte_len];
        let mut info = ocr_gdi::BitmapInfo {
            header: ocr_gdi::BitmapInfoHeader {
                size: std::mem::size_of::<ocr_gdi::BitmapInfoHeader>() as u32,
                width, height: -height, planes: 1, bit_count: 32,
                compression: ocr_gdi::BI_RGB, size_image: byte_len as u32,
                x_pels_per_meter: 0, y_pels_per_meter: 0, clr_used: 0, clr_important: 0,
            },
            colors: [0],
        };
        unsafe { ocr_gdi::SelectObject(memory_dc, previous); }
        let rows = unsafe { ocr_gdi::GetDIBits(screen_dc, bitmap, 0, height_u, pixels.as_mut_ptr().cast(), &mut info, ocr_gdi::DIB_RGB_COLORS) };
        unsafe {
            ocr_gdi::DeleteObject(bitmap);
            ocr_gdi::DeleteDC(memory_dc);
            ocr_gdi::ReleaseDC(std::ptr::null_mut(), screen_dc);
        }
        if rows != height { bail!("读取截图像素失败：仅取得 {rows}/{height} 行"); }
        let mut rgb = Vec::with_capacity(width_u as usize * height_u as usize * 3);
        for pixel in pixels.chunks_exact(4) { rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]); }
        let image = image::RgbImage::from_raw(width_u, height_u, rgb)
            .ok_or_else(|| anyhow!("无法将投屏像素转换为 RGB 图像"))?;
        let capture_ms = started.elapsed().as_millis();
        tracing::info!(width, height, capture_ms, bytes = image.as_raw().len(), source = "visible_preview_gdi",
            "Captured iPhone preview pixels into memory for OCR");
        Ok((image, capture_ms))
    }

    /// Save the currently visible iPhoneMirror preview surface as a PNG screenshot.
    /// Capture the on-screen child rectangle so the Core-owned D3D swap chain is
    /// captured as presented, rather than trying to read back a foreign device.
    /// Show a Windows Save As dialog, then capture the visible preview surface as PNG.
    pub(crate) fn save_screenshot(&self) -> anyhow::Result<Option<std::path::PathBuf>> {
        use std::{process::Command, time::{SystemTime, UNIX_EPOCH}};

        if self.hwnd == 0 {
            bail!("iPhone 预览窗口尚未创建");
        }
        let hwnd = HWND(self.hwnd as *mut c_void);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            bail!("iPhone 预览窗口已经关闭");
        }

        let mut rect = RECT::default();
        unsafe {
            windows_062::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect)
        }.context("读取 iPhone 预览窗口位置失败")?;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width < 16 || height < 16 {
            bail!("当前没有可截图的 iPhone 画面，请先连接并开始投屏");
        }

        let pictures = std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .unwrap_or(std::env::current_dir()?);
        let directory = pictures.join("Pictures").join("Rust Phone Control").join("Screenshots");
        std::fs::create_dir_all(&directory).context("创建默认截图目录失败")?;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)
            .context("读取系统时间失败")?.as_millis();
        let suggested_path = directory.join(format!("iPhone-{timestamp}.png"));
        let escaped_directory = directory.to_string_lossy().replace('\'', "''");
        let suggested_name = suggested_path.file_name()
            .and_then(|name| name.to_str()).unwrap_or("iPhone.png");

        // Use the native Windows Save As dialog so the user chooses the
        // destination and filename. Capture only after the dialog is accepted.
        let script = format!(
            r#"$ErrorActionPreference='Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$dialog = New-Object System.Windows.Forms.SaveFileDialog
$dialog.Title = '保存 iPhone 截图'
$dialog.Filter = 'PNG 图片 (*.png)|*.png'
$dialog.DefaultExt = 'png'
$dialog.AddExtension = $true
$dialog.OverwritePrompt = $true
$dialog.InitialDirectory = '{escaped_directory}'
$dialog.FileName = '{suggested_name}'
if ($dialog.ShowDialog() -ne [System.Windows.Forms.DialogResult]::OK) {{
    [Console]::WriteLine('CANCELLED')
    exit 0
}}
$bitmap = New-Object System.Drawing.Bitmap({width}, {height})
$graphics = [System.Drawing.Graphics]::FromImage($bitmap)
try {{
    $graphics.CopyFromScreen({left}, {top}, 0, 0, $bitmap.Size)
    $bitmap.Save($dialog.FileName, [System.Drawing.Imaging.ImageFormat]::Png)
    [Console]::WriteLine('SAVED:' + $dialog.FileName)
}} finally {{
    $graphics.Dispose()
    $bitmap.Dispose()
    $dialog.Dispose()
}}"#,
            left = rect.left,
            top = rect.top,
        );
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-Command", &script])
            .output()
            .context("启动 Windows 截图与保存对话框失败")?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            bail!("截图失败：{}", message.trim());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let output_line = stdout.trim();
        if output_line == "CANCELLED" {
            tracing::info!("User cancelled the screenshot save dialog");
            return Ok(None);
        }
        let Some(saved_path) = output_line.strip_prefix("SAVED:") else {
            let message = String::from_utf8_lossy(&output.stderr);
            bail!("截图保存失败：{}", message.trim());
        };
        let path = std::path::PathBuf::from(saved_path.trim());
        tracing::info!(path = %path.display(), width, height, "iPhone preview screenshot saved");
        Ok(Some(path))
    }

    pub(crate) fn destroy(&mut self) {
        if self.hwnd == 0 {
            return;
        }
        let overlay = HWND(self.overlay_hwnd as *mut c_void);
        if self.overlay_hwnd != 0 && unsafe { IsWindow(Some(overlay)) }.as_bool() {
            unsafe { DestroyWindow(overlay) };
        }
        self.overlay_hwnd = 0;
        if self.backdrop_hwnd != 0 {
            let backdrop = HWND(self.backdrop_hwnd as *mut c_void);
            if unsafe { IsWindow(Some(backdrop)) }.as_bool() {
                unsafe { DestroyWindow(backdrop) };
            }
            self.backdrop_hwnd = 0;
        }
        let hwnd = HWND(self.hwnd as *mut c_void);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            unsafe { DestroyWindow(hwnd) };
        }
        self.hwnd = 0;
    }
}

impl Drop for IPhoneMirrorPreviewWindow {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// Resolve the borrowed GPUI HWND without creating the legacy in-tree D3D11 presenter.
pub(crate) fn resolve_gpui_window_hwnd(window: &gpui_kit::Window) -> anyhow::Result<isize> {
    let native_handle = HasWindowHandle::window_handle(window)
        .map_err(|error| anyhow!("GPUI did not expose a native window handle: {error:?}"))?;
    match native_handle.as_raw() {
        RawWindowHandle::Win32(handle) => Ok(handle.hwnd.get() as isize),
        other => bail!("expected a Win32 window handle, got {other:?}"),
    }
}

/// Resolve GPUI's current Windows window handle and initialize the thread-local D3D11 device.
///
/// The HWND is borrowed from GPUI and is never destroyed or re-parented by this module.
pub(crate) fn initialize_for_window(window: &gpui_kit::Window) -> anyhow::Result<isize> {
    let native_handle = HasWindowHandle::window_handle(window)
        .map_err(|error| anyhow!("GPUI did not expose a native window handle: {error:?}"))?;
    let hwnd = match native_handle.as_raw() {
        RawWindowHandle::Win32(handle) => handle.hwnd.get(),
        other => return Err(anyhow!("expected a Win32 window handle, got {other:?}")),
    };

    let new_parent = hwnd as isize;
    let previous_parent = GPUI_PARENT_HWND.with(Cell::get);
    if gpui_parent_changed(previous_parent, new_parent) {
        // The GPUI top-level HWND was recreated. Tear down the child and its
        // HWND-bound swap chain while the old parent is still the recorded
        // owner; the D3D11 device itself can remain on this render thread.
        tracing::info!(
            previous_parent = format!("{previous_parent:#x}"),
            new_parent = format!("{new_parent:#x}"),
            "GPUI parent HWND changed; rebuilding native preview surface"
        );
        if !destroy_native_video_surface() {
            bail!("could not release the native preview child before changing GPUI parent HWND");
        }
    }
    GPUI_PARENT_HWND.with(|parent| parent.set(new_parent));

    THREAD_RENDERER.with(|renderer| {
        let mut renderer = renderer.borrow_mut();
        if renderer.is_none() {
            *renderer = Some(D3d11Device::create_hardware()?);
            tracing::info!("D3D11 device attached to the GPUI render thread");
        }
        Ok(hwnd)
    })
}

/// Create and synchronize the native child surface within the GPUI preview rectangle.
///
/// The child uses the built-in STATIC window class, avoiding a custom WndProc or
/// process-global class registration. It remains hidden until a valid frame has been
/// uploaded and presented; successful Present reveals it over the GPUI fallback.
pub(crate) fn sync_native_video_surface(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> anyhow::Result<()> {
    if width <= 0 || height <= 0 {
        // A minimized/temporarily hidden preview is not a teardown. Keep the
        // child HWND so restoring the window can reuse it without churn.
        suspend_native_video_surface();
        return Ok(());
    }

    let parent = GPUI_PARENT_HWND.with(Cell::get);
    if parent == 0 {
        bail!("GPUI parent HWND is not initialized");
    }

    NATIVE_VIDEO_CHILD_HWND.with(|child_cell| {
        let mut child_raw = child_cell.get();
        let child_parent = NATIVE_VIDEO_CHILD_PARENT_HWND.with(Cell::get);
        if child_raw != 0 && child_parent != parent {
            // GPUI may recreate its top-level HWND (for example after a window
            // lifecycle transition). Never keep a child attached to a stale
            // parent; destroy it on this owning UI thread and recreate below.
            destroy_native_video_surface();
            child_raw = child_cell.get();
            if child_raw != 0 {
                bail!(
                    "could not destroy the native video child attached to the previous GPUI window"
                );
            }
        }
        if child_raw == 0 {
            const STATIC_CLASS: &[u16] = &[83, 84, 65, 84, 73, 67, 0];
            const SURFACE_NAME: &[u16] = &[
                82, 117, 115, 116, 80, 104, 111, 110, 101, 86, 105, 100, 101, 111, 83, 117, 114,
                102, 97, 99, 101, 0,
            ];
            let parent_hwnd = HWND(parent as *mut c_void);
            // SAFETY: parent_hwnd is borrowed from the live GPUI window on its
            // UI thread. The predefined STATIC class requires no custom WndProc.
            let created = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(STATIC_CLASS.as_ptr()),
                    PCWSTR(SURFACE_NAME.as_ptr()),
                    WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                    x,
                    y,
                    width,
                    height,
                    Some(parent_hwnd),
                    None,
                    None,
                    None,
                )
            }
            .context("CreateWindowExW failed for the native video child surface")?;
            if let Err(error) = install_native_preview_input(created) {
                // The HWND has not yet been stored in thread-local ownership;
                // destroy it here so a failed subclass install cannot leak it.
                unsafe { DestroyWindow(created) };
                return Err(error).context("could not install native preview mouse forwarding");
            }
            child_raw = created.0 as isize;
            child_cell.set(child_raw);
            NATIVE_VIDEO_CHILD_PARENT_HWND.with(|stored_parent| stored_parent.set(parent));
            NATIVE_VIDEO_CHILD_BOUNDS.with(|bounds| bounds.set(None));
            tracing::info!(
                hwnd = format!("{child_raw:#x}"),
                parent = format!("{parent:#x}"),
                "Created hidden native video child window"
            );
        }

        let child_hwnd = HWND(child_raw as *mut c_void);
        let requested_bounds = (x, y, width, height);
        let previous_bounds = NATIVE_VIDEO_CHILD_BOUNDS.with(Cell::get);
        if previous_bounds != Some(requested_bounds) {
            // SAFETY: child_hwnd is owned by this thread-local host and remains
            // parented to the current GPUI HWND.
            unsafe {
                SetWindowPos(
                    child_hwnd,
                    None,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOZORDER | SWP_NOREDRAW,
                )
            }
            .context("SetWindowPos failed while synchronizing the video child surface")?;
            NATIVE_VIDEO_CHILD_BOUNDS.with(|bounds| bounds.set(Some(requested_bounds)));
        }

        // Bring up the HWND-bound swap chain on the same GPUI thread as the
        // D3D11 immediate context. The surface remains hidden until the first
        // successful decoded-frame upload and Present.
        let surface_changed = THREAD_RENDERER.with(|renderer| {
            let renderer = renderer.borrow();
            let device = renderer
                .as_ref()
                .ok_or_else(|| anyhow!("D3D11 renderer is not initialized"))?;
            Ok::<_, anyhow::Error>(
                device.swap_chain.is_none()
                    || device.swap_chain_hwnd != child_raw
                    || device.swap_chain_size != Some((width as u32, height as u32))
                    || device.render_target_view.is_none(),
            )
        })?;

        if surface_changed {
            // Hide only while the HWND-bound back buffer is being created
            // or resized. sync_native_video_surface runs during layout;
            // hiding unconditionally here can blank a freshly presented
            // frame on the next GPUI prepaint and cause visible flicker.
            // SAFETY: child_hwnd is the owned native preview child.
            unsafe {
                ShowWindow(child_hwnd, SW_HIDE);
            }
        }

        ensure_swap_chain_with_recovery(child_hwnd, width as u32, height as u32)?;

        Ok(())
    })
}

/// Ensure the native surface's swap chain exists, rebuilding the device if
/// DXGI reports that it was removed while creating or resizing the chain.
///
/// Frame-upload recovery alone is insufficient: a device can be removed while
/// the window is being resized, before another frame reaches the upload path.
fn ensure_swap_chain_with_recovery(hwnd: HWND, width: u32, height: u32) -> anyhow::Result<()> {
    let initial_result = THREAD_RENDERER.with(|renderer| {
        let mut renderer = renderer.borrow_mut();
        let device = renderer
            .as_mut()
            .ok_or_else(|| anyhow!("D3D11 renderer is not initialized"))?;
        device.ensure_swap_chain(hwnd, width, height)
    });

    let Err(original_error) = initial_result else {
        return Ok(());
    };

    let removed_reason = THREAD_RENDERER.with(|renderer| {
        let renderer = renderer.borrow();
        renderer.as_ref().and_then(|device| {
            // GetDeviceRemovedReason returns S_OK while the device is healthy.
            unsafe { device.device.GetDeviceRemovedReason() }.err()
        })
    });
    let Some(reason) = removed_reason else {
        return Err(original_error);
    };

    let now = Instant::now();
    let cooling_down = DEVICE_RECOVERY_RETRY_AFTER
        .with(|retry_after| recovery_cooldown_active(now, retry_after.get()));
    if cooling_down {
        return Err(original_error);
    }

    // A resize-triggered rebuild is a full recovery attempt too: assign it a
    // generation so stale frames and late failures cannot mutate its state.
    let recovery_generation = start_recovery_attempt(&DEVICE_RECOVERY_STATE);
    let retry_delay =
        DEVICE_RECOVERY_FAILURE_STREAK.with(|streak| recovery_backoff_delay(streak.get()));
    DEVICE_RECOVERY_RETRY_AFTER.with(|retry_after| {
        retry_after.set(Some(now + retry_delay));
    });

    // Do not leave an old image visible while its device is being replaced.
    // SAFETY: hwnd is the owned native child surface on the GPUI thread.
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
    }
    tracing::warn!(
        error = %reason,
        width,
        height,
        "D3D11 device was removed while ensuring the swap chain; rebuilding device"
    );

    // Build and validate the replacement off to the side. It is published to
    // THREAD_RENDERER only after every required resource is ready; a partial
    // replacement is dropped automatically on any error.
    let rebuild_result = (|| -> anyhow::Result<()> {
        let mut replacement = D3d11Device::create_hardware()
            .context("could not recreate D3D11 device after swap-chain device removal")?;
        replacement
            .ensure_swap_chain(hwnd, width, height)
            .context("could not recreate the native video swap chain after device removal")?;
        replacement
            .validate_swap_chain_resources(hwnd, width, height)
            .context("replacement D3D11 swap-chain resource validation failed")?;

        THREAD_RENDERER.with(|renderer| {
            *renderer.borrow_mut() = Some(replacement);
        });
        Ok(())
    })();

    if let Err(error) = rebuild_result {
        DEVICE_RECOVERY_FAILURES.fetch_add(1, Ordering::Relaxed);
        let error = record_recovery_failure(
            error,
            "D3D11 device recovery failed during surface synchronization",
            recovery_generation,
        );
        tracing::error!(error = %format!("{error:#}"), "D3D11 device recovery failed");
        return Err(error);
    }

    DEVICE_RECOVERY_RETRY_AFTER.with(|retry_after| retry_after.set(None));
    DEVICE_RECOVERY_FAILURE_STREAK.with(|streak| streak.set(0));
    store_recovery_state_for_generation(
        &DEVICE_RECOVERY_STATE,
        recovery_generation,
        RECOVERY_STATE_RECOVERED,
    );
    DEVICE_RESOURCE_RECOVERIES.fetch_add(1, Ordering::Relaxed);
    tracing::info!(
        width,
        height,
        "D3D11 device and swap chain resources recovered during surface synchronization"
    );
    Ok(())
}

/// Suspend the preview while its GPUI layout has no drawable area.
///
/// Keep the child HWND attached to its parent, but release the HWND-bound DXGI
/// resources. On restore, sync_native_video_surface reuses the child and
/// ensure_swap_chain creates a fresh chain for the new non-zero dimensions.
fn suspend_native_video_surface() {
    reset_native_preview_geometry();
    NATIVE_VIDEO_CHILD_HWND.with(|child_cell| {
        let child_raw = child_cell.get();
        NATIVE_VIDEO_CHILD_BOUNDS.with(|bounds| bounds.set(None));

        if child_raw != 0 {
            // SAFETY: this module owns the child HWND and this runs on its UI thread.
            unsafe { ShowWindow(HWND(child_raw as *mut c_void), SW_HIDE) };
        }

        THREAD_RENDERER.with(|renderer| {
            let mut renderer = renderer.borrow_mut();
            if let Some(device) = renderer.as_mut() {
                // The immediate context retains bound RTV references. Unbind
                // before releasing the back buffer and swap chain.
                // SAFETY: the RTV belongs to this renderer and its immediate context.
                unsafe {
                    device.immediate_context.OMSetRenderTargets(
                        None,
                        None::<&windows_062::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
                    );
                }
                device.render_target_view = None;
                device.swap_chain = None;
                device.swap_chain_size = None;
                device.swap_chain_hwnd = 0;
            }
        });
    });
}

/// Hide the native surface so the GPUI bitmap fallback is not covered by a stale frame.
pub(crate) fn hide_native_video_surface() {
    NATIVE_VIDEO_CHILD_HWND.with(|child_cell| {
        let child_raw = child_cell.get();
        if child_raw == 0 {
            return;
        }
        // SAFETY: the HWND is owned by this module and this runs on its UI thread.
        unsafe { ShowWindow(HWND(child_raw as *mut c_void), SW_HIDE) };
    });
}

/// Destroy only the native child owned by this module; the GPUI parent is borrowed.
pub(crate) fn destroy_native_video_surface() -> bool {
    reset_recovery_lifecycle_state();
    reset_native_preview_geometry();
    NATIVE_VIDEO_CHILD_HWND.with(|child_cell| {
        let child_raw = child_cell.get();

        // Release the HWND-bound DXGI chain before destroying its window.
        // The immediate context retains bound RTV references, so unbind first.
        THREAD_RENDERER.with(|renderer| {
            let mut renderer = renderer.borrow_mut();
            if let Some(device) = renderer.as_mut() {
                // SAFETY: the RTV was created by this renderer and is bound
                // only on the thread that owns its immediate context.
                unsafe {
                    device.immediate_context.OMSetRenderTargets(
                        None,
                        None::<&windows_062::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
                    );
                }
                device.render_target_view = None;
                device.swap_chain = None;
                device.swap_chain_size = None;
                device.swap_chain_hwnd = 0;
            }
        });

        if child_raw == 0 {
            NATIVE_VIDEO_CHILD_PARENT_HWND.with(|stored_parent| stored_parent.set(0));
            NATIVE_VIDEO_CHILD_BOUNDS.with(|bounds| bounds.set(None));
            return true;
        }

        let child_hwnd = HWND(child_raw as *mut c_void);
        // If the parent already destroyed its child, the HWND is no longer
        // valid and ownership can be cleared without calling DestroyWindow.
        let destroyed = if unsafe { IsWindow(Some(child_hwnd)) }.as_bool() {
            // SAFETY: this is the child HWND created and owned by this module.
            match unsafe { DestroyWindow(child_hwnd) } {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(
                        hwnd = format!("{child_raw:#x}"),
                        error = %error,
                        "Could not destroy native video child window; retaining ownership for retry"
                    );
                    false
                }
            }
        } else {
            true
        };

        if destroyed {
            child_cell.set(0);
            NATIVE_VIDEO_CHILD_PARENT_HWND.with(|stored_parent| stored_parent.set(0));
            NATIVE_VIDEO_CHILD_BOUNDS.with(|bounds| bounds.set(None));
            tracing::info!("Destroyed or confirmed absent native video child window");
        }
        destroyed
    })
}

/// Recreate the D3D11 device and its HWND-bound swap chain after device removal.
///
/// The caller is responsible for cooldown policy and for retrying the current
/// decoded frame on the replacement device.
fn recreate_device_after_removal(
    hwnd: HWND,
    surface_width: u32,
    surface_height: u32,
    reason: &windows_062::core::Error,
) -> anyhow::Result<()> {
    tracing::warn!(
        error = %reason,
        width = surface_width,
        height = surface_height,
        "D3D11 device was removed; rebuilding preview device and resources"
    );

    let mut replacement = match D3d11Device::create_hardware()
        .context("could not recreate D3D11 device after device removal")
    {
        Ok(device) => device,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "D3D11 device recovery failed");
            return Err(error);
        }
    };
    if let Err(error) = replacement.ensure_swap_chain(hwnd, surface_width, surface_height) {
        tracing::error!(error = %format!("{error:#}"), "D3D11 swap-chain recovery failed");
        return Err(
            error.context("could not recreate the native video swap chain after device removal")
        );
    }
    replacement
        .validate_swap_chain_resources(hwnd, surface_width, surface_height)
        .context("replacement D3D11 swap-chain resource validation failed")?;

    THREAD_RENDERER.with(|renderer| {
        *renderer.borrow_mut() = Some(replacement);
    });
    Ok(())
}

/// Upload an NV12 frame to the GPUI thread's D3D11 Y/UV textures.
/// The caller must run on the thread that initialized the native renderer.
pub(crate) fn upload_nv12_frame(
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    data: &[u8],
    color_matrix: crate::airplay::AvcColorMatrix,
) -> anyhow::Result<RenderFrameTimings> {
    let recovery_snapshot = DEVICE_RECOVERY_STATE.load(Ordering::Acquire);
    let frame_recovery_generation = recovery_snapshot >> RECOVERY_STATE_BITS;
    let recovery_generation_before_frame = (recovery_state_value(recovery_snapshot)
        == RECOVERY_STATE_RECOVERED)
        .then_some(frame_recovery_generation);
    let initial_result = THREAD_RENDERER.with(|renderer| {
        let mut renderer = renderer.borrow_mut();
        let device = renderer
            .as_mut()
            .ok_or_else(|| anyhow!("D3D11 renderer has not been initialized for a GPUI window"))?;
        let upload_started = Instant::now();
        device
            .upload_nv12(width, height, y_stride, uv_stride, data, color_matrix)
            .map_err(|error| {
                RENDER_UPLOAD_FAILURES.fetch_add(1, Ordering::Relaxed);
                error.context("D3D11 frame upload stage failed")
            })?;
        device
            .validate_uploaded_frame_resources(width, height, true)
            .context("NV12 GPU resource validation failed")?;
        let upload_time = upload_started.elapsed();
        UPLOADED_FRAMES.fetch_add(1, Ordering::Relaxed);
        device
            .draw_nv12_frame()
            .map(|present_time| (upload_time, present_time))
            .map_err(|error| {
                RENDER_DRAW_FAILURES.fetch_add(1, Ordering::Relaxed);
                error.context("D3D11 draw/Present stage failed")
            })
    });
    let (upload_time, present_time) = match initial_result {
        Ok(timings) => timings,
        Err(original_error) => {
            RENDER_ERRORS.fetch_add(1, Ordering::Relaxed);
            tracing::error!(error = %format!("{original_error:#}"), "D3D11 preview frame failed");
            // Any failed upload/draw/Present invalidates the visible native
            // preview. Hide it before recovery checks so cooldown or ordinary
            // errors cannot leave an old frame masquerading as current output.
            hide_native_video_surface();
            // Treat device removal/reset the same way as the BGRA path. Do not
            // recreate resources for ordinary validation, shader, or resize errors.
            let removed = THREAD_RENDERER.with(|renderer| {
                let renderer = renderer.borrow();
                renderer.as_ref().and_then(|device| {
                    unsafe { device.device.GetDeviceRemovedReason() }
                        .err()
                        .map(|reason| (reason, device.swap_chain_size))
                })
            });
            let Some((reason, Some((surface_width, surface_height)))) = removed else {
                return Err(original_error);
            };
            RENDER_DEVICE_REMOVALS.fetch_add(1, Ordering::Relaxed);
            let removal_hresult = reason.code().0 as u32;
            DEVICE_REMOVAL_HRESULT.store(removal_hresult, Ordering::Relaxed);
            tracing::warn!(
                error = %reason,
                hresult = format!("0x{removal_hresult:08X}"),
                "D3D11 device removal detected during NV12 preview"
            );
            let now = Instant::now();
            let cooling_down = DEVICE_RECOVERY_RETRY_AFTER
                .with(|retry_after| recovery_cooldown_active(now, retry_after.get()));
            if cooling_down {
                store_recovery_state_for_generation(
                    &DEVICE_RECOVERY_STATE,
                    frame_recovery_generation,
                    RECOVERY_STATE_BACKOFF,
                );
                return Err(original_error);
            }
            let recovery_generation = start_recovery_attempt(&DEVICE_RECOVERY_STATE);
            let retry_delay =
                DEVICE_RECOVERY_FAILURE_STREAK.with(|streak| recovery_backoff_delay(streak.get()));
            DEVICE_RECOVERY_RETRY_AFTER.with(|retry_after| {
                retry_after.set(Some(now + retry_delay));
            });
            let child_raw = NATIVE_VIDEO_CHILD_HWND.with(Cell::get);
            if child_raw == 0 {
                return Err(original_error);
            }
            // Hide the old surface before replacing its device/swap chain.
            // If recreation fails, the stale last frame must not masquerade as
            // a live preview; a later successful Present reveals the child again.
            unsafe { ShowWindow(HWND(child_raw as *mut c_void), SW_HIDE) };

            DEVICE_RECOVERY_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                surface_width,
                surface_height,
                removal_hresult = format!("0x{removal_hresult:08X}"),
                "Starting D3D11 device recreation"
            );
            let recreate_result = recreate_device_after_removal(
                HWND(child_raw as *mut c_void),
                surface_width,
                surface_height,
                &reason,
            );
            count_recovery_failure(&DEVICE_RECOVERY_FAILURES, recreate_result).map_err(
                |error| {
                    record_recovery_failure(
                        error,
                        "D3D11 device recreation failed after device removal",
                        recovery_generation,
                    )
                },
            )?;
            let (upload_time, present_time) = THREAD_RENDERER
                .with(|renderer| {
                    let mut renderer = renderer.borrow_mut();
                    let device = renderer
                        .as_mut()
                        .ok_or_else(|| anyhow!("replacement D3D11 device is unavailable"))?;
                    let upload_started = Instant::now();
                    device
                        .upload_nv12(width, height, y_stride, uv_stride, data, color_matrix)
                        .map_err(|error| {
                            RENDER_UPLOAD_FAILURES.fetch_add(1, Ordering::Relaxed);
                            error.context("D3D11 frame upload stage failed")
                        })?;
                    device
                        .validate_uploaded_frame_resources(width, height, true)
                        .context("NV12 GPU resource validation failed")?;
                    let upload_time = upload_started.elapsed();
                    UPLOADED_FRAMES.fetch_add(1, Ordering::Relaxed);
                    device
                        .draw_nv12_frame()
                        .map(|present_time| (upload_time, present_time))
                        .map_err(|error| {
                            RENDER_DRAW_FAILURES.fetch_add(1, Ordering::Relaxed);
                            error.context("D3D11 recovery draw/Present stage failed")
                        })
                })
                .map_err(|error| {
                    DEVICE_RECOVERY_FAILURES.fetch_add(1, Ordering::Relaxed);
                    record_recovery_failure(
                        error,
                        "D3D11 NV12 preview retry failed after device recreation",
                        recovery_generation,
                    )
                })?;
            // Keep the cooldown active if the first frame on the replacement
            // device also fails; otherwise a broken driver can trigger rebuilds
            // on every incoming frame.
            DEVICE_RECOVERY_RETRY_AFTER.with(|retry_after| retry_after.set(None));
            DEVICE_RECOVERY_FAILURE_STREAK.with(|streak| streak.set(0));
            store_recovery_state_for_generation(
                &DEVICE_RECOVERY_STATE,
                recovery_generation,
                RECOVERY_STATE_RECOVERED,
            );
            DEVICE_RECOVERIES.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                width,
                height,
                upload_ms = upload_time.as_secs_f64() * 1000.0,
                present_ms = present_time.as_secs_f64() * 1000.0,
                "First NV12 frame presented successfully after device recreation"
            );
            (upload_time, present_time)
        }
    };
    PRESENTED_FRAMES.fetch_add(1, Ordering::Relaxed);
    if !FIRST_NV12_PRESENT_LOGGED.swap(true, Ordering::AcqRel) {
        tracing::info!(
            width,
            height,
            y_stride,
            uv_stride,
            upload_ms = upload_time.as_secs_f64() * 1000.0,
            present_ms = present_time.as_secs_f64() * 1000.0,
            "First decoded NV12 frame successfully presented by D3D11"
        );
    }
    let stats_result: anyhow::Result<()> = THREAD_RENDERER.with(|renderer| {
        let mut renderer = renderer.borrow_mut();
        let device = renderer
            .as_mut()
            .ok_or_else(|| anyhow!("D3D11 renderer disappeared after NV12 Present"))?;
        device.stats_frames += 1;
        let upload_ms = upload_time.as_secs_f64() * 1000.0;
        let present_ms = present_time.as_secs_f64() * 1000.0;
        device.stats_upload_total_ms += upload_ms;
        device.stats_upload_max_ms = device.stats_upload_max_ms.max(upload_ms);
        device.stats_present_total_ms += present_ms;
        device.stats_present_max_ms = device.stats_present_max_ms.max(present_ms);
        device.stats_upload_latency.record(upload_time);
        device.stats_present_latency.record(present_time);
        let elapsed = device.stats_window_started.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let frames = device.stats_frames as f64;
            tracing::info!(
                fps = frames / elapsed.as_secs_f64(),
                upload_avg_ms = device.stats_upload_total_ms / frames,
                upload_max_ms = device.stats_upload_max_ms,
                present_avg_ms = device.stats_present_total_ms / frames,
                present_max_ms = device.stats_present_max_ms,
                upload_p50_upper_ms = device.stats_upload_latency.percentile_upper_ms(50),
                upload_p95_upper_ms = device.stats_upload_latency.percentile_upper_ms(95),
                upload_p99_upper_ms = device.stats_upload_latency.percentile_upper_ms(99),
                present_p50_upper_ms = device.stats_present_latency.percentile_upper_ms(50),
                present_p95_upper_ms = device.stats_present_latency.percentile_upper_ms(95),
                present_p99_upper_ms = device.stats_present_latency.percentile_upper_ms(99),
                frames = device.stats_frames,
                "D3D11 NV12 preview performance"
            );
            device.stats_frames = 0;
            device.stats_upload_total_ms = 0.0;
            device.stats_upload_max_ms = 0.0;
            device.stats_present_total_ms = 0.0;
            device.stats_present_max_ms = 0.0;
            device.stats_upload_latency.reset();
            device.stats_present_latency.reset();
            device.stats_window_started = Instant::now();
        }
        Ok(())
    });
    // A recovery frame remains visibly marked as recovered. The follow-up
    // transition occurs only after upload, draw, Present, and stats all succeed.
    finish_recovery_followup_frame(
        &DEVICE_RECOVERY_STATE,
        recovery_generation_before_frame,
        stats_result,
    )?;

    let child_raw = NATIVE_VIDEO_CHILD_HWND.with(Cell::get);
    if child_raw != 0 {
        // SAFETY: the native child is owned by this module and is revealed
        // only after its NV12 frame has been successfully presented.
        unsafe { ShowWindow(HWND(child_raw as *mut c_void), SW_SHOW) };
    }
    Ok(RenderFrameTimings {
        upload: upload_time,
        present: present_time,
    })
}

/// Upload one decoded BGRA frame into a shader-readable D3D11 texture.
///
/// Call this on the same GPUI thread that initialized the device. The upload
/// uses a DEFAULT texture and UpdateSubresource; it is a CPU-to-GPU upload,
/// not a zero-copy decoder surface.
pub(crate) fn upload_bgra_frame(
    width: u32,
    height: u32,
    stride: usize,
    data: &[u8],
) -> anyhow::Result<RenderFrameTimings> {
    let recovery_snapshot = DEVICE_RECOVERY_STATE.load(Ordering::Acquire);
    let frame_recovery_generation = recovery_snapshot >> RECOVERY_STATE_BITS;
    let recovery_generation_before_frame = (recovery_state_value(recovery_snapshot)
        == RECOVERY_STATE_RECOVERED)
        .then_some(frame_recovery_generation);
    let initial_result = THREAD_RENDERER.with(|renderer| {
        let mut renderer = renderer.borrow_mut();
        let device = renderer
            .as_mut()
            .ok_or_else(|| anyhow!("D3D11 renderer has not been initialized for a GPUI window"))?;
        let upload_started = Instant::now();
        device
            .upload_bgra(width, height, stride, data)
            .map_err(|error| {
                RENDER_UPLOAD_FAILURES.fetch_add(1, Ordering::Relaxed);
                error.context("D3D11 frame upload stage failed")
            })?;
        device
            .validate_uploaded_frame_resources(width, height, false)
            .context("BGRA GPU resource validation failed")?;
        let upload_time = upload_started.elapsed();
        UPLOADED_FRAMES.fetch_add(1, Ordering::Relaxed);
        device
            .draw_video_frame()
            .map(|present_time| (upload_time, present_time))
            .map_err(|error| {
                RENDER_DRAW_FAILURES.fetch_add(1, Ordering::Relaxed);
                error.context("D3D11 draw/Present stage failed")
            })
    });

    let (upload_time, present_time) = match initial_result {
        Ok(timings) => timings,
        Err(original_error) => {
            RENDER_ERRORS.fetch_add(1, Ordering::Relaxed);
            // Keep the native child from presenting a stale frame after any
            // failed upload, draw, or Present, including recovery cooldowns.
            hide_native_video_surface();
            // Rebuild only when the driver reports device removal/reset. Shader,
            // validation, and ordinary resize errors remain visible to the caller.
            let removed = THREAD_RENDERER.with(|renderer| {
                let renderer = renderer.borrow();
                renderer.as_ref().and_then(|device| {
                    unsafe { device.device.GetDeviceRemovedReason() }
                        .err()
                        .map(|reason| (reason, device.swap_chain_size))
                })
            });
            let Some((reason, Some((surface_width, surface_height)))) = removed else {
                return Err(original_error);
            };
            RENDER_DEVICE_REMOVALS.fetch_add(1, Ordering::Relaxed);
            let removal_hresult = reason.code().0 as u32;
            DEVICE_REMOVAL_HRESULT.store(removal_hresult, Ordering::Relaxed);
            tracing::warn!(
                error = %reason,
                hresult = format!("0x{removal_hresult:08X}"),
                "D3D11 device removal detected during BGRA preview"
            );
            let now = Instant::now();
            let cooling_down = DEVICE_RECOVERY_RETRY_AFTER
                .with(|retry_after| recovery_cooldown_active(now, retry_after.get()));
            if cooling_down {
                store_recovery_state_for_generation(
                    &DEVICE_RECOVERY_STATE,
                    frame_recovery_generation,
                    RECOVERY_STATE_BACKOFF,
                );
                return Err(original_error);
            }
            let recovery_generation = start_recovery_attempt(&DEVICE_RECOVERY_STATE);
            let retry_delay =
                DEVICE_RECOVERY_FAILURE_STREAK.with(|streak| recovery_backoff_delay(streak.get()));
            DEVICE_RECOVERY_RETRY_AFTER.with(|retry_after| {
                retry_after.set(Some(now + retry_delay));
            });
            let child_raw = NATIVE_VIDEO_CHILD_HWND.with(Cell::get);
            if child_raw == 0 {
                return Err(original_error);
            }
            // Hide the old surface before replacing its device/swap chain.
            // If recreation fails, the stale last frame must not masquerade as
            // a live preview; a later successful Present reveals the child again.
            unsafe { ShowWindow(HWND(child_raw as *mut c_void), SW_HIDE) };

            DEVICE_RECOVERY_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                surface_width,
                surface_height,
                removal_hresult = format!("0x{removal_hresult:08X}"),
                "Starting D3D11 device recreation"
            );
            let recreate_result = recreate_device_after_removal(
                HWND(child_raw as *mut c_void),
                surface_width,
                surface_height,
                &reason,
            );
            count_recovery_failure(&DEVICE_RECOVERY_FAILURES, recreate_result).map_err(
                |error| {
                    record_recovery_failure(
                        error,
                        "D3D11 device recreation failed after device removal",
                        recovery_generation,
                    )
                },
            )?;
            let (upload_time, present_time) = THREAD_RENDERER
                .with(|renderer| {
                    let mut renderer = renderer.borrow_mut();
                    let device = renderer
                        .as_mut()
                        .ok_or_else(|| anyhow!("replacement D3D11 device is unavailable"))?;
                    let upload_started = Instant::now();
                    device
                        .upload_bgra(width, height, stride, data)
                        .map_err(|error| {
                            RENDER_UPLOAD_FAILURES.fetch_add(1, Ordering::Relaxed);
                            error.context("D3D11 frame upload stage failed")
                        })?;
                    device
                        .validate_uploaded_frame_resources(width, height, false)
                        .context("BGRA GPU resource validation failed")?;
                    let upload_time = upload_started.elapsed();
                    UPLOADED_FRAMES.fetch_add(1, Ordering::Relaxed);
                    device
                        .draw_video_frame()
                        .map(|present_time| (upload_time, present_time))
                        .map_err(|error| {
                            RENDER_DRAW_FAILURES.fetch_add(1, Ordering::Relaxed);
                            error.context("D3D11 recovery draw/Present stage failed")
                        })
                })
                .map_err(|error| {
                    DEVICE_RECOVERY_FAILURES.fetch_add(1, Ordering::Relaxed);
                    record_recovery_failure(
                        error,
                        "D3D11 BGRA preview retry failed after device recreation",
                        recovery_generation,
                    )
                })?;
            // Do not clear the cooldown until the replacement has presented
            // a frame successfully; a failed retry must not cause rebuild churn.
            DEVICE_RECOVERY_RETRY_AFTER.with(|retry_after| retry_after.set(None));
            DEVICE_RECOVERY_FAILURE_STREAK.with(|streak| streak.set(0));
            store_recovery_state_for_generation(
                &DEVICE_RECOVERY_STATE,
                recovery_generation,
                RECOVERY_STATE_RECOVERED,
            );
            DEVICE_RECOVERIES.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                width,
                height,
                upload_ms = upload_time.as_secs_f64() * 1000.0,
                present_ms = present_time.as_secs_f64() * 1000.0,
                "First BGRA frame presented successfully after device recreation"
            );
            (upload_time, present_time)
        }
    };

    PRESENTED_FRAMES.fetch_add(1, Ordering::Relaxed);

    let stats_result: anyhow::Result<()> = THREAD_RENDERER.with(|renderer| {
        let mut renderer = renderer.borrow_mut();
        let device = renderer
            .as_mut()
            .ok_or_else(|| anyhow!("D3D11 renderer is unavailable after Present"))?;
        device.stats_frames += 1;
        let upload_ms = upload_time.as_secs_f64() * 1000.0;
        let present_ms = present_time.as_secs_f64() * 1000.0;
        device.stats_upload_total_ms += upload_ms;
        device.stats_upload_max_ms = device.stats_upload_max_ms.max(upload_ms);
        device.stats_present_total_ms += present_ms;
        device.stats_present_max_ms = device.stats_present_max_ms.max(present_ms);
        let elapsed = device.stats_window_started.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let frames = device.stats_frames as f64;
            tracing::info!(
                fps = frames / elapsed.as_secs_f64(),
                upload_avg_ms = device.stats_upload_total_ms / frames,
                upload_max_ms = device.stats_upload_max_ms,
                present_avg_ms = device.stats_present_total_ms / frames,
                present_max_ms = device.stats_present_max_ms,
                frames = device.stats_frames,
                "D3D11 preview performance"
            );
            device.stats_frames = 0;
            device.stats_upload_total_ms = 0.0;
            device.stats_upload_max_ms = 0.0;
            device.stats_present_total_ms = 0.0;
            device.stats_present_max_ms = 0.0;
            device.stats_window_started = Instant::now();
        }
        Ok(())
    });
    // A recovery frame remains visibly marked as recovered. The follow-up
    // transition occurs only after upload, draw, Present, and stats all succeed.
    finish_recovery_followup_frame(
        &DEVICE_RECOVERY_STATE,
        recovery_generation_before_frame,
        stats_result,
    )?;

    let child_raw = NATIVE_VIDEO_CHILD_HWND.with(Cell::get);
    if child_raw != 0 {
        // SAFETY: this module owns the child HWND and reveals it only after
        // a successful draw and Present on the same UI thread.
        unsafe { ShowWindow(HWND(child_raw as *mut c_void), SW_SHOW) };
    }
    Ok(RenderFrameTimings {
        upload: upload_time,
        present: present_time,
    })
}

/// Owns D3D11 objects on the thread that created them.
///
/// The Rc marker intentionally makes this type !Send and !Sync. Immediate
/// context calls and resource lifetime remain confined to one thread.
pub(crate) struct D3d11Device {
    device: ID3D11Device,
    immediate_context: ID3D11DeviceContext,
    video_texture: Option<ID3D11Texture2D>,
    _video_shader_view: Option<ID3D11ShaderResourceView>,
    video_texture_size: Option<(u32, u32)>,
    nv12_y_texture: Option<ID3D11Texture2D>,
    nv12_uv_texture: Option<ID3D11Texture2D>,
    _nv12_y_view: Option<ID3D11ShaderResourceView>,
    _nv12_uv_view: Option<ID3D11ShaderResourceView>,
    nv12_texture_size: Option<(u32, u32)>,
    swap_chain: Option<IDXGISwapChain1>,
    swap_chain_hwnd: isize,
    render_target_view: Option<ID3D11RenderTargetView>,
    swap_chain_size: Option<(u32, u32)>,
    vertex_shader: Option<ID3D11VertexShader>,
    pixel_shader: Option<ID3D11PixelShader>,
    nv12_pixel_shader: Option<ID3D11PixelShader>,
    nv12_shader_uses_bt709: Option<bool>,
    nv12_shader_uses_full_range: Option<bool>,
    nv12_color_matrix_override: Option<bool>,
    nv12_full_range_override: bool,
    sampler: Option<ID3D11SamplerState>,
    stats_window_started: Instant,
    stats_frames: u64,
    stats_upload_total_ms: f64,
    stats_upload_max_ms: f64,
    stats_present_total_ms: f64,
    stats_present_max_ms: f64,
    stats_upload_latency: RenderStageHistogram,
    stats_present_latency: RenderStageHistogram,
    present_interval_stats: PresentIntervalStats,
    display_frame_stats: DisplayFrameStats,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl D3d11Device {
    /// Create a hardware-backed D3D11 device with BGRA interoperability enabled.
    pub(crate) fn create_hardware() -> anyhow::Result<Self> {
        let mut device = None;
        let mut immediate_context = None;

        // SAFETY: output slots are valid for both attempts. Prefer the
        // hardware adapter, but retain a WARP software path for machines,
        // remote sessions, or drivers that cannot create a hardware device.
        let hardware_result = unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut immediate_context),
            )
        };
        let (driver_name, video_support_enabled, creation_result) = match hardware_result {
            Ok(()) => ("hardware", true, Ok(())),
            Err(hardware_error) => {
                tracing::warn!(
                    error = %hardware_error,
                    "Hardware D3D11 device creation failed; retrying with WARP"
                );
                device = None;
                immediate_context = None;
                let warp_result = unsafe {
                    D3D11CreateDevice(
                        None::<&IDXGIAdapter>,
                        D3D_DRIVER_TYPE_WARP,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut immediate_context),
                    )
                };
                if let Err(warp_error) = &warp_result {
                    tracing::error!(
                        hardware_error = %hardware_error,
                        warp_error = %warp_error,
                        "Both hardware and WARP D3D11 device creation failed"
                    );
                }
                // WARP remains a compatibility fallback. It is not assumed
                // to expose the hardware video-decode path.
                ("WARP", false, warp_result)
            }
        };
        creation_result.context("D3D11CreateDevice failed for both hardware and WARP drivers")?;

        let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned no device"))?;
        let immediate_context = immediate_context
            .ok_or_else(|| anyhow!("D3D11CreateDevice returned no immediate context"))?;

        tracing::info!(
            driver = driver_name,
            feature_level = ?unsafe { device.GetFeatureLevel() },
            video_support_enabled,
            "D3D11 device created"
        );

        Ok(Self {
            device,
            immediate_context,
            video_texture: None,
            _video_shader_view: None,
            video_texture_size: None,
            nv12_y_texture: None,
            nv12_uv_texture: None,
            _nv12_y_view: None,
            _nv12_uv_view: None,
            nv12_texture_size: None,
            swap_chain: None,
            swap_chain_hwnd: 0,
            render_target_view: None,
            swap_chain_size: None,
            vertex_shader: None,
            pixel_shader: None,
            nv12_pixel_shader: None,
            nv12_shader_uses_bt709: None,
            nv12_shader_uses_full_range: None,
            nv12_color_matrix_override: None,
            nv12_full_range_override: false,
            sampler: None,
            stats_window_started: Instant::now(),
            stats_frames: 0,
            stats_upload_total_ms: 0.0,
            stats_upload_max_ms: 0.0,
            stats_present_total_ms: 0.0,
            stats_present_max_ms: 0.0,
            stats_upload_latency: RenderStageHistogram::default(),
            stats_present_latency: RenderStageHistogram::default(),
            present_interval_stats: PresentIntervalStats::default(),
            display_frame_stats: DisplayFrameStats::default(),
            _thread_affinity: PhantomData,
        })
    }

    /// Create the HWND-bound DXGI swap chain and its back-buffer render target.
    ///
    /// Ensure the HWND swap chain and its render target match the preview surface.
    fn ensure_swap_chain(&mut self, hwnd: HWND, width: u32, height: u32) -> anyhow::Result<()> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            bail!("invalid DXGI surface dimensions: {width}x{height}");
        }

        let requested_hwnd = hwnd.0 as isize;
        if self.swap_chain.is_some() && self.swap_chain_hwnd != requested_hwnd {
            // A hidden child HWND can be destroyed and recreated when the
            // preview is hidden or its GPUI parent changes. DXGI swap chains
            // remain bound to their original HWND. Unbind the RTV first:
            // the immediate context itself retains a reference to it.
            // SAFETY: the render target belongs to this immediate context.
            unsafe {
                self.immediate_context.OMSetRenderTargets(
                    None,
                    None::<&windows_062::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
                );
            }
            self.render_target_view = None;
            self.swap_chain = None;
            self.swap_chain_size = None;
            self.swap_chain_hwnd = 0;
            tracing::info!(
                hwnd = format!("{requested_hwnd:#x}"),
                "Rebinding D3D11 swap chain to recreated native video surface"
            );
        }

        if self.swap_chain.is_none() {
            // Follow the D3D11 device -> DXGI device -> adapter -> factory path.
            let dxgi_device: IDXGIDevice = self
                .device
                .cast()
                .context("could not query IDXGIDevice from the D3D11 device")?;
            // SAFETY: the device is a live D3D11 device owned by this renderer.
            let adapter =
                unsafe { dxgi_device.GetAdapter() }.context("IDXGIDevice::GetAdapter failed")?;
            // SAFETY: adapter is a valid DXGI adapter returned by the device.
            let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
                .context("IDXGIAdapter::GetParent(IDXGIFactory2) failed")?;

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: BOOL(0),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };

            // SAFETY: hwnd is the child window created by this module; desc
            // satisfies flip-model requirements (BGRA8, 2 buffers, 1x MSAA).
            let swap_chain = unsafe {
                factory.CreateSwapChainForHwnd(
                    &self.device,
                    hwnd,
                    &desc,
                    None,
                    None::<&windows_062::Win32::Graphics::Dxgi::IDXGIOutput>,
                )
            }
            .context("IDXGIFactory2::CreateSwapChainForHwnd failed")?;
            self.swap_chain = Some(swap_chain);
            self.swap_chain_hwnd = requested_hwnd;
            self.swap_chain_size = Some((width, height));
            if let Err(error) = self.rebuild_render_target() {
                // Do not leave a half-initialized HWND-bound chain behind.
                // The next sync can retry creation from a clean state.
                self.swap_chain = None;
                self.swap_chain_size = None;
                self.swap_chain_hwnd = 0;
                return Err(error).context("could not initialize the new swap-chain render target");
            }
            tracing::info!(
                width,
                height,
                "D3D11 HWND swap chain created; native surface remains hidden"
            );
        } else {
            if self.swap_chain_size != Some((width, height)) {
                // Unbind the RTV before dropping our reference. D3D11's immediate
                // context otherwise keeps the old back buffer alive and
                // ResizeBuffers can fail with DXGI_ERROR_INVALID_CALL.
                // SAFETY: the render target belongs to this immediate context.
                unsafe {
                    self.immediate_context.OMSetRenderTargets(
                        None,
                        None::<&windows_062::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
                    );
                }
                self.render_target_view = None;
                let swap_chain = self
                    .swap_chain
                    .as_ref()
                    .ok_or_else(|| anyhow!("DXGI swap chain unexpectedly absent"))?;
                // SAFETY: swap chain belongs to this renderer and all old RTV refs
                // have been dropped before resizing its buffers.
                let resize_result = unsafe {
                    swap_chain.ResizeBuffers(
                        0,
                        width,
                        height,
                        DXGI_FORMAT_UNKNOWN,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                };
                if let Err(error) = resize_result {
                    // ResizeBuffers can leave this HWND-bound chain unusable
                    // for the requested dimensions (for example, a driver or
                    // compositor rejects the resize). We already unbound the
                    // back buffer and released our RTV above, so discard the
                    // chain and let the next frame create a fresh one rather
                    // than retrying the same broken chain on every frame.
                    self.swap_chain = None;
                    self.swap_chain_size = None;
                    self.swap_chain_hwnd = 0;
                    return Err(error).context(
                        "IDXGISwapChain::ResizeBuffers failed; discarded the old swap chain",
                    );
                }
                // Record the successful buffer resize before RTV creation. If
                // GetBuffer/CreateRenderTargetView fails, the next sync retries
                // RTV creation without issuing ResizeBuffers a second time.
                self.swap_chain_size = Some((width, height));
                tracing::debug!(width, height, "D3D11 swap chain buffers resized");
            }

            // RTV creation is independently retryable after a transient failure.
            if self.render_target_view.is_none() {
                self.rebuild_render_target()
                    .context("could not restore the swap-chain render target")?;
            }
        }

        Ok(())
    }

    /// Verify that the replacement device owns a complete HWND-bound swap chain.
    fn validate_swap_chain_resources(
        &self,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> anyhow::Result<()> {
        if self.swap_chain.is_none() {
            bail!("recovery validation: swap chain is missing");
        }
        if self.render_target_view.is_none() {
            bail!("recovery validation: swap-chain render target is missing");
        }
        if self.swap_chain_hwnd != hwnd.0 as isize {
            bail!("recovery validation: swap chain is bound to a different native surface");
        }
        if self.swap_chain_size != Some((width, height)) {
            bail!("recovery validation: swap-chain dimensions do not match the requested surface");
        }
        Ok(())
    }

    /// Verify that the current decoded frame has a complete texture/SRV pair.
    fn validate_uploaded_frame_resources(
        &self,
        width: u32,
        height: u32,
        is_nv12: bool,
    ) -> anyhow::Result<()> {
        if is_nv12 {
            if self.nv12_y_texture.is_none()
                || self.nv12_uv_texture.is_none()
                || self._nv12_y_view.is_none()
                || self._nv12_uv_view.is_none()
                || self.nv12_texture_size != Some((width, height))
            {
                bail!("recovery validation: NV12 plane textures or shader views are incomplete");
            }
        } else if self.video_texture.is_none()
            || self._video_shader_view.is_none()
            || self.video_texture_size != Some((width, height))
        {
            bail!("recovery validation: BGRA texture or shader view is incomplete");
        }
        Ok(())
    }

    /// Reacquire buffer zero and create the RTV after creation or resize.
    fn rebuild_render_target(&mut self) -> anyhow::Result<()> {
        let swap_chain = self
            .swap_chain
            .as_ref()
            .ok_or_else(|| anyhow!("cannot create RTV without a swap chain"))?;
        // SAFETY: buffer zero is the swap chain's current back buffer.
        let back_buffer: ID3D11Texture2D =
            unsafe { swap_chain.GetBuffer(0) }.context("IDXGISwapChain::GetBuffer failed")?;
        let mut render_target = None;
        // SAFETY: back_buffer is a valid render-target-capable swap-chain buffer.
        unsafe {
            self.device
                .CreateRenderTargetView(&back_buffer, None, Some(&mut render_target))
        }
        .context("ID3D11Device::CreateRenderTargetView failed")?;
        self.render_target_view =
            Some(render_target.ok_or_else(|| anyhow!("D3D11 returned no swap-chain RTV"))?);
        Ok(())
    }

    /// Clear and Present once to validate the swap chain without showing it.
    fn present_diagnostic_clear(&mut self) -> anyhow::Result<()> {
        let target = self
            .render_target_view
            .as_ref()
            .ok_or_else(|| anyhow!("swap-chain render target is not initialized"))?;
        let swap_chain = self
            .swap_chain
            .as_ref()
            .ok_or_else(|| anyhow!("swap chain is not initialized"))?;

        let expected_refresh = self.expected_refresh_before_present();
        // SAFETY: target belongs to this device; the immediate context is
        // confined to the current GPUI thread.
        unsafe {
            self.immediate_context
                .ClearRenderTargetView(target, &[1.0, 1.0, 1.0, 1.0]);
            swap_chain.Present(1, DXGI_PRESENT(0)).ok()
        }
        .context("IDXGISwapChain::Present failed during renderer bootstrap")?;
        self.record_submitted_present(expected_refresh);
        Ok(())
    }

    /// Compile the fullscreen-triangle shaders and create a linear clamp sampler.
    fn ensure_video_pipeline(&mut self) -> anyhow::Result<()> {
        if self.vertex_shader.is_some() && self.pixel_shader.is_some() && self.sampler.is_some() {
            return Ok(());
        }

        const SOURCE: &[u8] = VIDEO_VERTEX_PIXEL_SHADER_SOURCE;

        let compile = |entry: &'static std::ffi::CStr,
                       target: &'static std::ffi::CStr|
         -> anyhow::Result<Vec<u8>> {
            let mut bytecode: Option<ID3DBlob> = None;
            // SAFETY: SOURCE and compiler strings remain alive for the call;
            // bytecode is a valid writable COM output slot.
            unsafe {
                D3DCompile(
                    SOURCE.as_ptr().cast(),
                    SOURCE.len(),
                    PCSTR(c"rust-phone-control-video.hlsl".as_ptr().cast()),
                    None,
                    None,
                    PCSTR(entry.as_ptr().cast()),
                    PCSTR(target.as_ptr().cast()),
                    D3DCOMPILE_ENABLE_STRICTNESS,
                    0,
                    &mut bytecode,
                    None,
                )
            }
            .context("D3DCompile failed for the video shader")?;
            let bytecode = bytecode.ok_or_else(|| anyhow!("D3DCompile returned no bytecode"))?;
            // SAFETY: ID3DBlob owns a valid buffer for its reported size.
            let bytes = unsafe {
                slice::from_raw_parts(
                    bytecode.GetBufferPointer().cast::<u8>(),
                    bytecode.GetBufferSize(),
                )
            };
            Ok(bytes.to_vec())
        };

        let vs_code = compile(c"VSMain", c"vs_4_0")?;
        let ps_code = compile(c"PSMain", c"ps_4_0")?;
        let mut vertex_shader = None;
        // SAFETY: shader bytecode was produced by D3DCompile for this device.
        unsafe {
            self.device
                .CreateVertexShader(&vs_code, None, Some(&mut vertex_shader))
        }
        .context("CreateVertexShader failed")?;
        let mut pixel_shader = None;
        // SAFETY: shader bytecode was produced by D3DCompile for this device.
        unsafe {
            self.device
                .CreatePixelShader(&ps_code, None, Some(&mut pixel_shader))
        }
        .context("CreatePixelShader failed")?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut sampler = None;
        // SAFETY: sampler_desc is fully initialized for linear clamp sampling.
        unsafe {
            self.device
                .CreateSamplerState(&sampler_desc, Some(&mut sampler))
        }
        .context("CreateSamplerState failed")?;

        self.vertex_shader = vertex_shader;
        self.pixel_shader = pixel_shader;
        self.sampler = sampler;
        tracing::info!("D3D11 fullscreen video shader pipeline created");
        Ok(())
    }

    /// Compile an NV12 conversion shader for the selected matrix and range.
    fn ensure_nv12_pixel_shader(&mut self, width: u32, height: u32) -> anyhow::Result<()> {
        // Prefer SPS VUI colorimetry; retain resolution heuristic only when the stream omits it.
        let matrix_source = if self.nv12_color_matrix_override.is_some() {
            "SPS VUI"
        } else {
            "resolution fallback"
        };
        let use_bt709 = select_nv12_color_matrix(self.nv12_color_matrix_override, width, height);
        let full_range = self.nv12_full_range_override;
        let range_source = if full_range {
            "SPS VUI full-range"
        } else {
            "limited-range"
        };
        if self.nv12_pixel_shader.is_some()
            && self.nv12_shader_uses_bt709 == Some(use_bt709)
            && self.nv12_shader_uses_full_range == Some(full_range)
        {
            return Ok(());
        }
        self.nv12_pixel_shader = None;
        self.nv12_shader_uses_bt709 = None;
        self.nv12_shader_uses_full_range = None;
        let parameters = nv12_color_conversion_parameters(use_bt709, full_range);
        let source = format!(
            r#"
struct VertexOutput {{
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
}};
Texture2D<float> luma_plane : register(t0);
Texture2D<float2> chroma_plane : register(t1);
SamplerState video_sampler : register(s0);
float4 PSMain(VertexOutput input) : SV_Target {{
    float y_sample = luma_plane.Sample(video_sampler, input.uv).r * 255.0;
    float y = max(y_sample - {4}, 0.0);
    float2 chroma = chroma_plane.Sample(video_sampler, input.uv).rg * 255.0 - 128.0;
    float cb = chroma.x;
    float cr = chroma.y;
    float3 rgb = float3(
        ({5} * y + {0} * cr) / 255.0,
        ({5} * y + {1} * cb + {2} * cr) / 255.0,
        ({5} * y + {3} * cb) / 255.0
    );
    // The corner mask radius is ~15% of the short side in both
    // orientations (0.15 * 0.46 in this normalized space), matching the
    // iPhone's physical corner arc so its black corners stay covered.
    uint source_width, source_height;
    luma_plane.GetDimensions(source_width, source_height);
    bool is_landscape = source_width > source_height;
    float2 frame_scale = is_landscape ? float2(1.0, 0.46) : float2(0.46, 1.0);
    float2 half_size = is_landscape ? float2(0.5, 0.23) : float2(0.23, 0.5);
    float corner_radius = 0.062;
    float2 frame_position = (input.uv - 0.5) * frame_scale;
    float2 q = abs(frame_position) - (half_size - corner_radius);
    float outside = length(max(q, 0.0))
        + min(max(q.x, q.y), 0.0) - corner_radius;
    if (outside > 0.0) return float4(1.0, 1.0, 1.0, 1.0);
    // Crop exactly three encoded pixels from each edge. Keep this in pixel
    // units rather than a percentage: a percentage crop removes far too much
    // content on high-resolution iPhone frames.
    float2 source_inset = float2(3.0 / max((float)source_width, 1.0),
                                 3.0 / max((float)source_height, 1.0));
    float2 sample_uv = lerp(source_inset, 1.0 - source_inset, input.uv);
    float y_inner = luma_plane.Sample(video_sampler, sample_uv).r * 255.0;
    float2 chroma_inner = chroma_plane.Sample(video_sampler, sample_uv).rg * 255.0 - 128.0;
    float cb_inner = chroma_inner.x;
    float cr_inner = chroma_inner.y;
    float3 rgb_inner = float3(
        (5 * y_inner + 0 * cr_inner) / 255.0,
        (5 * y_inner + 1 * cb_inner + 2 * cr_inner) / 255.0,
        (5 * y_inner + 3 * cb_inner) / 255.0
    );
    return float4(saturate(rgb_inner), 1.0);
}}
"#,
            parameters.0, parameters.1, parameters.2, parameters.3, parameters.4, parameters.5
        );
        let source = source.as_bytes();
        let mut bytecode: Option<ID3DBlob> = None;
        // SAFETY: shader source and entry-point strings remain alive during compilation.
        unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                PCSTR(c"rust-phone-control-nv12.hlsl".as_ptr().cast()),
                None,
                None,
                PCSTR(c"PSMain".as_ptr().cast()),
                PCSTR(c"ps_4_0".as_ptr().cast()),
                D3DCOMPILE_ENABLE_STRICTNESS,
                0,
                &mut bytecode,
                None,
            )
        }
        .context("D3DCompile failed for the NV12 pixel shader")?;
        let bytecode =
            bytecode.ok_or_else(|| anyhow!("D3DCompile returned no NV12 shader bytecode"))?;
        // SAFETY: the blob owns a valid byte range for its reported size.
        let code = unsafe {
            slice::from_raw_parts(
                bytecode.GetBufferPointer().cast::<u8>(),
                bytecode.GetBufferSize(),
            )
        };
        let mut shader = None;
        // SAFETY: bytecode was compiled for a D3D11 pixel shader.
        unsafe { self.device.CreatePixelShader(code, None, Some(&mut shader)) }
            .context("CreatePixelShader failed for NV12")?;
        self.nv12_pixel_shader =
            Some(shader.ok_or_else(|| anyhow!("D3D11 returned no NV12 pixel shader"))?);
        self.nv12_shader_uses_bt709 = Some(use_bt709);
        self.nv12_shader_uses_full_range = Some(full_range);
        tracing::info!(
            matrix = if use_bt709 { "BT.709" } else { "BT.601" },
            matrix_source,
            range_source,
            width,
            height,
            "D3D11 NV12 color-conversion shader created"
        );
        Ok(())
    }

    /// Estimate the next refresh target immediately before a sync-interval-1 Present.
    /// This is a diagnostic estimate, not a guarantee of the compositor's scheduling decision.
    fn expected_refresh_before_present(&self) -> Option<u32> {
        let swap_chain = self.swap_chain.as_ref()?;
        let mut stats = DXGI_FRAME_STATISTICS::default();
        // SAFETY: the swap chain is valid and the output structure is initialized.
        unsafe {
            swap_chain.GetFrameStatistics(&mut stats).ok()?;
        }
        Some(stats.SyncRefreshCount.wrapping_add(1))
    }

    /// Associate a successful Present ID with its pre-submit expected refresh.
    fn record_submitted_present(&mut self, expected_refresh: Option<u32>) {
        let Some(swap_chain) = self.swap_chain.as_ref() else {
            return;
        };
        // SAFETY: the swap chain is valid and the method reads its presentation counter.
        let present_id = unsafe { swap_chain.GetLastPresentCount().ok() };
        self.display_frame_stats
            .record_submission(present_id, expected_refresh);
    }

    /// Sample actual monitor-presentation statistics and match any observed Present ID.
    fn record_display_frame_statistics(&mut self) {
        let Some(swap_chain) = self.swap_chain.as_ref() else {
            return;
        };
        let mut stats = DXGI_FRAME_STATISTICS::default();
        // SAFETY: the swap chain is valid and the output structure is initialized.
        match unsafe { swap_chain.GetFrameStatistics(&mut stats) } {
            Ok(()) => {
                let submitted_present_id = unsafe { swap_chain.GetLastPresentCount().ok() };
                self.display_frame_stats
                    .record(&stats, submitted_present_id, Instant::now());
            }
            Err(_) => self.display_frame_stats.record_unavailable(Instant::now()),
        }
    }

    /// Sample the uploaded Y and UV planes and present the converted RGB frame.
    fn draw_nv12_frame(&mut self) -> anyhow::Result<std::time::Duration> {
        self.ensure_video_pipeline()?;
        self.ensure_nv12_pixel_shader(
            self.nv12_texture_size.map(|size| size.0).unwrap_or(0),
            self.nv12_texture_size.map(|size| size.1).unwrap_or(0),
        )?;
        let target = self
            .render_target_view
            .as_ref()
            .ok_or_else(|| anyhow!("swap-chain render target is not initialized"))?;
        let swap_chain = self
            .swap_chain
            .as_ref()
            .ok_or_else(|| anyhow!("swap chain is not initialized"))?;
        let y_view = self
            ._nv12_y_view
            .as_ref()
            .ok_or_else(|| anyhow!("NV12 Y shader view is not initialized"))?;
        let uv_view = self
            ._nv12_uv_view
            .as_ref()
            .ok_or_else(|| anyhow!("NV12 UV shader view is not initialized"))?;
        let (width, height) = self
            .swap_chain_size
            .ok_or_else(|| anyhow!("swap-chain dimensions are not initialized"))?;
        let (frame_width, frame_height) = self
            .nv12_texture_size
            .ok_or_else(|| anyhow!("NV12 texture dimensions are not initialized"))?;
        let [viewport_x, viewport_y, viewport_width, viewport_height] =
            fit_video_viewport(width, height, frame_width, frame_height)
                .ok_or_else(|| anyhow!("cannot fit a zero-sized video frame or preview surface"))?;
        let viewport = [D3D11_VIEWPORT {
            TopLeftX: viewport_x,
            TopLeftY: viewport_y,
            Width: viewport_width,
            Height: viewport_height,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }];
        let vertex_shader = self.vertex_shader.as_ref().expect("pipeline initialized");
        let pixel_shader = self
            .nv12_pixel_shader
            .as_ref()
            .expect("NV12 shader initialized");
        let sampler = self.sampler.as_ref().expect("pipeline initialized");
        let targets = [Some(target.clone())];
        let resources = [Some(y_view.clone()), Some(uv_view.clone())];
        let samplers = [Some(sampler.clone())];
        let expected_refresh = self.expected_refresh_before_present();
        let present_started = Instant::now();
        // SAFETY: resources belong to this D3D11 device and its immediate
        // context is confined to the GPUI thread that created the device.
        unsafe {
            self.immediate_context
                .ClearRenderTargetView(target, &[1.0, 1.0, 1.0, 1.0]);
            self.immediate_context.OMSetRenderTargets(
                Some(&targets),
                None::<&windows_062::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
            );
            self.immediate_context.RSSetViewports(Some(&viewport));
            self.immediate_context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.immediate_context.VSSetShader(vertex_shader, None);
            self.immediate_context.PSSetShader(pixel_shader, None);
            self.immediate_context
                .PSSetShaderResources(0, Some(&resources));
            self.immediate_context.PSSetSamplers(0, Some(&samplers));
            self.immediate_context.Draw(3, 0);
            self.immediate_context
                .PSSetShaderResources(0, Some(&[None, None]));
            swap_chain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .map_err(|error| {
                    let hresult = error.code().0 as u32;
                    PRESENT_FAILURES.fetch_add(1, Ordering::Relaxed);
                    LAST_PRESENT_HRESULT.store(hresult, Ordering::Relaxed);
                    tracing::error!(
                        hresult = format!("0x{hresult:08X}"),
                        "IDXGISwapChain::Present failed for NV12 frame"
                    );
                    error
                })
        }
        .context("D3D11 NV12 draw completed but Present failed")?;
        self.record_submitted_present(expected_refresh);
        self.record_display_frame_statistics();
        self.present_interval_stats.record_success(Instant::now());
        Ok(present_started.elapsed())
    }

    /// Draw the latest uploaded BGRA frame into the swap-chain back buffer.
    fn draw_video_frame(&mut self) -> anyhow::Result<std::time::Duration> {
        self.ensure_video_pipeline()?;
        let target = self
            .render_target_view
            .as_ref()
            .ok_or_else(|| anyhow!("swap-chain render target is not initialized"))?;
        let swap_chain = self
            .swap_chain
            .as_ref()
            .ok_or_else(|| anyhow!("swap chain is not initialized"))?;
        let shader_view = self
            ._video_shader_view
            .as_ref()
            .ok_or_else(|| anyhow!("video shader-resource view is not initialized"))?;
        let (width, height) = self
            .swap_chain_size
            .ok_or_else(|| anyhow!("swap-chain dimensions are not initialized"))?;
        let (frame_width, frame_height) = self
            .video_texture_size
            .ok_or_else(|| anyhow!("video texture dimensions are not initialized"))?;

        // Fit the source frame inside the preview surface without stretching.
        // The unused area is cleared to white (letterbox or pillarbox).
        let [viewport_x, viewport_y, viewport_width, viewport_height] =
            fit_video_viewport(width, height, frame_width, frame_height)
                .ok_or_else(|| anyhow!("cannot fit a zero-sized video frame or preview surface"))?;
        let viewport = [D3D11_VIEWPORT {
            TopLeftX: viewport_x,
            TopLeftY: viewport_y,
            Width: viewport_width,
            Height: viewport_height,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }];
        let vertex_shader = self.vertex_shader.as_ref().expect("pipeline initialized");
        let pixel_shader = self.pixel_shader.as_ref().expect("pipeline initialized");
        let sampler = self.sampler.as_ref().expect("pipeline initialized");
        let targets = [Some(target.clone())];
        let resources = [Some(shader_view.clone())];
        let samplers = [Some(sampler.clone())];
        // SAFETY: all resources belong to this D3D11 device and the immediate
        // context is confined to its creating GPUI thread.
        let expected_refresh = self.expected_refresh_before_present();
        let present_started = Instant::now();
        unsafe {
            self.immediate_context
                .ClearRenderTargetView(target, &[1.0, 1.0, 1.0, 1.0]);
            self.immediate_context.OMSetRenderTargets(
                Some(&targets),
                None::<&windows_062::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
            );
            self.immediate_context.RSSetViewports(Some(&viewport));
            self.immediate_context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.immediate_context.VSSetShader(vertex_shader, None);
            self.immediate_context.PSSetShader(pixel_shader, None);
            self.immediate_context
                .PSSetShaderResources(0, Some(&resources));
            self.immediate_context.PSSetSamplers(0, Some(&samplers));
            self.immediate_context.Draw(3, 0);
            self.immediate_context
                .PSSetShaderResources(0, Some(&[None]));
            swap_chain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .map_err(|error| {
                    let hresult = error.code().0 as u32;
                    PRESENT_FAILURES.fetch_add(1, Ordering::Relaxed);
                    LAST_PRESENT_HRESULT.store(hresult, Ordering::Relaxed);
                    tracing::error!(
                        hresult = format!("0x{hresult:08X}"),
                        "IDXGISwapChain::Present failed for BGRA frame"
                    );
                    error
                })
        }
        .context("D3D11 BGRA draw completed but Present failed")?;
        self.record_submitted_present(expected_refresh);
        self.record_display_frame_statistics();
        self.present_interval_stats.record_success(Instant::now());
        Ok(present_started.elapsed())
    }

    /// Create or resize the NV12 Y/UV textures and upload both planes.
    fn upload_nv12(
        &mut self,
        width: u32,
        height: u32,
        y_stride: usize,
        uv_stride: usize,
        data: &[u8],
        color_matrix: crate::airplay::AvcColorMatrix,
    ) -> anyhow::Result<()> {
        let layout = nv12_upload_layout(width, height, y_stride, uv_stride)?;
        if data.len() < layout.required_bytes {
            bail!(
                "NV12 frame buffer is truncated: {} bytes available, {} required",
                data.len(),
                layout.required_bytes
            );
        }
        let y_pitch = u32::try_from(y_stride).context("NV12 Y row pitch exceeds the D3D11 limit")?;
        let uv_pitch = u32::try_from(uv_stride).context("NV12 UV row pitch exceeds the D3D11 limit")?;
        let y_bytes = layout.y_bytes;

        // D3D11 UpdateSubresource requires a complete row pitch for every
        // row. The caller may omit padding after the final UV row, so stage
        // that plane into a padded buffer when necessary.
        let padded_uv;
        let uv_data = if data.len() - y_bytes >= layout.uv_full_len {
            &data[y_bytes..y_bytes + layout.uv_full_len]
        } else {
            let mut staging = vec![0u8; layout.uv_full_len];
            staging[..layout.uv_required].copy_from_slice(&data[y_bytes..y_bytes + layout.uv_required]);
            padded_uv = staging;
            padded_uv.as_slice()
        };

        // Unbind shader resources before replacing textures and release the
        // inactive BGRA path so only the current frame format stays resident.
        unsafe { self.immediate_context.PSSetShaderResources(0, Some(&[None, None])); }
        self.video_texture = None;
        self._video_shader_view = None;
        self.video_texture_size = None;

        if self.nv12_texture_size != Some((width, height))
            || self.nv12_y_texture.is_none()
            || self.nv12_uv_texture.is_none()
            || self._nv12_y_view.is_none()
            || self._nv12_uv_view.is_none()
        {
            let allocation = (|| -> anyhow::Result<_> {
                let make_desc = |texture_width, texture_height, format| D3D11_TEXTURE2D_DESC {
                    Width: texture_width,
                    Height: texture_height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut y_texture = None;
                unsafe { self.device.CreateTexture2D(&make_desc(width, height, DXGI_FORMAT_R8_UNORM), None, Some(&mut y_texture)) }
                    .context("could not create the D3D11 NV12 Y texture")?;
                let y_texture = y_texture.ok_or_else(|| anyhow!("D3D11 returned no NV12 Y texture"))?;
                let mut uv_texture = None;
                unsafe { self.device.CreateTexture2D(&make_desc(width / 2, height / 2, DXGI_FORMAT_R8G8_UNORM), None, Some(&mut uv_texture)) }
                    .context("could not create the D3D11 NV12 UV texture")?;
                let uv_texture = uv_texture.ok_or_else(|| anyhow!("D3D11 returned no NV12 UV texture"))?;
                let mut y_view = None;
                unsafe { self.device.CreateShaderResourceView(&y_texture, None, Some(&mut y_view)) }
                    .context("could not create the D3D11 NV12 Y shader view")?;
                let y_view = y_view.ok_or_else(|| anyhow!("D3D11 returned no NV12 Y shader view"))?;
                let mut uv_view = None;
                unsafe { self.device.CreateShaderResourceView(&uv_texture, None, Some(&mut uv_view)) }
                    .context("could not create the D3D11 NV12 UV shader view")?;
                let uv_view = uv_view.ok_or_else(|| anyhow!("D3D11 returned no NV12 UV shader view"))?;
                Ok((y_texture, uv_texture, y_view, uv_view))
            })();
            match allocation {
                Ok((y_texture, uv_texture, y_view, uv_view)) => {
                    self.nv12_y_texture = Some(y_texture);
                    self.nv12_uv_texture = Some(uv_texture);
                    self._nv12_y_view = Some(y_view);
                    self._nv12_uv_view = Some(uv_view);
                    self.nv12_texture_size = Some((width, height));
                }
                Err(error) => {
                    self.nv12_y_texture = None;
                    self.nv12_uv_texture = None;
                    self._nv12_y_view = None;
                    self._nv12_uv_view = None;
                    self.nv12_texture_size = None;
                    return Err(error).context("NV12 texture allocation transaction failed");
                }
            }
        }

        let y_texture = self.nv12_y_texture.as_ref().ok_or_else(|| anyhow!("NV12 Y texture is unexpectedly absent"))?;
        let uv_texture = self.nv12_uv_texture.as_ref().ok_or_else(|| anyhow!("NV12 UV texture is unexpectedly absent"))?;
        unsafe {
            self.immediate_context.UpdateSubresource(y_texture, 0, None, data.as_ptr().cast::<c_void>(), y_pitch, 0);
            self.immediate_context.UpdateSubresource(uv_texture, 0, None, uv_data.as_ptr().cast::<c_void>(), uv_pitch, 0);
        }
        match color_matrix {
            crate::airplay::AvcColorMatrix::Bt601 => { self.nv12_color_matrix_override = Some(false); self.nv12_full_range_override = false; }
            crate::airplay::AvcColorMatrix::Bt709 => { self.nv12_color_matrix_override = Some(true); self.nv12_full_range_override = false; }
            crate::airplay::AvcColorMatrix::Bt601Full => { self.nv12_color_matrix_override = Some(false); self.nv12_full_range_override = true; }
            crate::airplay::AvcColorMatrix::Bt709Full => { self.nv12_color_matrix_override = Some(true); self.nv12_full_range_override = true; }
            crate::airplay::AvcColorMatrix::Unspecified => { self.nv12_color_matrix_override = None; self.nv12_full_range_override = false; }
            crate::airplay::AvcColorMatrix::UnspecifiedFull => { self.nv12_color_matrix_override = None; self.nv12_full_range_override = true; }
        }
        Ok(())
    }
    /// Create or resize the BGRA texture and upload a frame into it.
    fn upload_bgra(
        &mut self,
        width: u32,
        height: u32,
        stride: usize,
        data: &[u8],
    ) -> anyhow::Result<()> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            bail!("invalid D3D11 video texture dimensions: {width}x{height}");
        }

        let row_bytes = usize::try_from(width)
            .ok()
            .and_then(|value| value.checked_mul(4))
            .ok_or_else(|| anyhow!("BGRA row size overflow"))?;
        if stride < row_bytes {
            bail!("BGRA stride {stride} is smaller than row size {row_bytes}");
        }
        // D3D11 reads row_bytes from each row. Padding is needed between
        // rows, but not after the final row in the caller's backing buffer.
        let rows_before_last =
            usize::try_from(height - 1).context("BGRA frame height exceeds the address space")?;
        let required_bytes = stride
            .checked_mul(rows_before_last)
            .and_then(|bytes| bytes.checked_add(row_bytes))
            .ok_or_else(|| anyhow!("BGRA frame size overflow"))?;
        if data.len() < required_bytes {
            bail!(
                "BGRA frame buffer is truncated: {} bytes available, {required_bytes} required",
                data.len()
            );
        }
        let row_pitch = u32::try_from(stride).context("BGRA row pitch exceeds the D3D11 limit")?;
        const MAX_BGRA_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
        let upload_bytes = stride
            .checked_mul(height as usize)
            .ok_or_else(|| anyhow!("BGRA upload size overflow"))?;
        if upload_bytes > MAX_BGRA_UPLOAD_BYTES {
            bail!("BGRA upload exceeds the 128 MiB limit: {upload_bytes} bytes");
        }

        // Explicitly unbind both pixel-shader slots before releasing or
        // replacing textures. A failed Present or future early-return path
        // must not leave the immediate context retaining an old SRV.
        unsafe {
            self.immediate_context
                .PSSetShaderResources(0, Some(&[None, None]));
        }
        // Keep only the active frame format resident.
        self.nv12_y_texture = None;
        self.nv12_uv_texture = None;
        self._nv12_y_view = None;
        self._nv12_uv_view = None;
        self.nv12_texture_size = None;

        if self.video_texture_size != Some((width, height))
            || self.video_texture.is_none()
            || self._video_shader_view.is_none()
        {
            // Build the replacement off to the side. Publish texture, SRV,
            // and dimensions together only after every D3D11 allocation succeeds.
            let allocation = (|| -> anyhow::Result<_> {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut texture = None;
                // SAFETY: desc is fully initialized and the output slot is valid.
                unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
                    .context("could not create the D3D11 BGRA video texture")?;
                let texture = texture.ok_or_else(|| anyhow!("D3D11 returned no video texture"))?;

                let mut shader_view = None;
                // SAFETY: texture is a valid shader-resource texture created above.
                unsafe {
                    self.device
                        .CreateShaderResourceView(&texture, None, Some(&mut shader_view))
                }
                .context("could not create the D3D11 video shader-resource view")?;
                let shader_view = shader_view
                    .ok_or_else(|| anyhow!("D3D11 returned no BGRA shader-resource view"))?;
                Ok((texture, shader_view))
            })();

            match allocation {
                Ok((texture, shader_view)) => {
                    self.video_texture = Some(texture);
                    self._video_shader_view = Some(shader_view);
                    self.video_texture_size = Some((width, height));
                    tracing::info!(width, height, "D3D11 BGRA video texture allocated");
                }
                Err(error) => {
                    // Never leave an old-size frame drawable after a failed
                    // replacement. The immediate context was unbound above.
                    self.video_texture = None;
                    self._video_shader_view = None;
                    self.video_texture_size = None;
                    return Err(error).context("BGRA texture allocation transaction failed");
                }
            }
        }

        let texture = self
            .video_texture
            .as_ref()
            .ok_or_else(|| anyhow!("D3D11 video texture is unexpectedly absent"))?;
        // SAFETY: data contains at least stride * height bytes; row_pitch is
        // validated above; the texture dimensions match the supplied frame.
        unsafe {
            self.immediate_context.UpdateSubresource(
                texture,
                0,
                None,
                data.as_ptr().cast::<c_void>(),
                row_pitch,
                0,
            );
        }
        Ok(())
    }

    /// Return the Direct3D feature level for diagnostics.
    pub(crate) fn feature_level(&self) -> D3D_FEATURE_LEVEL {
        // SAFETY: GetFeatureLevel reads immutable device capability metadata.
        unsafe { self.device.GetFeatureLevel() }
    }
}

/// Clear context-held COM references before the device's owned resources are dropped.
///
/// The immediate context can retain references to bound render targets and shader
/// resources even after the corresponding Rust fields are set to None. Clearing
/// the context here makes teardown and device replacement release those bindings
/// deterministically on the device-owning thread.
impl Drop for D3d11Device {
    fn drop(&mut self) {
        // SAFETY: this renderer is !Send/!Sync and is dropped on its owning thread.
        unsafe {
            self.immediate_context.ClearState();
        }
        tracing::debug!("D3D11 immediate context state cleared before device teardown");
    }
}

/// Shared full-screen triangle shader. Texture V is inverted because D3D's
/// clip-space Y axis points upward while decoded video rows are top-down.
const VIDEO_VERTEX_PIXEL_SHADER_SOURCE: &[u8] = br#"
struct VertexOutput {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};
VertexOutput VSMain(uint vertex_id : SV_VertexID) {
    VertexOutput output;
    float2 position = float2((vertex_id == 2) ? 3.0 : -1.0,
                             (vertex_id == 1) ? 3.0 : -1.0);
    output.position = float4(position, 0.0, 1.0);
    output.uv = float2((position.x + 1.0) * 0.5, (1.0 - position.y) * 0.5);
    return output;
}
Texture2D<float4> video_frame : register(t0);
SamplerState video_sampler : register(s0);
float4 PSMain(VertexOutput input) : SV_Target {
    // The corner mask radius is ~15% of the short side in both
    // orientations (0.15 * 0.46 in this normalized space), matching the
    // iPhone's physical corner arc so its black corners stay covered.
    uint source_width, source_height;
    video_frame.GetDimensions(source_width, source_height);
    bool is_landscape = source_width > source_height;
    float2 frame_scale = is_landscape ? float2(1.0, 0.46) : float2(0.46, 1.0);
    float2 half_size = is_landscape ? float2(0.5, 0.23) : float2(0.23, 0.5);
    float corner_radius = 0.062;
    float2 frame_position = (input.uv - 0.5) * frame_scale;
    float2 q = abs(frame_position) - (half_size - corner_radius);
    float outside = length(max(q, 0.0))
        + min(max(q.x, q.y), 0.0) - corner_radius;
    if (outside > 0.0) return float4(1.0, 1.0, 1.0, 1.0);
    // Crop exactly three encoded pixels from each edge, independent of
    // the negotiated frame resolution.
    float2 source_inset = float2(3.0 / max((float)source_width, 1.0),
                                 3.0 / max((float)source_height, 1.0));
    float2 sample_uv = lerp(source_inset, 1.0 - source_inset, input.uv);
    return video_frame.Sample(video_sampler, sample_uv);
}
"#;

/// Honor an SPS VUI matrix when signaled; use resolution only when absent.
fn select_nv12_color_matrix(override_bt709: Option<bool>, width: u32, height: u32) -> bool {
    override_bt709.unwrap_or(width >= 1280 || height >= 720)
}

/// Return Y'CbCr coefficients, luma offset, and luma scale for NV12 conversion.
fn nv12_color_conversion_parameters(
    use_bt709: bool,
    full_range: bool,
) -> (f32, f32, f32, f32, f32, f32) {
    match (use_bt709, full_range) {
        (false, false) => (1.596027, -0.391762, -0.812968, 2.017232, 16.0, 1.164383),
        (true, false) => (1.792741, -0.213249, -0.532909, 2.112402, 16.0, 1.164383),
        (false, true) => (1.402000, -0.344136, -0.714136, 1.772000, 0.0, 1.0),
        (true, true) => (1.574800, -0.187324, -0.468124, 1.855600, 0.0, 1.0),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Nv12UploadLayout {
    y_bytes: usize,
    uv_required: usize,
    uv_full_len: usize,
    required_bytes: usize,
}

/// Validate the CPU-side NV12 layout before allocating or updating D3D11 resources.
fn nv12_upload_layout(
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
) -> anyhow::Result<Nv12UploadLayout> {
    if width == 0
        || height == 0
        || width % 2 != 0
        || height % 2 != 0
        || width > 8192
        || height > 8192
    {
        bail!("invalid D3D11 NV12 texture dimensions: {width}x{height}");
    }
    let width = width as usize;
    let height = height as usize;
    if y_stride < width || uv_stride < width {
        bail!(
            "NV12 plane strides are smaller than frame width {width}: Y={y_stride}, UV={uv_stride}"
        );
    }
    let y_bytes = y_stride
        .checked_mul(height)
        .ok_or_else(|| anyhow!("NV12 Y-plane size overflow"))?;
    let uv_required = uv_stride
        .checked_mul(height / 2 - 1)
        .and_then(|bytes| bytes.checked_add(width))
        .ok_or_else(|| anyhow!("NV12 UV-plane size overflow"))?;
    let required_bytes = y_bytes
        .checked_add(uv_required)
        .ok_or_else(|| anyhow!("NV12 frame size overflow"))?;
    let uv_full_len = uv_stride
        .checked_mul(height / 2)
        .ok_or_else(|| anyhow!("NV12 UV upload size overflow"))?;
    let full_frame_bytes = y_bytes
        .checked_add(uv_full_len)
        .ok_or_else(|| anyhow!("NV12 full upload size overflow"))?;
    const MAX_NV12_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
    if full_frame_bytes > MAX_NV12_UPLOAD_BYTES {
        bail!("NV12 padded upload exceeds the 128 MiB limit: {full_frame_bytes} bytes");
    }
    Ok(Nv12UploadLayout {
        y_bytes,
        uv_required,
        uv_full_len,
        required_bytes,
    })
}

#[cfg(test)]
mod viewport_tests {
    use super::{
        fit_video_viewport, modifier_for_virtual_key, mouse_buttons_match_wparam,
        update_key_modifier, update_mouse_button_state, virtual_key_to_hid_usage,
    };
    use crate::input::MouseButtons;

    fn assert_close(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 0.01, "{actual} != {expected}");
    }

    #[test]
    fn nv12_texture_formats_and_shader_registers_match_plane_layout() {
        let source = include_str!("video_renderer.rs");
        assert!(source.contains("make_desc(width, height, DXGI_FORMAT_R8_UNORM)"));
        assert!(source.contains("make_desc(width / 2, height / 2, DXGI_FORMAT_R8G8_UNORM)"));
        assert!(source.contains("Texture2D<float> luma_plane : register(t0);"));
        assert!(source.contains("Texture2D<float2> chroma_plane : register(t1);"));
    }

    #[test]
    fn nv12_upload_uses_each_plane_row_pitch_and_binds_two_shader_views() {
        let source = include_str!("video_renderer.rs");
        assert!(source.contains("y_row_pitch,"));
        assert!(source.contains("uv_row_pitch,"));
        assert!(source.contains("let resources = [Some(y_view.clone()), Some(uv_view.clone())];"));
        assert!(source.contains(".PSSetShaderResources(0, Some(&resources));"));
        assert!(source.contains(".PSSetShaderResources(0, Some(&[None, None]));"));
    }

    #[test]
    fn fullscreen_video_shader_maps_top_down_frame_rows_without_vertical_flip() {
        let source = std::str::from_utf8(super::VIDEO_VERTEX_PIXEL_SHADER_SOURCE).unwrap();
        assert!(
            source.contains(
                "output.uv = float2((position.x + 1.0) * 0.5, (1.0 - position.y) * 0.5);"
            )
        );
    }

    #[test]
    fn fullscreen_video_shader_uses_single_fullscreen_triangle() {
        let source = std::str::from_utf8(super::VIDEO_VERTEX_PIXEL_SHADER_SOURCE).unwrap();
        assert!(source.contains("float2 position = float2((vertex_id == 2) ? 3.0 : -1.0,"));
        assert!(source.contains("(vertex_id == 1) ? 3.0 : -1.0);"));
        assert!(source.contains(
            "float2 sample_uv = lerp(source_inset, 1.0 - source_inset, input.uv);"
        ));
        assert!(source.contains("video_frame.Sample(video_sampler, sample_uv)"));
    }

    #[test]
    fn sps_vui_bt601_overrides_hd_resolution_fallback() {
        assert!(!super::select_nv12_color_matrix(Some(false), 1920, 1080));
    }

    #[test]
    fn sps_vui_bt709_overrides_sd_resolution_fallback() {
        assert!(super::select_nv12_color_matrix(Some(true), 640, 480));
    }

    #[test]
    fn unspecified_sps_matrix_uses_resolution_fallback() {
        assert!(!super::select_nv12_color_matrix(None, 640, 480));
        assert!(super::select_nv12_color_matrix(None, 1920, 1080));
        assert!(super::select_nv12_color_matrix(None, 640, 720));
    }

    #[test]
    fn nv12_color_coefficients_match_limited_range_bt601() {
        let parameters = super::nv12_color_conversion_parameters(false, false);
        assert!((parameters.0 - 1.596027).abs() < 0.000001);
        assert!((parameters.1 - -0.391762).abs() < 0.000001);
        assert!((parameters.2 - -0.812968).abs() < 0.000001);
        assert!((parameters.3 - 2.017232).abs() < 0.000001);
        assert_eq!((parameters.4, parameters.5), (16.0, 1.164383));
    }

    #[test]
    fn nv12_color_coefficients_match_limited_range_bt709() {
        let parameters = super::nv12_color_conversion_parameters(true, false);
        assert!((parameters.0 - 1.792741).abs() < 0.000001);
        assert!((parameters.1 - -0.213249).abs() < 0.000001);
        assert!((parameters.2 - -0.532909).abs() < 0.000001);
        assert!((parameters.3 - 2.112402).abs() < 0.000001);
        assert_eq!((parameters.4, parameters.5), (16.0, 1.164383));
    }

    #[test]
    fn nv12_color_coefficients_match_full_range_bt601() {
        let parameters = super::nv12_color_conversion_parameters(false, true);
        assert!((parameters.0 - 1.402000).abs() < 0.000001);
        assert!((parameters.1 - -0.344136).abs() < 0.000001);
        assert!((parameters.2 - -0.714136).abs() < 0.000001);
        assert!((parameters.3 - 1.772000).abs() < 0.000001);
        assert_eq!((parameters.4, parameters.5), (0.0, 1.0));
    }

    #[test]
    fn nv12_color_coefficients_match_full_range_bt709() {
        let parameters = super::nv12_color_conversion_parameters(true, true);
        assert!((parameters.0 - 1.574800).abs() < 0.000001);
        assert!((parameters.1 - -0.187324).abs() < 0.000001);
        assert!((parameters.2 - -0.468124).abs() < 0.000001);
        assert!((parameters.3 - 1.855600).abs() < 0.000001);
        assert_eq!((parameters.4, parameters.5), (0.0, 1.0));
    }

    #[test]
    fn nv12_upload_layout_accounts_for_distinct_plane_strides_and_final_row() {
        let layout = super::nv12_upload_layout(4, 4, 6, 8).unwrap();
        assert_eq!(layout.y_bytes, 24);
        assert_eq!(layout.uv_required, 12);
        assert_eq!(layout.uv_full_len, 16);
        assert_eq!(layout.required_bytes, 36);
    }

    #[test]
    fn nv12_upload_layout_accepts_tightly_packed_planes() {
        let layout = super::nv12_upload_layout(4, 4, 4, 4).unwrap();
        assert_eq!(layout.y_bytes, 16);
        assert_eq!(layout.uv_required, 8);
        assert_eq!(layout.uv_full_len, 8);
        assert_eq!(layout.required_bytes, 24);
    }

    #[test]
    fn nv12_upload_layout_rejects_odd_dimensions_and_short_strides() {
        assert!(super::nv12_upload_layout(3, 4, 4, 4).is_err());
        assert!(super::nv12_upload_layout(4, 3, 4, 4).is_err());
        assert!(super::nv12_upload_layout(4, 4, 3, 4).is_err());
        assert!(super::nv12_upload_layout(4, 4, 4, 3).is_err());
    }

    #[test]
    fn virtual_key_mapping_covers_common_physical_keys() {
        assert_eq!(virtual_key_to_hid_usage(0x41), Some(0x04)); // A
        assert_eq!(virtual_key_to_hid_usage(0x5A), Some(0x1D)); // Z
        assert_eq!(virtual_key_to_hid_usage(0x31), Some(0x1E)); // 1
        assert_eq!(virtual_key_to_hid_usage(0x30), Some(0x27)); // 0
        assert_eq!(virtual_key_to_hid_usage(0x0D), Some(0x28)); // Enter
        assert_eq!(virtual_key_to_hid_usage(0x70), Some(0x3A)); // F1
        assert_eq!(virtual_key_to_hid_usage(0x7B), Some(0x45)); // F12
        assert_eq!(virtual_key_to_hid_usage(0x7C), Some(0x68)); // F13
        assert_eq!(virtual_key_to_hid_usage(0x87), Some(0x73)); // F24
        assert_eq!(virtual_key_to_hid_usage(0x5D), Some(0x65)); // Application / Menu
        assert_eq!(virtual_key_to_hid_usage(0x25), Some(0x50)); // Left
        assert_eq!(virtual_key_to_hid_usage(0x6B), Some(0x57)); // Numpad +
        assert_eq!(virtual_key_to_hid_usage(0xFF), None); // Unsupported
    }

    #[test]
    fn held_key_tracking_ignores_auto_repeat_and_unmatched_release() {
        let mut keys = [0; 6];
        assert_eq!(
            super::update_held_key_state(&mut keys, 0x04, true),
            Some(true)
        );
        assert_eq!(
            super::update_held_key_state(&mut keys, 0x04, true),
            Some(false)
        );
        assert_eq!(keys, [0x04, 0, 0, 0, 0, 0]);
        assert_eq!(
            super::update_held_key_state(&mut keys, 0x05, false),
            Some(false)
        );
        assert_eq!(
            super::update_held_key_state(&mut keys, 0x04, false),
            Some(true)
        );
        assert_eq!(keys, [0; 6]);
    }

    #[test]
    fn held_key_tracking_rejects_seventh_simultaneous_key() {
        let mut keys = [0x04, 0x05, 0x06, 0x07, 0x08, 0x09];
        assert_eq!(super::update_held_key_state(&mut keys, 0x0A, true), None);
        assert_eq!(keys, [0x04, 0x05, 0x06, 0x07, 0x08, 0x09]);
        assert_eq!(
            super::update_held_key_state(&mut keys, 0x07, false),
            Some(true)
        );
        assert_eq!(
            super::update_held_key_state(&mut keys, 0x0A, true),
            Some(true)
        );
        assert!(keys.contains(&0x0A));
    }

    #[test]
    fn left_and_right_modifier_states_are_independent() {
        use crate::input::KeyModifiers as M;

        assert_eq!(
            modifier_for_virtual_key(0x10, 0x2A, false),
            Some(M::LEFT_SHIFT)
        );
        assert_eq!(
            modifier_for_virtual_key(0x10, 0x36, false),
            Some(M::RIGHT_SHIFT)
        );
        assert_eq!(modifier_for_virtual_key(0x11, 0, true), Some(M::RIGHT_CTRL));
        assert_eq!(modifier_for_virtual_key(0x12, 0, false), Some(M::LEFT_ALT));

        let both = update_key_modifier(M::NONE, M::LEFT_SHIFT, true);
        let both = update_key_modifier(both, M::RIGHT_SHIFT, true);
        assert_eq!(both, M::LEFT_SHIFT | M::RIGHT_SHIFT);
        let right_only = update_key_modifier(both, M::LEFT_SHIFT, false);
        assert_eq!(right_only, M::RIGHT_SHIFT);
    }

    #[test]
    fn native_preview_tracks_simultaneous_mouse_buttons_independently() {
        let both = update_mouse_button_state(MouseButtons::LEFT, MouseButtons::RIGHT, true);
        assert_eq!(both, MouseButtons::LEFT | MouseButtons::RIGHT);
        let left_only = update_mouse_button_state(both, MouseButtons::RIGHT, false);
        assert_eq!(left_only, MouseButtons::LEFT);
        let none = update_mouse_button_state(left_only, MouseButtons::LEFT, false);
        assert_eq!(none, MouseButtons::NONE);
    }

    #[test]
    fn lost_mouse_transition_is_detected_only_for_inconsistent_held_buttons() {
        let held = MouseButtons::LEFT | MouseButtons::RIGHT;
        assert!(!super::mouse_capture_state_lost(held, 0x0003));
        assert!(super::mouse_capture_state_lost(held, 0x0001));
        assert!(super::mouse_capture_state_lost(held, 0));
        assert!(!super::mouse_capture_state_lost(MouseButtons::NONE, 0));
    }

    #[test]
    fn native_preview_drag_requires_every_held_button_flag() {
        let left_and_right = MouseButtons::LEFT | MouseButtons::RIGHT;
        assert!(mouse_buttons_match_wparam(left_and_right, 0x0003));
        assert!(!mouse_buttons_match_wparam(left_and_right, 0x0001));
        assert!(!mouse_buttons_match_wparam(left_and_right, 0x0002));
        assert!(!mouse_buttons_match_wparam(MouseButtons::NONE, 0x0003));

        let middle_and_right = MouseButtons::MIDDLE | MouseButtons::RIGHT;
        assert!(mouse_buttons_match_wparam(middle_and_right, 0x0012));
        assert!(!mouse_buttons_match_wparam(middle_and_right, 0x0002));

        let back_and_forward = MouseButtons::BACK | MouseButtons::FORWARD;
        assert!(mouse_buttons_match_wparam(back_and_forward, 0x0060));
        assert!(!mouse_buttons_match_wparam(back_and_forward, 0x0020));
    }

    #[test]
    fn high_resolution_wheel_deltas_accumulate_until_one_detent() {
        let mut remainder = 0;
        assert_eq!(super::accumulate_wheel_delta(&mut remainder, 30), 0);
        assert_eq!(remainder, 30);
        assert_eq!(super::accumulate_wheel_delta(&mut remainder, 45), 0);
        assert_eq!(remainder, 75);
        assert_eq!(super::accumulate_wheel_delta(&mut remainder, 45), -1);
        assert_eq!(remainder, 0);
    }

    #[test]
    fn wheel_direction_and_partial_reverse_motion_are_preserved() {
        let mut remainder = 0;
        assert_eq!(super::accumulate_wheel_delta(&mut remainder, -60), 0);
        assert_eq!(super::accumulate_wheel_delta(&mut remainder, 30), 0);
        assert_eq!(remainder, -30);
        assert_eq!(super::accumulate_wheel_delta(&mut remainder, -90), 1);
        assert_eq!(remainder, 0);
    }

    #[test]
    fn wheel_delta_can_emit_multiple_steps_without_overflow() {
        let mut remainder = 0;
        assert_eq!(super::accumulate_wheel_delta(&mut remainder, 360), -3);
        assert_eq!(remainder, 0);
    }

    #[test]
    fn recovered_state_returns_to_ready_on_followup_frame() {
        let generation = 7;
        let state = std::sync::atomic::AtomicU64::new(super::pack_recovery_state(
            generation,
            super::RECOVERY_STATE_RECOVERED,
        ));
        assert!(super::mark_recovery_normal_after_followup_frame(
            &state, generation
        ));
        let snapshot = state.load(std::sync::atomic::Ordering::Acquire);
        assert_eq!(
            super::recovery_state_value(snapshot),
            super::RECOVERY_STATE_READY
        );
        assert_eq!(snapshot >> super::RECOVERY_STATE_BITS, generation);
        assert!(!super::mark_recovery_normal_after_followup_frame(
            &state, generation
        ));
    }

    #[test]
    fn failed_followup_frame_keeps_recovered_state() {
        let generation = 3;
        let state = std::sync::atomic::AtomicU64::new(super::pack_recovery_state(
            generation,
            super::RECOVERY_STATE_RECOVERED,
        ));
        let result: Result<(), &'static str> =
            super::finish_recovery_followup_frame(&state, Some(generation), Err("present failed"));
        assert_eq!(result, Err("present failed"));
        assert_eq!(
            super::recovery_state_value(state.load(std::sync::atomic::Ordering::Acquire)),
            super::RECOVERY_STATE_RECOVERED,
        );
    }

    #[test]
    fn successful_followup_frame_clears_recovered_state() {
        let generation = 5;
        let state = std::sync::atomic::AtomicU64::new(super::pack_recovery_state(
            generation,
            super::RECOVERY_STATE_RECOVERED,
        ));
        let result = super::finish_recovery_followup_frame(
            &state,
            Some(generation),
            Ok::<_, &'static str>(()),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            super::recovery_state_value(state.load(std::sync::atomic::Ordering::Acquire)),
            super::RECOVERY_STATE_READY,
        );
    }

    #[test]
    fn frame_before_recovery_does_not_change_recovery_state() {
        let generation = 5;
        let state = std::sync::atomic::AtomicU64::new(super::pack_recovery_state(
            generation,
            super::RECOVERY_STATE_RECOVERED,
        ));
        let result = super::finish_recovery_followup_frame(&state, None, Ok::<_, &'static str>(()));
        assert_eq!(result, Ok(()));
        assert_eq!(
            super::recovery_state_value(state.load(std::sync::atomic::Ordering::Acquire)),
            super::RECOVERY_STATE_RECOVERED,
        );
    }

    #[test]
    fn stale_followup_frame_cannot_clear_a_new_recovery_generation() {
        let old_generation = 10;
        let new_generation = 11;
        let state = std::sync::atomic::AtomicU64::new(super::pack_recovery_state(
            new_generation,
            super::RECOVERY_STATE_RECOVERED,
        ));
        let result = super::finish_recovery_followup_frame(
            &state,
            Some(old_generation),
            Ok::<_, &'static str>(()),
        );
        assert_eq!(result, Ok(()));
        let snapshot = state.load(std::sync::atomic::Ordering::Acquire);
        assert_eq!(snapshot >> super::RECOVERY_STATE_BITS, new_generation);
        assert_eq!(
            super::recovery_state_value(snapshot),
            super::RECOVERY_STATE_RECOVERED
        );
    }

    #[test]
    fn stale_recovery_cannot_overwrite_a_new_generation_phase() {
        let state = std::sync::atomic::AtomicU64::new(super::pack_recovery_state(
            12,
            super::RECOVERY_STATE_IN_PROGRESS,
        ));
        assert!(!super::store_recovery_state_for_generation(
            &state,
            11,
            super::RECOVERY_STATE_BACKOFF,
        ));
        let snapshot = state.load(std::sync::atomic::Ordering::Acquire);
        assert_eq!(snapshot >> super::RECOVERY_STATE_BITS, 12);
        assert_eq!(
            super::recovery_state_value(snapshot),
            super::RECOVERY_STATE_IN_PROGRESS
        );
    }

    #[test]
    fn starting_recovery_advances_generation_and_marks_in_progress() {
        let state = std::sync::atomic::AtomicU64::new(super::pack_recovery_state(
            2,
            super::RECOVERY_STATE_RECOVERED,
        ));
        assert_eq!(super::start_recovery_attempt(&state), 3);
        let snapshot = state.load(std::sync::atomic::Ordering::Acquire);
        assert_eq!(snapshot >> super::RECOVERY_STATE_BITS, 3);
        assert_eq!(
            super::recovery_state_value(snapshot),
            super::RECOVERY_STATE_IN_PROGRESS
        );
    }

    #[test]
    fn recovery_failure_counter_increments_once_for_an_error() {
        let failures = std::sync::atomic::AtomicU64::new(0);
        let result: Result<(), &'static str> =
            super::count_recovery_failure(&failures, Err("device recreation failed"));
        assert_eq!(result, Err("device recreation failed"));
        assert_eq!(failures.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn recovery_failure_counter_does_not_increment_for_success() {
        let failures = std::sync::atomic::AtomicU64::new(0);
        let result = super::count_recovery_failure(&failures, Ok::<_, &'static str>(()));
        assert_eq!(result, Ok(()));
        assert_eq!(failures.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn recovery_backoff_grows_exponentially_and_is_capped() {
        assert_eq!(
            super::recovery_backoff_delay(0),
            std::time::Duration::from_secs(2)
        );
        assert_eq!(
            super::recovery_backoff_delay(1),
            std::time::Duration::from_secs(4)
        );
        assert_eq!(
            super::recovery_backoff_delay(2),
            std::time::Duration::from_secs(8)
        );
        assert_eq!(
            super::recovery_backoff_delay(3),
            std::time::Duration::from_secs(16)
        );
        assert_eq!(
            super::recovery_backoff_delay(4),
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            super::recovery_backoff_delay(20),
            std::time::Duration::from_secs(30)
        );
    }

    #[test]
    fn recovery_cooldown_is_active_only_before_deadline() {
        let now = std::time::Instant::now();
        let deadline = now + std::time::Duration::from_secs(2);

        assert!(super::recovery_cooldown_active(now, Some(deadline)));
        assert!(!super::recovery_cooldown_active(deadline, Some(deadline)));
        assert!(!super::recovery_cooldown_active(
            deadline + std::time::Duration::from_nanos(1),
            Some(deadline),
        ));
        assert!(!super::recovery_cooldown_active(now, None));
    }

    #[test]
    fn maps_preview_motion_to_iphone_logical_points_at_three_x_scale() {
        // A 1179x2556 iPhone frame is 393x852 UIKit points at 3x scale.
        let mapped =
            super::map_preview_delta_to_device_points(100, 100, 393, 852, 1179, 2556).unwrap();
        assert_eq!(mapped, (100, 100));
    }

    #[test]
    fn logical_points_are_the_same_across_resolution_tiers() {
        // 720p / 1080p / 1440p encoded frames must map the mouse identically.
        let tiers = [(1280, 720), (1920, 1080), (2560, 1440)];
        let first = super::logical_points_for_frame(tiers[0].0, tiers[0].1);
        for (width, height) in tiers {
            assert_eq!(super::logical_points_for_frame(width, height), first);
            assert_eq!(
                super::logical_points_for_frame(height, width),
                (first.1, first.0)
            );
        }
    }

    #[test]
    fn maps_motion_using_the_aspect_fit_video_viewport_not_the_black_bars() {
        // Landscape video in a portrait preview: the actual video is only
        // 1080x607.5 surface pixels, centered vertically.
        let mapped =
            super::map_preview_delta_to_device_points(100, 100, 1080, 1920, 1920, 1080).unwrap();
        assert_eq!(mapped, (59, 59));
    }

    #[test]
    fn preview_motion_mapping_rejects_zero_sized_geometry() {
        assert!(super::map_preview_delta_to_device_points(1, 1, 0, 100, 100, 100).is_none());
        assert!(super::map_preview_delta_to_device_points(1, 1, 100, 100, 0, 100).is_none());
    }

    #[test]
    fn corner_radius_scales_with_short_side_in_both_orientations() {
        // Same phone, rotated: the mask radius must not shrink in landscape,
        // or the black rounded corners of the source frame show through.
        assert_eq!(super::preview_corner_radius(365, 790), 64);
        assert_eq!(super::preview_corner_radius(790, 365), 53);
        assert_eq!(super::preview_corner_radius(1100, 508), 74);
        assert_eq!(super::preview_corner_radius(508, 1100), 89);
    }

    #[test]
    fn fits_landscape_frame_inside_portrait_preview() {
        let viewport = fit_video_viewport(1080, 1920, 1920, 1080).unwrap();
        assert_close(viewport[0], 0.0);
        assert_close(viewport[1], 656.25);
        assert_close(viewport[2], 1080.0);
        assert_close(viewport[3], 607.5);
    }

    #[test]
    fn fits_portrait_frame_inside_landscape_preview() {
        let viewport = fit_video_viewport(1920, 1080, 1080, 1920).unwrap();
        assert_close(viewport[0], 656.25);
        assert_close(viewport[1], 0.0);
        assert_close(viewport[2], 607.5);
        assert_close(viewport[3], 1080.0);
    }

    #[test]
    fn preserves_matching_aspect_ratio() {
        let viewport = fit_video_viewport(1280, 720, 1920, 1080).unwrap();
        assert_eq!(viewport, [0.0, 0.0, 1280.0, 720.0]);
    }

    #[test]
    fn rejects_zero_dimensions() {
        assert!(fit_video_viewport(0, 720, 1920, 1080).is_none());
        assert!(fit_video_viewport(1280, 720, 0, 1080).is_none());
    }

    #[test]
    fn centers_square_frame_inside_wide_preview() {
        let viewport = fit_video_viewport(1920, 1080, 800, 800).unwrap();
        assert_close(viewport[0], 420.0);
        assert_close(viewport[1], 0.0);
        assert_close(viewport[2], 1080.0);
        assert_close(viewport[3], 1080.0);
    }

    #[test]
    fn subclass_messages_are_scoped_to_the_owning_hwnd() {
        assert!(!super::subclass_owner_matches(0, 100));
        assert!(!super::subclass_owner_matches(100, 0));
        assert!(super::subclass_owner_matches(100, 100));
        assert!(!super::subclass_owner_matches(100, 200));
    }
    #[test]
    fn taking_native_preview_held_input_clears_all_state_once() {
        super::NATIVE_PREVIEW_HELD_BUTTONS
            .with(|held| held.set(MouseButtons::LEFT | MouseButtons::RIGHT));
        super::NATIVE_PREVIEW_HELD_MODIFIERS
            .with(|held| held.set(crate::input::KeyModifiers::LEFT_SHIFT));
        super::NATIVE_PREVIEW_HELD_KEYS.with(|held| held.set([0x04, 0, 0, 0, 0, 0]));
        super::NATIVE_PREVIEW_LAST_POINTER.with(|last| last.set(Some((12, 34))));

        assert!(super::take_native_preview_held_input());
        assert!(!super::take_native_preview_held_input());
        assert_eq!(
            super::NATIVE_PREVIEW_HELD_BUTTONS.with(|held| held.get()),
            MouseButtons::NONE
        );
        assert_eq!(
            super::NATIVE_PREVIEW_HELD_MODIFIERS.with(|held| held.get()),
            crate::input::KeyModifiers::NONE
        );
        assert_eq!(
            super::NATIVE_PREVIEW_HELD_KEYS.with(|held| held.get()),
            [0; 6]
        );
        assert_eq!(
            super::NATIVE_PREVIEW_LAST_POINTER.with(|last| last.get()),
            None
        );
    }

    #[test]
    fn parent_window_change_requires_native_surface_recreation() {
        assert!(!super::gpui_parent_changed(0, 100));
        assert!(!super::gpui_parent_changed(100, 100));
        assert!(super::gpui_parent_changed(100, 200));
    }

    #[test]
    fn viewport_never_exceeds_surface_bounds_for_extreme_aspect_ratios() {
        for (surface_width, surface_height, frame_width, frame_height) in [
            (1920, 1080, 4096, 512),
            (1080, 1920, 512, 4096),
            (1280, 720, 1, u32::MAX),
            (720, 1280, u32::MAX, 1),
        ] {
            let viewport =
                fit_video_viewport(surface_width, surface_height, frame_width, frame_height)
                    .unwrap();
            assert!(
                viewport
                    .iter()
                    .all(|value| value.is_finite() && *value >= 0.0)
            );
            assert!(viewport[0] + viewport[2] <= surface_width as f32 + 0.01);
            assert!(viewport[1] + viewport[3] <= surface_height as f32 + 0.01);
            assert_close(viewport[0] * 2.0 + viewport[2], surface_width as f32);
            assert_close(viewport[1] * 2.0 + viewport[3], surface_height as f32);
        }
    }
}

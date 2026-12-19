use gpui::{InteractiveElement, MouseButton, StatefulInteractiveElement};
use gpui_kit::component::{
    ActiveTheme as _,
    Icon,
    button::{Button, ButtonVariants},
    input::{Input, InputState},
    label::Label,
    scroll::ScrollableElement,
};
use gpui_kit::component::Disableable;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;


#[cfg(windows)]
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(windows)]
static GPUI_FALLBACK_PUBLISHED: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static GPUI_FALLBACK_FAILURES: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
#[derive(Clone)]
struct PreviewLatencyHistogram {
    buckets: [u64; 64],
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
}

#[cfg(windows)]
impl Default for PreviewLatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            total_nanos: 0,
            max_nanos: 0,
        }
    }
}

#[cfg(windows)]
impl PreviewLatencyHistogram {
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

    fn percentile_ms(&self, percentile: u32) -> Option<f64> {
        if self.count == 0 || !(1..=100).contains(&percentile) {
            return None;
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
                return Some(upper as f64 / 1_000_000.0);
            }
        }
        Some(self.max_nanos as f64 / 1_000_000.0)
    }

    fn average_ms(&self) -> Option<f64> {
        (self.count > 0).then(|| self.total_nanos as f64 / self.count as f64 / 1_000_000.0)
    }
}

#[cfg(windows)]
struct FallbackConversionInFlightGuard(Option<Arc<AtomicBool>>);

#[cfg(windows)]
impl FallbackConversionInFlightGuard {
    fn disarm(mut self) {
        let _ = self.0.take();
    }
}

#[cfg(windows)]
impl Drop for FallbackConversionInFlightGuard {
    fn drop(&mut self) {
        if let Some(in_flight) = self.0.as_ref() {
            in_flight.store(false, Ordering::Release);
        }
    }
}

#[cfg(all(test, windows))]
mod fallback_worker_guard_tests {
    use super::FallbackConversionInFlightGuard;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn dropping_worker_guard_releases_in_flight_ownership() {
        let in_flight = Arc::new(AtomicBool::new(true));

        drop(FallbackConversionInFlightGuard(Some(in_flight.clone())));

        assert!(!in_flight.load(Ordering::Acquire));
    }

    #[test]
    fn disarmed_worker_guard_does_not_release_already_transferred_ownership() {
        let in_flight = Arc::new(AtomicBool::new(true));

        FallbackConversionInFlightGuard(Some(in_flight.clone())).disarm();

        assert!(in_flight.load(Ordering::Acquire));
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct PreviewSurfaceBounds {
    /// Preview rectangle origin relative to the GPUI client-area origin, in device pixels.
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// Match iPhoneMirror's independent-preview sizing behavior: preserve the
/// actual source aspect ratio, center the phone image, and keep it bounded
/// instead of stretching it across the entire workspace.
#[cfg(windows)]
fn fit_phone_preview_bounds(
    stage: PreviewSurfaceBounds,
    frame_width: u32,
    frame_height: u32,
) -> PreviewSurfaceBounds {
    let source_width = frame_width.max(1) as f32;
    let source_height = frame_height.max(1) as f32;
    // Aspect-fit inside the stage with a margin on every side, so the phone
    // image never touches the panel borders (in landscape it used to sit
    // flush against the left/right border lines, which looked cramped and
    // made the corners hard to judge).
    const PREVIEW_MARGIN: i32 = 12;
    let available_width = (stage.width - PREVIEW_MARGIN * 2).max(1) as f32;
    let available_height = (stage.height - PREVIEW_MARGIN * 2).max(1) as f32;
    let fit_scale = (available_width / source_width)
        .min(available_height / source_height);
    let width = (source_width * fit_scale).round().max(1.0) as i32;
    let height = (source_height * fit_scale).round().max(1.0) as i32;

    PreviewSurfaceBounds {
        x: stage.x + (stage.width - width).max(0) / 2,
        y: stage.y + (stage.height - height).max(0) / 2,
        width: width.min(stage.width.max(1)),
        height: height.min(stage.height.max(1)),
    }
}

/// Read the real decoded frame dimensions from the status line. Before the
/// first frame arrives, use a modern iPhone portrait ratio as a placeholder.
#[cfg(windows)]
fn preview_frame_dimensions(status: &str) -> (u32, u32) {
    status
        .lines()
        .nth(2)
        .and_then(|line| line.split(" · ").next())
        .and_then(|value| value.strip_prefix("投屏："))
        .and_then(|value| value.split_once('x'))
        .and_then(|(width, height)| Some((width.trim().parse().ok()?, height.trim().parse().ok()?)))
        .filter(|(width, height)| *width > 0 && *height > 0)
        .unwrap_or((1170, 2532))
}

/// A completed CPU fallback may be shown only while its frame is still the
/// newest observed frame and its stream generation remains active.
fn fallback_result_is_eligible(
    mailbox_cleared: bool,
    newer_frame_pending: bool,
    sequence: u64,
    latest_observed_sequence: u64,
    generation_current: bool,
) -> bool {
    !mailbox_cleared
        && !newer_frame_pending
        && sequence >= latest_observed_sequence
        && generation_current
}

#[cfg(any(windows, test))]
fn preview_output_frame_count(d3d11_presented: u64, gpui_fallback_published: u64) -> u64 {
    d3d11_presented.saturating_add(gpui_fallback_published)
}

#[cfg(any(windows, test))]
fn preview_frame_rate_is_lagging(decoded_fps: f64, presented_fps: f64) -> bool {
    let gap = (decoded_fps - presented_fps).max(0.0);
    decoded_fps >= 12.0 && gap >= (decoded_fps * 0.20).max(5.0)
}

#[cfg(test)]
mod preview_lag_tests {
    use super::{preview_frame_rate_is_lagging, preview_output_frame_count};

    #[test]
    fn preview_fps_includes_native_and_gpui_fallback_outputs() {
        assert_eq!(preview_output_frame_count(120, 30), 150);
        assert_eq!(preview_output_frame_count(0, 30), 30);
        assert_eq!(preview_output_frame_count(u64::MAX, 1), u64::MAX);
    }

    #[test]
    fn ignores_idle_or_low_rate_streams() {
        assert!(!preview_frame_rate_is_lagging(0.0, 0.0));
        assert!(!preview_frame_rate_is_lagging(8.0, 0.0));
    }

    #[test]
    fn requires_both_absolute_and_relative_frame_rate_gap() {
        assert!(!preview_frame_rate_is_lagging(30.0, 25.0));
        assert!(!preview_frame_rate_is_lagging(20.0, 16.0));
        assert!(preview_frame_rate_is_lagging(30.0, 20.0));
        assert!(preview_frame_rate_is_lagging(60.0, 47.0));
    }

    #[test]
    fn does_not_flag_when_presentation_matches_or_exceeds_decode_rate() {
        assert!(!preview_frame_rate_is_lagging(30.0, 30.0));
        assert!(!preview_frame_rate_is_lagging(30.0, 35.0));
    }
}

#[cfg(test)]
mod fallback_result_tests {
    use super::fallback_result_is_eligible;

    #[test]
    fn accepts_current_or_equal_sequence_when_stream_is_active() {
        assert!(fallback_result_is_eligible(false, false, 42, 42, true));
        assert!(fallback_result_is_eligible(false, false, 43, 42, true));
    }

    #[test]
    fn rejects_result_after_mailbox_clear() {
        assert!(!fallback_result_is_eligible(true, false, 42, 42, true));
    }

    #[test]
    fn rejects_result_when_a_newer_frame_is_waiting() {
        assert!(!fallback_result_is_eligible(false, true, 42, 42, true));
    }

    #[test]
    fn rejects_older_sequence() {
        assert!(!fallback_result_is_eligible(false, false, 41, 42, true));
    }

    #[test]
    fn rejects_result_from_inactive_stream_generation() {
        assert!(!fallback_result_is_eligible(false, false, 42, 42, false));
    }
}

#[derive(Default)]
pub struct PhoneControlApp {
    airplay_status: String,
    ble_connection_status: String,
    /// Windows BLE device selected in the binding panel.
    #[cfg(windows)]
    selected_ble_device_id: Option<String>,
    show_connect_panel: bool,
    show_settings: bool,
    /// Show the compact quality picker as a right-side drawer over the mirroring workspace.
    show_quality_panel: bool,
    source_panel_collapsed: bool,
    /// Selected item in the iPhoneMirror Fluent navigation rail.
    active_navigation: u8,
    /// Selected subsection in the settings workspace.
    active_settings_section: u8,
    app_settings: crate::app_settings::AppSettings,
    /// Status and text returned by the latest local OCR operation.
    ocr_status: String,
    ocr_text: String,
    /// Wall-clock time from starting OCR to receiving its result, in milliseconds.
    ocr_elapsed_ms: Option<u128>,
    /// Brief confirmation shown beside the OCR copy action.
    ocr_copy_status: String,
    /// Show the OCR console only after the user requests text recognition.
    show_ocr_console: bool,
    show_ocr_details: bool,
    show_task_menu: bool,
    show_task_console: bool,
    task_panel: crate::automation::TaskPanelState,
    task_history: Option<crate::automation::TaskHistoryRecord>,
    task_config: crate::automation::TaskConfig,
    qishui_metrics: crate::automation::HomeMetrics,
    qishui_task: Option<Task<()>>,
    #[cfg(windows)]
    qishui_scheduler: Option<crate::automation::TaskScheduler>,
    ocr_task: Option<Task<()>>,
    /// Retains the asynchronous screenshot workflow while its save dialog is open.
    #[cfg(windows)]
    screenshot_task: Option<Task<()>>,
    #[cfg(windows)]
    pending_airplay_controller: Option<String>,
    #[cfg(windows)]
    trusted_airplay_controllers: Vec<String>,
    #[cfg(windows)]
    denied_airplay_controllers: Vec<String>,
    #[cfg(windows)]
    airplay_approval_status: String,
    #[cfg(windows)]
    preview_image: Option<Arc<Image>>,
    #[cfg(windows)]
    preview_status: String,
    /// True only after a real video frame has been successfully presented.
    /// Keeps the native child HWND hidden during idle/connecting states.
    #[cfg(windows)]
    preview_has_presented_frame: bool,
    /// Selects the physical top cutout shown in the preview frame.
    #[cfg(windows)]
    preview_uses_dynamic_island: bool,
    pipeline_status: String,
    d3d11_metrics_label: String,
    /// Persistent GPUI text field used to send ASCII keyboard input over BLE HID.
    keyboard_input: Option<Entity<InputState>>,
    external_receiver_executable: Option<Entity<InputState>>,
    external_receiver_args: Option<Entity<InputState>>,
    external_receiver_status: String,
    latest_ocr_boxes: Vec<phone_automation::OcrTextBox>,
    /// Manual BLE cursor origin; invalidated whenever the HID subscription generation changes.
    #[cfg(windows)]
    pointer_calibration: Option<rust_phone_control::input::ble::pointer::RelativePointerCalibration>,
    #[cfg(windows)]
    pointer_calibration_generation: u64,
    #[cfg(windows)]
    pointer_calibration_status: String,
    /// Latest measured preview rectangle, shared with the future native-surface host.
    #[cfg(windows)]
    preview_surface_bounds: Arc<Mutex<Option<PreviewSurfaceBounds>>>,
    /// Staged iPhoneMirror child HWND. It remains hidden and does not claim
    /// BLE input ownership until the active backend is switched deliberately.
    #[cfg(windows)]
    iphonemirror_preview_window: Arc<Mutex<Option<crate::video_renderer::IPhoneMirrorPreviewWindow>>>,
    /// iPhoneMirror Core receiver discovery and session state.
    #[cfg(windows)]
    iphonemirror_status: String,
    #[cfg(windows)]
    iphonemirror_devices: Vec<crate::airplay::iphonemirror::WirelessDevice>,
    /// Connection source shown in the projection-source panel.
    #[cfg(windows)]
    usb_source_selected: bool,
    #[cfg(windows)]
    usb_devices: Vec<crate::airplay::iphonemirror::WirelessDevice>,
    #[cfg(windows)]
    usb_refreshing: bool,
    #[cfg(windows)]
    usb_status: String,
    #[cfg(windows)]
    selected_usb_device_id: Option<String>,
    #[cfg(windows)]
    usb_refresh_task: Option<Task<()>>,
    #[cfg(windows)]
    usb_monitor_task: Option<Task<()>>,
    /// Active QuickTime USB capture, independent from the AirPlay session.
    #[cfg(windows)]
    usb_capture_active: bool,
    #[cfg(windows)]
    usb_capture_task: Option<Task<()>>,
    #[cfg(windows)]
    iphonemirror_busy: bool,
    #[cfg(windows)]
    iphonemirror_active: bool,
    /// Once the Core HWND owns BLE input, switching back requires recreating
    /// the legacy preview surface on a fresh application window.
    #[cfg(windows)]
    iphonemirror_preview_claimed: bool,
    #[cfg(windows)]
    iphonemirror_task: Option<Task<()>>,
    /// Receiver capability profile: 0=720p, 1=1080p, 2=1440p.
    #[cfg(windows)]
    mirroring_quality: u8,
    /// Expanded transport diagnostics are hidden by default.
    #[cfg(windows)]
    show_debug_details: bool,
    #[cfg(windows)]
    renderer_init_attempted: bool,
    #[cfg(windows)]
    frame_poll_task: Option<Task<()>>,
    #[cfg(windows)]
    quit_subscription: Option<Subscription>,
}

impl PhoneControlApp {
    /// Creates the application view with its persistent keyboard input state.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut app = Self::default();
        app.app_settings = crate::app_settings::AppSettings::load();
        app.task_config = crate::automation::TaskConfig::load();
        app.task_history = crate::automation::TaskHistoryStore::new()
            .latest()
            .ok()
            .flatten();
        #[cfg(windows)]
        {
            app.mirroring_quality = app.app_settings.mirroring_quality;
            app.show_debug_details = app.app_settings.show_debug_details;
            apply_mouse_orientation_settings(&app.app_settings);
            rust_phone_control::input::ble::hid_backend::set_bound_device_id(
                app.app_settings.bound_ble_device_id.clone(),
            );
            crate::airplay::set_mirroring_quality(app.mirroring_quality);
        }
        app.keyboard_input = Some(cx.new(|cx| {
            InputState::new(window, cx).placeholder("输入 ASCII 文本，按发送传到 iPhone")
        }));
        #[cfg(windows)]
        {
            app.external_receiver_executable = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("外部接收器 exe 完整路径")),
            );
            app.external_receiver_args = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("参数 JSON 数组，例如 [\"--output\", \"{rtp_url}\"]")
            }));
        }
        app
    }
}

impl Drop for PhoneControlApp {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            tracing::info!("PhoneControlApp teardown: begin");
            // Signal detached fallback workers before releasing UI-owned state.
            // Conversion already in progress is allowed to finish, but it must
            // not publish a result after application teardown has begun.
            // Drop the task explicitly so its cancellation point is visible in
            // the log. The task is cancelled before the image it may publish.
            if let Some(task) = self.frame_poll_task.take() {
                tracing::debug!("PhoneControlApp teardown: cancelling GPUI frame poll task");
                drop(task);
                tracing::debug!("PhoneControlApp teardown: GPUI frame poll task cancelled");
            } else {
                tracing::debug!("PhoneControlApp teardown: no GPUI frame poll task");
            }

            if let Some(image) = self.preview_image.take() {
                tracing::debug!("PhoneControlApp teardown: releasing preview image");
                drop(image);
                tracing::debug!("PhoneControlApp teardown: preview image released");
            } else {
                tracing::debug!("PhoneControlApp teardown: no preview image to release");
            }
            tracing::info!("PhoneControlApp teardown: complete");
        }
    }
}

impl Render for PhoneControlApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::logging::startup_checkpoint("render: entered");
        #[cfg(windows)]
        {
            let current_generation = rust_phone_control::input::ble::desktop::subscription_generation();
            let input_ready = rust_phone_control::input::ble::desktop::ensure_input_ready().is_ok();
            let calibration_is_current = self.pointer_calibration.is_some()
                && self.pointer_calibration_generation != 0
                && self.pointer_calibration_generation == current_generation
                && input_ready;
            if self.pointer_calibration.is_some() && !calibration_is_current {
                self.pointer_calibration = None;
                self.pointer_calibration_generation = 0;
                self.pointer_calibration_status = "蓝牙连接状态已变化，校准失效，请重新校准".to_owned();
                tracing::info!("BLE pointer calibration invalidated after HID connection change");
            }
        }
        #[cfg(windows)]
        if !self.renderer_init_attempted {
            self.renderer_init_attempted = true;
            match crate::video_renderer::resolve_gpui_window_hwnd(window) {
                Ok(hwnd) => {
                    tracing::info!(
                        hwnd = format!("{hwnd:#x}"),
                        "GPUI native HWND resolved for iPhoneMirror preview"
                    );
                    // iPhoneMirror Core owns decoding and the native D3D11 swap
                    // chain. Do not create a second legacy video renderer here.
                    if let Ok(mut preview) = self.iphonemirror_preview_window.lock() {
                        if preview.is_none() {
                            match crate::video_renderer::IPhoneMirrorPreviewWindow::new_unsubclassed(hwnd) {
                                Ok(window) => {
                                    *preview = Some(window);
                                    tracing::info!("Staged hidden iPhoneMirror preview child HWND");
                                }
                                Err(error) => tracing::warn!(
                                    error = %format!("{error:#}"),
                                    "Could not stage iPhoneMirror native preview child"
                                ),
                            }
                        }
                    }
                }
                Err(error) => tracing::warn!(
                    error = %format!("{error:#}"),
                    "Could not resolve the GPUI HWND for iPhoneMirror preview"
                ),
            }
        }
        #[cfg(windows)]
        crate::logging::startup_checkpoint("render: before quit subscription");
        #[cfg(windows)]
        if self.quit_subscription.is_none() {
            tracing::debug!(
                "Registering GPUI application-quit cleanup for AirPlay preview resources"
            );
            self.quit_subscription = Some(cx.on_app_quit(|this, _cx| {
                tracing::info!("GPUI application-quit cleanup: begin");
                // Stop all GPUI-side users of the native VideoView before
                // dropping it. The poll task can still call set_bounds while
                // it owns the shared view slot, so cancel it before teardown.
                if let Some(task) = this.frame_poll_task.take() {
                    tracing::debug!("GPUI application-quit cleanup: cancelling frame poll task");
                    drop(task);
                    tracing::debug!("GPUI application-quit cleanup: frame poll task cancelled");
                }

                if let Some(task) = this.iphonemirror_task.take() {
                    tracing::debug!("GPUI application-quit cleanup: cancelling iPhoneMirror task");
                    drop(task);
                }
                if let Some(task) = this.usb_capture_task.take() {
                    tracing::debug!("GPUI application-quit cleanup: cancelling USB capture task");
                    drop(task);
                }
                if this.usb_capture_active {
                    if let Err(error) = crate::airplay::stop_iphonemirror_usb_capture() {
                        tracing::warn!(error = %format!("{error:#}"), "Could not stop USB capture during application quit");
                    }
                    this.usb_capture_active = false;
                }
                let _ = crate::airplay::stop();
                // Destroy the staged Core child on the GPUI/UI thread, after
                // stopping the receiver and before the parent window is cleared.
                if let Ok(mut preview) = this.iphonemirror_preview_window.lock() {
                    preview.take();
                }

                // GPUI invokes quit observers before clearing its window map,
                if !crate::video_renderer::destroy_native_video_surface() {
                    tracing::error!(
                        "Native preview child could not be destroyed during application quit"
                    );
                }
                // but awaits their returned futures only after the windows have
                // been cleared. Release window-backed preview resources now,
                // synchronously in the observer, rather than in the future.
                if let Some(image) = this.preview_image.take() {
                    tracing::debug!("GPUI application-quit cleanup: releasing preview image");
                    drop(image);
                    tracing::debug!("GPUI application-quit cleanup: preview image released");
                }

                tracing::info!("GPUI application-quit cleanup: complete");
                async {}
            }));
            crate::logging::startup_checkpoint("render: quit subscription registered");
        }
        #[cfg(windows)]
        crate::logging::startup_checkpoint("render: after quit subscription");

        #[cfg(windows)]
        if self.frame_poll_task.is_none() {
            tracing::debug!("Starting iPhoneMirror and BLE status poll task");
            self.frame_poll_task = Some(cx.spawn(async move |this, cx| {
                let mut device_refresh_ticks = 0u8;
                loop {
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    device_refresh_ticks = device_refresh_ticks.wrapping_add(1);
                    if device_refresh_ticks >= 4 {
                        device_refresh_ticks = 0;

                        // Wireless discovery is valid only after the AirPlay receiver
                        // has completed startup. The Core runtime may already be loaded
                        // for USB capture while its WirelessHost is intentionally stopped.
                        let airplay_receiver_ready = this.update(cx, |app, _cx| {
                            !app.usb_source_selected
                                && (app.airplay_status.contains("运行中")
                                    || app.iphonemirror_active)
                        }).unwrap_or(false);

                        if !airplay_receiver_ready {
                            continue;
                        }

                        let devices = cx.background_executor().spawn(async move {
                            crate::airplay::iphonemirror_wireless_devices()
                        }).await;
                        if let Ok(devices) = devices {
                            let _ = this.update(cx, |app, cx| {
                                if !app.iphonemirror_active
                                    && !app.iphonemirror_busy
                                {
                                    app.iphonemirror_devices = devices.clone();
                                }

                                // The iPhone has already selected this AirPlay receiver.
                                // Start the Core mirroring session automatically; no second
                                // "Connect iPhone" click should be required on the desktop.
                                let connected = devices.iter().find(|device| {
                                    let status = device.status.to_ascii_lowercase();
                                    status.contains("connected via")
                                        || status == "connected"
                                        || device.status.contains("已连接")
                                }).cloned();

                                if !app.iphonemirror_active && !app.iphonemirror_busy {
                                    if let Some(device) = connected {
                                        let hwnd = app.iphonemirror_preview_window.lock().ok()
                                            .and_then(|slot| slot.as_ref().map(|preview| preview.hwnd() as usize))
                                            .filter(|hwnd| *hwnd != 0);
                                        if let Some(hwnd) = hwnd {
                                            app.iphonemirror_busy = true;
                                            app.iphonemirror_status = format!("检测到 {} 已连接，正在自动启动镜像…", device.name);
                                            let device_id = device.id.clone();
                                            let device_name = if device.name.is_empty() { "iPhone".to_owned() } else { device.name.clone() };
                                            let product_type = if device.product_type.is_empty() {
                                                "型号：暂不可获取".to_owned()
                                            } else {
                                                format!("型号：{}", iphone_model_name(&device.product_type))
                                            };
                                            let os_version = if device.os_version.is_empty() {
                                                "iOS：暂不可获取".to_owned()
                                            } else {
                                                format!("iOS：{}", device.os_version)
                                            };
                                            let connection_type = if device.connection_type.is_empty() {
                                                "连接方式：AirPlay".to_owned()
                                            } else {
                                                format!("连接方式：{}", device.connection_type)
                                            };
                                            let device_status = format!("状态：{}", device.status);
                                            let task = cx.spawn(async move |this, cx| {
                                                let result = cx.background_executor().spawn(async move {
                                                    crate::airplay::select_iphonemirror_device(&device_id)?;
                                                    if let Err(error) = crate::airplay::attach_iphonemirror_preview(hwnd as *mut std::ffi::c_void) {
                                                        let _ = crate::airplay::stop_iphonemirror_session();
                                                        return Err(error);
                                                    }
                                                    Ok::<(), anyhow::Error>(())
                                                }).await;
                                                let session_started = result.is_ok();
                                                let activation_succeeded = this.update(cx, |app, cx| {
                                                    app.iphonemirror_busy = false;
                                                    let activated = match result {
                                                        Ok(()) => {
                                                            let activated = app.iphonemirror_preview_window.lock().ok()
                                                                .and_then(|slot| slot.as_ref().map(|preview| preview.activate_input()));
                                                            match activated {
                                                                Some(Ok(())) => {
                                                                    app.iphonemirror_preview_claimed = true;
                                                                    app.iphonemirror_active = true;
                                                                    // A new AirPlay session starts a fresh binding choice.
                                                                    // Do not keep a stale manual selection from the previous phone.
                                                                    app.selected_ble_device_id = None;
                                                                    app.preview_has_presented_frame = false;
                                                                    app.preview_status = "iPhoneMirror 等待视频帧".to_owned();
                                                                    app.iphonemirror_status = format!("{device_name} 已自动连接，正在等待视频帧");
                                                                    true
                                                                }
                                                                Some(Err(error)) => {
                                                                    app.iphonemirror_preview_claimed = false;
                                                                    app.iphonemirror_active = false;
                                                                    app.iphonemirror_status = format!("预览输入切换失败：{error:#}");
                                                                    false
                                                                }
                                                                None => {
                                                                    app.iphonemirror_preview_claimed = false;
                                                                    app.iphonemirror_active = false;
                                                                    app.iphonemirror_status = "预览窗口不可用".to_owned();
                                                                    false
                                                                }
                                                            }
                                                        }
                                                        Err(error) => {
                                                            app.iphonemirror_preview_claimed = false;
                                                            app.iphonemirror_active = false;
                                                            app.iphonemirror_status = format!("自动连接失败：{error:#}");
                                                            tracing::error!(error = %error, "Automatic iPhoneMirror session start failed");
                                                            false
                                                        }
                                                    };
                                                    cx.notify();
                                                    activated
                                                }).unwrap_or(false);

                                                // A session is not usable until the preview input subclass
                                                // has been activated. Do not leave a hidden session attached
                                                // to the HWND when that final hand-off fails.
                                                if session_started && !activation_succeeded {
                                                    let cleanup = cx.background_executor().spawn(async move {
                                                        crate::airplay::stop_iphonemirror_session()
                                                    }).await;
                                                    if let Err(error) = cleanup {
                                                        tracing::error!(
                                                            error = %format!("{error:#}"),
                                                            "Could not stop iPhoneMirror session after preview input activation failed"
                                                        );
                                                    }
                                                }

                                                if session_started && activation_succeeded {
                                                    let mut consecutive_status_errors = 0u8;
                                                    let mut last_video_frames = 0u64;
                                                    loop {
                                                        cx.background_executor().timer(Duration::from_millis(500)).await;
                                                        let status = cx.background_executor().spawn(async move {
                                                            crate::airplay::iphonemirror_session_status()
                                                        }).await;
                                                        let status = match status {
                                                            Ok(status) => {
                                                                consecutive_status_errors = 0;
                                                                if status.video_frames > last_video_frames {
                                                                    last_video_frames = status.video_frames;
                                                                }

                                                                // A stalled frame counter is a preview/decoder symptom, not
                                                                // proof that the AirPlay transport is disconnected. OCR and
                                                                // screenshot work can temporarily delay frame publication.
                                                                // Only a terminal state reported by iPhoneMirror Core may
                                                                // retire the session; never stop a live session from this watchdog.
                                                                if status.is_terminal() {
                                                                    let reason = format!("iPhoneMirror 会话{}", status.state_label());
                                                                    tracing::warn!(
                                                                        state = status.state,
                                                                        state_label = status.state_label(),
                                                                        video_frames = status.video_frames,
                                                                        %reason,
                                                                        "iPhoneMirror session is no longer making progress; recovering"
                                                                    );

                                                                    let cleanup = cx.background_executor().spawn(async move {
                                                                        crate::airplay::stop_iphonemirror_session()
                                                                    }).await;
                                                                    if let Err(error) = cleanup {
                                                                        tracing::error!(
                                                                            error = %format!("{error:#}"),
                                                                            "Could not clean up stalled iPhoneMirror session"
                                                                        );
                                                                    }
                                                                    let input_cleanup = cx.background_executor().spawn(async move {
                                                                        rust_phone_control::input::ble::desktop::invalidate_pending_inputs_and_release_all()
                                                                    }).await;
                                                                    if let Err(error) = input_cleanup {
                                                                        tracing::warn!(
                                                                            error = %format!("{error:#}"),
                                                                            "Could not release held BLE input after AirPlay session loss"
                                                                        );
                                                                    }
                                                                    let _ = this.update(cx, |app, cx| {
                                                                        app.iphonemirror_active = false;
                                                                        app.iphonemirror_busy = false;
                                                                        app.iphonemirror_preview_claimed = false;
                                                                        app.preview_has_presented_frame = false;
                                                                        app.preview_status = "iPhoneMirror 连接中断".to_owned();
                                                                        app.iphonemirror_status = format!("{reason}，正在等待 iPhone 重新连接");
                                                                        cx.notify();
                                                                    });
                                                                    break;
                                                                }
                                                                status
                                                            }
                                                            Err(error) => {
                                                                consecutive_status_errors = consecutive_status_errors.saturating_add(1);
                                                                tracing::warn!(
                                                                    consecutive_status_errors,
                                                                    error = %format!("{error:#}"),
                                                                    "iPhoneMirror session status poll failed"
                                                                );
                                                                if consecutive_status_errors == 8 {
                                                                    // IPC failures do not establish that the AirPlay session
                                                                    // has ended. Keep the native session and retry; Core's
                                                                    // terminal state is the sole teardown signal.
                                                                    tracing::warn!(
                                                                        device_name,
                                                                        consecutive_status_errors,
                                                                        "iPhoneMirror status IPC is temporarily unavailable; keeping session alive"
                                                                    );
                                                                }
                                                                continue;
                                                            }
                                                        };
                                                        let _ = this.update(cx, |app, cx| {
                                                            if app.iphonemirror_active {
                                                                app.preview_status = if status.video_frames > 0 {
                                                                    "iPhoneMirror 原生预览".to_owned()
                                                                } else {
                                                                    "iPhoneMirror 等待视频帧".to_owned()
                                                                };
                                                                app.iphonemirror_status = format!(
                                                                    "{}\n{} · {} · {} · {}\n投屏：{}x{} · {:.1} FPS · {:.1} ms · 视频帧 {} · 音频包 {} · {} Hz · {} 声道",
                                                                    device_name, product_type, os_version, connection_type, device_status,
                                                                    status.width, status.height, status.fps, status.latency_ms,
                                                                    status.video_frames, status.audio_packets, status.audio_sample_rate, status.audio_channels
                                                                );
                                                                cx.notify();
                                                            }
                                                        });
                                                    }
                                                }
                                            });
                                            app.iphonemirror_task = Some(task);
                                        }
                                    }
                                }
                                cx.notify();
                            });
                        }
                    }
                    let ble_state = rust_phone_control::input::ble::desktop::connection_state();
                    let ble_label = match ble_state {
                        rust_phone_control::input::ble::BleConnectionState::Disconnected => "未订阅 HID 报告",
                        rust_phone_control::input::ble::BleConnectionState::PartiallySubscribed => "部分 HID 报告已订阅",
                        rust_phone_control::input::ble::BleConnectionState::Suspended => "HID 输入已暂停",
                        rust_phone_control::input::ble::BleConnectionState::Ready => "HID 鼠标和键盘输入就绪",
                    };
                    let connected_name = rust_phone_control::input::ble::desktop::connected_device_name();
                    let ble_status = if ble_state == rust_phone_control::input::ble::BleConnectionState::Ready {
                        if rust_phone_control::input::ble::desktop::active_device_is_bound() {
                            match connected_name {
                                Some(name) => format!("蓝牙已绑定：{name} · {ble_label}"),
                                None => format!("蓝牙已绑定 · {ble_label}"),
                            }
                        } else {
                            match connected_name {
                                Some(name) => format!("检测到 iPhone：{name} · 等待确认绑定"),
                                None => format!("检测到 HID 设备 · 等待确认绑定"),
                            }
                        }
                    } else {
                        format!("{} · {}", rust_phone_control::input::ble::desktop::lifecycle_status(), ble_label)
                    };
                    let updated = this.update(cx, |app, cx| {
                        if app.ble_connection_status != ble_status {
                            app.ble_connection_status = ble_status;
                            cx.notify();
                        }
                    });
                    if updated.is_err() {
                        tracing::debug!("Stopping BLE status poll because the app entity is unavailable");
                        break;
                    }
                }
            }));
            crate::logging::startup_checkpoint("render: iPhoneMirror status poll spawned");
        }


        // Build each major region in its own function. Keeping the opaque GPUI
        // element types shallow avoids a single enormous nested builder tree.
        let header = render_header(self, cx);
        crate::logging::startup_checkpoint("render: header built");
        // Keep the handset preview at one consistent default size for every iPhone model.
        let workspace = render_workspace(self, cx);
        crate::logging::startup_checkpoint("render: workspace built");
        let body = div()
            .flex()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .child(render_navigation_rail(self, cx))
            .child(workspace);
        // Keep the entire GPUI client area on the same opaque white surface.
        // A padded gray card creates a second visible edge inside the native
        // window and cannot mask the Win32/DWM frame or native preview HWND.
        let mut root = div()
            .flex()
            .size_full()
            .bg(gpui_kit::rgb(0xFFFFFF))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .size_full()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .rounded(px(12.))
                    .overflow_hidden()
                    .bg(gpui_kit::rgb(0xFFFFFF))
                    .text_color(cx.theme().foreground)
                    .child(header)
                    .child(body),
            );
        crate::logging::startup_checkpoint("render: element tree built");
        root
    }
}

fn fluent_icon(data: &'static [u8]) -> Icon {
    Icon::default().data(data)
}

/// Compact Fluent navigation rail matching iPhoneMirror's NavigationView.
/// Each icon is the exact upstream Fluent System Icon artwork, not an emoji
/// or a substitute glyph.
fn render_navigation_rail(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> impl IntoElement {
    let nav_button = |id: &'static str, icon: Icon, tooltip: &'static str, selected: bool| {
        let button = Button::new(id).icon(icon).tooltip(tooltip).compact();
        if selected { button.secondary() } else { button.ghost() }
    };

    div()
        .flex()
        .flex_col()
        .items_center()
        .w(px(54.))
        .h_full()
        .gap_3()
        .p_2()
        .bg(gpui_kit::rgb(0xF7F8FA))
        .child(
            nav_button(
                "nav-mirroring",
                fluent_icon(include_bytes!("../../assets/fluent/phone-desktop-24-regular.svg")),
                "投屏",
                true,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 0;
                this.show_settings = false;
                this.show_quality_panel = false;
                this.show_connect_panel = false;
                cx.notify();
            })),
        )
}

fn airplay_connection_indicator(app: &PhoneControlApp) -> (&'static str, u32) {
    // Receiver lifecycle states such as "waiting for iPhone" or "waiting for
    // video configuration" are not proof of a working mirror session. Only
    // report connected after a real preview frame has been presented.
    if app.preview_status.contains("镜像已断开") {
        ("已断开", 0xEAB308)
    } else if app.preview_status.starts_with("D3D11 原生预览")
        || app.preview_status.starts_with("GPUI 图像回退（D3D11 不可用）")
        || app.preview_status.starts_with("iPhoneMirror 原生预览")
    {
        ("连接成功", 0x22C55E)
    } else if app.preview_status.contains("失败") {
        ("连接失败", 0xEF4444)
    } else {
        ("等待投屏", 0x9CA3AF)
    }
}

fn render_header(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    let (connection_label, connection_color) = airplay_connection_indicator(app);
    div()
        .flex()
        .items_center()
        .justify_between()
        .h(px(68.))
        .px_4()
        .gap_3()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_b_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    gpui::img(std::sync::Arc::new(gpui::Image::from_bytes(
                        gpui::ImageFormat::Png,
                        include_bytes!("../../assets/mirrordesk-logo-v4-256.png").to_vec(),
                    )))
                    .w(px(36.))
                    .h(px(36.))
                    .rounded(px(8.)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0()
                        .child(div().text_color(gpui_kit::rgb(0x111827)).text_size(px(16.)).font_weight(gpui::FontWeight::SEMIBOLD).child(Label::new("投屏 MirrorDesk")))
                        .child(div().text_color(gpui_kit::rgb(0x6B7280)).text_size(px(11.)).child(Label::new("无线设备连接与屏幕镜像"))),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .rounded(px(16.))
                .bg(gpui_kit::rgb(0xFFFBEB))
                .border_1()
                .border_color(gpui_kit::rgb(0xFDE68A))
                .child(
                    div()
                        .w(px(8.))
                        .h(px(8.))
                        .bg(gpui_kit::rgb(connection_color)),
                )
                .child(Label::new(connection_label)),
        )
        .child(div().flex_1())
        .child(
            {
                let receiver_running = app.airplay_status.contains("运行中")
                    || app.iphonemirror_active
                    || app.usb_capture_active
                    || app.iphonemirror_busy;
                let button_label = if app.iphonemirror_busy {
                    "连接中…"
                } else if receiver_running {
                    "停止投屏"
                } else if app.usb_source_selected {
                    "开始 USB 投屏"
                } else {
                    "开始投屏"
                };
                let button_icon = if receiver_running {
                    fluent_icon(include_bytes!("../../assets/fluent/dismiss-20-regular.svg"))
                } else {
                    fluent_icon(include_bytes!("../../assets/fluent/video-recording-20-regular.svg"))
                };
                let button = Button::new("airplay-toggle-header")
                    ;
                let button = if receiver_running {
                    button.danger()
                } else {
                    button.primary()
                };
                button
                    .icon(button_icon)
                    .label(button_label)
                    .disabled(app.iphonemirror_busy
                        || (app.usb_source_selected
                            && !app.usb_capture_active
                            && app.selected_usb_device_id.is_none()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        tracing::info!(
                            busy = this.iphonemirror_busy,
                            active = this.iphonemirror_active,
                            airplay_status = %this.airplay_status,
                            "AirPlay header toggle button click received"
                        );
                        if this.iphonemirror_busy {
                            tracing::warn!("Ignoring projection toggle click because startup is already busy");
                            return;
                        }
                        let receiver_running = this.airplay_status.contains("运行中")
                            || this.iphonemirror_active
                            || this.usb_capture_active
                            || this.iphonemirror_busy;
                        if this.usb_source_selected {
                            if this.usb_capture_active {
                                tracing::warn!("User requested USB capture stop from projection toggle");
                                if let Some(task) = this.usb_capture_task.take() {
                                    drop(task);
                                }
                                this.usb_capture_active = false;
                                this.usb_status = "正在停止 USB 视频采集…".to_owned();
                                let _ = cx.spawn(async move |_this, cx| {
                                    let result = cx.background_executor().spawn(async move {
                                        crate::airplay::stop_iphonemirror_usb_capture()
                                    }).await;
                                    if let Err(error) = result {
                                        tracing::warn!(error = %format!("{error:#}"), "Could not stop iPhoneMirror USB capture");
                                    }
                                });
                                cx.notify();
                                return;
                            }

                            if receiver_running || this.iphonemirror_busy {
                                return;
                            }
                            let Some(device_id) = this.selected_usb_device_id.clone() else {
                                this.usb_status = "请先选择一台 USB iPhone。".to_owned();
                                cx.notify();
                                return;
                            };
                            let Some(device) = this.usb_devices.iter().find(|device| device.id == device_id).cloned() else {
                                this.usb_status = "所选 USB 设备已断开，请等待扫描后重新选择。".to_owned();
                                cx.notify();
                                return;
                            };
                            let device_name = if device.name.trim().is_empty() {
                                "iPhone".to_owned()
                            } else {
                                device.name.clone()
                            };
                            this.iphonemirror_busy = true;
                            this.usb_status = format!("正在启动 {device_name} 的 USB 视频采集…");
                            cx.notify();
                            let task = cx.spawn(async move |this, cx| {
                                tracing::info!(device_id = %device_id, "USB capture supervisor task started");
                                let started = cx.background_executor().spawn(async move {
                                    crate::airplay::start_iphonemirror_usb_capture(&device_id)
                                }).await;
                                match started {
                                    Ok(()) => {
                                        tracing::info!("USB capture start returned successfully; activating supervisor");
                                        let accepted = match this.update(cx, |app, cx| {
                                            app.iphonemirror_busy = false;
                                            app.usb_capture_active = true;
                                            app.usb_status = format!("{device_name} USB 采集已启动，正在等待视频帧…");
                                            app.preview_status = "USB 视频采集已启动，等待接入预览".to_owned();
                                            app.preview_has_presented_frame = false;
                                            cx.notify();
                                        }) {
                                            Ok(()) => true,
                                            Err(error) => {
                                                tracing::error!(error = %error, "USB capture supervisor could not update the application entity");
                                                false
                                            }
                                        };
                                        if !accepted {
                                            tracing::error!("Stopping USB capture because the application entity is no longer available");
                                            let _ = cx.background_executor().spawn(async move {
                                                crate::airplay::stop_iphonemirror_usb_capture()
                                            }).await;
                                            return;
                                        }
                                        let mut consecutive_errors = 0u8;
                                        tracing::info!("USB capture supervisor entering status polling loop");
                                        loop {
                                            cx.background_executor().timer(Duration::from_millis(500)).await;
                                            tracing::debug!("USB capture supervisor polling native status");
                                            let status = cx.background_executor().spawn(async move {
                                                crate::airplay::iphonemirror_usb_capture_status()
                                            }).await;
                                            match status {
                                                Ok(status) => {
                                                    consecutive_errors = 0;
                                                    let message = format!(
                                                        "{} · {} · USB {}x{} · {:.1} FPS · {:.1} ms · 视频帧 {} · 音频包 {}",
                                                        device_name, status.state_label(), status.width, status.height,
                                                        status.fps, status.latency_ms,
                                                        status.video_frames, status.audio_packets
                                                    );
                                                    let terminal = status.is_terminal();
                                                    tracing::info!(
                                                        state = status.state,
                                                        state_label = status.state_label(),
                                                        width = status.width,
                                                        height = status.height,
                                                        fps = status.fps,
                                                        latency_ms = status.latency_ms,
                                                        video_frames = status.video_frames,
                                                        audio_packets = status.audio_packets,
                                                        native_message = %status.message,
                                                        terminal,
                                                        "iPhoneMirror USB capture status"
                                                    );
                                                    let _ = this.update(cx, |app, cx| {
                                                        if app.usb_capture_active {
                                                            app.usb_status = message;
                                                            app.preview_status = if status.video_frames > 0 {
                                                                format!("USB 已收到 {} 帧，等待中央预览渲染接入", status.video_frames)
                                                            } else {
                                                                "USB 已连接，等待第一帧视频".to_owned()
                                                            };
                                                            cx.notify();
                                                        }
                                                    });
                                                    if terminal {
                                                        let reason = if status.message.trim().is_empty() {
                                                            format!("USB 采集{}", status.state_label())
                                                        } else {
                                                            format!("USB 采集{}：{}", status.state_label(), status.message.trim())
                                                        };
                                                        tracing::error!(
                                                            state = status.state,
                                                            native_message = %status.message,
                                                            video_frames = status.video_frames,
                                                            "iPhoneMirror USB capture entered terminal state"
                                                        );
                                                        let _ = cx.background_executor().spawn(async move {
                                                            crate::airplay::stop_iphonemirror_usb_capture()
                                                        }).await;
                                                        let _ = this.update(cx, |app, cx| {
                                                            app.usb_capture_active = false;
                                                            app.usb_status = format!("{reason}，请检查数据线、信任状态和驱动。");
                                                            app.preview_has_presented_frame = false;
                                                            cx.notify();
                                                        });
                                                        break;
                                                    }
                                                }
                                                Err(error) => {
                                                    consecutive_errors = consecutive_errors.saturating_add(1);
                                                    tracing::warn!(
                                                        consecutive_errors,
                                                        error = %format!("{error:#}"),
                                                        "iPhoneMirror USB capture status poll failed"
                                                    );
                                                    if consecutive_errors >= 8 {
                                                        let _ = this.update(cx, |app, cx| {
                                                            app.usb_status = format!("USB 状态读取暂时失败：{error:#}");
                                                            cx.notify();
                                                        });
                                                        consecutive_errors = 0;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        let message = format!("{error:#}");
                                        let _ = this.update(cx, |app, cx| {
                                            app.iphonemirror_busy = false;
                                            app.usb_capture_active = false;
                                            app.usb_status = format!("USB 投屏启动失败：{message}");
                                            tracing::error!(error = %message, "Could not start iPhoneMirror USB capture");
                                            cx.notify();
                                        });
                                    }
                                }
                            });
                            this.usb_capture_task = Some(task);
                            return;
                        }
                        if receiver_running {
                            this.airplay_status = stop_airplay_status();
                            reset_iphonemirror_ui_state(this);
                            cx.notify();
                            return;
                        }

                        // Do not initialize the native iPhoneMirror runtime on the GPUI
                        // event thread. Mark the button busy immediately, then start the
                        // receiver on the background executor so the UI stays responsive.
                        this.iphonemirror_busy = true;
                        this.airplay_status = "正在启动 iPhoneMirror 接收服务…".to_owned();
                        this.iphonemirror_status = "正在启动 iPhoneMirror 接收服务…".to_owned();
                        this.iphonemirror_devices.clear();
                        cx.notify();

                        let task = cx.spawn(async move |this, cx| {
                            let result = cx.background_executor().spawn(async move {
                                crate::airplay::start()?;
                                crate::airplay::iphonemirror_wireless_devices()
                            }).await;
                            let _ = this.update(cx, |app, cx| {
                                app.iphonemirror_busy = false;
                                match result {
                                    Ok(devices) => {
                                        app.airplay_status = "iPhoneMirror 接收服务运行中".to_owned();
                                        app.iphonemirror_status = format!(
                                            "iPhoneMirror 接收服务运行中，发现 {} 台设备；请在 iPhone 控制中心打开屏幕镜像",
                                            devices.len()
                                        );
                                        app.iphonemirror_devices = devices;
                                        tracing::info!("AirPlay receiver startup completed from background task");
                                    }
                                    Err(error) => {
                                        let message = format!("{error:#}");
                                        app.airplay_status = format!("启动失败：{message}");
                                        app.iphonemirror_status = format!("接收服务启动失败：{message}");
                                        tracing::error!(error = %message, "Background AirPlay receiver startup failed");
                                    }
                                }
                                cx.notify();
                            });
                        });
                        this.iphonemirror_task = Some(task);
                    }))
            }
        )
}

#[cfg(windows)]
fn render_iphonemirror_controls(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> impl IntoElement {
    let device = app.iphonemirror_devices.iter()
        .find(|device| {
            let status = device.status.to_ascii_lowercase();
            status.contains("connected") || device.status.contains("已连接")
        })
        .or_else(|| app.iphonemirror_devices.first());

    let device_name = device
        .map(|device| if device.name.trim().is_empty() { "iPhone" } else { device.name.as_str() })
        .unwrap_or("iPhone");
    let product = device.map(|device| iphone_model_name(&device.product_type))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "型号暂不可获取".to_owned());
    let os_version = device.map(|device| device.os_version.as_str())
        .filter(|value| !value.is_empty())
        .map(|value| format!("iOS {value}"))
        .unwrap_or_else(|| "iOS 版本暂不可获取".to_owned());
    let device_detail = format!("{product} · {os_version}");

    let metric_line = app.iphonemirror_status.lines().nth(2).unwrap_or("");
    let parts: Vec<&str> = metric_line.split(" · ").collect();
    let resolution = parts.first()
        .and_then(|value| value.strip_prefix("投屏："))
        .unwrap_or("—");
    let fps = parts.get(1).copied().unwrap_or("— FPS");
    let latency = parts.get(2).copied().unwrap_or("— ms");
    let video_frames = parts.iter()
        .find_map(|value| value.strip_prefix("视频帧 "))
        .unwrap_or("0");
    let audio_packets = parts.iter()
        .find_map(|value| value.strip_prefix("音频包 "))
        .unwrap_or("0");
    let sample_rate = parts.iter()
        .find(|value| value.ends_with(" Hz"))
        .copied()
        .unwrap_or("— Hz");
    let channels = parts.iter()
        .find(|value| value.ends_with(" 声道"))
        .copied()
        .unwrap_or("— 声道");

    let connected = app.iphonemirror_active;
    let detail_row = |label: &'static str, value: String| {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(div().text_color(gpui_kit::rgb(0x6B7280)).child(Label::new(label)))
            .child(div().text_color(gpui_kit::rgb(0x111827)).child(Label::new(value)))
    };

    let airplay_controls = div()
        .flex()
        .flex_col()
        .w_full()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(gpui_kit::rgb(0xFFFFFF))
                .border_1()
                .border_color(gpui_kit::rgb(0xE2E8F0))
                .rounded(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(fluent_icon(include_bytes!("../../assets/fluent/phone-desktop-24-regular.svg")) )
                                .child(div().text_color(gpui_kit::rgb(0x111827)).child(Label::new(device_name.to_owned()))),
                        )
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .bg(gpui_kit::rgb(if connected { 0xDCFCE7 } else { 0xF3F4F6 }))
                                .child(div().text_color(gpui_kit::rgb(if connected { 0x15803D } else { 0x6B7280 }))
                                    .child(Label::new(if connected { "● AirPlay" } else { "○ AirPlay" }))),
                        ),
                )
                .child(div().text_color(gpui_kit::rgb(0x4B5563)).text_size(px(12.)).child(Label::new(device_detail))),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(gpui_kit::rgb(0xFFFFFF))
                .border_1()
                .border_color(gpui_kit::rgb(0xE2E8F0))
                .rounded(px(8.))
                .child(detail_row(
                    "连接状态",
                    if connected { "已连接".to_owned() } else { "等待连接".to_owned() },
                ))
                .child(detail_row(
                    "画面规格",
                    if resolution == "—" { "—".to_owned() } else { format!("{resolution} · {fps}") },
                ))
                .child(detail_row("传输延迟", latency.to_owned()))
                .child(detail_row(
                    "音频采样",
                    if sample_rate == "— Hz" { "等待音频数据".to_owned() } else { format!("{sample_rate} · {channels}") },
                ))
                .child(div().w_full().h(px(1.)).bg(gpui_kit::rgb(0xE5E7EB)))
                .child(
                    div().text_color(gpui_kit::rgb(0x9CA3AF))
                        .child(div().text_size(px(11.)).child(Label::new(format!("数据统计: 视频帧 {video_frames} · 音频包 {audio_packets}")))),
                ),
        );

    let source_switch = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::rgb(0xE2E8F0))
        .rounded(px(8.))
        .child(Label::new("连接方式"))
        .child(
            div()
                .flex()
                .gap_2()
                .child({
                    let button = Button::new("projection-source-airplay").label("AirPlay");
                    let button = if app.usb_source_selected { button.ghost() } else { button.primary() };
                    button
                        .disabled(app.iphonemirror_active || app.iphonemirror_busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.usb_source_selected = false;
                            // Stop periodic USB discovery when leaving the USB source.
                            this.usb_monitor_task.take();
                            this.usb_refreshing = false;
                            cx.notify();
                        }))
                })
                .child({
                    let button = Button::new("projection-source-usb").label("USB 有线");
                    let button = if app.usb_source_selected { button.primary() } else { button.ghost() };
                    button
                        .disabled(app.iphonemirror_active || app.iphonemirror_busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.usb_source_selected = true;
                            this.usb_status = "正在初始化 USB 设备管理并自动扫描…".to_owned();
                            if this.usb_monitor_task.is_none() {
                                this.usb_refreshing = true;
                                let task = cx.spawn(async move |this, cx| {
                                    loop {
                                        let result = cx.background_executor().spawn(async move {
                                            crate::airplay::iphonemirror_usb_devices()
                                        }).await;
                                        let _ = this.update(cx, |app, cx| {
                                            app.usb_refreshing = false;
                                            match result {
                                                Ok(devices) => {
                                                    let count = devices.len();
                                                    if app.selected_usb_device_id.as_ref().is_some_and(|id| {
                                                        !devices.iter().any(|device| &device.id == id)
                                                    }) {
                                                        app.selected_usb_device_id = None;
                                                    }
                                                    if app.selected_usb_device_id.is_none() {
                                                        app.selected_usb_device_id =
                                                            devices.first().map(|device| device.id.clone());
                                                    }
                                                    app.usb_devices = devices;
                                                    app.usb_status = if count == 0 {
                                                        "USB 已就绪，暂未发现 iPhone。连接数据线、解锁手机并信任此电脑；程序会继续自动扫描。".to_owned()
                                                    } else {
                                                        format!("已发现 {count} 台 USB iPhone，设备插拔会自动更新。")
                                                    };
                                                    tracing::info!(
                                                        device_count = count,
                                                        "Automatic iPhoneMirror USB device scan completed"
                                                    );
                                                }
                                                Err(error) => {
                                                    app.usb_status = format!("USB 设备扫描失败：{error:#}");
                                                    tracing::warn!(
                                                        error = %format!("{error:#}"),
                                                        "Automatic iPhoneMirror USB device scan failed"
                                                    );
                                                }
                                            }
                                            cx.notify();
                                        });
                                        cx.background_executor().timer(Duration::from_secs(3)).await;
                                    }
                                });
                                this.usb_monitor_task = Some(task);
                            }
                            cx.notify();
                        }))
                }),
        );

    let mut usb_panel = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::rgb(0xE2E8F0))
        .rounded(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(Label::new("USB 设备"))
                .child(
                    Button::new("refresh-usb-devices")
                        .label(if app.usb_refreshing { "扫描中…" } else { "自动扫描中 · 3 秒刷新" })
                        .ghost()
                        .disabled(true),
                ),
        )
        .child(Label::new(app.usb_status.clone()));

    for (index, device) in app.usb_devices.iter().enumerate() {
        let device_id = device.id.clone();
        let is_selected = app.selected_usb_device_id.as_deref() == Some(device.id.as_str());
        let name = if device.name.trim().is_empty() { "iPhone".to_owned() } else { device.name.clone() };
        let model = if device.product_type.trim().is_empty() {
            "型号暂不可获取".to_owned()
        } else {
            iphone_model_name(&device.product_type)
        };
        let identity = device.id.clone();
        usb_panel = usb_panel.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .bg(gpui_kit::rgb(if is_selected { 0xEFF6FF } else { 0xF8FAFC }))
                .border_1()
                .border_color(gpui_kit::rgb(if is_selected { 0x93C5FD } else { 0xE2E8F0 }))
                .rounded(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(Label::new(format!("{name} · {model}")))
                        .child(
                            Button::new(format!("select-usb-device-{index}"))
                                .label(if is_selected { "当前选择" } else { "选择设备" })
                                .ghost()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.iphonemirror_active && !this.iphonemirror_busy {
                                        this.selected_usb_device_id = Some(device_id.clone());
                                        this.usb_status = format!("已选择 USB 设备：{name}");
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .child(Label::new(format!("设备标识：{identity}")))
                .child(Label::new(format!("连接状态：{}", device.status))),
        );
    }

    usb_panel = usb_panel.child(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(gpui_kit::rgb(0xF8FAFC))
            .rounded(px(6.))
            .child(Label::new("控制通道"))
            .child(Label::new("USB HID 控制通道待接入；现有蓝牙 HID 控制保持不变。"))
    );

    let mut root = div()
        .flex()
        .flex_col()
        .w_full()
        .gap_3()
        .child(source_switch);
    if app.usb_source_selected {
        root = root.child(usb_panel);
    } else {
        root = root.child(airplay_controls);
    }
    root
}
#[cfg(not(windows))]
fn render_iphonemirror_controls(
    _: &PhoneControlApp,
    _: &Context<PhoneControlApp>,
) -> impl IntoElement {
    div()
}


#[cfg(windows)]
fn detail_row(label: &str, value: String) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_size(px(12.))
                .text_color(gpui_kit::rgb(0x64748B))
                .child(Label::new(label.to_owned())),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(gpui_kit::rgb(0x1F2937))
                .child(Label::new(value)),
        )
}

fn apply_mouse_orientation_settings(settings: &crate::app_settings::AppSettings) {
    crate::input::ble::orientation::set_runtime_directions(
        settings.bluetooth_portrait_direction,
        settings.bluetooth_landscape_direction,
    );
}

#[cfg(windows)]
fn render_bluetooth_base_card(
    bound: bool,
    has_saved_binding: bool,
    ready: bool,
    saved_name: &str,
    active_name: Option<&str>,
    status_text: &str,
    status_color: u32,
) -> gpui::Div {
    let card_status_text = if bound { "● 已绑定" } else if has_saved_binding { "● 绑定已保存" } else { "○ 尚未绑定" };
    let phone_name = if bound { saved_name } else if ready { active_name.unwrap_or("检测到 iPhone") } else { "绑定 iPhone 以启用控制" };
    let card_header = div().flex().items_center().justify_between().h(px(32.))
        .child(div().text_color(gpui_kit::rgb(0x111827)).text_size(px(14.))
            .font_weight(gpui::FontWeight::SEMIBOLD).child(Label::new("蓝牙控制")))
        .child(div().text_color(gpui_kit::rgb(status_color)).text_size(px(12.))
            .child(Label::new(card_status_text)));
    let phone_summary = div().flex().items_center().gap_2()
        .child(div().size(px(36.)).flex().items_center().justify_center()
            .rounded(px(8.)).bg(gpui_kit::rgb(0xDBEAFE))
            .child(fluent_icon(include_bytes!("../../assets/fluent/phone-desktop-24-regular.svg"))))
        .child(div().flex().flex_col().gap_1().flex_1().min_w(px(0.))
            .child(div().text_color(gpui_kit::rgb(0x111827)).font_weight(gpui::FontWeight::SEMIBOLD)
                .child(Label::new(phone_name.to_owned())))
            .child(div().text_color(gpui_kit::rgb(status_color)).text_size(px(12.))
                .child(Label::new(status_text.to_owned()))));
    div().flex().flex_col().w_full().min_w(px(0.)).gap_2().p_3()
        .bg(gpui_kit::rgb(0xFFFFFF)).border_1()
        .border_color(gpui_kit::rgb(0xE2E8F0)).rounded(px(8.))
        .child(card_header).child(phone_summary)
}

#[cfg(windows)]
fn render_bluetooth_device_id_row(
    device_id: String,
    _cx: &Context<PhoneControlApp>,
) -> gpui::Div {
    crate::logging::startup_checkpoint("bluetooth device id row: entered");
    let chars: Vec<char> = device_id.chars().collect();
    let display_id = if chars.len() > 24 {
        format!(
            "{}...{}",
            chars.iter().take(13).collect::<String>(),
            chars.iter().rev().take(5).collect::<Vec<_>>().into_iter().rev().collect::<String>()
        )
    } else {
        device_id
    };
    crate::logging::startup_checkpoint("bluetooth device id row: display text ready");
    let row = div()
        .text_size(px(11.))
        .text_color(gpui_kit::rgb(0x1F2937))
        .child(Label::new(format!("设备标识：{display_id}")));
    crate::logging::startup_checkpoint("bluetooth device id row: built");
    row
}

#[cfg(windows)]
fn render_bluetooth_panel(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> impl IntoElement {
    use rust_phone_control::input::ble::{self, BleConnectionState};

    let state = ble::desktop::connection_state();
    let ready = state == BleConnectionState::Ready;
    let partially_connected = state == BleConnectionState::PartiallySubscribed;
    let bound = ble::desktop::active_device_is_bound();
    let advertising = ble::desktop::lifecycle_status() == "蓝牙广播中，等待 iPhone HID 订阅";
    let active_name = ble::desktop::connected_device_name();
    let active_id = ble::desktop::connected_device_id();
    let connected_device_ids = ble::desktop::connected_device_ids();
    // Keep an explicit user choice; otherwise prefer the currently active BLE
    // peer so the binding panel defaults to the phone currently connected for HID.
    let selected_device_id = app.selected_ble_device_id.clone()
        .or_else(|| active_id.clone())
        .or_else(|| app.app_settings.bound_ble_device_id.clone())
        .or_else(|| connected_device_ids.first().cloned());
    let saved_name = app.app_settings.bound_ble_device_name.as_deref().unwrap_or("iPhone");
    let saved_id = app.app_settings.bound_ble_device_id.as_deref().unwrap_or("尚未绑定");
    let has_saved_binding = app.app_settings.bound_ble_device_id.is_some();

    let status_text = if bound {
        "已连接 · 鼠标和键盘控制已授权"
    } else if has_saved_binding && ready {
        "当前连接的不是已绑定设备 · 控制已锁定"
    } else if has_saved_binding {
        "已绑定 · 等待原 iPhone 重新连接"
    } else if ready {
        "iPhone 已连接 · 可以确认绑定"
    } else if partially_connected {
        "iPhone 已连接 · 正在完成 HID 订阅"
    } else if advertising {
        "电脑已就绪 · 请在 iPhone 上选择此设备"
    } else {
        ble::desktop::lifecycle_status()
    };
    let status_color = if bound { 0x15803D } else if ready && !has_saved_binding { 0x2563EB } else { 0x6B7280 };

    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: before base card");
    let mut panel = render_bluetooth_base_card(
        bound,
        has_saved_binding,
        ready,
        saved_name,
        active_name.as_deref(),
        status_text,
        status_color,
    );
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: base card built");

    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: device summary built");
    if !connected_device_ids.is_empty() {
        panel = panel.child(
            div().flex().flex_col().gap_2().pt_2()
                .border_t_1().border_color(gpui_kit::rgb(0xE5E7EB))
                .child(Label::new(format!("选择要绑定的蓝牙手机（{} 台）", connected_device_ids.len())))
                .children(connected_device_ids.iter().enumerate().map(|(index, id)| {
                    let id_for_click = id.clone();
                    let suffix = id.chars().rev().take(10).collect::<String>().chars().rev().collect::<String>();
                    let is_selected = selected_device_id.as_deref() == Some(id.as_str());
                    let title = format!("{} iPhone（设备 {}） · …{}", if is_selected { "●" } else { "○" }, index + 1, suffix);
                    Button::new(format!("ble-device-choice-{index}"))
                        .label(title)
                        .ghost()
                        .compact()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_ble_device_id = Some(id_for_click.clone());
                            cx.notify();
                        }))
                }))
                .child(Label::new("设备名称可能相同，请根据设备 ID 后缀选择正确的手机。"))
        );
    } else {
        panel = panel.child(
            div().p_2().rounded(px(8.)).bg(gpui_kit::rgb(0xFFFBEB))
                .border_1().border_color(gpui_kit::rgb(0xFDE68A))
                .child(div().text_color(gpui_kit::rgb(0x92400E)).text_size(px(12.))
                    .child(Label::new("尚未发现蓝牙 HID 设备，请先连接手机")))
        );
    }

    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: device selector built");
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: before direction controls");
    let direction_label = |value: u8| match value % 4 {
        0 => "上", 1 => "右", 2 => "下", _ => "左",
    };
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: direction label ready");
    let portrait_text = format!("竖屏：{}", direction_label(app.app_settings.bluetooth_portrait_direction));
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: portrait label built");
    let portrait_label = Label::new(portrait_text).into_any_element();
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: portrait label element ready");
    let portrait_button = div()
        .child(Label::new("切换方向"))
        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
            this.app_settings.bluetooth_portrait_direction = (this.app_settings.bluetooth_portrait_direction + 1) % 4;
            match this.app_settings.save() {
                Ok(()) => {
                    apply_mouse_orientation_settings(&this.app_settings);
                    this.ble_connection_status = "竖屏鼠标方向已保存".to_owned();
                }
                Err(error) => this.ble_connection_status = format!("方向设置保存失败：{error}"),
            }
            cx.notify();
        }));
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: portrait clickable div built");
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: before portrait direction row");
    let portrait_direction_row = div().flex().items_center().justify_between()
        .child(portrait_label)
        .child(portrait_button);
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: portrait direction row built");
    let landscape_direction_button = div()
        .child(Label::new("切换方向"))
        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
            this.app_settings.bluetooth_landscape_direction = (this.app_settings.bluetooth_landscape_direction + 1) % 4;
            match this.app_settings.save() {
                Ok(()) => {
                    apply_mouse_orientation_settings(&this.app_settings);
                    this.ble_connection_status = "横屏鼠标方向已保存".to_owned();
                }
                Err(error) => this.ble_connection_status = format!("方向设置保存失败：{error}"),
            }
            cx.notify();
        }));
    let landscape_direction_row = div().flex().items_center().justify_between()
        .child(Label::new(format!("横屏：{}", direction_label(app.app_settings.bluetooth_landscape_direction))))
        .child(landscape_direction_button);
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: landscape direction row built");
    let direction_panel = div().flex().flex_col().gap_2().pt_2()
        .border_t_1().border_color(gpui_kit::rgb(0xE5E7EB))
        .child(Label::new("鼠标方向校准"))
        .child(portrait_direction_row)
        .child(landscape_direction_row);
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: direction panel built");
    panel = panel.child(direction_panel);

    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: direction controls built");
    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: probe A after direction controls");
    let show_bound_device_details = bound || has_saved_binding;
    #[cfg(windows)]
    crate::logging::startup_checkpoint(if show_bound_device_details {
        "bluetooth panel: probe B bound branch selected"
    } else {
        "bluetooth panel: probe B first-time branch selected"
    });
    if show_bound_device_details {
        #[cfg(windows)]
        crate::logging::startup_checkpoint("bluetooth panel: entering bound device details branch");
        crate::logging::startup_checkpoint("bluetooth panel: bound details before container");
        let mut bound_details = div().flex().flex_col().gap_2().pt_2()
            .border_t_1().border_color(gpui_kit::rgb(0xE5E7EB));
        crate::logging::startup_checkpoint("bluetooth panel: bound details base built");
        bound_details = bound_details.child(Label::new("设备信息"));
        crate::logging::startup_checkpoint("bluetooth panel: bound details title built");
        let bound_name_row = detail_row("已绑定设备", saved_name.to_owned());
        crate::logging::startup_checkpoint("bluetooth panel: bound name row element built");
        bound_details = bound_details.child(bound_name_row);
        crate::logging::startup_checkpoint("bluetooth panel: bound name row attached");
        let active_name_row = detail_row("当前连接", active_name.as_deref().unwrap_or("未连接").to_owned());
        crate::logging::startup_checkpoint("bluetooth panel: active name row element built");
        bound_details = bound_details.child(active_name_row);
        crate::logging::startup_checkpoint("bluetooth panel: active name row attached");
        let hid_status_text = if bound { "鼠标 / 键盘已授权".to_owned() } else if ready { "其他设备，控制已锁定".to_owned() } else { "等待已绑定设备连接".to_owned() };
        crate::logging::startup_checkpoint("bluetooth panel: HID status text built");
        let hid_status_row = detail_row("HID 状态", hid_status_text);
        crate::logging::startup_checkpoint("bluetooth panel: HID status row element built");
        bound_details = bound_details.child(hid_status_row);
        crate::logging::startup_checkpoint("bluetooth panel: HID status row attached");
        let device_id = active_id.as_deref().unwrap_or(saved_id).to_owned();
        bound_details = bound_details
            .child(render_bluetooth_device_id_row(device_id, cx))
                .child(
                    {
                        #[cfg(windows)]
                        crate::logging::startup_checkpoint("bluetooth panel: bound details before rebind button");
                        div().w_full().h(px(32.)).rounded(px(6.)).bg(gpui_kit::rgb(0xEFF6FF))
                        .border_1().border_color(gpui_kit::rgb(0xBFDBFE))
                        .flex().items_center().justify_center()
                        .text_color(gpui_kit::rgb(0x2563EB))
                        .child(Button::new("right-panel-rebind-selected-ble").label("绑定所选手机").ghost().compact()
                        .on_click(cx.listener(|this, _, _, cx| {
                            let selected_id = this.selected_ble_device_id.clone()
                                .or_else(|| ble::desktop::connected_device_id());
                            if let Some(selected_id) = selected_id {
                                if !ble::desktop::connected_device_ids().contains(&selected_id) {
                                    this.ble_connection_status = "所选手机当前没有 HID 订阅，请先在该 iPhone 上连接电脑".to_owned();
                                } else {
                                    let previous_id = this.app_settings.bound_ble_device_id.clone();
                                    let previous_name = this.app_settings.bound_ble_device_name.clone();
                                    this.app_settings.bound_ble_device_id = Some(selected_id.clone());
                                    this.app_settings.bound_ble_device_name = ble::desktop::connected_device_name()
                                        .filter(|_| ble::desktop::connected_device_id().as_deref() == Some(selected_id.as_str()))
                                        .or_else(|| Some("iPhone".to_owned()));
                                    match this.app_settings.save() {
                                        Ok(()) => {
                                            ble::hid_backend::set_bound_device_id(Some(selected_id));
                                            this.ble_connection_status = "已切换绑定目标，正在确认该手机的鼠标和键盘订阅".to_owned();
                                        }
                                        Err(error) => {
                                            this.app_settings.bound_ble_device_id = previous_id;
                                            this.app_settings.bound_ble_device_name = previous_name;
                                            this.ble_connection_status = format!("绑定保存失败：{error}");
                                        }
                                    }
                                }
                            } else {
                                this.ble_connection_status = "请先选择一个已连接的蓝牙设备".to_owned();
                            }
                            cx.notify();
                        })))
                    },
                )
                .child(
                    {
                        #[cfg(windows)]
                        crate::logging::startup_checkpoint("bluetooth panel: bound details before unbind button");
                        div().w_full().h(px(32.)).rounded(px(6.)).bg(gpui_kit::rgb(0xFEF2F2))
                        .border_1().border_color(gpui_kit::rgb(0xFECACA))
                        .flex().items_center().justify_center()
                        .text_color(gpui_kit::rgb(0xDC2626))
                        .child(Button::new("right-panel-unbind-ble").label("解除绑定").ghost().compact()
                        .on_click(cx.listener(|this, _, _, cx| {
                            let previous_id = this.app_settings.bound_ble_device_id.clone();
                            let previous_name = this.app_settings.bound_ble_device_name.clone();
                            this.app_settings.bound_ble_device_id = None;
                            this.app_settings.bound_ble_device_name = None;
                            if let Err(error) = this.app_settings.save() {
                                this.app_settings.bound_ble_device_id = previous_id;
                                this.app_settings.bound_ble_device_name = previous_name;
                                this.ble_connection_status = format!("解除绑定未保存：{error}");
                            } else {
                                ble::hid_backend::set_bound_device_id(None);
                                this.ble_connection_status = "蓝牙设备已解除绑定".to_owned();
                                tracing::info!("Bluetooth HID device binding removed");
                            }
                            cx.notify();
                        })))
                    },
                );
        crate::logging::startup_checkpoint("bluetooth panel: bound details controls attached");
        panel = panel.child(bound_details);
    } else {
        #[cfg(windows)]
        crate::logging::startup_checkpoint("bluetooth panel: entering first-time binding branch");
        let step_color = |done: bool| if done { 0x15803D } else { 0x64748B };
        panel = panel.child(
            div().flex().flex_col().gap_2().pt_2()
                .border_t_1().border_color(gpui_kit::rgb(0xE5E7EB))
                .child(Label::new("首次绑定 · 只需完成一次"))
                .child(
                    div().flex().items_start().gap_2()
                        .child(div().size(px(22.)).rounded(px(11.)).bg(gpui_kit::rgb(if advertising || ready { 0xDCFCE7 } else { 0xDBEAFE }))
                            .flex().items_center().justify_center()
                            .child(Label::new(if advertising || ready { "✓" } else { "1" })))
                        .child(div().flex().flex_col().gap_1().flex_1()
                            .child(Label::new("启动电脑蓝牙 HID"))
                            .child(div().text_size(px(12.)).text_color(gpui_kit::rgb(step_color(advertising || ready)))
                                .child(Label::new(if advertising || ready { "电脑已准备好等待连接" } else { "点击下方按钮启动蓝牙服务" })))),
                )
                .child(
                    div().flex().items_start().gap_2()
                        .child(div().size(px(22.)).rounded(px(11.)).bg(gpui_kit::rgb(if ready { 0xDCFCE7 } else { 0xDBEAFE }))
                            .flex().items_center().justify_center()
                            .child(Label::new(if ready { "✓" } else { "2" })))
                        .child(div().flex().flex_col().gap_1().flex_1()
                            .child(Label::new("在 iPhone 上连接电脑"))
                            .child(div().text_size(px(12.)).text_color(gpui_kit::rgb(step_color(ready)))
                                .child(Label::new("设置 → 辅助功能 → 触控 → 辅助触控 → 设备，选择 Rust Phone Control")))),
                )
                .child(
                    div().flex().items_start().gap_2()
                        .child(div().size(px(22.)).rounded(px(11.)).bg(gpui_kit::rgb(if ready { 0xDCFCE7 } else { 0xDBEAFE }))
                            .flex().items_center().justify_center()
                            .child(Label::new("3")))
                        .child(div().flex().flex_col().gap_1().flex_1()
                            .child(Label::new("确认绑定此 iPhone"))
                            .child(div().text_size(px(12.)).text_color(gpui_kit::rgb(0x64748B))
                                .child(Label::new("连接并完成 HID 订阅后，点击下方确认")))),
                )
                .when(ready, |this| this.child(
                    div().p_2().rounded(px(6.)).bg(gpui_kit::rgb(0xDBEAFE))
                        .child(Label::new(format!("检测到设备：{}", active_name.as_deref().unwrap_or("iPhone")))),
                ))
                .child(
                    div().w_full().h(px(32.)).rounded(px(6.)).bg(gpui_kit::rgb(0xEFF6FF))
                        .border_1().border_color(gpui_kit::rgb(0xBFDBFE))
                        .flex().items_center().justify_center()
                        .text_color(gpui_kit::rgb(0x2563EB))
                        .child(Button::new("right-panel-bind-ble")
                        .label(if !connected_device_ids.is_empty() { "确认绑定所选手机" } else if advertising { "等待 iPhone 连接…" } else { "启动蓝牙 HID" })
                        .ghost().compact()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !ble::desktop::connected_device_ids().is_empty() {
                                let device_id = this.selected_ble_device_id.clone()
                                    .or_else(|| ble::desktop::connected_device_id())
                                    .or_else(|| ble::desktop::connected_device_ids().first().cloned());
                                let device_name = ble::desktop::connected_device_name();
                                if let Some(device_id) = device_id {
                                    if !ble::desktop::connected_device_ids().contains(&device_id) {
                                        this.ble_connection_status = "所选手机尚未完成 HID 订阅，请先在 iPhone 上连接电脑".to_owned();
                                        cx.notify();
                                        return;
                                    }
                                    let previous_id = this.app_settings.bound_ble_device_id.clone();
                                    let previous_name = this.app_settings.bound_ble_device_name.clone();
                                    this.app_settings.bound_ble_device_id = Some(device_id.clone());
                                    this.app_settings.bound_ble_device_name = device_name
                                        .filter(|_| ble::desktop::connected_device_id().as_deref() == Some(device_id.as_str()))
                                        .or_else(|| Some("iPhone".to_owned()));
                                    match this.app_settings.save() {
                                        Ok(()) => {
                                            ble::hid_backend::set_bound_device_id(Some(device_id));
                                            this.ble_connection_status = "已绑定所选手机，正在等待该手机完整 HID 订阅".to_owned();
                                            tracing::info!(device = %this.app_settings.bound_ble_device_name.as_deref().unwrap_or("iPhone"), "Bluetooth HID device bound and authorized");
                                        }
                                        Err(error) => {
                                            this.app_settings.bound_ble_device_id = previous_id;
                                            this.app_settings.bound_ble_device_name = previous_name;
                                            this.ble_connection_status = format!("绑定未保存，输入未授权：{error}");
                                        }
                                    }
                                } else {
                                    this.ble_connection_status = "尚未检测到完整 HID 订阅，请先在 iPhone 上连接电脑".to_owned();
                                }
                            } else if ble::desktop::lifecycle_status() == "蓝牙广播中，等待 iPhone HID 订阅" {
                                this.ble_connection_status = "蓝牙已启动，请在 iPhone 的辅助触控设备列表中选择 Rust Phone Control".to_owned();
                            } else {
                                start_ble();
                                this.ble_connection_status = "蓝牙 HID 正在启动，请按上方步骤在 iPhone 上连接".to_owned();
                                tracing::info!("Bluetooth HID start requested from mirroring source panel");
                            }
                            cx.notify();
                        }))),
                ),
        );
    }

    #[cfg(windows)]
    crate::logging::startup_checkpoint("bluetooth panel: before returning completed panel");
    panel
}



fn render_operation_console(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    let ocr_text = app.ocr_text.clone();
    let lines: Vec<String> = ocr_text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect();
    let copy_text = ocr_text.clone();
    let ocr_status = if app.ocr_status.is_empty() { "尚未开始识别".to_owned() } else { app.ocr_status.clone() };
    let elapsed = app.ocr_elapsed_ms.map(|value| format!("{:.2}s", value as f64 / 1000.0)).unwrap_or_else(|| "—".to_owned());
    let backend = ocr_status.split(" · ").nth(1).filter(|value| !value.contains("ms")).unwrap_or("DirectML").to_owned();
    let status_summary = if ocr_status.contains("失败") { ocr_status.clone() } else if ocr_status.contains("正在") || ocr_status.contains("抓取") { "正在识别…".to_owned() } else if ocr_status.contains("识别完成") { format!("识别完成 · {elapsed}") } else { ocr_status.clone() };
    let has_text = !lines.is_empty();
    div().flex().flex_col().w(px(360.)).min_w(px(300.)).h_full().min_h(px(0.)).gap_3().p_3()
        .bg(gpui_kit::rgb(0xFFFFFF)).border_l_1().border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            div().flex().items_center().justify_between().h(px(32.))
                .child(div().text_color(gpui_kit::rgb(0x111827)).text_size(px(15.)).font_weight(gpui::FontWeight::SEMIBOLD).child(Label::new("文字识别")))
                .child(Button::new("console-ocr-close")
                    .icon(fluent_icon(include_bytes!("../../assets/fluent/dismiss-20-regular.svg")))
                    .tooltip("关闭文字识别面板").ghost().compact()
                    .on_click(cx.listener(|this, _, _, cx| { this.show_ocr_console = false; cx.notify(); })))
        )
        .child(
            div().flex().items_center().justify_between().h(px(32.))
                .child(Label::new("当前投屏画面"))
                .child(
                    Button::new("console-ocr-refresh")
                                            .label("↻ 重新识别").ghost().compact()
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.show_ocr_console = true;
                                                if !this.iphonemirror_active {
                                                    this.ocr_status = "请先连接 iPhone 并开始投屏".to_owned();
                                                    this.ocr_text.clear();
                                                    this.ocr_elapsed_ms = None;
                                                    cx.notify();
                                                    return;
                                                }
                                                this.ocr_status = "正在抓取投屏画面并识别文字…".to_owned();
                                                this.ocr_text.clear();
                                                this.ocr_elapsed_ms = None;
                                                this.ocr_copy_status.clear();
                                                let preview_window = Arc::clone(&this.iphonemirror_preview_window);
                                                let started_at = Instant::now();
                                                let task = cx.spawn(async move |this, cx| {
                                                    let result = cx.background_executor().spawn(async move {
                                                        let (image, capture_ms) = {
                                                            let preview = preview_window.lock().map_err(|_| anyhow::anyhow!("iPhone 预览窗口状态暂时不可用"))?;
                                                            let preview = preview.as_ref().ok_or_else(|| anyhow::anyhow!("iPhone 预览窗口尚未准备好"))?;
                                                            preview.capture_for_ocr()?
                                                        };
                                                        let recognized = crate::automation::recognize_frame(image, 0, |frame| rust_phone_control::ocr::recognize_rgb_cached(frame));
                                                        recognized.map(|(backend, text, performance)| (backend, text, performance, capture_ms))
                                                    }).await;
                                                    let elapsed_ms = started_at.elapsed().as_millis();
                                                    let _ = this.update(cx, |app, cx| {
                                                        app.ocr_elapsed_ms = Some(elapsed_ms);
                                                        match result {
                                                            Ok((backend, text, performance, capture_ms)) => {
                                                                app.ocr_status = format!("识别完成 · {backend} · 截图 {} ms · 初始化 {} ms · 解码 {} ms · 检测 {} ms · 识别 {} ms · 推理合计 {} ms", capture_ms, performance.model_init_ms, performance.image_decode_ms, performance.det_inference_ms, performance.rec_inference_ms, performance.inference_ms);
                                                                app.ocr_text = text;
                                                                app.ocr_copy_status.clear();
                                                            }
                                                            Err(error) => {
                                                                app.ocr_status = format!("识别失败：{error:#}");
                                                                app.ocr_text.clear();
                                                            }
                                                        }
                                                        cx.notify();
                                                    });
                                                });
                                                this.ocr_task = Some(task);
                                                cx.notify();
                                            }))
                )
        )
        .child(
            div().flex().items_center().justify_between().gap_2().p_2().rounded(px(9.))
                .bg(gpui_kit::rgb(0xF3F4F6))
                .child(div().flex().items_center().gap_2()
                    .child(div().size(px(7.)).rounded(px(4.)).bg(if ocr_status.contains("失败") { gpui_kit::rgb(0xEF4444) } else { gpui_kit::rgb(0x22C55E) }))
                    .child(div().text_color(gpui_kit::rgb(0x374151)).text_size(px(12.)).font_weight(gpui::FontWeight::MEDIUM).child(Label::new(status_summary)))
                    .child(div().px_2().py_1().rounded(px(5.)).bg(gpui_kit::rgb(0xE5E7EB)).text_color(gpui_kit::rgb(0x4B5563)).text_size(px(10.)).child(Label::new(backend))))
                .child(Button::new("console-ocr-details").label(if app.show_ocr_details { "耗时详情 ▴" } else { "耗时详情 ▾" }).ghost().compact()
                    .on_click(cx.listener(|this, _, _, cx| { this.show_ocr_details = !this.show_ocr_details; cx.notify(); })))
        )
        .when(app.show_ocr_details, |panel| panel.child(
            div().p_2().rounded(px(8.)).bg(gpui_kit::rgb(0xF9FAFB)).text_color(gpui_kit::rgb(0x6B7280)).text_size(px(11.)).child(Label::new(ocr_status.clone()))
        ))
        .child(
            div().flex().items_center().justify_between()
                .child(div().flex().items_center().gap_2()
                    .child(div().text_color(gpui_kit::rgb(0x111827)).font_weight(gpui::FontWeight::SEMIBOLD).child(Label::new("识别结果")))
                    .child(div().px_2().py_1().rounded(px(10.)).bg(gpui_kit::rgb(0xF3F4F6)).text_color(gpui_kit::rgb(0x6B7280)).text_size(px(10.)).child(Label::new(format!("{} 条", lines.len())))))
                .child(div().flex().items_center().gap_1()
                    .child(Label::new(app.ocr_copy_status.clone()))
                    .child(Button::new("console-ocr-copy").label("复制全部")
                        .icon(fluent_icon(include_bytes!("../../assets/fluent/copy-20-regular.svg")))
                        .ghost().compact().disabled(!has_text)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !copy_text.trim().is_empty() {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                this.ocr_copy_status = "已复制".to_owned();
                                cx.notify();
                            }
                        }))))
        )
        .child(
            div().flex().flex_col().flex_1().min_h(px(0.)).gap_1().overflow_y_scrollbar()
                .when(!has_text, |list| list.child(
                    div().p_3().rounded(px(8.)).bg(gpui_kit::rgb(0xF9FAFB)).text_color(gpui_kit::rgb(0x9CA3AF))
                        .child(Label::new(if ocr_status.contains("正在") || ocr_status.contains("抓取") { "正在识别，请稍候…" } else if ocr_status.contains("失败") { "识别失败，请查看状态详情。" } else { "识别结果会显示在这里。" }))
                ))
                .when(has_text, |list| {
                    let mut list = list;
                    for (index, line) in lines.iter().enumerate() {
                        let row_text = line.clone();
                        list = list.child(
                            div().flex().items_center().gap_2().p_2().rounded(px(7.))
                                .bg(gpui_kit::rgb(0xFFFFFF))
                                .child(div().w(px(22.)).text_color(gpui_kit::rgb(0x9CA3AF)).text_size(px(11.)).child(Label::new(format!("{:02}", index + 1))))
                                .child(div().flex_1().min_w(px(0.)).text_color(gpui_kit::rgb(0x1F2937)).text_size(px(12.)).child(Label::new(line.clone())))
                                .child(Button::new(format!("console-ocr-copy-line-{index}"))
                                    .icon(fluent_icon(include_bytes!("../../assets/fluent/copy-20-regular.svg")))
                                    .tooltip("复制此行").ghost().compact()
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(row_text.clone()));
                                    })))
                        );
                        if index + 1 < lines.len() {
                            list = list.child(div().h(px(1.)).bg(gpui_kit::rgb(0xF1F5F9)));
                        }
                    }
                    list
                })
        )
        .when(app.show_task_console, |panel| {
            panel.child(
                div().flex().flex_col().gap_2().p_2().rounded(px(8.)).border_1()
                    .border_color(gpui_kit::rgb(0xE5E7EB)).bg(gpui_kit::rgb(0xF8FAFF))
                    .child(Label::new("主页收益监控"))
                    .child(div().flex().items_center().gap_2()
                        .child(div().flex().flex_col().flex_1().gap_1()
                            .child(Label::new("金币收益值"))
                            .child(Label::new(app.qishui_metrics.coin_income.as_deref().unwrap_or("未识别"))))
                        .child(div().flex().flex_col().flex_1().gap_1()
                            .child(Label::new("现金收益"))
                            .child(Label::new(app.qishui_metrics.cash_income.as_deref().unwrap_or("未识别"))))
                        .child(div().flex().flex_col().flex_1().gap_1()
                            .child(Label::new("免费听时长"))
                            .child(Label::new(app.qishui_metrics.free_listen_duration.as_deref().unwrap_or("未识别")))))
                    .child(Label::new(if app.qishui_metrics.free_listen_limit_reached() {
                        "免费听时长已满 30 天，已跳过「领时长」"
                    } else {
                        "数据来自手机主页 OCR，自动保留最近一次识别值"
                    }))
            )
            .child(
                div().flex().flex_col().gap_2().p_2().rounded(px(8.)).border_1()
                    .border_color(gpui_kit::rgb(0xE5E7EB)).bg(gpui_kit::rgb(0xEFF6FF))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(Label::new(app.task_config.task_name.clone())))
                    .child(Label::new(if app.task_panel.status().is_empty() { "任务尚未启动" } else { app.task_panel.status() }))
                    .when_some(app.task_history.as_ref(), |panel, history| {
                        panel.child(div().text_size(px(11.)).text_color(gpui_kit::rgb(0x64748B))
                            .child(Label::new(format!(
                                "上次执行：{} · {} 帧成功 · {} 次失败 · {:.1} 秒 · {}",
                                history.state,
                                history.recognized_frames,
                                history.failed_frames,
                                history.elapsed_ms as f64 / 1000.0,
                                history.summary
                            ))))
                    })
                    .child(div().text_size(px(11.)).text_color(gpui_kit::rgb(0x475569))
                        .child(Label::new(format!(
                            "状态 {:?} · 已识别 {} 帧 · 失败 {} 次（截图 {} / OCR {} / 其他 {}）· 运行 {:.1} 秒",
                            app.task_panel.runtime_state(),
                            app.task_panel.recognized_frames(),
                            app.task_panel.failed_frames(),
                            app.task_panel.capture_failures(),
                            app.task_panel.ocr_failures(),
                            app.task_panel.other_failures(),
                            app.task_panel.elapsed_ms() as f64 / 1000.0
                        ))))
                    .child(div().text_size(px(11.)).text_color(gpui_kit::rgb(0x64748B))
                        .child(Label::new("任务配置（自动保存；识别间隔和截图选项下次启动生效）")))
                    .child(div().flex().items_center().gap_2().flex_wrap()
                        .child(Label::new("间隔"))
                        .child(Button::new("task-interval-1").label(if app.task_config.interval_seconds == 1 { "1 秒 ✓" } else { "1 秒" }).compact()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.task_config.set_interval_seconds(1);
                                if let Err(error) = this.task_config.save() { this.task_panel.push_log(format!("配置保存失败：{error}")); }
                                this.task_panel.push_log("已保存：下次启动将每 1 秒识别一次");
                                cx.notify();
                            })))
                        .child(Button::new("task-interval-3").label(if app.task_config.interval_seconds == 3 { "3 秒 ✓" } else { "3 秒" }).compact()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.task_config.set_interval_seconds(3);
                                if let Err(error) = this.task_config.save() { this.task_panel.push_log(format!("配置保存失败：{error}")); }
                                this.task_panel.push_log("已保存：下次启动将每 3 秒识别一次");
                                cx.notify();
                            })))
                        .child(Button::new("task-interval-5").label(if app.task_config.interval_seconds == 5 { "5 秒 ✓" } else { "5 秒" }).compact()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.task_config.set_interval_seconds(5);
                                if let Err(error) = this.task_config.save() { this.task_panel.push_log(format!("配置保存失败：{error}")); }
                                this.task_panel.push_log("已保存：下次启动将每 5 秒识别一次");
                                cx.notify();
                            })))
                        .child(Button::new("task-log-limit").label(if app.task_config.log_limit == 200 { "日志 200 条" } else { "日志 500 条" }).compact()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let limit = if this.task_config.log_limit == 200 { 500 } else { 200 };
                                this.task_config.set_log_limit(limit);
                                this.task_panel.set_log_limit(limit);
                                if let Err(error) = this.task_config.save() { this.task_panel.push_log(format!("配置保存失败：{error}")); }
                                this.task_panel.push_log(format!("日志保留上限：{limit} 条"));
                                cx.notify();
                            })))
                        .child(Button::new("task-save-failures").label(if app.task_config.save_failed_screenshots { "保存失败截图：开" } else { "保存失败截图：关" }).compact()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.task_config.save_failed_screenshots = !this.task_config.save_failed_screenshots;
                                if let Err(error) = this.task_config.save() { this.task_panel.push_log(format!("配置保存失败：{error}")); }
                                this.task_panel.push_log(if this.task_config.save_failed_screenshots { "已保存：下次启动开启失败截图留存" } else { "已保存：下次启动关闭失败截图留存" });
                                cx.notify();
                            }))))
                    .child(div().flex().items_center().gap_2()
                        .when(app.task_panel.runtime_state() == phone_automation::RuntimeState::Running, |row| {
                            row.child(Button::new("task-monitor-pause").label("暂停监控").compact()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(scheduler) = this.qishui_scheduler.as_ref() {
                                        match this.task_panel.pause() {
                                            Ok(()) => {
                                                scheduler.set_paused(true);
                                                this.task_panel.set_status("监控已暂停；投屏和蓝牙连接保持不变");
                                                this.task_panel.push_log("已暂停截图与 OCR 识别");
                                            }
                                            Err(error) => this.task_panel.push_log(format!("暂停失败：{error}")),
                                        }
                                    }
                                    cx.notify();
                                })))
                        })
                        .when(app.task_panel.runtime_state() == phone_automation::RuntimeState::Paused, |row| {
                            row.child(Button::new("task-monitor-resume").label("继续监控").primary().compact()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(scheduler) = this.qishui_scheduler.as_ref() {
                                        match this.task_panel.resume() {
                                            Ok(()) => {
                                                scheduler.set_paused(false);
                                                this.task_panel.set_status("正在继续监控当前投屏画面");
                                                this.task_panel.push_log("已恢复截图与 OCR 识别");
                                            }
                                            Err(error) => this.task_panel.push_log(format!("继续失败：{error}")),
                                        }
                                    }
                                    cx.notify();
                                })))
                        }))
                    .child(div().max_h(px(360.)).overflow_y_scrollbar().gap_1()
                        .children(app.task_panel.logs().iter().rev().take(80).map(|line| {
                            div().text_size(px(11.)).text_color(gpui_kit::rgb(0x475569)).child(Label::new(line.clone()))
                        })))
            )
        })
}
#[cfg(not(windows))]
fn render_bluetooth_panel(_: &PhoneControlApp, _: &Context<PhoneControlApp>) -> impl IntoElement {
    div()
}
fn render_quality_panel(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    let quality_options = [
        (0u8, "流畅 720p", "低延迟，适合日常操作"),
        (1u8, "标准 1080p", "清晰度与流畅度平衡"),
        (2u8, "高清 1440p", "更高分辨率，对性能要求更高"),
    ];

    // Match the OCR/task console: a 360px right-side workspace panel,
    // not a centered modal or a separate floating window.
    div()
        .flex()
        .flex_col()
        .w(px(360.))
        .min_w(px(300.))
        .h_full()
        .min_h(px(0.))
        .gap_2()
        .p_3()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_l_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .h(px(32.))
                .child(
                    div()
                        .text_color(gpui_kit::rgb(0x111827))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(Label::new("投屏画质"))
                )
                .child(
                    Button::new("close-quality-panel")
                        .icon(fluent_icon(include_bytes!("../../assets/fluent/dismiss-20-regular.svg")))
                        .tooltip("关闭画质面板")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_quality_panel = false;
                            cx.notify();
                        }))
                )
        )
        .child(
            div()
                .text_color(gpui_kit::rgb(0x6B7280))
                .text_size(px(11.))
                .child(Label::new("选择 iPhone 投屏接收规格"))
        )
        .child(
            div()
                .h(px(1.))
                .bg(gpui_kit::rgb(0xF0F1F3))
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .children(quality_options.into_iter().map(|(value, title, description)| {
                    let selected = app.mirroring_quality == value;
                    let button_id = match value {
                        0 => "quality-card-720p",
                        1 => "quality-card-1080p",
                        _ => "quality-card-1440p",
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_3()
                        .rounded(px(12.))
                        .border_2()
                        .border_color(gpui_kit::rgb(if selected { 0x374151 } else { 0xE5E7EB }))
                        .bg(gpui_kit::rgb(if selected { 0xF9FAFB } else { 0xFFFFFF }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new(button_id)
                                        .flex_1()
                                        .ghost()
                                        .label(title)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.mirroring_quality = value;
                                            this.app_settings.mirroring_quality = value;
                                            crate::airplay::set_mirroring_quality(value);
                                            if let Err(error) = this.app_settings.save() {
                                                tracing::warn!(error = %format!("{error:#}"), "Could not persist mirroring quality");
                                            }
                                            cx.notify();
                                        }))
                                )
                                .when(value == 1, |row| row.child(
                                    div()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(8.))
                                        .bg(gpui_kit::rgb(0xF3F4F6))
                                        .child(
                                            div()
                                                .text_color(gpui_kit::rgb(0x6B7280))
                                                .text_size(px(10.))
                                                .child(Label::new("推荐"))
                                        )
                                ))
                                .child(
                                    div()
                                        .size(px(20.))
                                        .rounded(px(10.))
                                        .border_1()
                                        .border_color(gpui_kit::rgb(if selected { 0x374151 } else { 0x9CA3AF }))
                                        .bg(gpui_kit::rgb(if selected { 0x374151 } else { 0xFFFFFF }))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(selected, |circle| circle.child(
                                            div()
                                                .text_color(gpui_kit::rgb(0xFFFFFF))
                                                .child(Label::new("✓"))
                                        ))
                                )
                        )
                        .child(
                            div()
                                .text_color(gpui_kit::rgb(0x6B7280))
                                .text_size(px(12.))
                                .child(Label::new(description))
                        )
                        .into_any_element()
                }))
        )
        .child(
            div()
                .flex()
                .gap_2()
                .p_3()
                .rounded(px(10.))
                .bg(gpui_kit::rgb(0xF3F4F6))
                .child(
                    div()
                        .text_color(gpui_kit::rgb(0x6B7280))
                        .child(Label::new("ⓘ"))
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_color(gpui_kit::rgb(0x6B7280))
                                .text_size(px(11.))
                                .child(Label::new("画质变更将在下一次镜像协商时生效。"))
                        )
                        .child(
                            div()
                                .text_color(gpui_kit::rgb(0x6B7280))
                                .text_size(px(11.))
                                .child(Label::new("当前投屏画面不会被拉伸或额外处理。"))
                        )
                )
        )
}
fn render_workspace(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    #[cfg(windows)]
    crate::logging::startup_checkpoint("workspace: entered");
    let content = if app.show_settings {
        #[cfg(windows)]
        crate::logging::startup_checkpoint("workspace: before settings panel");
        let panel = render_settings_panel(app, cx).into_any_element();
        #[cfg(windows)]
        crate::logging::startup_checkpoint("workspace: settings panel built");
        panel
    } else {
        #[cfg(windows)]
        crate::logging::startup_checkpoint("workspace: before left sidebar");
        let sidebar = render_left_sidebar(app, cx).into_any_element();
        #[cfg(windows)]
        crate::logging::startup_checkpoint("workspace: left sidebar built");
        #[cfg(windows)]
        crate::logging::startup_checkpoint("workspace: before preview column");
        let preview = render_preview_column(app, cx).into_any_element();
        #[cfg(windows)]
        crate::logging::startup_checkpoint("workspace: preview column built");
        let mut row = div()
            .flex()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap_0()
            .child(sidebar)
            .child(preview);
        // Right-side workspace is exclusive: render only the most recently selected page.
        if app.show_task_menu {
            row = row.child(render_task_picker(app, cx));
        } else if app.show_ocr_console || app.show_task_console {
            #[cfg(windows)]
            crate::logging::startup_checkpoint("workspace: before operation console");
            row = row.child(render_operation_console(app, cx));
            #[cfg(windows)]
            crate::logging::startup_checkpoint("workspace: operation console built");
        } else if app.show_quality_panel {
            row = row.child(render_quality_panel(app, cx));
        }
        row.into_any_element()
    };

    let mut workspace = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .gap_2()
        .child(content);

    if app.pending_airplay_controller.is_some() || !app.airplay_approval_status.is_empty() {
        workspace = workspace.child(pending_airplay_approval_panel(app, cx).into_any_element());
    }

    workspace
}

fn render_mirroring_actions_panel(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> AnyElement {
    // Horizontal accordion: collapse the entire source panel to a slim
    // icon rail instead of merely hiding its contents.
    if app.source_panel_collapsed {
        return div()
            .flex()
            .flex_col()
            .items_center()
            .w(px(44.))
            .h_full()
            .min_h(px(0.))
            .gap_2()
            .pt_3()
            .bg(gpui_kit::rgb(0xEEF2F6))
            .border_r_1()
            .border_color(gpui_kit::rgb(0xE5E7EB))
            .child(
                Button::new("expand-source-panel")
                    .icon(fluent_icon(include_bytes!("../../assets/fluent/chevron-right-20-regular.svg")))
                    .tooltip("展开投屏来源")
                    .ghost()
                    .compact()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.source_panel_collapsed = false;
                        cx.notify();
                    })),
            )
            .into_any_element();
    }

    let source_count = if app.iphonemirror_active {
        app.iphonemirror_devices.len().max(1)
    } else {
        app.iphonemirror_devices.len()
    };
    let mut panel = div()
        .flex()
        .flex_col()
        .w(px(300.))
        .h_full()
        .min_h(px(0.))
        .overflow_y_scrollbar()
        .gap_3()
        .p_3()
        .bg(gpui_kit::rgb(0xEEF2F6))
        .border_r_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .h(px(32.))
                .child(div().text_color(gpui_kit::rgb(0x111827)).text_size(px(14.))
                    .font_weight(gpui::FontWeight::SEMIBOLD).child(Label::new("投屏来源")))
                .child(
                    div().flex().items_center().gap_2()
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .bg(gpui_kit::rgb(0xF3F4F6))
                                .child(div().text_color(gpui_kit::rgb(0x6B7280)).text_size(px(12.))
                                    .child(Label::new(format!("{source_count} 个来源")))),
                        )
                        .child(
                            Button::new("collapse-source-panel")
                                .icon(fluent_icon(include_bytes!("../../assets/fluent/chevron-left-20-regular.svg")))
                                .tooltip("折叠投屏来源")
                                .ghost()
                                .compact()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.source_panel_collapsed = true;
                                    cx.notify();
                                })),
                        ),
                ),
        );

    {
        panel = panel
            .child({
                #[cfg(windows)]
                crate::logging::startup_checkpoint("source panel: before iPhoneMirror controls");
                let controls = render_iphonemirror_controls(app, cx);
                #[cfg(windows)]
                crate::logging::startup_checkpoint("source panel: iPhoneMirror controls built");
                controls
            })
            .child({
                #[cfg(windows)]
                crate::logging::startup_checkpoint("source panel: before Bluetooth panel");
                let bluetooth = render_bluetooth_panel(app, cx);
                #[cfg(windows)]
                crate::logging::startup_checkpoint("source panel: Bluetooth panel built");
                bluetooth
            });
    }

    panel.into_any_element()
}

fn iphone_model_name(product_type: &str) -> String {
    let marketing_name = match product_type {
        "iPhone13,1" => "iPhone 12 mini",
        "iPhone13,2" => "iPhone 12",
        "iPhone13,3" => "iPhone 12 Pro",
        "iPhone13,4" => "iPhone 12 Pro Max",
        "iPhone14,2" => "iPhone 13 Pro",
        "iPhone14,3" => "iPhone 13 Pro Max",
        "iPhone14,4" => "iPhone 13 mini",
        "iPhone14,5" => "iPhone 13",
        "iPhone14,6" => "iPhone SE (第 3 代)",
        "iPhone14,7" => "iPhone 14",
        "iPhone14,8" => "iPhone 14 Plus",
        "iPhone15,2" => "iPhone 14 Pro",
        "iPhone15,3" => "iPhone 14 Pro Max",
        "iPhone15,4" => "iPhone 15",
        "iPhone15,5" => "iPhone 15 Plus",
        "iPhone16,1" => "iPhone 15 Pro",
        "iPhone16,2" => "iPhone 15 Pro Max",
        "iPhone17,1" => "iPhone 16 Pro",
        "iPhone17,2" => "iPhone 16 Pro Max",
        "iPhone17,3" => "iPhone 16",
        "iPhone17,4" => "iPhone 16 Plus",
        "iPhone18,1" => "iPhone 17 Pro",
        "iPhone18,2" => "iPhone 17 Pro Max",
        _ => return product_type.to_owned(),
    };
    format!("{marketing_name} ({product_type})")
}

fn render_iphonemirror_status_bar(app: &PhoneControlApp) -> impl IntoElement {
    let lines: Vec<&str> = app.iphonemirror_status.lines().collect();
    let device_name = if app.iphonemirror_active {
        lines.first().copied().unwrap_or("iPhone 已连接").to_owned()
    } else {
        app.iphonemirror_devices
            .iter()
            .find(|device| {
                let status = device.status.to_ascii_lowercase();
                status.contains("connected") || status.contains("已连接")
            })
            .map(|device| device.name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "等待设备连接".to_owned())
    };
    let metric_line = lines.get(2).copied().unwrap_or("");
    let metric_parts: Vec<&str> = metric_line.split(" · ").collect();
    let resolution = metric_parts.first()
        .and_then(|v| v.strip_prefix("投屏："))
        .unwrap_or("—");
    let fps = metric_parts.get(1).copied().unwrap_or("— FPS");
    let latency = metric_parts.get(2).copied().unwrap_or("— ms");
    let audio = metric_parts.iter().position(|part| part.starts_with("音频包 "))
        .map(|index| metric_parts[index..].join(" · "))
        .unwrap_or_else(|| "等待音频数据".to_owned());

    let metric = |id: &'static str, title: &'static str, value: String, hint: &'static str| {
        div()
            .id(id)
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .gap_1()
            .px_3()
            .py_2()
            .child(Label::new(title))
            .child(Label::new(value))
            .child(Label::new(hint))
    };

    div()
        .flex()
        .items_center()
        .w_full()
        .h(px(76.))
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(metric("status-resolution", "分辨率", resolution.to_owned(), "实时视频尺寸"))
        .child(div().w(px(1.)).h(px(48.)).bg(gpui_kit::rgb(0xE5E7EB)))
        .child(metric("status-fps", "帧率", fps.to_owned(), "本地预览帧率"))
        .child(div().w(px(1.)).h(px(48.)).bg(gpui_kit::rgb(0xE5E7EB)))
        .child(metric("status-latency", "延迟", latency.to_owned(), "接收端统计"))
        .child(div().w(px(1.)).h(px(48.)).bg(gpui_kit::rgb(0xE5E7EB)))
        .child(metric("status-audio", "音频", audio, "接收端音频包统计"))
        .child(div().flex().w(px(1.)).h(px(48.)).bg(gpui_kit::rgb(0xE5E7EB)))
        .child(
            div().flex().flex_col().flex_1().min_w(px(0.)).gap_1().px_3().py_2()
                .child(Label::new("当前设备"))
                .child(Label::new(device_name))
                .child(Label::new(if app.usb_source_selected {
                    "USB 有线 · 设备发现阶段"
                } else if app.iphonemirror_active {
                    "无线 AirPlay · 已连接"
                } else {
                    "无线 AirPlay · 等待连接"
                })),
        )
}


fn render_left_sidebar(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    #[cfg(windows)]
    crate::logging::startup_checkpoint("sidebar: before mirroring actions panel");
    let panel = render_mirroring_actions_panel(app, cx).into_any_element();
    #[cfg(windows)]
    crate::logging::startup_checkpoint("sidebar: mirroring actions panel built");
    panel
}

fn render_preview_column(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    // Match ZenLink's central stage: it occupies the available workspace,
    // while the video child is independently aspect-fitted inside it.
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .gap_0()
        .child(render_preview_toolbar(app, cx))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .bg(gpui_kit::rgb(0xFFFFFF))
                // CursorStyle has no Hidden variant in this GPUI version.
                .child(preview_panel_for_app(app))
                // GPUI owns pointer hit-testing over this embedded native surface.
                // Keep these handlers visual-only: BLE input remains exclusively
                // in the native preview WndProc, avoiding duplicate HID movement.
                .on_mouse_move(cx.listener(|_, _: &MouseMoveEvent, _, _| {
                    if crate::video_renderer::update_native_preview_hover_dot() {
                        crate::video_renderer::hide_gpui_preview_system_cursor();
                    } else {
                        crate::video_renderer::restore_gpui_preview_system_cursor();
                    }
                }))
                // The native preview child owns WM_MOUSELEAVE and clears its
                // hover marker there. GPUI can report mouse-exit when the pointer
                // merely crosses from the parent panel into that child HWND; do
                // not clear the marker at that boundary.
                .on_mouse_exit(cx.listener(|_, _: &MouseExitEvent, _, _| {
                    crate::video_renderer::restore_gpui_preview_system_cursor();
                }))
        )

}

fn render_preview_toolbar(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    let bluetooth_connected = rust_phone_control::input::ble::desktop::connection_state()
        == rust_phone_control::input::ble::BleConnectionState::Ready;
    let bluetooth_bound = rust_phone_control::input::ble::desktop::active_device_is_bound();
    let preview_ready = app.iphonemirror_active;
    let bluetooth_label = if bluetooth_bound {
        "停止蓝牙"
    } else if bluetooth_connected {
        "绑定 iPhone"
    } else {
        "蓝牙控制"
    };
    let bluetooth_tooltip = if bluetooth_bound {
        "断开已绑定 iPhone 的蓝牙 HID 控制"
    } else if bluetooth_connected {
        "确认将当前连接的 iPhone 绑定为唯一控制设备"
    } else {
        "启动蓝牙 HID 广播，等待 iPhone 连接"
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .h(px(38.))
        .px_3()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_b_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(Label::new("iPhone 预览"))
                .child(Label::new(if app.usb_source_selected { "USB 有线" } else { "无线镜像" })),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    Button::new("preview-screenshot")
                        .icon(fluent_icon(include_bytes!("../../assets/fluent/camera-20-regular.svg")))
                        .label("截图")
                        .tooltip("截取当前 iPhone 画面并保存为 PNG 或 JPEG")
                        .ghost()
                        .compact()
                        .disabled(!preview_ready)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.screenshot_task.is_some() {
                                tracing::debug!("Screenshot request ignored because one is already active");
                                return;
                            }
                            tracing::info!("Screenshot button clicked");
                            this.preview_status = "正在准备截图并打开保存窗口…".to_owned();
                            cx.notify();

                            // The Win32 common dialog runs a modal message loop. Never invoke it
                            // from GPUI's event callback: keep the UI thread free and do not hold
                            // the preview mutex on the UI thread while the dialog is open.
                            let preview_window = Arc::clone(&this.iphonemirror_preview_window);
                            let task = cx.spawn(async move |this, cx| {
                                let result = cx.background_executor().spawn(async move {
                                    // Hold the preview mutex only long enough to copy HWNDs.
                                    // Never keep it locked while the native modal dialog is open:
                                    // GPUI rendering also needs this mutex and would otherwise hang.
                                    let (preview_hwnd, parent_hwnd) = {
                                        let preview = preview_window
                                            .lock()
                                            .map_err(|_| anyhow::anyhow!("iPhone 预览窗口状态暂时不可用"))?;
                                        let preview = preview
                                            .as_ref()
                                            .ok_or_else(|| anyhow::anyhow!("iPhone 预览窗口尚未准备好"))?;
                                        preview.screenshot_window_handles()
                                    };
                                    crate::video_renderer::IPhoneMirrorPreviewWindow::save_screenshot_with_handles(
                                        preview_hwnd,
                                        parent_hwnd,
                                    )
                                }).await;

                                let _ = this.update(cx, |app, cx| {
                                    app.screenshot_task = None;
                                    match result {
                                        Ok(Some(path)) => {
                                            app.preview_status = format!("截图已保存：{}", path.display());
                                            tracing::info!(path = %path.display(), "Screenshot saved successfully");
                                        }
                                        Ok(None) => {
                                            app.preview_status = "已取消截图保存".to_owned();
                                            tracing::info!("Screenshot save cancelled by user");
                                        }
                                        Err(error) => {
                                            app.preview_status = format!("截图失败：{error:#}");
                                            tracing::error!(error = %format!("{error:#}"), "Screenshot request failed");
                                        }
                                    }
                                    cx.notify();
                                });
                            });
                            this.screenshot_task = Some(task);
                        })),
                )
                .child(
                    Button::new("preview-ocr-recognize")
                        .icon(fluent_icon(include_bytes!("../../assets/fluent/text-recognition-20-regular.svg")))
                        .label("识别文字")
                        .tooltip("抓取当前 iPhone 投屏画面并使用 RapidOCR 识别文字")
                        .ghost()
                        .compact()
                        .disabled(!preview_ready)
                        .on_click(cx.listener(|this, _, _, cx| {
                            // The most recently selected workspace is the only right-side page.
                            this.show_settings = false;
                            this.show_connect_panel = false;
                            this.show_task_menu = false;
                            this.show_task_console = false;
                            this.show_quality_panel = false;
                            this.show_ocr_console = true;
                            if !this.iphonemirror_active {
                                this.ocr_status = "请先连接 iPhone 并开始投屏".to_owned();
                                this.ocr_text.clear();
                                this.ocr_elapsed_ms = None;
                                this.ocr_copy_status.clear();
                                cx.notify();
                                return;
                            }
                            this.ocr_status = "正在抓取投屏画面并识别文字…".to_owned();
                            this.ocr_text.clear();
                            this.ocr_elapsed_ms = None;
                            // Publish progress and the final result in the right-side console.
                            this.ocr_copy_status.clear();
                            let preview_window = Arc::clone(&this.iphonemirror_preview_window);
                            let started_at = std::time::Instant::now();
                            let task = cx.spawn(async move |this, cx| {
                                let result = cx.background_executor().spawn(async move {
                                    let (image, capture_ms) = {
                                        let preview = preview_window.lock()
                                            .map_err(|_| anyhow::anyhow!("iPhone 预览窗口状态暂时不可用"))?;
                                        let preview = preview.as_ref()
                                            .ok_or_else(|| anyhow::anyhow!("iPhone 预览窗口尚未准备好"))?;
                                        preview.capture_for_ocr()?
                                    };
                                    let recognized = crate::automation::recognize_frame(
                                        image, 0,
                                        |frame| rust_phone_control::ocr::recognize_rgb_cached(frame),
                                    );
                                    recognized.map(|(backend, text, performance)| {
                                        (backend, text, performance, capture_ms)
                                    })
                                }).await;
                                let elapsed_ms = started_at.elapsed().as_millis();
                                let _ = this.update(cx, |app, cx| {
                                    app.ocr_elapsed_ms = Some(elapsed_ms);
                                    match result {
                                        Ok((backend, text, performance, capture_ms)) => {
                                            app.ocr_status = if text.trim().is_empty() {
                                                format!(
                                                    "识别完成 · {backend} · 未检测到文字 · 截图 {} ms · 初始化 {} ms · 解码 {} ms · 检测 {} ms · 识别 {} ms · 推理合计 {} ms",
                                                    capture_ms,
                                                    performance.model_init_ms,
                                                    performance.image_decode_ms,
                                                    performance.det_inference_ms,
                                                    performance.rec_inference_ms,
                                                    performance.inference_ms
                                                )
                                            } else {
                                                format!(
                                                    "识别完成 · {backend} · 截图 {} ms · 初始化 {} ms · 解码 {} ms · 检测 {} ms · 识别 {} ms · 推理合计 {} ms",
                                                    capture_ms,
                                                    performance.model_init_ms,
                                                    performance.image_decode_ms,
                                                    performance.det_inference_ms,
                                                    performance.rec_inference_ms,
                                                    performance.inference_ms
                                                )
                                            };
                                            app.ocr_text = text;
                                            app.ocr_copy_status.clear();
                                            tracing::info!(
                                                backend,
                                                text_chars = app.ocr_text.chars().count(),
                                                elapsed_ms,
                                                "Live iPhone preview OCR completed"
                                            );
                                        }
                                        Err(error) => {
                                            app.ocr_status = format!("识别失败：{error:#}");
                                            app.ocr_text.clear();
                                            tracing::warn!(
                                                error = %format!("{error:#}"),
                                                "Live iPhone preview OCR failed"
                                            );
                                        }
                                    }
                                    cx.notify();
                                });
                            });
                            this.ocr_task = Some(task);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("preview-image-settings")
                        .icon(fluent_icon(include_bytes!("../../assets/fluent/image-edit-20-regular.svg")))
                        .label("画质")
                        .tooltip("调整投屏画质")
                        .ghost()
                        .compact()
                        .disabled(!preview_ready)
                        .on_click(cx.listener(|this, _, _, cx| {
                            // Keep the quality workspace exclusive and close other right-side panels.
                            this.show_settings = false;
                            this.show_connect_panel = false;
                            this.show_task_menu = false;
                            this.show_ocr_console = false;
                            this.show_task_console = false;
                            this.show_ocr_details = false;
                            this.show_quality_panel = true;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("preview-bluetooth-control")
                        .icon(fluent_icon(include_bytes!("../../assets/fluent/cursor-20-regular.svg")))
                        .label(bluetooth_label)
                        .tooltip(bluetooth_tooltip)
                        .when(bluetooth_bound, |button| button.primary())
                        .when(!bluetooth_bound, |button| button.ghost())
                        .compact()
                        .disabled(!preview_ready)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let connected = rust_phone_control::input::ble::desktop::connection_state()
                                == rust_phone_control::input::ble::BleConnectionState::Ready;
                            let bound = rust_phone_control::input::ble::desktop::active_device_is_bound();
                            if bound {
                                stop_ble();
                            } else if connected {
                                // Connection settings replace every other workspace page.
                                this.show_connect_panel = false;
                                this.show_task_menu = false;
                                this.show_ocr_console = false;
                                this.show_task_console = false;
                                this.show_quality_panel = false;
                                this.show_ocr_details = false;
                                this.show_settings = true;
                                this.active_navigation = 3;
                                this.active_settings_section = 1;
                            } else {
                                start_ble();
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("preview-task-menu")
                        .icon(fluent_icon(include_bytes!("../../assets/fluent/task-list-20-regular.svg")))
                        .tooltip("任务：打开自动化任务列表")
                        .ghost()
                        .compact()
                        .disabled(!preview_ready)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let open = !this.show_task_menu;
                            this.show_task_menu = open;
                            if open {
                                this.show_settings = false;
                                this.show_connect_panel = false;
                                this.show_ocr_console = false;
                                this.show_task_console = false;
                                this.show_quality_panel = false;
                            }
                            cx.notify();
                        })),
                )
        )
        
}

fn render_task_picker(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    div().flex().flex_col().w(px(360.)).min_w(px(300.)).h_full().min_h(px(0.)).gap_3().p_3().overflow_y_scrollbar()
        .bg(gpui_kit::rgb(0xFFFFFF)).border_l_1().border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            div().flex().items_center().justify_between().h(px(32.))
                .child(div().text_color(gpui_kit::rgb(0x111827)).text_size(px(15.)).font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(Label::new("自动化任务")))
                .child(Button::new("task-panel-close")
                    .icon(fluent_icon(include_bytes!("../../assets/fluent/dismiss-20-regular.svg")))
                    .tooltip("关闭任务面板").ghost().compact()
                    .on_click(cx.listener(|this, _, _, cx| { this.show_task_menu = false; cx.notify(); })))
        )
        .child(
            div().flex().flex_col().gap_2().p_3().rounded(px(9.))
                .bg(gpui_kit::rgb(0xF8FAFC)).border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                .child(div().text_color(gpui_kit::rgb(0x111827)).font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(Label::new("汽水音乐任务")))
                .child(div().text_color(gpui_kit::rgb(0x64748B)).text_size(px(12.))
                    .child(Label::new("自动识别任务入口、广告流程与领奖状态；启动后持续监控投屏画面。")))
                .child(div().text_color(gpui_kit::rgb(0x475569)).text_size(px(12.))
                    .child(Label::new(if app.task_panel.status().is_empty() { "状态：尚未启动" } else { app.task_panel.status() })))
        )
        .child(Button::new("task-qishui-start").label("领时长").primary().compact()
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_task_menu = true; this.show_task_console = false; this.show_ocr_console = false; this.show_quality_panel = false;
                if !this.iphonemirror_active {
                    this.task_panel.set_status("请先连接 iPhone 并开始投屏");
                    this.task_panel.push_log("启动失败：当前没有活动的 iPhone 投屏");
                    cx.notify(); return;
                }
                if this.qishui_task.is_some() { this.task_panel.set_status("汽水音乐任务正在运行"); cx.notify(); return; }
                // Check BLE authorization separately from cursor calibration so
                // an already-bound phone is never incorrectly told to bind again.
                #[cfg(windows)]
                {
                    use rust_phone_control::input::ble::desktop as ble_desktop;
                    let generation = ble_desktop::subscription_generation();
                    if let Err(error) = ble_desktop::ensure_input_ready() {
                        let active = ble_desktop::connected_device_id();
                        let bound = ble_desktop::bound_device_id();
                        let message = format!("启动失败：蓝牙输入未就绪：{error}");
                        this.task_panel.set_status(message.clone());
                        this.task_panel.push_log(format!(
                            "{message}；连接设备 ID={active:?}；绑定设备 ID={bound:?}；HID 状态={:?}；订阅代数={generation}",
                            ble_desktop::connection_state()
                        ));
                        cx.notify();
                        return;
                    }
                    if generation == 0 {
                        let message = "启动失败：蓝牙已绑定，但 iPhone 的 HID 订阅尚未就绪，请重新连接 iPhone 蓝牙鼠标";
                        this.task_panel.set_status(message);
                        this.task_panel.push_log(message);
                        cx.notify();
                        return;
                    }
                }
                if let Err(error) = this.task_panel.start() {
                    this.task_panel.set_status(format!("任务状态错误：{error}"));
                    this.task_panel.push_log(format!("启动失败：{error}"));
                    cx.notify();
                    return;
                }
                this.task_panel.push_log(format!("汽水音乐任务日志文件：{}", crate::automation::TaskPanelState::persistent_log_path().display()));
                let task_config = this.task_config.clone();
                this.task_panel.set_log_limit(task_config.log_limit);
                let interval_seconds = task_config.interval_seconds;
                let save_failed_screenshots = task_config.save_failed_screenshots;
                this.task_panel.set_status("正在执行四角坐标移动校准，完成后识别「领时长」入口");
                this.task_panel.push_log(format!("已启动 {}；先依次移动到屏幕四角（不点击）→ OCR 定位「领时长」→ 单击进入；随后普通页面每 {} 秒监控、直播倒计时自动加速到 300ms；失败截图留存 {}", task_config.task_name, interval_seconds, if save_failed_screenshots { "开启" } else { "关闭" }));
                tracing::info!("OCR page monitor started");
                let preview_window = Arc::clone(&this.iphonemirror_preview_window);
                let pause_flag = Arc::new(AtomicBool::new(false));
                let scheduler = crate::automation::TaskScheduler::new(interval_seconds, Arc::clone(&pause_flag));
                this.qishui_scheduler = Some(scheduler.clone());
                let task = cx.spawn(async move |this, cx| {
                    // Startup calibration: move through four inset screen corners without clicking,
                    // then OCR the live frame and click only the recognized task entry.
                    #[cfg(windows)]
                    let preflight_result: Result<(String, String, f32, f32, f32, f32, f32, u32, u32, u128, u128, bool), anyhow::Error> = async {
                        use rust_phone_control::input::ble::desktop as ble_desktop;
                        let generation = ble_desktop::subscription_generation();
                        if generation == 0 {
                            anyhow::bail!("HID 订阅代数为 0，无法开始四角校准");
                        }
                        let points = [
                            ("左上", 0.15_f64, 0.15_f64),
                            ("右上", 0.85_f64, 0.15_f64),
                            ("左下", 0.15_f64, 0.85_f64),
                            ("右下", 0.85_f64, 0.85_f64),
                        ];
                        for (name, x, y) in points {
                            ble_desktop::ensure_input_ready()
                                .map_err(|error| anyhow::anyhow!("{name}校准前蓝牙输入未就绪：{error}"))?;
                            if ble_desktop::subscription_generation() != generation {
                                anyhow::bail!("四角校准期间 BLE 订阅发生变化，已中止");
                            }
                            rust_phone_control::input::ble::hid_backend::move_to_normalized(x, y)
                                .map_err(|error| anyhow::anyhow!("{name}角移动失败：{error}"))?;
                            cx.background_executor().timer(std::time::Duration::from_millis(400)).await;
                            tracing::info!(corner = name, x, y, "Qishui startup corner calibration move sent");
                            cx.background_executor().timer(std::time::Duration::from_millis(350)).await;
                        }

                        let preview = Arc::clone(&preview_window);
                        let (backend, recognized_text, confidence, pixel_x, pixel_y, normalized_x, normalized_y, frame_width, frame_height, capture_ms, inference_ms, should_click_entry) =
                            cx.background_executor().spawn(async move {
                                let (captured_image, capture_ms) = {
                                    let slot = preview.lock().map_err(|_| anyhow::anyhow!("OCR 截图阶段：预览窗口状态不可用"))?;
                                    let window = slot.as_ref().ok_or_else(|| anyhow::anyhow!("OCR 截图阶段：预览窗口尚未准备好"))?;
                                    anyhow::Context::context(window.capture_for_ocr(), "OCR 截图阶段")?
                                };
                                let frame_width = captured_image.width();
                                let frame_height = captured_image.height();
                                let (backend, text, performance, boxes) =
                                    rust_phone_control::ocr::recognize_rgb_cached_with_boxes(&captured_image)?;
                                if frame_width == 0 || frame_height == 0 {
                                    anyhow::bail!("OCR 截图尺寸无效：{}×{}", frame_width, frame_height);
                                }
                                let homepage_metrics = crate::automation::HomeMetrics::from_ocr_boxes(&boxes);
                                if homepage_metrics.free_listen_limit_reached() {
                                    return Ok::<_, anyhow::Error>((
                                        backend,
                                        format!("免费听时长 {}，已达到 30 天，跳过领时长", homepage_metrics.free_listen_duration.as_deref().unwrap_or("30天")),
                                        1.0, 0.0, 0.0, 0.0, 0.0,
                                        frame_width, frame_height, capture_ms, performance.inference_ms, false,
                                    ));
                                }
                                let matched = crate::automation::propose_qishui_entry_target(
                                    &boxes, frame_width, frame_height, 0.60,
                                )
                                .map_err(|error| anyhow::anyhow!("领时长目标定位失败：{error}"))?
                                .ok_or_else(|| anyhow::anyhow!(
                                    "没有识别到「领时长 / 领取时长 / 继续领」。本次识别结果：{}",
                                    if text.trim().is_empty() { "（无文字）".to_owned() } else { text.clone() }
                                ))?;
                                Ok::<_, anyhow::Error>((
                                    backend, matched.text, matched.confidence,
                                    matched.source_x, matched.source_y,
                                    matched.normalized_x as f64, matched.normalized_y as f64,
                                    frame_width, frame_height, capture_ms, performance.inference_ms, true,
                                ))
                            }).await?;

                        if should_click_entry {
                            ble_desktop::ensure_input_ready()
                                .map_err(|error| anyhow::anyhow!("点击领时长前蓝牙输入未就绪：{error}"))?;
                            if ble_desktop::subscription_generation() != generation {
                                anyhow::bail!("OCR 定位后 BLE 订阅发生变化，已取消点击");
                            }
                            rust_phone_control::input::ble::hid_backend::click_at_normalized(normalized_x, normalized_y)
                                .map_err(|error| anyhow::anyhow!("定位并点击「领时长」失败：{error}"))?;
                        }
                        Ok((
                            backend, recognized_text, confidence, pixel_x, pixel_y,
                            normalized_x as f32, normalized_y as f32,
                            frame_width, frame_height, capture_ms, inference_ms, should_click_entry,
                        ))
                    }.await;

                    #[cfg(windows)]
                    match preflight_result {
                        Ok((backend, text, confidence, px, py, nx, ny, fw, fh, capture_ms, inference_ms, should_click_entry)) => {
                            let message = if should_click_entry {
                                format!(
                                    "四角移动校准完成；已点击入口「{}」：置信度 {:.1}% · OCR 中心 ({:.1},{:.1}) / {}×{} · 归一化 ({:.4},{:.4}) · {} · 截图 {} ms · OCR 推理 {} ms",
                                    text, confidence * 100.0, px, py, fw, fh, nx, ny, backend, capture_ms, inference_ms
                                )
                            } else {
                                format!("四角移动校准完成；{text} · {backend} · 截图 {capture_ms} ms · OCR 推理 {inference_ms} ms")
                            };
                            let _ = this.update(cx, |app, cx| {
                                app.task_panel.push_log(message);
                                if should_click_entry {
                                    app.task_panel.set_status("已点击「领时长」，开始页面监控");
                                    app.task_panel.push_log("入口点击的 BLE 按下/释放报告已完成；后续只进行页面识别与状态监控");
                                } else {
                                    app.task_panel.set_status("免费听时长已达 30 天，跳过「领时长」，继续监控");
                                    app.task_panel.push_log("达到 30 天阈值：本次启动不点击「领时长」");
                                }
                                cx.notify();
                            });
                        }
                        Err(error) => {
                            let message = format!("启动校准或入口点击失败：{error:#}");
                            let _ = this.update(cx, |app, cx| {
                                app.task_panel.fail();
                                app.task_panel.set_status(message.clone());
                                app.task_panel.push_log(message);
                                app.task_panel.push_log("安全保护：未继续启动页面监控；请检查手机当前画面和蓝牙连接");
                                cx.notify();
                            });
                            scheduler.set_paused(true);
                            return;
                        }
                    }

                    let runner = Arc::new(Mutex::new(crate::automation::TaskRunner::new()));
                    let mut consecutive_failures = 0u32;
                    let mut previous_cursor_center: Option<(f32, f32)> = None;
                    let mut previous_frame_was_final_countdown = false;
                    let mut reward_success_close_attempts = 0u8;
                    let mut last_action_signature: Option<(crate::automation::QishuiActionKind, i32, i32)> = None;
                    let mut ad_started_at: Option<std::time::Instant> = None;
                    let mut live_room_started_at: Option<std::time::Instant> = None;
                    let mut reward_started_at: Option<std::time::Instant> = None;
                    let mut completed_ads = 0u32;
                    // After choosing 「领取奖励」 on the retention popup, the app should return
                    // to an ad-video page. Keep this transition pending until OCR confirms AdPlaying.
                    let mut retention_claim_waiting_for_ad_page: Option<std::time::Instant> = None;
                    // The main ad workflow may finish at its daily limit; the entry monitor keeps scanning independently.
                    let mut main_task_stopped_for_daily_limit = false;
                    let mut free_listen_limit_logged = false;
                    // (expected x, expected y, BLE generation, remaining capture attempts)
                    let mut pending_pointer_verification: Option<(f32, f32, u64, u8)> = None;
                    loop {
                        if scheduler.is_paused() {
                            cx.background_executor().timer(scheduler.pause_poll_interval()).await;
                            continue;
                        }
                        let preview = Arc::clone(&preview_window);
                        let frame_runner = Arc::clone(&runner);
                        let previous_cursor = previous_cursor_center;
                        let result = cx.background_executor().spawn(async move {
                            let (frame, _capture_ms) = {
                                let slot = preview.lock().map_err(|_| anyhow::anyhow!("截图阶段：预览窗口状态不可用"))?;
                                let window = slot.as_ref().ok_or_else(|| anyhow::anyhow!("截图阶段：预览窗口尚未准备好"))?;
                                anyhow::Context::context(window.capture_for_ocr(), "截图阶段")?
                            };
                            let frame_width = frame.width();
                            let frame_height = frame.height();
                            let cursor_frame = frame.clone();
                            let update = frame_runner
                                .lock()
                                .map_err(|_| anyhow::anyhow!("任务执行器状态不可用"))?
                                .process_frame(
                                    frame,
                                    save_failed_screenshots,
                                    |image| rust_phone_control::ocr::recognize_rgb_cached_with_boxes(image)
                                        .map(|(backend, text, performance, boxes)| (backend, text, performance.inference_ms, boxes)),
                                )
                                .map_err(|error| anyhow::anyhow!("OCR阶段：{error}"))?;
                            let final_countdown = crate::automation::qishui_final_countdown_active(&update.boxes);
                            let cursor_detection = if final_countdown {
                                None
                            } else {
                                crate::automation::detect_cursor_in_rgb_image_near(
                                    &cursor_frame,
                                    if previous_frame_was_final_countdown { None } else { previous_cursor },
                                ).ok().flatten()
                            };
                            Ok::<_, anyhow::Error>((update, cursor_detection, final_countdown, frame_width, frame_height))
                        }).await;
                        let mut scan_interval_ms = scheduler.interval().as_millis() as u64;
                        match result {
                            Ok((update, cursor_detection, final_countdown, frame_width, frame_height)) => {
                                previous_frame_was_final_countdown = final_countdown;
                                if final_countdown {
                                    tracing::info!("Qishui final countdown detected; preserving last known BLE pointer position and skipping visual cursor detection");
                                }
                                if let Some(cursor) = cursor_detection {
                                    previous_cursor_center = Some((cursor.center_x, cursor.center_y));
                                    tracing::debug!(
                                        x = cursor.center_x,
                                        y = cursor.center_y,
                                        radius = cursor.radius,
                                        score = cursor.score,
                                        "OpenCV detected iOS pointer"
                                    );
                                }
                                consecutive_failures = 0;
                                scan_interval_ms = crate::automation::qishui_scan_interval_ms(
                                    &update.boxes,
                                    scheduler.interval().as_millis() as u64,
                                );
                                let now = std::time::Instant::now();
                                let page_summary = update.update.summary.as_str();
                                let is_ad_video_page = page_summary.contains("AdPlaying");
                                let mut retention_transition_message: Option<String> = None;
                                if let Some(claimed_at) = retention_claim_waiting_for_ad_page {
                                    if is_ad_video_page {
                                        retention_transition_message = Some("挽留奖励领取成功：已通过 OCR 确认重新进入广告视频页面，继续执行视频倒计时与后续领取流程".to_owned());
                                        retention_claim_waiting_for_ad_page = None;
                                    } else if claimed_at.elapsed() >= std::time::Duration::from_secs(20) {
                                        retention_transition_message = Some(format!("领取奖励后 20 秒内未识别到广告视频页面（当前：{page_summary}）；继续监控，不重复点击领取奖励"));
                                        retention_claim_waiting_for_ad_page = None;
                                    }
                                }
                                let daily_limit_reached = page_summary.contains("DailyLimitReached");
                                let newly_reached_daily_limit = daily_limit_reached && !main_task_stopped_for_daily_limit;
                                if daily_limit_reached { main_task_stopped_for_daily_limit = true; }
                                let free_listen_limit_reached = update.update.metrics.free_listen_limit_reached();
                                let newly_reached_free_listen_limit = free_listen_limit_reached && !free_listen_limit_logged;
                                if free_listen_limit_reached { free_listen_limit_logged = true; }
                                let mut flow_timeout_messages = Vec::new();
                                if page_summary.contains("AdPlaying") {
                                    let started = ad_started_at.get_or_insert(now);
                                    if started.elapsed() >= std::time::Duration::from_secs(120) {
                                        flow_timeout_messages.push("广告播放超时（120 秒），按参考流程返回空闲监控".to_owned());
                                        ad_started_at = None;
                                    }
                                } else {
                                    ad_started_at = None;
                                }
                                if page_summary.contains("LiveRoom") {
                                    let started = live_room_started_at.get_or_insert(now);
                                    if started.elapsed() >= std::time::Duration::from_secs(20) {
                                        flow_timeout_messages.push("直播间退出超时（20 秒），停止本轮直播间处理并继续监控".to_owned());
                                        live_room_started_at = None;
                                    }
                                } else {
                                    live_room_started_at = None;
                                }
                                if page_summary.contains("RewardActionPopup") {
                                    let started = reward_started_at.get_or_insert(now);
                                    if started.elapsed() >= std::time::Duration::from_secs(15) {
                                        flow_timeout_messages.push("奖励弹窗超时（15 秒），返回普通页面监控".to_owned());
                                        reward_started_at = None;
                                    }
                                } else {
                                    reward_started_at = None;
                                }
                                let frame_is_reward_success = update.update.summary.contains("RewardSuccessPopup");
                                let should_dismiss_reward_success = frame_is_reward_success && reward_success_close_attempts < 3;
                                if !frame_is_reward_success {
                                    reward_success_close_attempts = 0;
                                }
                                // A page transition invalidates any pointer target from the previous
                                // screen. In particular, never keep correcting toward the old
                                // “领取成功 ×” coordinate after the retention offer appears.
                                if page_summary.contains("ContinueWatchingPopup") {
                                    if pending_pointer_verification.take().is_some() {
                                        tracing::info!("Discarded stale pointer verification after entering retention popup");
                                    }
                                }
                                let _ = this.update(cx, |app, cx| {
                                    app.task_panel.record_frame();
                                    let frame_metrics = crate::automation::HomeMetrics::from_ocr_boxes(&update.boxes);
                                    app.latest_ocr_boxes = update.boxes;
                                    app.qishui_metrics.update_from(&frame_metrics);

                                    // Verify a previous OCR-directed move against a NEW screenshot.
                                    // The screenshot used to issue the move is necessarily stale.
                                    if let Some((expected_x, expected_y, expected_generation, attempts_left)) =
                                        pending_pointer_verification.take()
                                    {
                                        let current_generation =
                                            rust_phone_control::input::ble::desktop::subscription_generation();
                                        if current_generation != expected_generation {
                                            app.task_panel.push_log("鼠标落点校验取消：蓝牙订阅代次已变化");
                                        } else if let Some(cursor) = cursor_detection {
                                            let dx = cursor.center_x - expected_x;
                                            let dy = cursor.center_y - expected_y;
                                            let error_px = (dx * dx + dy * dy).sqrt();
                                            if error_px <= 24.0 {
                                                app.task_panel.push_log(format!(
                                                    "鼠标落点校验通过：目标 ({:.1}, {:.1})，实际 ({:.1}, {:.1})，直线误差 {:.1}px（阈值 24px）",
                                                    expected_x, expected_y, cursor.center_x, cursor.center_y, error_px
                                                ));
                                            } else if attempts_left > 1
                                                && current_generation == expected_generation
                                                && rust_phone_control::input::ble::desktop::ensure_input_ready().is_ok()
                                            {
                                                let nx = (expected_x / frame_width.max(1) as f32).clamp(0.0, 1.0);
                                                let ny = (expected_y / frame_height.max(1) as f32).clamp(0.0, 1.0);
                                                match rust_phone_control::input::ble::hid_backend::move_to_normalized(nx as f64, ny as f64) {
                                                    Ok(()) => {
                                                        pending_pointer_verification = Some((
                                                            expected_x, expected_y, expected_generation, attempts_left - 1,
                                                        ));
                                                        app.task_panel.push_log(format!(
                                                            "鼠标落点偏差 {:.1}px，已发送第 {} 次视觉纠偏移动",
                                                            error_px, 4 - attempts_left + 1
                                                        ));
                                                    }
                                                    Err(error) => app.task_panel.push_log(format!(
                                                        "鼠标视觉纠偏失败：{error}"
                                                    )),
                                                }
                                            } else {
                                                app.task_panel.push_log(format!(
                                                    "鼠标落点校验未通过：目标 ({:.1}, {:.1})，实际 ({:.1}, {:.1})，误差 {:.1}px；已达到纠偏次数上限",
                                                    expected_x, expected_y, cursor.center_x, cursor.center_y, error_px
                                                ));
                                            }
                                        } else if attempts_left > 1 {
                                            pending_pointer_verification =
                                                Some((expected_x, expected_y, expected_generation, attempts_left - 1));
                                            app.task_panel.push_log(format!(
                                                "鼠标落点校验：本帧未检测到圆点，剩余 {} 次截图机会",
                                                attempts_left - 1
                                            ));
                                        } else {
                                            app.task_panel.push_log("鼠标落点校验失败：连续截图未检测到鼠标圆点");
                                        }
                                    }
                                    // Print OCR text boxes with source-frame coordinates for visual verification.
                                    if app.latest_ocr_boxes.is_empty() {
                                        app.task_panel.push_log("OCR 坐标：本帧没有识别到文字框");
                                    } else {
                                        for item in app.latest_ocr_boxes.iter().take(30) {
                                            app.task_panel.push_log(format!(
                                                "OCR 坐标：「{}」置信度 {:.1}% | 左上 ({:.1},{:.1}) | 尺寸 {:.1}×{:.1} | 中心 ({:.1},{:.1})",
                                                item.text,
                                                item.confidence * 100.0,
                                                item.left,
                                                item.top,
                                                item.width,
                                                item.height,
                                                item.left + item.width / 2.0,
                                                item.top + item.height / 2.0
                                            ));
                                        }
                                        if app.latest_ocr_boxes.len() > 30 {
                                            app.task_panel.push_log(format!(
                                                "OCR 坐标：本帧共 {} 个文字框，仅显示前 30 个",
                                                app.latest_ocr_boxes.len()
                                            ));
                                        }
                                    }
                                    app.task_panel.set_status(update.update.summary.clone());
                                    app.task_panel.push_log(update.update.summary);
                                    app.task_panel.push_logs(update.update.entries);
                                    for message in flow_timeout_messages {
                                        app.task_panel.push_log(message);
                                    }
                                    if let Some(message) = retention_transition_message {
                                        app.task_panel.push_log(message);
                                    }
                                    if let Some(cursor) = cursor_detection {
                                        app.task_panel.push_log(format!(
                                            "OpenCV 鼠标检测：中心 ({:.1}, {:.1})；半径 {:.1}px；候选评分 {:.2}",
                                            cursor.center_x, cursor.center_y, cursor.radius, cursor.score
                                        ));
                                    } else if final_countdown {
                                        app.task_panel.push_log("广告最后 5 秒：页面隐藏鼠标圆点，保留上次有效坐标；继续 OCR 定位，不等待圆点出现");
                                    } else {
                                        app.task_panel.push_log("OpenCV 暂未可靠检测到鼠标圆点，本帧不进行视觉纠偏");
                                    }

                                    // In the local mock-app task, move the BLE cursor to the
                                    // left edge of the OCR match. This sends pointer movement
                                    // only; it never emits a mouse-button/click event.
                                    #[cfg(windows)]
                                    {
                                        let generation = rust_phone_control::input::ble::desktop::subscription_generation();
                                        let input_ready = rust_phone_control::input::ble::desktop::ensure_input_ready().is_ok();
                                        let calibration_matches = generation != 0
                                            && generation == app.pointer_calibration_generation;
                                        // Closing a confirmed reward popup is an absolute BLE action.
                                        // It must not depend on the optional visual pointer-tracking object.
                                        let allow_reward_close_without_calibration =
                                            should_dismiss_reward_success && input_ready && generation != 0;
                                        if input_ready && generation != 0
                                            && (calibration_matches || allow_reward_close_without_calibration)
                                        {
                                            // Rebase tracked cursor only when a calibration object and a
                                            // fresh visual cursor are both available. Absolute OCR actions
                                            // below remain available without this optional tracker.
                                            if let (Some(pointer), Some(cursor)) =
                                                (app.pointer_calibration.as_mut(), cursor_detection)
                                            {
                                                if calibration_matches {
                                                    if let Err(error) = pointer.observe_position(cursor.center_x, cursor.center_y) {
                                                        app.task_panel.push_log(format!("视觉坐标同步失败：{error}"));
                                                        cx.notify();
                                                        return;
                                                    }
                                                    app.task_panel.push_log(format!(
                                                        "视觉坐标已同步：鼠标圆点 ({:.1}, {:.1}) → 跟踪坐标 ({}, {})",
                                                        cursor.center_x,
                                                        cursor.center_y,
                                                        pointer.current_position().map_or(0, |p| p.x),
                                                        pointer.current_position().map_or(0, |p| p.y)
                                                    ));
                                                }
                                            } else if cursor_detection.is_none() && should_dismiss_reward_success {
                                                app.task_panel.push_log("领取成功弹窗：不依赖鼠标圆点或指针跟踪对象，直接使用已就绪 BLE 绝对坐标定位");
                                            } else if cursor_detection.is_none() {
                                                app.task_panel.push_log("本帧未检测到鼠标圆点；仍可使用已校准 BLE 的绝对坐标执行 OCR 目标定位，随后校验落点");
                                            }
                                                // One action per OCR frame, following the reference watcher's global priority.
                                                // All actions are sent only through the explicitly bound BLE HID peer.
                                                // 任务一达到免费听 30 天后切换到任务二：只识别「去签到」，
                                                // 不再触发广告领奖、直播处理或重新进入「领时长」。
                                                let action = if app.qishui_metrics.free_listen_limit_reached() {
                                                    crate::automation::plan_qishui_sign_in_action(
                                                        &app.latest_ocr_boxes, frame_width, frame_height,
                                                    )
                                                } else {
                                                    crate::automation::plan_qishui_action(
                                                        &app.latest_ocr_boxes, frame_width, frame_height,
                                                    ).filter(|action| {
                                                        !main_task_stopped_for_daily_limit
                                                            || action.kind == crate::automation::QishuiActionKind::EnterAd
                                                    })
                                                };
                                                if let Some(action) = action {
                                                    let signature = (
                                                        action.kind,
                                                        action.x.round() as i32,
                                                        action.y.round() as i32,
                                                    );
                                                    let retry_reward_success = action.kind == crate::automation::QishuiActionKind::CloseRewardSuccess
                                                        && reward_success_close_attempts < 3;
                                                    if last_action_signature != Some(signature) || retry_reward_success {
                                                        if cursor_detection.is_none() {
                                                            app.task_panel.push_log(format!(
                                                                "视觉圆点未检测到：仍尝试绝对定位「{}」，发送后继续校验实际落点",
                                                                action.label
                                                            ));
                                                        }
                                                        let reward_close_can_bypass_calibration =
                                                            should_dismiss_reward_success
                                                                && action.kind == crate::automation::QishuiActionKind::CloseRewardSuccess;
                                                        if generation == 0
                                                            || (!calibration_matches && !reward_close_can_bypass_calibration)
                                                            || !input_ready
                                                        {
                                                            app.task_panel.push_log(format!(
                                                                "自动操作取消：识别到「{}」，但 BLE 未就绪或订阅代次不匹配",
                                                                action.label
                                                            ));
                                                        } else {
                                                            let nx = (action.x / frame_width.max(1) as f32).clamp(0.0, 1.0);
                                                            let ny = (action.y / frame_height.max(1) as f32).clamp(0.0, 1.0);
                                                            match rust_phone_control::input::ble::hid_backend::click_at_normalized(
                                                                nx as f64, ny as f64,
                                                            ) {
                                                                Ok(()) => {
                                                                    last_action_signature = Some(signature);
                                                                    pending_pointer_verification = Some((
                                                                        action.x, action.y, generation, 3,
                                                                    ));
                                                                    if action.kind == crate::automation::QishuiActionKind::CloseRewardSuccess {
                                                                        reward_success_close_attempts = reward_success_close_attempts.saturating_add(1);
                                                                        app.task_panel.push_log(format!(
                                                                            "领取成功区域点击尝试：{}/3",
                                                                            reward_success_close_attempts
                                                                        ));
                                                                    }
                                                                    match action.kind {
                                                                        crate::automation::QishuiActionKind::ClaimReward => {
                                                                            completed_ads = completed_ads.saturating_add(1);
                                                                            reward_started_at = None;
                                                                            ad_started_at = Some(std::time::Instant::now());
                                                                            app.task_panel.push_log(format!(
                                                                                "已完成第 {completed_ads} 个广告，等待下一条广告加载"
                                                                            ));
                                                                        }
                                                                        crate::automation::QishuiActionKind::RetentionClaimReward => {
                                                                            reward_started_at = None;
                                                                            ad_started_at = Some(std::time::Instant::now());
                                                                            retention_claim_waiting_for_ad_page = Some(std::time::Instant::now());
                                                                            app.task_panel.push_log("已点击挽留弹窗「领取奖励」；等待 OCR 确认重新进入广告视频页面");
                                                                        }
                                                                        crate::automation::QishuiActionKind::EnterAd
                                                                        | crate::automation::QishuiActionKind::ContinueWatching => {
                                                                            ad_started_at = Some(std::time::Instant::now());
                                                                        }
                                                                        crate::automation::QishuiActionKind::GoSignIn => {
                                                                            app.task_panel.set_status("任务一已完成：免费听时长达到 30 天；任务二已点击「去签到」，等待签到页面");
                                                                            app.task_panel.push_log("任务二：已识别「去签到」，BLE 点击报告已完成，等待页面确认");
                                                                        }
                                                                        _ => {}
                                                                    }
                                                                    app.task_panel.push_log(format!(
                                                                        "汽水自动操作：{:?} · 「{}」置信度 {:.1}% · 目标 ({:.1},{:.1}) / {}×{} · BLE 原子定位点击的按下/释放报告已完成，等待页面确认",
                                                                        action.kind, action.label, action.confidence * 100.0,
                                                                        action.x, action.y, frame_width, frame_height
                                                                    ));
                                                                    tracing::info!(
                                                                        action = ?action.kind,
                                                                        label = %action.label,
                                                                        confidence = action.confidence,
                                                                        x = action.x,
                                                                        y = action.y,
                                                                        "Qishui atomic BLE click reports completed"
                                                                    );
                                                                }
                                                                Err(error) => app.task_panel.push_log(format!(
                                                                    "汽水自动操作失败：「{}」的 BLE 定位点击未能完成：{error}",
                                                                    action.label
                                                                )),
                                                            }
                                                        }
                                                    } else {
                                                        app.task_panel.push_log(format!(
                                                            "汽水状态机：当前「{}」动作已发送，等待页面状态变化，不重复点击",
                                                            action.label
                                                        ));
                                                    }
                                                } else {
                                                    last_action_signature = None;
                                                }
                                        } else if should_dismiss_reward_success {
                                            app.task_panel.push_log(format!(
                                                "领取成功弹窗已识别，但 BLE 暂不可执行：input_ready={} generation={} calibration_generation={}",
                                                input_ready, generation, app.pointer_calibration_generation
                                            ));
                                        } else if app.latest_ocr_boxes.iter().any(|item| item.text.contains("领时长")) {
                                            let message = "已识别「领时长」，但鼠标尚未校准；请先在设置 → 控制中校准鼠标位置";
                                            if app.pointer_calibration_status != message {
                                                app.pointer_calibration_status = message.to_owned();
                                                app.task_panel.push_log(message);
                                            }
                                        }
                                    }
                                    if daily_limit_reached {
                                        app.task_panel.set_status("主任务今日已达上限；「领时长」独立监控仍在运行");
                                        if newly_reached_daily_limit {
                                            app.task_panel.push_log("主广告任务达到每日上限，已停止主任务动作；继续独立扫描「领时长」入口");
                                        }
                                    } else if main_task_stopped_for_daily_limit {
                                        app.task_panel.set_status("主广告任务已因每日上限停止；「领时长」独立监控仍在运行");
                                    }
                                    if newly_reached_free_listen_limit {
                                        app.task_panel.set_status("任务一完成：免费听时长已达到 30 天；正在执行任务二，识别「去签到」");
                                        app.task_panel.push_log("任务一完成：免费听时长达到 30 天，已停止所有领时长/广告动作；任务二开始扫描「去签到」");
                                    }
                                    cx.notify();
                                });
                            }
                            Err(error) => {
                                consecutive_failures = consecutive_failures.saturating_add(1);
                                let message = format!("截图或 OCR 失败（连续 {consecutive_failures}/5）：{error:#}");
                                let should_stop = consecutive_failures >= 5;
                                let _ = this.update(cx, |app, cx| {
                                    let stage = if message.contains("截图阶段") { crate::automation::TaskFailureStage::Capture } else if message.contains("OCR阶段") { crate::automation::TaskFailureStage::Ocr } else { crate::automation::TaskFailureStage::Other };
                                    app.task_panel.record_failure(stage);
                                    if should_stop {
                                        app.task_panel.fail();
                                        app.task_panel.set_status("任务已自动停止：连续 5 次截图或 OCR 失败");
                                        app.task_panel.push_log("错误保护已触发：连续失败达到 5 次，任务状态标记为失败");
                                        let record = crate::automation::TaskHistoryRecord::from_panel(
                                            app.task_config.task_name.clone(),
                                            &app.task_panel,
                                            "Failed",
                                            app.task_panel.status().to_owned(),
                                        );
                                        match crate::automation::TaskHistoryStore::new().append(record.clone()) {
                                            Ok(()) => app.task_history = Some(record),
                                            Err(error) => app.task_panel.push_log(format!("任务历史保存失败：{error}")),
                                        }
                                    } else {
                                        app.task_panel.set_status(message.clone());
                                    }
                                    app.task_panel.push_log(message);
                                    cx.notify();
                                });
                                if should_stop {
                                    scheduler.set_paused(true);
                                    break;
                                }
                            }
                        }
                        cx.background_executor().timer(std::time::Duration::from_millis(scan_interval_ms)).await;
                    }
                });
                this.qishui_task = Some(task); cx.notify();
            })))
        .child(Button::new("task-qishui-stop").label("停止任务").ghost().compact()
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(task) = this.qishui_task.take() {
                    // Cancelling the OCR loop does not cancel HID reports already queued
                    // on the BLE worker. Queue neutral reports after the task is dropped
                    // so a drag/click cannot leave a button held for the next run.
                    drop(task);
                    #[cfg(windows)]
                    if let Err(error) = rust_phone_control::input::ble::desktop::invalidate_pending_inputs_and_release_all() {
                        this.task_panel.push_log(format!("停止任务时释放 HID 输入失败：{error:#}"));
                    } else {
                        this.task_panel.push_log("停止任务：已请求释放鼠标按键和键盘状态");
                    }
                    if let Some(scheduler) = this.qishui_scheduler.take() {
                        scheduler.set_paused(false);
                    }
                    if matches!(this.task_panel.runtime_state(), phone_automation::RuntimeState::Running | phone_automation::RuntimeState::Paused) {
                        let _ = this.task_panel.stop();
                        this.task_panel.set_status("任务已停止");
                        this.task_panel.push_log("已停止页面监控");
                        let record = crate::automation::TaskHistoryRecord::from_panel(
                            this.task_config.task_name.clone(),
                            &this.task_panel,
                            "Stopped",
                            this.task_panel.status().to_owned(),
                        );
                        match crate::automation::TaskHistoryStore::new().append(record.clone()) {
                            Ok(()) => this.task_history = Some(record),
                            Err(error) => this.task_panel.push_log(format!("任务历史保存失败：{error}")),
                        }
                    }
                    tracing::info!("Qishui Music task monitor stopped");
                }
                this.show_task_menu = true; this.show_task_console = false; cx.notify();
            })))
        .child(
            div().flex().flex_col().gap_2()
                .child(Button::new("task-qishui-listen").label("监听任务").ghost().compact()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_task_menu = true; this.show_task_console = false; this.show_ocr_console = false; this.show_quality_panel = false;
                        if !this.iphonemirror_active {
                            this.task_panel.set_status("请先连接 iPhone 并开始投屏");
                            this.task_panel.push_log("监听任务启动失败：当前没有活动的 iPhone 投屏");
                            cx.notify();
                            return;
                        }
                        #[cfg(windows)]
                        {
                            let preview = Arc::clone(&this.iphonemirror_preview_window);
                            this.task_panel.set_status("正在监听：截图并识别当前汽水音乐页面…");
                            this.task_panel.push_log("监听任务：执行一次 OCR 页面观察；不移动鼠标、不点击");
                            let task = cx.spawn(async move |this, cx| {
                                let result = cx.background_executor().spawn(async move {
                                    let (frame, capture_ms) = {
                                        let slot = preview.lock().map_err(|_| anyhow::anyhow!("预览窗口状态不可用"))?;
                                        let window = slot.as_ref().ok_or_else(|| anyhow::anyhow!("预览窗口尚未准备好"))?;
                                        window.capture_for_ocr()?
                                    };
                                    let width = frame.width();
                                    let height = frame.height();
                                    let (backend, text, performance, boxes) =
                                        rust_phone_control::ocr::recognize_rgb_cached_with_boxes(&frame)?;
                                    let observation = crate::automation::QishuiObservation::from_ocr(&boxes, width, height);
                                    Ok::<_, anyhow::Error>((backend, text, performance.inference_ms, capture_ms, observation))
                                }).await;
                                let _ = this.update(cx, |app, cx| {
                                    match result {
                                        Ok((backend, text, inference_ms, capture_ms, observation)) => {
                                            let status = format!(
                                                "监听完成：免费听 {} · 领时长入口 {} · 去签到入口 {}",
                                                observation.free_listen_duration.as_deref().unwrap_or("未识别"),
                                                if observation.claim_entry_detected { "已识别" } else { "未识别" },
                                                if observation.sign_in_entry_detected { "已识别" } else { "未识别" }
                                            );
                                            app.task_panel.set_status(status.clone());
                                            app.task_panel.push_log(format!("{status}；{}；截图 {} ms，OCR {} ms", backend, capture_ms, inference_ms));
                                            if !text.trim().is_empty() {
                                                app.task_panel.push_log(format!("OCR：{}", text.replace('\n', " | ")));
                                            }
                                        }
                                        Err(error) => {
                                            let message = format!("监听识别失败：{error:#}");
                                            app.task_panel.set_status(message.clone());
                                            app.task_panel.push_log(message);
                                        }
                                    }
                                    cx.notify();
                                });
                            });
                            this.ocr_task = Some(task);
                        }
                        #[cfg(not(windows))]
                        this.task_panel.set_status("监听任务仅支持 Windows");
                        cx.notify();
                    })))
                .child(Button::new("task-qishui-check-in").label("去签到").ghost().compact()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_task_menu = true;
                        if !this.iphonemirror_active {
                            this.task_panel.set_status("请先连接 iPhone 并开始投屏");
                            this.task_panel.push_log("去签到任务启动失败：当前没有活动的 iPhone 投屏");
                            cx.notify();
                            return;
                        }
                        #[cfg(windows)]
                        {
                            use rust_phone_control::input::ble::desktop as ble_desktop;
                            if let Err(error) = ble_desktop::ensure_input_ready() {
                                let message = format!("去签到失败：蓝牙输入未就绪：{error}");
                                this.task_panel.set_status(message.clone());
                                this.task_panel.push_log(message);
                                cx.notify();
                                return;
                            }
                            let generation = ble_desktop::subscription_generation();
                            let preview = Arc::clone(&this.iphonemirror_preview_window);
                            this.task_panel.set_status("正在识别「去签到」入口…");
                            this.task_panel.push_log("去签到任务：只在 OCR 明确识别到「去签到」时移动并点击");
                            let task = cx.spawn(async move |this, cx| {
                                let result = cx.background_executor().spawn(async move {
                                    let (frame, _) = {
                                        let slot = preview.lock().map_err(|_| anyhow::anyhow!("预览窗口状态不可用"))?;
                                        let window = slot.as_ref().ok_or_else(|| anyhow::anyhow!("预览窗口尚未准备好"))?;
                                        window.capture_for_ocr()?
                                    };
                                    let width = frame.width();
                                    let height = frame.height();
                                    let (_, _, _, boxes) = rust_phone_control::ocr::recognize_rgb_cached_with_boxes(&frame)?;
                                    let action = crate::automation::plan_check_in_task(&boxes, width, height)
                                        .ok_or_else(|| anyhow::anyhow!("当前画面未识别到「去签到」，未执行点击"))?;
                                    Ok::<_, anyhow::Error>((action, width, height))
                                }).await;
                                let result = match result {
                                    Ok((action, width, height)) => {
                                        if let Err(error) = ble_desktop::ensure_input_ready() {
                                            Err(anyhow::anyhow!("点击前蓝牙输入未就绪：{error}"))
                                        } else if ble_desktop::subscription_generation() != generation {
                                            Err(anyhow::anyhow!("BLE 连接已变化，已取消签到点击"))
                                        } else {
                                            let nx = (action.x / width.max(1) as f32).clamp(0.0, 1.0) as f64;
                                            let ny = (action.y / height.max(1) as f32).clamp(0.0, 1.0) as f64;
                                            rust_phone_control::input::ble::hid_backend::click_at_normalized(nx, ny)
                                                .map_err(|error| anyhow::anyhow!("定位并点击去签到入口失败：{error}"))
                                                .map(|_| format!("已识别并点击「去签到」：OCR 坐标 ({:.0},{:.0})", action.x, action.y))
                                        }
                                    }
                                    Err(error) => Err(error),
                                };
                                let _ = this.update(cx, |app, cx| {
                                    match result {
                                        Ok(message) => {
                                            app.task_panel.set_status(message.clone());
                                            app.task_panel.push_log(message);
                                        }
                                        Err(error) => {
                                            let message = format!("去签到：{error:#}");
                                            app.task_panel.set_status(message.clone());
                                            app.task_panel.push_log(message);
                                        }
                                    }
                                    cx.notify();
                                });
                            });
                            this.ocr_task = Some(task);
                        }
                        #[cfg(not(windows))]
                        this.task_panel.set_status("去签到任务仅支持 Windows");
                        cx.notify();
                    })))
                .child(Button::new("task-qishui-browse").label("去逛街").ghost().compact()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_task_menu = true;
                        this.show_task_console = false;
                        this.show_ocr_console = false;
                        this.show_quality_panel = false;
                        if !this.iphonemirror_active {
                            this.task_panel.set_status("请先连接 iPhone 并开始投屏");
                            this.task_panel.push_log("去逛街任务启动失败：当前没有活动的 iPhone 投屏");
                            cx.notify();
                            return;
                        }
                        if this.qishui_task.is_some() {
                            this.task_panel.set_status("已有汽水音乐任务正在运行，请先停止当前任务");
                            cx.notify();
                            return;
                        }
                        #[cfg(windows)]
                        {
                            use rust_phone_control::input::ble::desktop as ble_desktop;
                            if let Err(error) = ble_desktop::ensure_input_ready() {
                                let message = format!("去逛街启动失败：蓝牙输入未就绪：{error}");
                                this.task_panel.set_status(message.clone());
                                this.task_panel.push_log(message);
                                cx.notify();
                                return;
                            }
                            let generation = ble_desktop::subscription_generation();
                            if generation == 0 {
                                this.task_panel.set_status("去逛街启动失败：HID 订阅尚未就绪");
                                cx.notify();
                                return;
                            }
                            if let Err(error) = this.task_panel.start() {
                                this.task_panel.set_status(format!("任务状态错误：{error}"));
                                cx.notify();
                                return;
                            }
                            let preview = Arc::clone(&this.iphonemirror_preview_window);
                            this.task_panel.set_status("去逛街：正在识别福利中心每日进度");
                            this.task_panel.push_log("去逛街任务已启动：识别每日进度与入口；进入后每 3 秒滚动，倒计时归零并识别到左上角返回后退出");
                            let task = cx.spawn(async move |this, cx| {
                                let mut flow = crate::automation::QishuiBrowseFlow::default();
                                let started = std::time::Instant::now();
                                let mut failures = 0u8;
                                loop {
                                    if let Err(error) = ble_desktop::ensure_input_ready() {
                                        let message = format!("去逛街已暂停：蓝牙输入不可用：{error}");
                                        let _ = this.update(cx, |app, cx| {
                                            app.task_panel.set_status(message.clone());
                                            app.task_panel.push_log(message);
                                            cx.notify();
                                        });
                                        break;
                                    }
                                    if ble_desktop::subscription_generation() != generation {
                                        let _ = this.update(cx, |app, cx| {
                                            app.task_panel.set_status("去逛街已停止：BLE 设备连接发生变化");
                                            app.task_panel.push_log("安全保护：BLE 订阅代数变化，未继续向其他设备发送操作");
                                            cx.notify();
                                        });
                                        break;
                                    }
                                    let preview_for_capture = Arc::clone(&preview);
                                    let observed = cx.background_executor().spawn(async move {
                                        let (frame, capture_ms) = {
                                            let slot = preview_for_capture.lock()
                                                .map_err(|_| anyhow::anyhow!("预览窗口状态不可用"))?;
                                            let window = slot.as_ref()
                                                .ok_or_else(|| anyhow::anyhow!("预览窗口尚未准备好"))?;
                                            window.capture_for_ocr()?
                                        };
                                        let width = frame.width();
                                        let height = frame.height();
                                        let (backend, text, performance, boxes) =
                                            rust_phone_control::ocr::recognize_rgb_cached_with_boxes(&frame)?;
                                        Ok::<_, anyhow::Error>((width, height, boxes, backend, text, capture_ms, performance.inference_ms))
                                    }).await;

                                    let (width, height, boxes, backend, recognized_text, capture_ms, inference_ms) =
                                        match observed {
                                            Ok(value) => { failures = 0; value }
                                            Err(error) => {
                                                failures = failures.saturating_add(1);
                                                let message = format!("去逛街截图/OCR 失败（{failures}/5）：{error:#}");
                                                let _ = this.update(cx, |app, cx| {
                                                    app.task_panel.set_status(message.clone());
                                                    app.task_panel.push_log(message);
                                                    cx.notify();
                                                });
                                                if failures >= 5 { break; }
                                                cx.background_executor().timer(std::time::Duration::from_millis(900)).await;
                                                continue;
                                            }
                                        };

                                    let now_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                                    let action = match flow.phase() {
                                        crate::automation::BrowsePhase::AwaitingBrowsePage
                                        | crate::automation::BrowsePhase::Browsing
                                        | crate::automation::BrowsePhase::ReadyToReturn =>
                                            flow.observe_browse_page(&boxes, width, height, now_ms),
                                        crate::automation::BrowsePhase::Finished =>
                                            crate::automation::BrowseAction::StopDailyLimit,
                                        crate::automation::BrowsePhase::NeedsAttention =>
                                            crate::automation::BrowseAction::PauseForReview,
                                        _ => flow.observe_task_center(&boxes, width, height),
                                    };

                                    let mut status: Option<String> = None;
                                    let mut log: Option<String> = None;
                                    let mut should_stop = false;
                                    match action {
                                        crate::automation::BrowseAction::TapGoBrowse { x, y } => {
                                            let frame_width = width.max(1) as f32;
                                            let frame_height = height.max(1) as f32;
                                            let nx = (x / frame_width).clamp(0.0, 1.0) as f64;
                                            let ny = (y / frame_height).clamp(0.0, 1.0) as f64;
                                            let click_result = (|| -> anyhow::Result<()> {
                                                ble_desktop::ensure_input_ready()
                                                    .map_err(|error| anyhow::anyhow!("点击前 BLE 未就绪：{error}"))?;
                                                if ble_desktop::subscription_generation() != generation {
                                                    anyhow::bail!("点击前 BLE 订阅代次已变化");
                                                }
                                                rust_phone_control::input::ble::hid_backend::click_at_normalized(nx, ny)
                                                    .map_err(|error| anyhow::anyhow!("定位并点击任务入口失败：{error}"))?;
                                                tracing::info!(
                                                    ocr_x = x, ocr_y = y, frame_width, frame_height, nx, ny,
                                                    "Qishui 去逛街通过统一 HID 接口：按 OCR 坐标定位并执行原子左键点击"
                                                );
                                                Ok(())
                                            })();
                                            match click_result {
                                                Ok(()) => {
                                                    flow.entered_browse_page(now_ms);
                                                    status = Some("去逛街：入口点击指令已发送，等待 2 秒并识别「逛街得金币」".to_owned());
                                                    log = Some(format!(
                                                        "去逛街点击报告已完成：OCR 中心 ({x:.1},{y:.1}) / {}×{}；归一化 ({nx:.4},{ny:.4})；BLE 工作线程已先释放按键，再按下并释放左键（按下保持 180ms）",
                                                        width, height
                                                    ));
                                                }
                                                Err(error) => {
                                                    status = Some(format!("去逛街入口点击失败：{error:#}"));
                                                    log = Some(format!(
                                                        "点击诊断：OCR 中心 ({x:.1},{y:.1}) / {}×{}；归一化 ({nx:.4},{ny:.4})；错误：{error:#}",
                                                        width, height
                                                    ));
                                                    should_stop = true;
                                                }
                                            }
                                        }
                                        crate::automation::BrowseAction::ScrollDown => {
                                            match rust_phone_control::input::ble::hid_backend::controller().drag(0, 480) {
                                                Ok(()) => {
                                                    status = Some("去逛街：浏览中，已按住左键向下拖动".to_owned());
                                                    log = Some("已发送左键按下 → 向下拖动 480 → 松开左键".to_owned());
                                                }
                                                Err(error) => {
                                                    status = Some(format!("去逛街滚动失败：{error}"));
                                                    should_stop = true;
                                                }
                                            }
                                        }
                                        crate::automation::BrowseAction::TapBack { x, y } => {
                                            let nx = (x / width.max(1) as f32).clamp(0.0, 1.0) as f64;
                                            let ny = (y / height.max(1) as f32).clamp(0.0, 1.0) as f64;
                                            match rust_phone_control::input::ble::hid_backend::click_at_normalized(nx, ny) {
                                                Ok(()) => {
                                                    flow.returned_to_task_center();
                                                    status = Some("去逛街：浏览倒计时结束，已返回任务中心".to_owned());
                                                    log = Some(format!("已识别左上角返回并点击，坐标 ({x:.0},{y:.0})"));
                                                }
                                                Err(error) => {
                                                    status = Some(format!("去逛街返回失败：{error}"));
                                                    should_stop = true;
                                                }
                                            }
                                        }
                                        crate::automation::BrowseAction::StopDailyLimit => {
                                            status = Some("去逛街已完成：今日次数已达到上限".to_owned());
                                            log = Some("每日去逛街次数已完成，任务自动结束".to_owned());
                                            should_stop = true;
                                        }
                                        crate::automation::BrowseAction::PauseForReview => {
                                            status = Some("去逛街已暂停：未能可靠识别每日进度、入口或返回按钮，请检查手机画面".to_owned());
                                            log = Some(format!("OCR 后端：{backend}；截图 {capture_ms} ms；推理 {inference_ms} ms；识别文本：{}", recognized_text.lines().collect::<Vec<_>>().join(" | ")));
                                            should_stop = true;
                                        }
                                        crate::automation::BrowseAction::Wait => {}
                                    }
                                    if status.is_some() || log.is_some() {
                                        let _ = this.update(cx, |app, cx| {
                                            if let Some(status) = status { app.task_panel.set_status(status); }
                                            if let Some(log) = log { app.task_panel.push_log(log); }
                                            cx.notify();
                                        });
                                    }
                                    if should_stop { break; }
                                    cx.background_executor().timer(std::time::Duration::from_millis(700)).await;
                                }
                                // The browse loop may end automatically (daily limit, OCR
                                // review, or an error). Always release any held HID buttons.
                                #[cfg(windows)]
                                if let Err(error) = ble_desktop::invalidate_pending_inputs_and_release_all() {
                                    tracing::warn!(error = %format!("{error:#}"), "Could not release HID inputs after Qishui browse loop");
                                }
                                let _ = this.update(cx, |app, cx| {
                                    if matches!(app.task_panel.runtime_state(), phone_automation::RuntimeState::Running | phone_automation::RuntimeState::Paused) {
                                        let _ = app.task_panel.stop();
                                    }
                                    app.task_panel.push_log("去逛街任务循环已结束");
                                    cx.notify();
                                });
                            });
                            this.qishui_task = Some(task);
                        }
                        #[cfg(not(windows))]
                        this.task_panel.set_status("去逛街任务仅支持 Windows");
                        cx.notify();
                    })))
        )

}

fn render_settings_panel(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    tracing::info!(
        active_settings_section = app.active_settings_section,
        preview_active = app.iphonemirror_active,
        "Rendering settings panel"
    );
    let navigation = div()
        .flex().flex_col().w(px(208.)).min_w(px(208.)).gap_1().p_2()
        .bg(gpui_kit::rgb(0xFFFFFF)).border_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(Label::new("设置分类"))
        .child(Button::new("settings-nav-projection").label(if app.active_settings_section == 0 { "●  投屏" } else { "投屏" }).ghost()
            .on_click(cx.listener(|this, _, _, cx| { this.active_settings_section = 0; cx.notify(); })))
        .child(Button::new("settings-nav-control").label(if app.active_settings_section == 1 { "●  控制" } else { "控制" }).ghost()
            .on_click(cx.listener(|this, _, _, cx| { this.active_settings_section = 1; cx.notify(); })))
        .child(Button::new("settings-nav-application").label(if app.active_settings_section == 2 { "●  应用" } else { "应用" }).ghost()
            .on_click(cx.listener(|this, _, _, cx| { this.active_settings_section = 2; cx.notify(); })));

    let section = match app.active_settings_section {
        1 => {
            let bluetooth_status = if app.ble_connection_status.is_empty() { "蓝牙 HID 尚未启动" } else { app.ble_connection_status.as_str() };
            div().flex().flex_col().flex_1().min_w(px(0.)).gap_3()
                .child(div().flex().flex_col().gap_1()
                    .child(Label::new("控制设置"))
                    .child(Label::new("管理 iPhone 的蓝牙 HID 鼠标与键盘控制。")))
                .child(div().flex().flex_col().gap_3().p_4()
                    .bg(gpui_kit::rgb(0xFFFFFF)).border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                    .child(Label::new("蓝牙 HID"))
                    .child(Label::new(bluetooth_status))
                    .child(Label::new("先启动蓝牙 HID，在 iPhone 辅助触控中连接电脑。可同时连接多台手机；绑定后仅向所选手机发送鼠标和键盘事件。"))
                    .child(Label::new(format!("已绑定设备：{}", app.app_settings.bound_ble_device_name.as_deref().unwrap_or("未绑定"))))
                    .child(Button::new("settings-bind-current-ble").label("绑定当前连接的 iPhone")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let device_id = rust_phone_control::input::ble::desktop::connected_device_id();
                            let device_name = rust_phone_control::input::ble::desktop::connected_device_name();
                            if let Some(device_id) = device_id {
                                let previous_id = this.app_settings.bound_ble_device_id.clone();
                                let previous_name = this.app_settings.bound_ble_device_name.clone();
                                this.app_settings.bound_ble_device_id = Some(device_id.clone());
                                this.app_settings.bound_ble_device_name = device_name;
                                match this.app_settings.save() {
                                    Ok(()) => {
                                        rust_phone_control::input::ble::hid_backend::set_bound_device_id(Some(device_id));
                                        this.pointer_calibration = None;
                                        this.pointer_calibration_generation = 0;
                                        this.pointer_calibration_status = "设备已绑定，请重新校准鼠标起点".to_owned();
                                        this.ble_connection_status = "iPhone 已绑定，蓝牙输入已授权".to_owned();
                                    }
                                    Err(error) => {
                                        this.app_settings.bound_ble_device_id = previous_id;
                                        this.app_settings.bound_ble_device_name = previous_name;
                                        this.ble_connection_status = format!("绑定未保存，输入未授权：{error}");
                                    }
                                }
                            } else {
                                this.ble_connection_status = "尚未检测到完整的 HID 订阅，请先在 iPhone 上连接电脑".to_owned();
                            }
                            cx.notify();
                        })))
                    .child(Label::new("鼠标位置校准"))
                    .child(Label::new("点击下方按钮自动从投屏截图识别鼠标圆点并校准，无需手动移动到左上角。断开或重新绑定蓝牙后需要重新校准。"))
                    .child(Label::new(if app.pointer_calibration.is_some()
                        && app.pointer_calibration_generation == rust_phone_control::input::ble::desktop::subscription_generation()
                        && app.pointer_calibration_generation != 0 {
                        "校准状态：已校准"
                    } else {
                        "校准状态：待校准"
                    }))
                    .child(Label::new(if app.pointer_calibration_status.is_empty() { "请先绑定并连接 iPhone" } else { app.pointer_calibration_status.as_str() }))
                    .child(Button::new("settings-calibrate-pointer").label("自动识别鼠标位置")
                        .on_click(cx.listener(|this, _, _, cx| {
                            use rust_phone_control::input::ble::pointer::RelativePointerCalibration;
                            let result = (|| -> anyhow::Result<_> {
                                rust_phone_control::input::ble::desktop::ensure_input_ready()?;
                                let generation = rust_phone_control::input::ble::desktop::subscription_generation();
                                if generation == 0 {
                                    anyhow::bail!("蓝牙 HID 尚未完成订阅");
                                }
                                // Auto-calibrate from the cursor ring visible in a fresh
                                // phone screenshot. The user does not need to drag it to (0,0).
                                let (frame, _) = {
                                    let preview = this.iphonemirror_preview_window.lock()
                                        .map_err(|_| anyhow::anyhow!("iPhone 预览窗口状态暂时不可用"))?;
                                    let preview = preview.as_ref()
                                        .ok_or_else(|| anyhow::anyhow!("iPhone 预览窗口尚未准备好"))?;
                                    preview.capture_for_ocr()?
                                };
                                let frame_width = frame.width();
                                let frame_height = frame.height();
                                let detection = crate::automation::detect_cursor_in_rgb_image(&frame)
                                    .map_err(|error| anyhow::anyhow!("鼠标圆点识别失败：{error}"))?
                                    .ok_or_else(|| anyhow::anyhow!("截图中没有可靠识别到鼠标圆点，请确认手机上显示蓝牙鼠标圆点后重试"))?;
                                let (width, height) = (frame_width, frame_height);
                                let mut calibration = RelativePointerCalibration::new(width, height)
                                    .map_err(anyhow::Error::msg)?;
                                calibration.observe_position(detection.center_x, detection.center_y)
                                    .map_err(anyhow::Error::msg)?;
                                Ok((calibration, generation, detection))
                            })();
                            match result {
                                Ok((calibration, generation, detection)) => {
                                    this.pointer_calibration = Some(calibration);
                                    this.pointer_calibration_generation = generation;
                                    this.pointer_calibration_status = format!(
                                        "自动校准完成：检测到鼠标圆点 ({:.0}, {:.0})",
                                        detection.center_x, detection.center_y
                                    );
                                    this.task_panel.push_log(format!(
                                        "自动校准成功：鼠标当前位置 ({:.1}, {:.1})；候选评分 {:.2}",
                                        detection.center_x, detection.center_y, detection.score
                                    ));
                                }
                                Err(error) => {
                                    this.pointer_calibration = None;
                                    this.pointer_calibration_generation = 0;
                                    this.pointer_calibration_status = format!("校准失败：{error}");
                                }
                            }
                            cx.notify();
                        })))
                    .child(Button::new("settings-unbind-ble").label("解除绑定")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let previous_id = this.app_settings.bound_ble_device_id.clone();
                            let previous_name = this.app_settings.bound_ble_device_name.clone();
                            this.app_settings.bound_ble_device_id = None;
                            this.app_settings.bound_ble_device_name = None;
                            if let Err(error) = this.app_settings.save() {
                                this.app_settings.bound_ble_device_id = previous_id;
                                this.app_settings.bound_ble_device_name = previous_name;
                                this.ble_connection_status = format!("解除绑定未保存：{error}");
                            } else {
                                rust_phone_control::input::ble::hid_backend::set_bound_device_id(None);
                                this.pointer_calibration = None;
                                this.pointer_calibration_generation = 0;
                                this.pointer_calibration_status = "未绑定设备，校准已失效".to_owned();
                                this.ble_connection_status = "蓝牙设备已解除绑定".to_owned();
                            }
                            cx.notify();
                        })))
                    .child(Button::new("settings-open-bluetooth").label("打开 Windows 蓝牙设置")
                        .on_click(|_, _, _| {
                            #[cfg(windows)]
                            if let Err(error) = std::process::Command::new("explorer.exe").arg("ms-settings:bluetooth").spawn() {
                                tracing::warn!(error = %error, "Could not open Windows Bluetooth settings");
                            }
                        }))
                ).into_any_element()
        }
        2 => div().flex().flex_col().flex_1().min_w(px(0.)).gap_3()
            .child(div().flex().flex_col().gap_1()
                .child(Label::new("应用设置"))
                .child(Label::new("管理外部接收器与运行诊断。")))
            .child(div().flex().flex_col().gap_3().p_4()
                .bg(gpui_kit::rgb(0xFFFFFF)).border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                .child(Label::new("外部接收器"))
                .child(if let Some(input) = app.external_receiver_executable.as_ref() { div().child(Input::new(input).w_full()) } else { div().child(Label::new("外部接收器路径输入未初始化")) })
                .child(if let Some(input) = app.external_receiver_args.as_ref() { div().child(Input::new(input).w_full()) } else { div().child(Label::new("外部接收器参数输入未初始化")) })
                .child(Button::new("settings-start-external-receiver").primary().label("启动外部接收器")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let executable = this.external_receiver_executable.as_ref().map(|input| input.read(cx).value().to_string()).unwrap_or_default();
                        let args = this.external_receiver_args.as_ref().map(|input| input.read(cx).value().to_string()).unwrap_or_default();
                        this.external_receiver_status = start_external_receiver_status(executable, args);
                        cx.notify();
                    })))
                .child(Label::new(if app.external_receiver_status.is_empty() { "外部接收器尚未启动" } else { app.external_receiver_status.as_str() }))
            )
            .child(div().flex().flex_col().gap_3().p_4()
                .bg(gpui_kit::rgb(0xFFFFFF)).border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                .child(Label::new("运行诊断"))
                .child(Label::new("详细传输指标显示在投屏工作区右侧。"))
                .child(Button::new("settings-toggle-diagnostics").primary()
                    .label(if app.show_debug_details { "收起传输诊断" } else { "显示传输诊断" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_debug_details = !this.show_debug_details;
                        this.app_settings.show_debug_details = this.show_debug_details;
                        if let Err(error) = this.app_settings.save() {
                            tracing::warn!(error = %format!("{error:#}"), "Could not persist application settings");
                        }
                        this.show_settings = false;
                        this.active_navigation = 0;
                        cx.notify();
                    })))
            ).into_any_element(),
        _ => div().flex().flex_col().flex_1().min_w(px(0.)).gap_3()
            .child(div().flex().flex_col().gap_1()
                .child(Label::new("投屏设置"))
                .child(Label::new("选择接收端向 iPhone 公布的显示规格。修改将在下一次镜像协商时生效。")))
            .child(div().flex().flex_col().gap_3().p_4()
                .bg(gpui_kit::rgb(0xFFFFFF)).border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                .child(Label::new("接收画质"))
                .child(Label::new("选择接收端能力档位"))
                .child(div().flex().flex_col().gap_2()
                    .child(Button::new("settings-quality-smooth")
                        .when(app.mirroring_quality == 0, |button| button.primary())
                        .when(app.mirroring_quality != 0, |button| button.ghost())
                        .label(if app.mirroring_quality == 0 { "✓ 流畅 720p" } else { "流畅 720p" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mirroring_quality = 0;
                            this.app_settings.mirroring_quality = 0;
                            crate::airplay::set_mirroring_quality(0);
                            if let Err(error) = this.app_settings.save() { tracing::warn!(error = %format!("{error:#}"), "Could not persist application settings"); }
                            cx.notify();
                        })))
                     .child(Button::new("settings-quality-standard")
                        .when(app.mirroring_quality == 1, |button| button.primary())
                        .when(app.mirroring_quality != 1, |button| button.ghost())
                        .label(if app.mirroring_quality == 1 { "✓ 标准 1080p" } else { "标准 1080p" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mirroring_quality = 1;
                            this.app_settings.mirroring_quality = 1;
                            crate::airplay::set_mirroring_quality(1);
                            if let Err(error) = this.app_settings.save() { tracing::warn!(error = %format!("{error:#}"), "Could not persist application settings"); }
                            cx.notify();
                        })))
                     .child(Button::new("settings-quality-high")
                        .when(app.mirroring_quality == 2, |button| button.primary())
                        .when(app.mirroring_quality != 2, |button| button.ghost())
                        .label(if app.mirroring_quality == 2 { "✓ 高清 1440p" } else { "高清 1440p" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mirroring_quality = 2;
                            this.app_settings.mirroring_quality = 2;
                            crate::airplay::set_mirroring_quality(2);
                            if let Err(error) = this.app_settings.save() { tracing::warn!(error = %format!("{error:#}"), "Could not persist application settings"); }
                            cx.notify();
                        })))
                )
            )
            .child(render_iphonemirror_status_bar(app))
            .into_any_element(),
    };

    div().flex().flex_col().flex_1().min_w(px(0.)).min_h(px(0.)).gap_3()
        .child(div().flex().items_center().justify_between()
            .child(div().flex().flex_col().gap_1()
                .child(Label::new("设置"))
                .child(Label::new("配置 Rust Phone Control")))
            .child(Button::new("close-settings").label("返回投屏")
                .on_click(cx.listener(|this, _, _, cx| { this.show_settings = false; this.active_navigation = 0; cx.notify(); }))))
        .child(
            div().flex().flex_1().min_h(px(0.)).gap_3()
                .child(navigation)
                .child(
                    div().flex().flex_col().flex_1().min_w(px(0.)).min_h(px(0.))
                        .overflow_y_scrollbar()
                        .child(section)
                )
                .child(
                    div().flex().flex_col().w(px(272.)).min_w(px(240.)).h_full()
                        .gap_2().p_3()
                        .bg(gpui_kit::rgb(0xFFFFFF))
                        .border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                        .child(div().flex().items_center().justify_between()
                            .child(Label::new("实时预览"))
                            .child(Label::new(if app.iphonemirror_active { "已连接" } else { "待机" })))
                        .child(
                            div().flex().flex_1().min_h(px(0.)).min_w(px(0.))
                                .overflow_hidden()
                                .bg(gpui_kit::rgb(0xFFFFFF))
                                .child(preview_panel_for_app(app))
                        )
                )
        )
}
fn pending_airplay_approval_panel(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> impl IntoElement {
    let mut panel = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .bg(gpui_kit::rgb(0xFFFBEB))
        .border_1()
        .border_color(gpui_kit::rgb(0xF3D9A4))
        .child(Label::new("设备安全授权"));

    if let Some(fingerprint) = app.pending_airplay_controller.as_ref() {
        panel = panel
            .child(Label::new("检测到新的 iPhone，正在等待你在此电脑上批准。"))
            .child(Label::new(format!("设备身份指纹：{fingerprint}")))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("airplay-approve-controller")
                            .primary()
                            .label("允许此设备")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.airplay_approval_status =
                                    match crate::airplay::approve_pending_controller() {
                                        Ok(true) => "设备已批准。请在 iPhone 上重新选择此接收器连接。".into(),
                                        Ok(false) => "当前没有等待批准的设备。".into(),
                                        Err(error) => format!("批准失败：{error}"),
                                    };
                                tracing::info!(status = %this.airplay_approval_status, "AirPlay approval action");
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("airplay-reject-controller")
                            .label("拒绝")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.airplay_approval_status =
                                    match crate::airplay::reject_pending_controller() {
                                        Ok(true) => "设备已拒绝；解除拒绝后仍需重新批准。".into(),
                                        Ok(false) => "当前没有等待拒绝的设备。".into(),
                                        Err(error) => format!("拒绝设备失败：{error}"),
                                    };
                                tracing::info!(status = %this.airplay_approval_status, "AirPlay rejection action");
                                cx.notify();
                            })),
                    ),
            );
    } else {
        panel = panel.child(Label::new("当前没有等待授权的新设备。"));
    }

    panel = panel.child(Label::new("已批准设备"));
    if app.trusted_airplay_controllers.is_empty() {
        panel = panel.child(Label::new("暂无已批准设备。"));
    } else {
        for (index, fingerprint) in app.trusted_airplay_controllers.iter().enumerate() {
            let target = fingerprint.clone();
            panel =
                panel.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(Label::new(fingerprint.clone()))
                        .child(
                            Button::new(format!("airplay-revoke-controller-{index}"))
                                .label("撤销授权")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.airplay_approval_status =
                                        match crate::airplay::revoke_trusted_controller(&target) {
                                            Ok(true) => format!("已撤销设备 {target} 的授权；重新连接时需要再次批准。"),
                                            Ok(false) => format!("设备 {target} 当前没有授权记录。"),
                                            Err(error) => format!("撤销设备 {target} 的授权失败：{error}"),
                                        };
                                    tracing::info!(status = %this.airplay_approval_status, "AirPlay revoke action");
                                    cx.notify();
                                })),
                        ),
                );
        }
    }

    panel = panel.child(Label::new("已拒绝设备"));
    if app.denied_airplay_controllers.is_empty() {
        panel = panel.child(Label::new("暂无已拒绝设备。"));
    } else {
        for (index, fingerprint) in app.denied_airplay_controllers.iter().enumerate() {
            let target = fingerprint.clone();
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(Label::new(fingerprint.clone()))
                    .child(
                        Button::new(format!("airplay-clear-denial-{index}"))
                            .label("解除拒绝")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.airplay_approval_status =
                                    match crate::airplay::clear_denied_controller(&target) {
                                        Ok(true) => format!("已解除设备 {target} 的拒绝状态；仍需批准该设备。"),
                                        Ok(false) => format!("设备 {target} 当前没有拒绝记录。"),
                                        Err(error) => format!("解除设备 {target} 的拒绝状态失败：{error}"),
                                    };
                                tracing::info!(status = %this.airplay_approval_status, "AirPlay clear-denial action");
                                cx.notify();
                            })),
                    ),
            );
        }
    }

    if !app.airplay_approval_status.is_empty() {
        panel = panel.child(Label::new(app.airplay_approval_status.clone()));
    }
    panel
}

#[cfg(not(windows))]
fn pending_airplay_approval_panel(
    _: &PhoneControlApp,
    _: &Context<PhoneControlApp>,
) -> impl IntoElement {
    Label::new("AirPlay 设备授权仅在 Windows 上可用")
}

#[cfg(windows)]
fn preview_panel_for_app(app: &PhoneControlApp) -> impl IntoElement {
    let preview_surface_bounds = Arc::clone(&app.preview_surface_bounds);
    let preview_window = Arc::clone(&app.iphonemirror_preview_window);
    let visible = app.iphonemirror_active;
    let (frame_width, frame_height) = preview_frame_dimensions(&app.iphonemirror_status);
    div()
        .flex()
        .items_center()
        .justify_center()
        .w_full()
        .h_full()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .w_full()
                .h_full()
                .when(!visible, |stage| stage.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .when(frame_height >= frame_width, |phone| {
                            phone.h_full().aspect_ratio(frame_width as f32 / frame_height.max(1) as f32)
                        })
                        .when(frame_width > frame_height, |phone| {
                            phone.w_full().aspect_ratio(frame_width as f32 / frame_height.max(1) as f32)
                        })
                        .rounded(px(38.))
                        .border_2()
                        .border_dashed()
                        .border_color(gpui_kit::rgb(0xCBD5E1))
                        .bg(gpui_kit::rgb(0xF9FAFB))
                        .p_4()
                        .child(
                            div().w(px(60.)).h(px(7.)).rounded(px(5.))
                                .bg(gpui_kit::rgb(0x111827))
                        )
                        .child(div().flex_1())
                        .child(
                            div().size(px(68.)).rounded(px(20.))
                                .flex().items_center().justify_center()
                                .bg(gpui_kit::rgb(0xDBEAFE))
                                .text_color(gpui_kit::rgb(0x2563EB))
                                .child(fluent_icon(include_bytes!("../../assets/fluent/phone-desktop-24-regular.svg")))
                        )
                        .child(div().w_full().flex().justify_center()
                            .text_color(gpui_kit::rgb(0x111827)).text_size(px(17.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(Label::new("等待 iPhone 连接")))
                        .child(
                            div().flex().flex_col().w_full().gap_2()
                                .child(
                                    div().w_full().p_2().rounded(px(8.)).bg(gpui_kit::rgb(0xF3F4F6)).flex().justify_center()
                                        .child(div().text_color(gpui_kit::rgb(0x374151)).text_size(px(12.)).child(Label::new("1. 同一 Wi-Fi")))
                                )
                                .child(
                                    div().w_full().p_2().rounded(px(8.)).bg(gpui_kit::rgb(0xF3F4F6)).flex().justify_center()
                                        .child(div().text_color(gpui_kit::rgb(0x374151)).text_size(px(12.)).child(Label::new("2. 点击投屏")))
                                )
                                .child(
                                    div().w_full().p_2().rounded(px(8.)).bg(gpui_kit::rgb(0xF3F4F6)).flex().justify_center()
                                        .child(div().text_color(gpui_kit::rgb(0x374151)).text_size(px(12.)).child(Label::new("3. 打开投屏中心连接")))
                                )
                        )
                        .child(
                            div().flex_1().w_full().flex().flex_col().items_center().justify_center()
                                .child(div().text_size(px(11.)).text_color(gpui_kit::rgb(0x6B7280)).child(Label::new("在 iPhone 控制中心打开")))
                                .child(div().text_size(px(11.)).text_color(gpui_kit::rgb(0x6B7280)).child(Label::new("「屏幕镜像」并选择此电脑")))
                        )
                        .child(
                            div().w(px(72.)).h(px(5.)).rounded(px(4.))
                                .bg(gpui_kit::rgb(0xCBD5E1))
                        )
                ))
        )
        .on_children_prepainted(move |children, window, _cx| {
            let scale = window.scale_factor();
            let stage = children.first().map(|bounds| PreviewSurfaceBounds {
                x: (bounds.origin.x.as_f32() * scale).round() as i32,
                y: (bounds.origin.y.as_f32() * scale).round() as i32,
                width: (bounds.size.width.as_f32() * scale).round() as i32,
                height: (bounds.size.height.as_f32() * scale).round() as i32,
            });
            let phone_bounds = stage.map(|stage| fit_phone_preview_bounds(stage, frame_width, frame_height));
            if let Ok(mut current) = preview_surface_bounds.lock() {
                *current = phone_bounds;
            }
            if let Ok(preview) = preview_window.lock() {
                if let Some(preview) = preview.as_ref() {
                    if let Some(phone) = phone_bounds {
                        crate::video_renderer::update_native_preview_geometry(
                            phone.width,
                            phone.height,
                            frame_width,
                            frame_height,
                        );
                        let _ = preview.set_bounds(
                            phone.x, phone.y, phone.width.max(1), phone.height.max(1), visible,
                        );
                    } else {
                        let _ = preview.set_bounds(0, 0, 1, 1, false);
                    }
                }
            }
        })
}
#[cfg(not(windows))]
fn preview_panel_for_app(_: &PhoneControlApp) -> impl IntoElement {
    Label::new("实时投屏预览仅支持 Windows")
}

#[cfg(windows)]
fn start_ble() {
    queue_ble(rust_phone_control::input::ble::desktop::start());
}

#[cfg(not(windows))]
fn start_ble() {
    tracing::warn!("BLE HID desktop controls are only available on Windows");
}

#[cfg(windows)]
fn stop_ble() {
    queue_ble(rust_phone_control::input::ble::desktop::stop());
}

#[cfg(not(windows))]
fn stop_ble() {
    tracing::warn!("BLE HID desktop controls are only available on Windows");
}

#[cfg(windows)]
fn queue_ble(result: anyhow::Result<()>) {
    if let Err(error) = result {
        tracing::error!(error = %format!("{error:#}"), "Could not queue BLE desktop command");
    }
}

#[cfg(not(windows))]
fn queue_ble(_: ()) {}

#[cfg(windows)]
fn send_text_ble(text: String) -> bool {
    match rust_phone_control::input::ble::hid_backend::type_text(text) {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "Could not queue BLE keyboard text");
            false
        }
    }
}

#[cfg(not(windows))]
fn send_text_ble(_: String) -> bool {
    tracing::warn!("BLE keyboard input is only available on Windows");
    false
}

#[cfg(windows)]
fn type_sample_ble() {
    queue_ble(rust_phone_control::input::ble::desktop::type_sample());
}
#[cfg(not(windows))]
fn type_sample_ble() {}

#[cfg(windows)]
fn copy_airplay_pairing_code(cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(crate::airplay::setup_code()));
}

#[cfg(not(windows))]
fn copy_airplay_pairing_code(_: &mut App) {}

#[cfg(windows)]
fn airplay_pairing_code_label() -> String {
    format!("iPhone 配对码：{}", crate::airplay::setup_code())
}

#[cfg(not(windows))]
fn airplay_pairing_code_label() -> String {
    "配对码功能仅支持 Windows".to_owned()
}

#[cfg(windows)]
fn start_external_receiver_status(executable: String, args_json: String) -> String {
    let executable = executable.trim();
    if executable.is_empty() {
        return "启动失败：请先填写外部接收器 exe 完整路径".to_owned();
    }
    let args: Vec<String> = if args_json.trim().is_empty() {
        Vec::new()
    } else {
        match serde_json::from_str(args_json.trim()) {
            Ok(args) => args,
            Err(error) => return format!("启动失败：参数必须是 JSON 字符串数组：{error}"),
        }
    };
    match crate::airplay::start_external_receiver(std::path::Path::new(executable), &args) {
        Ok(address) => {
            tracing::info!(%address, "External AirPlay receiver start button completed");
            format!("外部接收器运行中 · RTP {address}")
        }
        Err(error) => {
            let message = format!("{error:#}");
            tracing::error!(error = %message, "Could not start external AirPlay receiver");
            format!("外部接收器启动失败：{message}")
        }
    }
}

#[cfg(not(windows))]
fn start_external_receiver_status(_: String, _: String) -> String {
    "当前功能仅支持 Windows".to_owned()
}

#[cfg(windows)]
fn reset_iphonemirror_ui_state(app: &mut PhoneControlApp) {
    app.iphonemirror_active = false;
    app.iphonemirror_busy = false;
    app.iphonemirror_devices.clear();
    app.iphonemirror_status = "iPhoneMirror Core 已停止".to_owned();
    app.preview_has_presented_frame = false;
    app.preview_status = "镜像已断开".to_owned();
    if let Some(task) = app.iphonemirror_task.take() {
        drop(task);
    }
}

#[cfg(not(windows))]
fn reset_iphonemirror_ui_state(_: &mut PhoneControlApp) {}

#[cfg(windows)]
fn stop_airplay_status() -> String {
    match crate::airplay::stop() {
        Ok(()) => {
            tracing::info!("AirPlay stop button completed successfully");
            "已停止".to_owned()
        }
        Err(error) => {
            tracing::error!(%error, "Failed to stop AirPlay receiver");
            format!("停止失败：{error}")
        }
    }
}

#[cfg(not(windows))]
fn stop_airplay_status() -> String {
    "当前功能仅支持 Windows".to_owned()
}

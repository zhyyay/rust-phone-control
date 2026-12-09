#[cfg(windows)]
use gpui::MouseButton;
use gpui::{InteractiveElement, StatefulInteractiveElement};
use gpui_kit::component::{
    ActiveTheme as _,
    Icon,
    button::{Button, ButtonVariants},
    input::{Input, InputState},
    label::Label,
    scroll::ScrollableElement,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
#[cfg(windows)]
use rust_phone_control::input::{InputEvent, MouseButtons};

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
    apple_driver_mode: bool,
    apple_driver_status: String,
    apple_devices: Vec<crate::apple_driver::AppleDriverDevice>,
    selected_apple_device: Option<String>,
    show_connect_panel: bool,
    show_settings: bool,
    /// Selected item in the iPhoneMirror Fluent navigation rail.
    active_navigation: u8,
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
    /// Latest measured preview rectangle, shared with the future native-surface host.
    #[cfg(windows)]
    preview_surface_bounds: Arc<Mutex<Option<PreviewSurfaceBounds>>>,
    /// ZenLink owns AirPlay decoding and D3D11 presentation; GPUI only positions its child HWND.
    #[cfg(windows)]
    zenlink_video_view: Arc<Mutex<Option<zenlink_video::VideoView>>>,
    /// Staged iPhoneMirror child HWND. It remains hidden and does not claim
    /// BLE input ownership until the active backend is switched deliberately.
    #[cfg(windows)]
    iphonemirror_preview_window: Arc<Mutex<Option<crate::video_renderer::IPhoneMirrorPreviewWindow>>>,
    /// iPhoneMirror Core receiver discovery and session state.
    #[cfg(windows)]
    iphonemirror_status: String,
    #[cfg(windows)]
    iphonemirror_devices: Vec<crate::airplay::iphonemirror::WirelessDevice>,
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
    /// Last pointer location while a left-button drag is active in the preview.
    #[cfg(windows)]
    preview_pointer_position: Option<(f32, f32)>,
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
    fallback_worker_cancel: Arc<AtomicBool>,
    #[cfg(windows)]
    quit_subscription: Option<Subscription>,
}

impl PhoneControlApp {
    /// Creates the application view with its persistent keyboard input state.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut app = Self::default();
        #[cfg(windows)]
        {
            app.mirroring_quality = 0;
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
            self.fallback_worker_cancel.store(true, Ordering::Release);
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
        if !self.renderer_init_attempted {
            self.renderer_init_attempted = true;
            match crate::video_renderer::resolve_gpui_window_hwnd(window) {
                Ok(hwnd) => {
                    tracing::info!(
                        hwnd = format!("{hwnd:#x}"),
                        "GPUI native HWND resolved for ZenLink VideoView"
                    );
                    match zenlink_video::VideoView::new(hwnd) {
                        Ok(mut view) => {
                            view.set_fit(zenlink_video::Fit::Contain);
                            view.set_background(0x000000);
                            if let Err(error) =
                                crate::video_renderer::install_zenlink_preview_input(view.hwnd())
                            {
                                tracing::warn!(error = %format!("{error:#}"), "Could not attach BLE mouse/keyboard forwarding to ZenLink VideoView");
                            }
                            if let Ok(mut slot) = self.zenlink_video_view.lock() {
                                *slot = Some(view);
                                tracing::info!("ZenLink VideoView created for the GPUI preview");
                            }
                            crate::airplay::register_zenlink_video_view(Arc::clone(
                                &self.zenlink_video_view,
                            ));
                        }
                        Err(error) => {
                            tracing::error!(error = %error, "Could not create ZenLink VideoView; native video preview is unavailable")
                        }
                    }
                    // Stage the Core-owned child independently of ZenLink renderer
                    // creation. The Core path must still work if the legacy view
                    // cannot initialize on this graphics driver.
                    if let Ok(mut preview) = self.iphonemirror_preview_window.lock() {
                        if preview.is_none() {
                            match crate::video_renderer::IPhoneMirrorPreviewWindow::new_unsubclassed(hwnd) {
                                Ok(window) => {
                                    *preview = Some(window);
                                    tracing::info!("Staged hidden iPhoneMirror preview child HWND without taking BLE input ownership");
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
                    "Could not resolve the GPUI HWND for ZenLink VideoView"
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
                this.fallback_worker_cancel.store(true, Ordering::Release);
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
                if let Ok(mut view) = this.zenlink_video_view.lock() {
                    if let Some(view) = view.as_mut() {
                        view.stop();
                    }
                }
                let _ = crate::airplay::stop();
                if let Ok(mut view) = this.zenlink_video_view.lock() {
                    view.take();
                }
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
            tracing::debug!("Starting GPUI AirPlay frame and device-state poll task");
            crate::logging::startup_checkpoint("render: before frame poll spawn");
            let fallback_worker_cancel = self.fallback_worker_cancel.clone();
            let zenlink_video_view = Arc::clone(&self.zenlink_video_view);
            self.frame_poll_task = Some(cx.spawn(async move |this, cx| {
                let mut pairing_refresh_ticks = 0u8;
                // Once native presentation fails, prepare subsequent bitmap
                // fallback frames on the background executor rather than
                // converting NV12/BGRA while the GPUI thread is blocked.
                // A native-present success invalidates any in-flight bitmap fallback.
                let mut fallback_conversion_cancel: Option<Arc<AtomicBool>> = None;
                // At most one CPU fallback conversion may run at a time.
                // The render loop never awaits it; completed results are
                // consumed on a later tick and stale sequences are discarded.
                let fallback_conversion_in_flight = Arc::new(AtomicBool::new(false));
                // A single replaceable slot keeps only the newest frame that arrived
                // while the fallback worker was busy; it never builds an unbounded queue.
                let fallback_pending_frame: Arc<
                    crate::airplay::LatestPendingSlot<(
                        u64,
                        u64,
                        u32,
                        u32,
                        Arc<crate::airplay::DecodedVideoFrame>,
                        Arc<AtomicBool>,
                    )>,
                > = Arc::new(crate::airplay::LatestPendingSlot::default());
                let worker_cancel = fallback_worker_cancel;
                let fallback_conversion_result: Arc<
                    Mutex<Option<(u64, u64, u32, u32, Result<Vec<u8>, &'static str>, Duration)>>,
                > = Arc::new(Mutex::new(None));
                let mut mailbox_stats_log_at = Instant::now();
                let mut last_mailbox_published = 0u64;
                let mut last_mailbox_replaced = 0u64;
                let mut last_mailbox_consumed = 0u64;
                let mut last_mailbox_cleared = 0u64;
                let mut last_mailbox_clear_events = crate::airplay::video_preview_clear_events();
                let mut last_metrics_mailbox_published = 0u64;
                let mut last_metrics_mailbox_consumed = 0u64;
                let mut last_metrics_mailbox_replaced = 0u64;
                let mut last_metrics_mailbox_cleared = 0u64;
                let mut last_preview_output_frames = 0u64;
                let mut last_metrics_at = Instant::now();
                let mut preview_lag_windows = 0u8;
                let mut preview_lag_active = false;
                let mut preview_latency_window_started_at = Instant::now();
                let mut mailbox_age_latency = PreviewLatencyHistogram::default();
                let mut d3d11_upload_latency = PreviewLatencyHistogram::default();
                let mut d3d11_present_latency = PreviewLatencyHistogram::default();
                let mut fallback_conversion_latency = PreviewLatencyHistogram::default();
                let mut mailbox_age_total_ms = 0.0f64;
                let mut mailbox_age_max_ms = 0.0f64;
                let mut mailbox_age_samples = 0u64;
                // Track source PTS only for successfully dequeued video frames.
                // PTS can legitimately move backwards when a decoder reorders frames,
                // so this is telemetry rather than a frame-rejection rule.
                let mut last_observed_presentation_time_100ns: Option<i64> = None;
                let mut stale_frames_dropped = 0u64;
                // Mailbox sequence numbers are monotonic for this receiver
                // lifetime. Keep the newest observed value even when its
                // frame is rejected as stale, so an older async fallback can
                // never replace a newer (but intentionally dropped) frame.
                let mut latest_observed_frame_sequence = 0u64;
                // Track the dimensions of the bitmap currently visible in the GPUI fallback.
                // A resolution switch must not leave the previous-size frame on screen while
                // the replacement bitmap is being converted asynchronously.
                let mut fallback_displayed_dimensions: Option<(u32, u32)> = None;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(33))
                        .await;

                    if worker_cancel.load(Ordering::Acquire) {
                        tracing::debug!("Fallback conversion worker cancellation observed by frame poll task");
                        break;
                    }

                    // Video preview remains responsive at ~30 FPS, while the
                    // DPAPI-backed pairing registry is refreshed only twice
                    // per second instead of being read on every frame tick.
                    pairing_refresh_ticks = pairing_refresh_ticks.wrapping_add(1);
                    let refresh_pairing = pairing_refresh_ticks >= 15;
                    if refresh_pairing {
                        pairing_refresh_ticks = 0;
                    }

                    // Observe teardown independently of the receiver runtime. stop()
                    // detaches that runtime before joining workers, so its mailbox stats
                    // are no longer reachable by the time the UI poll runs.
                    let clear_events = crate::airplay::video_preview_clear_events();
                    let mailbox_cleared = clear_events != last_mailbox_clear_events;
                    last_mailbox_clear_events = clear_events;
                    if mailbox_cleared {
                        // A new receiver runtime owns a fresh mailbox whose sequence
                        // starts over. Do not compare its frames with the previous
                        // session's last observed sequence.
                        latest_observed_frame_sequence = 0;
                    }

                    // Keep decoder output in its native format. Do not spend CPU
                    // converting every frame into a GPUI bitmap: the bitmap is
                    // created only if native D3D11 presentation actually fails.
                    // A stop/reconnect can happen between UI polls. If a teardown
                    // signal is observed, leave any newly published frame in the mailbox
                    // until the old preview surface has been cleared below. Otherwise this
                    // tick could consume the new session's first frame and then erase it.
                    let prepared_frame = if mailbox_cleared {
                        None
                    } else {
                        match crate::airplay::take_latest_video_frame() {
                        Ok(Some(snapshot)) => {
                            latest_observed_frame_sequence =
                                latest_observed_frame_sequence.max(snapshot.sequence);
                            let mailbox_age = snapshot.enqueued_at.elapsed();
                            let mailbox_age_ms = mailbox_age.as_secs_f64() * 1000.0;
                            if mailbox_age > Duration::from_millis(250) {
                                stale_frames_dropped = stale_frames_dropped.saturating_add(1);
                                tracing::warn!(
                                    sequence = snapshot.sequence,
                                    mailbox_age_ms = mailbox_age.as_millis() as u64,
                                    "Dropping stale AirPlay preview frame instead of presenting delayed video"
                                );
                                None
                            } else {
                                mailbox_age_total_ms += mailbox_age_ms;
                                mailbox_age_max_ms = mailbox_age_max_ms.max(mailbox_age_ms);
                                mailbox_age_samples = mailbox_age_samples.saturating_add(1);
                                Some((snapshot.sequence, snapshot.generation, snapshot.frame, mailbox_age))
                            }
                        }
                        Ok(None) => None,
                        Err(error) => {
                            tracing::warn!(%error, "Could not read decoded AirPlay frame");
                            None
                        }
                    }
                    };

                    if mailbox_stats_log_at.elapsed() >= Duration::from_secs(1) {
                        match crate::airplay::video_frame_mailbox_stats() {
                            Ok(Some(stats)) => {
                                tracing::info!(
                                    published_per_sec = stats.published.saturating_sub(last_mailbox_published),
                                    replaced_per_sec = stats.replaced_before_consumption
                                        .saturating_sub(last_mailbox_replaced),
                                    consumed_per_sec = stats.consumed.saturating_sub(last_mailbox_consumed),
                                    cleared_per_sec = stats.cleared.saturating_sub(last_mailbox_cleared),
                                    pending = stats.pending,
                                    "Decoded video frame mailbox"
                                );
                                last_mailbox_published = stats.published;
                                last_mailbox_replaced = stats.replaced_before_consumption;
                                last_mailbox_consumed = stats.consumed;
                                last_mailbox_cleared = stats.cleared;
                            }
                            Ok(None) => {}
                            Err(error) => tracing::debug!(%error, "Could not read video frame mailbox stats"),
                        }
                        match zenlink_video_view.lock() {
                            Ok(slot) => match slot.as_ref() {
                                Some(view) => {
                                    let size = view.frame_size();
                                    let stats = view.stats();
                                    tracing::info!(
                                        width = size.0,
                                        height = size.1,
                                        decoded_fps = stats.decoded_fps,
                                        presented_fps = stats.presented_fps,
                                        hardware = stats.hardware,
                                        decode_ms = stats.decode_ms,
                                        mf_input_ms = stats.mf_input_ms,
                                        mf_input_max_ms = stats.mf_input_max_ms,
                                        mf_output_ms = stats.mf_output_ms,
                                        mf_output_max_ms = stats.mf_output_max_ms,
                                        mf_drain_ms = stats.mf_drain_ms,
                                        mf_drain_max_ms = stats.mf_drain_max_ms,
                                        mf_output_calls = stats.mf_output_calls,
                                        publish_ms = stats.publish_ms,
                                        publish_max_ms = stats.publish_max_ms,
                                        gpu_copy_submit_ms = stats.gpu_copy_submit_ms,
                                        gpu_copy_submit_max_ms = stats.gpu_copy_submit_max_ms,
                                        software_upload_ms = stats.software_upload_ms,
                                        software_upload_max_ms = stats.software_upload_max_ms,
                                        bitrate_mbps = stats.mbps,
                                        replaced = stats.replaced,
                                        "ZenLink VideoView diagnostics"
                                    );
                                }
                                None => tracing::error!("ZenLink VideoView is not registered"),
                            },
                            Err(error) => tracing::error!(%error, "ZenLink VideoView lock is poisoned"),
                        }
                        mailbox_stats_log_at = Instant::now();
                    }

                    // A fallback conversion may take longer than one video
                    // frame interval. Do not require it to match the newest
                    // sequence exactly, or slow conversions can be starved
                    // forever at normal camera frame rates.
                    let completed_fallback = fallback_conversion_result
                        .lock()
                        .ok()
                        .and_then(|mut result| result.take());
                    // A frame may arrive after this tick consumed its mailbox
                    // snapshot but before the completed fallback is published.
                    // Treat a pending frame as newer and let the next tick
                    // decide whether it is fresh enough to present.
                    let newer_frame_pending = if completed_fallback.is_some() {
                        crate::airplay::has_pending_video_frame().unwrap_or(true)
                    } else {
                        false
                    };
                    let completed_fallback = completed_fallback.filter(
                        |(sequence, generation, _, _, _, _)| {
                            fallback_result_is_eligible(
                                mailbox_cleared,
                                newer_frame_pending,
                                *sequence,
                                latest_observed_frame_sequence,
                                crate::airplay::is_video_frame_generation_current(*generation)
                                    .unwrap_or(false),
                            )
                        },
                    );

                    let _legacy_metrics = if refresh_pairing {
                        let crate::video_renderer::PreviewMetrics {
                            presented,
                            uploaded,
                            recoveries,
                            resource_recoveries,
                            recovery_failures,
                            render_errors,
                            upload_failures,
                            draw_failures,
                            device_removals,
                            present_failures,
                            last_present_hresult,
                            device_removal_hresult,
                            recovery_attempts,
                            recovery_state,
                        } = crate::video_renderer::preview_metrics();
                        let recovery_state_label = match recovery_state {
                            1 => "恢复中",
                            2 => "退避等待",
                            3 => "刚刚恢复",
                            _ => "正常",
                        };
                        let elapsed = last_metrics_at.elapsed().as_secs_f64().max(0.001);
                        // Preview output can use either native D3D11 or the GPUI
                        // bitmap fallback. Count both paths to avoid false zero-FPS
                        // lag alarms while the fallback is presenting frames.
                        let fallback_published = GPUI_FALLBACK_PUBLISHED.load(Ordering::Relaxed);
                        let preview_output_frames =
                            preview_output_frame_count(presented, fallback_published);
                        let fps = preview_output_frames
                            .saturating_sub(last_preview_output_frames) as f64 / elapsed;
                        let (decoded_fps, consumed_fps, replaced_fps, cleared_fps) =
                            crate::airplay::video_frame_mailbox_stats()
                                .ok()
                                .flatten()
                                .map(|stats| {
                                    let published = stats
                                        .published
                                        .saturating_sub(last_metrics_mailbox_published);
                                    let consumed = stats
                                        .consumed
                                        .saturating_sub(last_metrics_mailbox_consumed);
                                    let replaced = stats
                                        .replaced_before_consumption
                                        .saturating_sub(last_metrics_mailbox_replaced);
                                    let cleared = stats
                                        .cleared
                                        .saturating_sub(last_metrics_mailbox_cleared);
                                    last_metrics_mailbox_published = stats.published;
                                    last_metrics_mailbox_consumed = stats.consumed;
                                    last_metrics_mailbox_replaced = stats.replaced_before_consumption;
                                    last_metrics_mailbox_cleared = stats.cleared;
                                    (
                                        published as f64 / elapsed,
                                        consumed as f64 / elapsed,
                                        replaced as f64 / elapsed,
                                        cleared as f64 / elapsed,
                                    )
                                })
                                .unwrap_or((0.0, 0.0, 0.0, 0.0));
                        let frame_rate_gap = (decoded_fps - fps).max(0.0);
                        let preview_is_lagging =
                            preview_frame_rate_is_lagging(decoded_fps, fps);
                        if preview_is_lagging {
                            preview_lag_windows = preview_lag_windows.saturating_add(1);
                            if preview_lag_windows >= 3 && !preview_lag_active {
                                tracing::warn!(
                                    decoded_fps,
                                    preview_fps = fps,
                                    frame_rate_gap,
                                    consumed_fps,
                                    replaced_fps,
                                    "AirPlay preview is persistently falling behind decoded video"
                                );
                                preview_lag_active = true;
                            }
                        } else {
                            preview_lag_windows = 0;
                            if preview_lag_active {
                                tracing::info!(
                                    decoded_fps,
                                    preview_fps = fps,
                                    frame_rate_gap,
                                    "AirPlay preview frame-rate lag recovered"
                                );
                                preview_lag_active = false;
                            }
                        }
                        let mailbox_age_avg_ms = if mailbox_age_samples == 0 {
                            0.0
                        } else {
                            mailbox_age_total_ms / mailbox_age_samples as f64
                        };
                        let mailbox_age_peak_ms = mailbox_age_max_ms;
                        let stale_drops_per_sec = stale_frames_dropped as f64 / elapsed;
                        mailbox_age_total_ms = 0.0;
                        mailbox_age_max_ms = 0.0;
                        mailbox_age_samples = 0;
                        stale_frames_dropped = 0;
                        last_preview_output_frames = preview_output_frames;
                        last_metrics_at = Instant::now();
                        Some(format!(
                            "预览 {:.1} FPS · 解码 {:.1}/s · 差值 {:.1} FPS · 消费 {:.1}/s · 覆盖 {:.1}/s · 清空 {:.1}/s · 等帧 {:.1}/{:.1}ms · 过期丢弃 {:.1}/s · D3D11 {} · Present {} · 上传 {} · GPUI 回退呈现累计 {} · GPUI 回退失败 {} · 设备恢复失败 {} · 首帧恢复 {} · 资源重建 {} · 渲染错误 {} · 上传/绘制失败 {}/{} · 设备移除 {} · Present 失败 {} · HRESULT 0x{:08X} · 设备移除 HRESULT 0x{:08X} · 重建尝试 {}",
                            fps, decoded_fps, frame_rate_gap, consumed_fps, replaced_fps, cleared_fps, mailbox_age_avg_ms, mailbox_age_peak_ms, stale_drops_per_sec, recovery_state_label, presented, uploaded, fallback_published, GPUI_FALLBACK_FAILURES.load(Ordering::Relaxed), recovery_failures, recoveries, resource_recoveries, render_errors, upload_failures, draw_failures, device_removals, present_failures, last_present_hresult, device_removal_hresult, recovery_attempts
                        ))
                    } else {
                        None
                    };
                    let metrics = if refresh_pairing {
                        let stats = zenlink_video_view
                            .lock()
                            .ok()
                            .and_then(|slot| slot.as_ref().map(|view| view.stats()));
                        Some(match stats {
                            Some(stats) => format!(
                                "ZenLink · {}×{} · 解码 {:.1} FPS · 呈现 {:.1} FPS · {} · {:.1} ms · {:.2} Mbps · 队列替换 {}",
                                stats.width,
                                stats.height,
                                stats.decoded_fps,
                                stats.presented_fps,
                                if stats.hardware { "硬件解码" } else { "软件解码" },
                                stats.decode_ms,
                                stats.mbps,
                                stats.replaced
                            ),
                            None => "ZenLink VideoView 未初始化".to_owned(),
                        })
                    } else {
                        None
                    };

                    let zenlink_receiver_state = crate::airplay::zenlink_receiver_state();

                    // Keep native D3D11 presentation and child-window operations outside
                    // Entity::update. Those calls can synchronously dispatch Win32 messages;
                    // doing so while GPUI holds its mutable App borrow can re-enter the
                    // window frame loop and trigger "RefCell already borrowed".
                    let mut native_present_for_frame = prepared_frame.as_ref().map(
                        |(_, generation, frame, _)| {
                            let started = Instant::now();
                            let result = if crate::airplay::is_video_frame_generation_current(*generation)
                                .unwrap_or(false)
                            {
                                match frame.as_ref() {
                                    crate::airplay::DecodedVideoFrame::Bgra(frame) => {
                                        crate::video_renderer::upload_bgra_frame(
                                            frame.width,
                                            frame.height,
                                            frame.stride,
                                            &frame.data,
                                        )
                                    }
                                    crate::airplay::DecodedVideoFrame::Nv12(frame) => {
                                        crate::video_renderer::upload_nv12_frame(
                                            frame.width,
                                            frame.height,
                                            frame.y_stride,
                                            frame.uv_stride,
                                            &frame.data,
                                            frame.color_matrix,
                                        )
                                    }
                                }
                            } else {
                                Err(anyhow::anyhow!("frame belongs to an inactive stream generation"))
                            };
                            (result, started.elapsed())
                        },
                    );
                    let mut hide_native_surface_after_update = false;

                    let updated = this.update(cx, |this, cx| {
                        let mut changed = false;
                        let preview_status = match zenlink_receiver_state {
                            0 => "等待 iPhone 连接".to_owned(),
                            1 => "iPhone 已连接，等待视频配置".to_owned(),
                            _ => "ZenLink 正在接收视频数据".to_owned(),
                        };
                        if this.preview_status != preview_status {
                            this.preview_status = preview_status;
                            changed = true;
                        }
                        let connection_status = match rust_phone_control::input::ble::desktop::connection_state() {
                            rust_phone_control::input::ble::BleConnectionState::Disconnected => "未订阅 HID 报告",
                            rust_phone_control::input::ble::BleConnectionState::PartiallySubscribed => "部分 HID 报告已订阅",
                            rust_phone_control::input::ble::BleConnectionState::Suspended => "HID 输入已暂停",
                            rust_phone_control::input::ble::BleConnectionState::Ready => "HID 鼠标和键盘输入就绪",
                        };
                        let connected_name = rust_phone_control::input::ble::desktop::connected_device_name();
                        let ble_status = if rust_phone_control::input::ble::desktop::connection_state()
                            == rust_phone_control::input::ble::BleConnectionState::Ready
                        {
                            match connected_name {
                                Some(name) => format!("蓝牙连接成功：{name} · HID 鼠标和键盘输入就绪"),
                                None => format!("蓝牙已连接 · {connection_status} · 正在读取设备名称"),
                            }
                        } else {
                            format!("{} · {}", rust_phone_control::input::ble::desktop::lifecycle_status(), connection_status)
                        };
                        if this.ble_connection_status != ble_status {
                            this.ble_connection_status = ble_status.clone();
                            changed = true;
                        }
                        if mailbox_cleared {
                            hide_native_surface_after_update = true;
                            if let Some(cancel) = fallback_conversion_cancel.take() {
                                cancel.store(true, Ordering::Release);
                            }
                            fallback_pending_frame.clear_pending().ok();
                            if let Ok(mut result) = fallback_conversion_result.lock() {
                                *result = None;
                            }
                            this.preview_image = None;
                            this.preview_has_presented_frame = false;
                            fallback_displayed_dimensions = None;
                            this.preview_status = "镜像已断开，等待 iPhone 重新投屏".to_owned();
                            tracing::debug!("Cleared native and bitmap preview after mirror session teardown");
                            changed = true;
                        }
                        if let Some(label) = metrics {
                            if this.d3d11_metrics_label != label {
                                this.d3d11_metrics_label = label;
                                changed = true;
                            }
                        }
                        if refresh_pairing {
                            let status = match crate::airplay::airplay_diagnostics() {
                                Ok(snapshot) => {
                                    let receiver = if !snapshot.running {
                                        "接收服务：未启动"
                                    } else if snapshot.built_in_receiver {
                                        "接收服务：内置 AirPlay"
                                    } else {
                                        "接收服务：外部模式"
                                    };
                                    let fairplay = if !snapshot.built_in_receiver {
                                        "FairPlay：外部模式不适用"
                                    } else if snapshot.fairplay_provider_configured {
                                        "FairPlay：Provider 已配置（不代表授权已验证）"
                                    } else {
                                        "FairPlay：未配置授权 Provider，内置安全镜像不可用"
                                    };
                                    let decoder = if snapshot.media_foundation_available {
                                        "Media Foundation：可用"
                                    } else {
                                        "Media Foundation：不可用"
                                    };
                                    format!(
                                        "{}\n{}\n{}\n{}",
                                        snapshot.pipeline_label, receiver, fairplay, decoder
                                    )
                                }
                                Err(error) => format!(
                                    "{}\n诊断读取失败：{error:#}",
                                    crate::airplay::pipeline_status_label()
                                ),
                            };
                            if this.pipeline_status != status {
                                this.pipeline_status = status;
                                changed = true;
                            }
                        }
                        if refresh_pairing {
                            let pending = crate::airplay::pending_controller_approval();
                            let trusted = crate::airplay::trusted_controller_fingerprints()
                                .unwrap_or_default();
                            let denied = crate::airplay::denied_controller_fingerprints()
                                .unwrap_or_default();
                            if this.pending_airplay_controller != pending {
                                this.pending_airplay_controller = pending;
                                changed = true;
                            }
                            if this.trusted_airplay_controllers != trusted {
                                this.trusted_airplay_controllers = trusted;
                                changed = true;
                            }
                            if this.denied_airplay_controllers != denied {
                                this.denied_airplay_controllers = denied;
                                changed = true;
                            }
                        }
                        if let Some((sequence, generation, width, height, result, conversion_elapsed)) =
                            completed_fallback
                        {
                            match result {
                                Ok(bytes)
                                    if sequence >= latest_observed_frame_sequence
                                        && crate::airplay::is_video_frame_generation_current(generation)
                                            .unwrap_or(false) =>
                                {
                                    this.preview_image = Some(Arc::new(Image::from_bytes(
                                        ImageFormat::Bmp,
                                        bytes,
                                    )));
                                    this.preview_has_presented_frame = true;
                                    fallback_displayed_dimensions = Some((width, height));
                                    crate::airplay::mark_video_preview_submitted(sequence);
                                    GPUI_FALLBACK_PUBLISHED.fetch_add(1, Ordering::Relaxed);
                                    this.preview_status = format!(
                                        "GPUI 图像回退（D3D11 不可用） · {width} × {height} · sequence {sequence}"
                                    );
                                    tracing::trace!(
                                        sequence,
                                        generation,
                                        conversion_ms = conversion_elapsed.as_secs_f64() * 1000.0,
                                        "Published completed asynchronous fallback frame"
                                    );
                                    changed = true;
                                }
                                Ok(_) => {
                                    tracing::debug!(
                                        sequence,
                                        latest_observed_frame_sequence,
                                        generation,
                                        "Discarding stale fallback frame or frame from an inactive stream generation"
                                    );
                                }
                                Err(error) if crate::airplay::is_video_frame_generation_current(generation)
                                    .unwrap_or(false) => {
                                    GPUI_FALLBACK_FAILURES.fetch_add(1, Ordering::Relaxed);
                                    tracing::warn!(
                                        %error,
                                        sequence,
                                        "Could not convert failed native frame for GPUI fallback"
                                    );
                                    // Do not leave an older bitmap on screen as if it
                                    // represented the current stream after conversion failed.
                                    this.preview_image = None;
                                    fallback_displayed_dimensions = None;
                                    this.preview_status = format!(
                                        "GPUI 图像回退失败 · sequence {sequence} · {error}"
                                    );
                                    changed = true;
                                }
                                Err(_) => {
                                    tracing::debug!(sequence, generation, "Discarding failed fallback from an inactive stream generation");
                                }
                            }
                        }

                        if let Some((sequence, generation, frame, mailbox_age)) = prepared_frame
                            .filter(|(_, generation, _, _)| {
                                crate::airplay::is_video_frame_generation_current(*generation)
                                    .unwrap_or(false)
                            })
                        {
                            let (width, height, presentation_time_100ns) = match frame.as_ref() {
                                crate::airplay::DecodedVideoFrame::Bgra(frame) => {
                                    (frame.width, frame.height, None)
                                }
                                crate::airplay::DecodedVideoFrame::Nv12(frame) => {
                                    (frame.width, frame.height, frame.presentation_time_100ns)
                                }
                            };
                            let pts_delta_ms = presentation_time_100ns
                                .zip(last_observed_presentation_time_100ns)
                                .and_then(|(current, previous)| current.checked_sub(previous))
                                .map(|delta| delta as f64 / 10_000.0);
                            if let Some(pts) = presentation_time_100ns {
                                last_observed_presentation_time_100ns = Some(pts);
                            }
                            // The native upload was performed on the foreground executor
                            // before entering Entity::update, so synchronous Win32 callbacks
                            // cannot re-enter GPUI while its mutable App borrow is held.
                            let mut render_timings = None;
                            let (native_present, upload_elapsed) = native_present_for_frame
                                .take()
                                .unwrap_or_else(|| {
                                    (
                                        Err(anyhow::anyhow!("native presentation result is unavailable")),
                                        Duration::ZERO,
                                    )
                                });
                            let (display_path, used_fallback, conversion_elapsed) =
                                match native_present {
                                    Ok(timings) if crate::airplay::is_video_frame_generation_current(generation)
                                        .unwrap_or(false) => {
                                        render_timings = Some(timings);
                                        crate::airplay::mark_video_preview_submitted(sequence);
                                        // The native child surface owns the visible image.
                                        // Cancel stale CPU conversion work and discard any
                                        // completed bitmap that raced with native recovery.
                                        if let Some(cancel) = fallback_conversion_cancel.take() {
                                            cancel.store(true, Ordering::Release);
                                        }
                                        fallback_pending_frame.clear_pending().ok();
                                        if let Ok(mut result) = fallback_conversion_result.lock() {
                                            *result = None;
                                        }
                                        this.preview_image = None;
                                        fallback_displayed_dimensions = None;
                                        ("D3D11 原生预览", false, Duration::ZERO)
                                    }
                                    Ok(_) | Err(_) if !crate::airplay::is_video_frame_generation_current(generation)
                                        .unwrap_or(false) => {
                                        hide_native_surface_after_update = true;
                                        this.preview_image = None;
                                        ("等待当前投屏会话的视频帧", false, Duration::ZERO)
                                    }
                                    Ok(_) => {
                                        hide_native_surface_after_update = true;
                                        this.preview_image = None;
                                        ("等待当前投屏会话的视频帧", false, Duration::ZERO)
                                    }
                                    Err(error) => {
                                        hide_native_surface_after_update = true;
                                        // Do not keep a bitmap from the previous resolution
                                        // visible while the new frame is converted in the
                                        // background. Same-resolution fallback may retain its
                                        // last frame to avoid flicker during normal conversion.
                                        if fallback_displayed_dimensions
                                            .is_some_and(|displayed| displayed != (width, height))
                                        {
                                            this.preview_image = None;
                                            fallback_displayed_dimensions = None;
                                        }
                                        tracing::debug!(
                                            %error,
                                            sequence,
                                            "D3D11 frame upload unavailable; scheduling bounded asynchronous GPUI fallback conversion"
                                        );
                                        let conversion_cancel = Arc::new(AtomicBool::new(false));
                                        if let Some(previous) =
                                            fallback_conversion_cancel.replace(conversion_cancel.clone())
                                        {
                                            // Stop converting an obsolete frame immediately; the
                                            // worker will continue with the newest pending request.
                                            previous.store(true, Ordering::Release);
                                        }
                                        let pending_frame = (
                                            sequence,
                                            generation,
                                            width,
                                            height,
                                            frame.clone(),
                                            conversion_cancel,
                                        );
                                        let pending_slot = fallback_pending_frame.clone();
                                        // Coalesce to one pending item. The slot and in-flight
                                        // flag are coordinated under one lock to avoid lost wakeups.
                                        let should_spawn = pending_slot.submit(
                                            pending_frame.clone(),
                                            &fallback_conversion_in_flight,
                                        );
                                        if should_spawn {
                                            let result_slot = fallback_conversion_result.clone();
                                            let in_flight = fallback_conversion_in_flight.clone();
                                            let pending_slot = fallback_pending_frame.clone();
                                            let cancel = worker_cancel.clone();
                                            let spawn = std::thread::Builder::new()
                                                .name("airplay-fallback-convert".to_owned())
                                                .spawn(move || {
                                                    let _in_flight_guard =
                                                        FallbackConversionInFlightGuard(Some(in_flight.clone()));
                                                    let mut current = Some(pending_frame);
                                                    while let Some((
                                                        sequence,
                                                        generation,
                                                        width,
                                                        height,
                                                        frame,
                                                        frame_cancel,
                                                    )) = current.take()
                                                    {
                                                        if cancel.load(Ordering::Acquire) {
                                                            let _ = pending_slot.clear_and_release(&in_flight);
                                                            _in_flight_guard.disarm();
                                                            return;
                                                        }
                                                        if !frame_cancel.load(Ordering::Acquire) {
                                                            let started = Instant::now();
                                                            let result = decoded_frame_to_bmp(
                                                                frame.as_ref(),
                                                                || cancel.load(Ordering::Acquire)
                                                                    || frame_cancel.load(Ordering::Acquire),
                                                            );
                                                            let elapsed = started.elapsed();
                                                            if !cancel.load(Ordering::Acquire)
                                                                && !frame_cancel.load(Ordering::Acquire)
                                                                && crate::airplay::is_video_frame_generation_current(generation).unwrap_or(false)
                                                            {
                                                                if let Ok(mut slot) = result_slot.lock() {
                                                                    if !cancel.load(Ordering::Acquire)
                                                                        && !frame_cancel.load(Ordering::Acquire)
                                                                        && crate::airplay::is_video_frame_generation_current(generation).unwrap_or(false)
                                                                    {
                                                                        *slot = Some((sequence, generation, width, height, result, elapsed));
                                                                    }
                                                                }
                                                            }
                                                        }

                                                        // A per-frame cancellation (for example, native
                                                        // D3D11 recovery) skips only that frame. A newer
                                                        // pending request has its own token and remains valid.
                                                        match pending_slot.take_or_release(&in_flight) {
                                                            Ok(Some(next)) => current = Some(next),
                                                            Ok(None) => {
                                                                _in_flight_guard.disarm();
                                                                return;
                                                            }
                                                            Err(()) => break,
                                                        }
                                                    }
                                                });
                                            if let Err(error) = spawn {
                                                fallback_pending_frame.clear_and_release(&fallback_conversion_in_flight).ok();
                                                fallback_conversion_in_flight.store(false, Ordering::Release);
                                                tracing::warn!(
                                                    %error,
                                                    sequence,
                                                    "Could not spawn bounded GPUI fallback conversion worker"
                                                );
                                            }
                                        }
                                        if this.preview_image.is_some() {
                                            (
                                                "GPUI 图像回退（等待最新帧）",
                                                false,
                                                Duration::ZERO,
                                            )
                                        } else {
                                            (
                                                "GPUI 回退准备中",
                                                false,
                                                Duration::ZERO,
                                            )
                                        }
                                    }
                                };
                            mailbox_age_latency.record(mailbox_age);
                            d3d11_upload_latency.record(
                                render_timings.map(|timings| timings.upload).unwrap_or(upload_elapsed),
                            );
                            if let Some(timings) = render_timings {
                                d3d11_present_latency.record(timings.present);
                            }
                            if used_fallback && !conversion_elapsed.is_zero() {
                                fallback_conversion_latency.record(conversion_elapsed);
                            }
                            if preview_latency_window_started_at.elapsed() >= Duration::from_secs(1) {
                                if let Some(average_ms) = mailbox_age_latency.average_ms() {
                                    tracing::info!(
                                        samples = mailbox_age_latency.count,
                                        average_ms,
                                        p50_ms = mailbox_age_latency.percentile_ms(50).unwrap_or_default(),
                                        p95_ms = mailbox_age_latency.percentile_ms(95).unwrap_or_default(),
                                        p99_ms = mailbox_age_latency.percentile_ms(99).unwrap_or_default(),
                                        max_ms = mailbox_age_latency.max_nanos as f64 / 1_000_000.0,
                                        "AirPlay preview mailbox-age latency (1s window; histogram upper-bound percentiles)"
                                    );
                                }
                                if let Some(average_ms) = d3d11_upload_latency.average_ms() {
                                    tracing::info!(
                                        samples = d3d11_upload_latency.count,
                                        average_ms,
                                        p50_ms = d3d11_upload_latency.percentile_ms(50).unwrap_or_default(),
                                        p95_ms = d3d11_upload_latency.percentile_ms(95).unwrap_or_default(),
                                        p99_ms = d3d11_upload_latency.percentile_ms(99).unwrap_or_default(),
                                        max_ms = d3d11_upload_latency.max_nanos as f64 / 1_000_000.0,
                                        "AirPlay D3D11 upload latency (1s window; histogram upper-bound percentiles)"
                                    );
                                }
                                if let Some(average_ms) = d3d11_present_latency.average_ms() {
                                    tracing::info!(
                                        samples = d3d11_present_latency.count,
                                        average_ms,
                                        p50_ms = d3d11_present_latency.percentile_ms(50).unwrap_or_default(),
                                        p95_ms = d3d11_present_latency.percentile_ms(95).unwrap_or_default(),
                                        p99_ms = d3d11_present_latency.percentile_ms(99).unwrap_or_default(),
                                        max_ms = d3d11_present_latency.max_nanos as f64 / 1_000_000.0,
                                        "AirPlay D3D11 Present-call latency (1s window; histogram upper-bound percentiles)"
                                    );
                                }
                                if let Some(average_ms) = fallback_conversion_latency.average_ms() {
                                    tracing::info!(
                                        samples = fallback_conversion_latency.count,
                                        average_ms,
                                        p50_ms = fallback_conversion_latency.percentile_ms(50).unwrap_or_default(),
                                        p95_ms = fallback_conversion_latency.percentile_ms(95).unwrap_or_default(),
                                        p99_ms = fallback_conversion_latency.percentile_ms(99).unwrap_or_default(),
                                        max_ms = fallback_conversion_latency.max_nanos as f64 / 1_000_000.0,
                                        "AirPlay GPUI fallback conversion latency (1s window; histogram upper-bound percentiles)"
                                    );
                                }
                                mailbox_age_latency = PreviewLatencyHistogram::default();
                                d3d11_upload_latency = PreviewLatencyHistogram::default();
                                d3d11_present_latency = PreviewLatencyHistogram::default();
                                fallback_conversion_latency = PreviewLatencyHistogram::default();
                                preview_latency_window_started_at = Instant::now();
                            }
                            tracing::trace!(
                                sequence,
                                presentation_time_100ns,
                                pts_delta_ms,
                                mailbox_age_ms = mailbox_age.as_secs_f64() * 1000.0,
                                fallback_conversion_ms = conversion_elapsed.as_secs_f64() * 1000.0,
                                d3d11_upload_ms = render_timings.map(|timings| timings.upload.as_secs_f64() * 1000.0),
                                d3d11_present_ms = render_timings.map(|timings| timings.present.as_secs_f64() * 1000.0),
                                d3d11_total_ms = upload_elapsed.as_secs_f64() * 1000.0,
                                fallback_frame = used_fallback,
                                "Video frame pipeline latency and source PTS"
                            );
                            if pts_delta_ms.is_some_and(|delta| delta.abs() > 250.0) {
                                tracing::warn!(
                                    sequence,
                                    presentation_time_100ns,
                                    pts_delta_ms,
                                    "Large AirPlay video PTS discontinuity observed; frame retained for presentation"
                                );
                            }

                            // A decoded frame is not necessarily a visible frame:
                            // native Present may have failed while the asynchronous GPUI
                            // bitmap fallback is still being prepared. Do not reveal the
                            // native child HWND until D3D11 actually presented a frame.
                            // A completed fallback bitmap is independently safe to show.
                            this.preview_has_presented_frame =
                                display_path == "D3D11 原生预览" || this.preview_image.is_some();
                            this.preview_status = format!(
                                "{display_path} · {width} × {height} · sequence {sequence}"
                            );
                            changed = true;
                        }
                        if changed {
                            cx.notify();
                        }
                        ()
                    });
                    match updated {
                        Ok(()) => {}
                        Err(_) => {
                            tracing::debug!("Stopping GPUI AirPlay poll task because its app entity is no longer available");
                            break;
                        }
                    }
                    // Hide the native child window only after Entity::update has released
                    // GPUI's mutable App borrow.
                    if hide_native_surface_after_update {
                        crate::video_renderer::hide_native_video_surface();
                    }
                }
            }));
            crate::logging::startup_checkpoint("render: frame poll spawned");
        }
        #[cfg(windows)]
        crate::logging::startup_checkpoint("render: after frame poll setup");

        // Build each major region in its own function. Keeping the opaque GPUI
        // element types shallow avoids a single enormous nested builder tree.
        let header = render_header(self, cx);
        crate::logging::startup_checkpoint("render: header built");
        // Keep the handset preview at one consistent default size for every iPhone model.
        let workspace = render_workspace(self, cx);
        crate::logging::startup_checkpoint("render: workspace built");
        let content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap_2()
            .child(header)
            .child(workspace);
        let root = div()
            .flex()
            .size_full()
            .p_2()
            .gap_2()
            .bg(gpui_kit::rgb(0xF3F4F6))
            .text_color(cx.theme().foreground)
            .child(render_navigation_rail(self, cx))
            .child(content);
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
        let button = Button::new(id)
            .icon(icon)
            .tooltip(tooltip)
            .compact();
        if selected { button.secondary() } else { button.ghost() }
    };

    div()
        .flex()
        .flex_col()
        .items_center()
        .w(px(48.))
        .h_full()
        .gap_2()
        .p_1()
        .rounded_xl()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            nav_button(
                "nav-mirroring",
                fluent_icon(include_bytes!("../assets/fluent/phone-desktop-24-regular.svg")),
                "投屏",
                app.active_navigation == 0,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 0;
                this.show_settings = false;
                this.show_connect_panel = false;
                cx.notify();
            })),
        )
        .child(
            nav_button(
                "nav-devices",
                fluent_icon(include_bytes!("../assets/fluent/projection-screen-24-regular.svg")),
                "设备",
                app.active_navigation == 1,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 1;
                this.show_settings = false;
                this.show_connect_panel = false;
                cx.notify();
            })),
        )
        .child(
            nav_button(
                "nav-device-hub",
                fluent_icon(include_bytes!("../assets/fluent/apps-24-regular.svg")),
                "设备中心",
                app.active_navigation == 2,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 2;
                this.show_settings = false;
                this.apple_driver_status = "设备中心".to_owned();
                cx.notify();
            })),
        )
        .child(
            nav_button(
                "nav-settings",
                fluent_icon(include_bytes!("../assets/fluent/settings-24-regular.svg")),
                "设置",
                app.active_navigation == 3,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 3;
                this.show_settings = true;
                cx.notify();
            })),
        )
        .child(div().w_full().h(px(1.)).my_1().bg(gpui_kit::rgb(0xE5E7EB)))
        .child(
            nav_button(
                "nav-device-binding",
                fluent_icon(include_bytes!("../assets/fluent/usb-plug-24-regular.svg")),
                "设备绑定",
                app.active_navigation == 4,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 4;
                this.show_settings = false;
                this.show_connect_panel = true;
                cx.notify();
            })),
        )
        .child(
            nav_button(
                "nav-output",
                fluent_icon(include_bytes!("../assets/fluent/video-recording-20-regular.svg")),
                "输出",
                app.active_navigation == 5,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 5;
                this.show_settings = true;
                this.external_receiver_status = "输出设置".to_owned();
                cx.notify();
            })),
        )
        .child(
            nav_button(
                "nav-driver",
                fluent_icon(include_bytes!("../assets/fluent/developer-board-20-regular.svg")),
                "驱动管理",
                app.active_navigation == 6,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 6;
                this.show_settings = true;
                this.apple_driver_mode = true;
                cx.notify();
            })),
        )
        .child(div().flex_1())
        .child(
            nav_button(
                "nav-about",
                fluent_icon(include_bytes!("../assets/fluent/info-24-regular.svg")),
                "关于",
                app.active_navigation == 7,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_navigation = 7;
                this.show_settings = true;
                this.external_receiver_status = "iPhoneMirror · Rust + GPUI".to_owned();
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
    let running = app.airplay_status.contains("运行中") || app.airplay_status.contains("Running");
    div()
        .flex()
        .items_center()
        .justify_between()
        .h(px(58.))
        .px_4()
        .gap_3()
        .rounded_xl()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::rgb(0xE5EAF1))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(px(32.))
                        .h(px(32.))
                        .rounded_lg()
                        .bg(gpui_kit::rgb(0x2563EB))
                        .child(Label::new("i")),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0()
                        .child(Label::new("iPhoneMirror"))
                        .child(Label::new("无线设备连接与屏幕镜像")),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .rounded_full()
                .bg(gpui_kit::rgb(0xF0FDF4))
                .border_1()
                .border_color(gpui_kit::rgb(0xBBF7D0))
                .child(
                    div()
                        .w(px(8.))
                        .h(px(8.))
                        .rounded_full()
                        .bg(gpui_kit::rgb(connection_color)),
                )
                .child(Label::new(if running {
                    "投屏中"
                } else {
                    connection_label
                })),
        )
        .child(render_iphonemirror_controls(app, cx))
        .child(div().flex_1())
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    Button::new("airplay-start-header")
                        .primary()
                        .icon(fluent_icon(include_bytes!("../assets/fluent/video-recording-20-regular.svg")))
                        .label("开始")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.airplay_status = start_legacy_airplay_from_ui(this);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("airplay-stop-header")
                        .icon(fluent_icon(include_bytes!("../assets/fluent/dismiss-20-regular.svg")))
                        .label("停止")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.airplay_status = stop_airplay_status();
                            reset_iphonemirror_ui_state(this);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("open-settings")
                        .icon(fluent_icon(include_bytes!("../assets/fluent/settings-24-regular.svg")))
                        .label(if app.show_settings {
                            "关闭设置"
                        } else {
                            "设置"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_settings = !this.show_settings;
                            cx.notify();
                        })),
                ),
        )
}

#[cfg(windows)]
fn render_iphonemirror_controls(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .max_w(px(260.))
                .child(Label::new(app.iphonemirror_status.clone()))
                .children(app.iphonemirror_devices.iter().map(|device| {
                    let device_id = device.id.clone();
                    let device_name = device.name.clone();
                    Button::new(format!("iphonemirror-device-{device_id}"))
                        .label(format!("连接 {device_name}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.iphonemirror_busy || this.iphonemirror_active {
                                return;
                            }
                            let hwnd = this.iphonemirror_preview_window.lock().ok()
                                .and_then(|slot| slot.as_ref().map(|preview| preview.hwnd() as usize));
                            let Some(hwnd) = hwnd.filter(|hwnd| *hwnd != 0) else {
                                this.iphonemirror_status = "预览窗口尚未初始化，请稍后重试".to_owned();
                                cx.notify();
                                return;
                            };
                            this.iphonemirror_busy = true;
                            this.iphonemirror_status = format!("正在连接 {device_name}…");
                            let selected_id = device_id.clone();
                            // The GPUI listener is Fn and may be invoked repeatedly.
                            // Clone per invocation before moving the name into the task.
                            let selected_name = device_name.clone();
                            let task = cx.spawn(async move |this, cx| {
                                let result = cx.background_executor().spawn(async move {
                                    crate::airplay::select_iphonemirror_device(&selected_id)?;
                                    if let Err(error) = crate::airplay::attach_iphonemirror_preview(hwnd as *mut std::ffi::c_void) {
                                        let _ = crate::airplay::stop_iphonemirror_session();
                                        return Err(error);
                                    }
                                    Ok::<(), anyhow::Error>(())
                                }).await;
                                let _ = this.update(cx, |this, cx| {
                                    this.iphonemirror_busy = false;
                                    match result {
                                        Ok(()) => {
                                            if let Ok(mut legacy) = this.zenlink_video_view.lock() {
                                                drop(legacy.take());
                                            }
                                            this.iphonemirror_preview_claimed = true;
                                            let activated = match this.iphonemirror_preview_window.lock() {
                                                Ok(slot) => match slot.as_ref() {
                                                    Some(preview) => preview.activate_input(),
                                                    None => Err(anyhow::anyhow!("iPhoneMirror preview window is missing")),
                                                },
                                                Err(_) => Err(anyhow::anyhow!("iPhoneMirror preview window lock is poisoned")),
                                            };
                                            match activated {
                                                Ok(()) => {
                                                    this.iphonemirror_active = true;
                                                    this.preview_has_presented_frame = false;
                                                    this.preview_status = "iPhoneMirror 等待视频帧".to_owned();
                                                    this.iphonemirror_status = format!("{selected_name} 已连接，正在等待视频帧");
                                                }
                                                Err(error) => {
                                                    this.iphonemirror_status = format!("预览输入切换失败：{error:#}");
                                                    tracing::error!(error = %error, "Could not activate iPhoneMirror preview input");
                                                }
                                            }
                                        }
                                        Err(error) => {
                                            this.iphonemirror_status = format!("连接失败：{error:#}");
                                            tracing::error!(error = %error, "Could not create iPhoneMirror wireless session");
                                        }
                                    }
                                    cx.notify();
                                });
                                // Poll the Core session independently from the legacy
                                // decoder mailbox so the UI reports real native frames.
                                for _ in 0..240 {
                                    cx.background_executor().timer(Duration::from_millis(500)).await;
                                    let status = cx.background_executor().spawn(async move {
                                        crate::airplay::iphonemirror_session_status()
                                    }).await;
                                    let Ok(status) = status else {
                                        break;
                                    };
                                    let _ = this.update(cx, |this, cx| {
                                        if this.iphonemirror_active {
                                            if status.video_frames > 0 {
                                                this.preview_status = "iPhoneMirror 原生预览".to_owned();
                                            } else {
                                                this.preview_status = "iPhoneMirror 等待视频帧".to_owned();
                                            }
                                            this.iphonemirror_status = format!(
                                                "{} · {}x{} · {:.1} FPS · {:.1} ms · 视频帧 {}",
                                                selected_name,
                                                status.width,
                                                status.height,
                                                status.fps,
                                                status.latency_ms,
                                                status.video_frames
                                            );
                                            cx.notify();
                                        }
                                    });
                                }
                            });
                            this.iphonemirror_task = Some(task);
                            cx.notify();
                        }))
                })),
        )
        .child(
            Button::new("iphonemirror-refresh")
                .label("刷新设备")
                .on_click(cx.listener(|this, _, _, cx| {
                    if this.iphonemirror_busy {
                        return;
                    }
                    this.iphonemirror_busy = true;
                    let task = cx.spawn(async move |this, cx| {
                        let result = cx.background_executor().spawn(async move {
                            crate::airplay::iphonemirror_wireless_devices()
                        }).await;
                        let _ = this.update(cx, |this, cx| {
                            this.iphonemirror_busy = false;
                            match result {
                                Ok(devices) => {
                                    this.iphonemirror_devices = devices;
                                    this.iphonemirror_status = format!(
                                        "已刷新，发现 {} 台设备",
                                        this.iphonemirror_devices.len()
                                    );
                                }
                                Err(error) => {
                                    this.iphonemirror_status = format!("刷新失败：{error:#}");
                                }
                            }
                            cx.notify();
                        });
                    });
                    this.iphonemirror_task = Some(task);
                    cx.notify();
                })),
        )
        .child(
            Button::new("iphonemirror-session-stop")
                .label("断开当前设备")
                .on_click(cx.listener(|this, _, _, cx| {
                    if this.iphonemirror_busy || !this.iphonemirror_active {
                        return;
                    }
                    this.iphonemirror_busy = true;
                    this.iphonemirror_status = "正在断开当前 iPhone…".to_owned();
                    let task = cx.spawn(async move |this, cx| {
                        let result = cx.background_executor().spawn(async move {
                            crate::airplay::stop_iphonemirror_session()
                        }).await;
                        let _ = this.update(cx, |this, cx| {
                            this.iphonemirror_busy = false;
                            this.iphonemirror_active = false;
                            this.preview_status = "镜像已断开".to_owned();
                            this.preview_has_presented_frame = false;
                            this.iphonemirror_status = match result {
                                Ok(()) => "当前设备已断开，可以选择另一台 iPhone".to_owned(),
                                Err(error) => format!("断开失败：{error:#}"),
                            };
                            cx.notify();
                        });
                    });
                    this.iphonemirror_task = Some(task);
                    cx.notify();
                })),
        )
        .child(
            Button::new("iphonemirror-core-start")
                 .label(if app.iphonemirror_busy { "Core 启动中…" } else if app.iphonemirror_active { "iPhoneMirror 已连接" } else { "启动 iPhoneMirror Core" })
                .on_click(cx.listener(|this, _, _, cx| {
                    if this.iphonemirror_busy || this.iphonemirror_active {
                        return;
                    }
                    this.iphonemirror_busy = true;
                    this.iphonemirror_status = "正在启动 iPhoneMirror Core…".to_owned();
                    this.iphonemirror_devices.clear();
                    let task = cx.spawn(async move |this, cx| {
                        let result = cx.background_executor().spawn(async move {
                            crate::airplay::start_iphonemirror()?;
                            crate::airplay::iphonemirror_wireless_devices()
                        }).await;
                        let _ = this.update(cx, |this, cx| {
                            this.iphonemirror_busy = false;
                            match result {
                                Ok(devices) => {
                                    this.iphonemirror_status = format!("Core 接收器已启动，发现 {} 台设备", devices.len());
                                    this.iphonemirror_devices = devices;
                                }
                                Err(error) => {
                                    this.iphonemirror_status = format!("Core 启动失败：{error:#}");
                                    tracing::error!(error = %error, "iPhoneMirror Core receiver start failed");
                                }
                            }
                            cx.notify();
                        });
                        // AirPlay discovery can complete after the receiver is ready.
                        // Refresh briefly so the iPhone appears after the user selects it
                        // from Control Center, without blocking the GPUI thread.
                        for _ in 0..60 {
                            cx.background_executor().timer(Duration::from_secs(1)).await;
                            let devices = cx.background_executor().spawn(async move {
                                crate::airplay::iphonemirror_wireless_devices()
                            }).await;
                            let Ok(devices) = devices else {
                                break;
                            };
                            let _ = this.update(cx, |this, cx| {
                                this.iphonemirror_devices = devices;
                                if !this.iphonemirror_active {
                                    this.iphonemirror_status = format!(
                                        "Core 接收器运行中，发现 {} 台设备；请在 iPhone 控制中心打开屏幕镜像",
                                        this.iphonemirror_devices.len()
                                    );
                                }
                                cx.notify();
                            });
                        }
                    });
                    this.iphonemirror_task = Some(task);
                    cx.notify();
                })),
        )
}

#[cfg(not(windows))]
fn render_iphonemirror_controls(
    _: &PhoneControlApp,
    _: &Context<PhoneControlApp>,
) -> impl IntoElement {
    div()
}

fn render_workspace(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    crate::logging::startup_checkpoint("workspace: before left sidebar");
    let sidebar = render_left_sidebar(app, cx).into_any_element();
    crate::logging::startup_checkpoint("workspace: left sidebar built");

    let preview = render_preview_column(app, cx).into_any_element();
    crate::logging::startup_checkpoint("workspace: preview column built");

    let mut stage = div()
        .flex()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .gap_2()
        .p_2()
        .rounded_xl()
        .bg(gpui_kit::rgb(0xF5F6F8))
        .border_1()
        .border_color(gpui_kit::rgb(0xE3E5E8))
        .child(sidebar)
        .child(preview);
    if app.show_settings {
        crate::logging::startup_checkpoint("workspace: before settings panel");
        let settings = render_settings_panel(app, cx).into_any_element();
        crate::logging::startup_checkpoint("workspace: settings panel built");
        stage = stage.child(div().w(px(362.)).h_full().child(settings));
    }
    let stage = stage.into_any_element();
    crate::logging::startup_checkpoint("workspace: stage built");

    let dock = div()
        .flex()
        .items_center()
        .justify_center()
        .h(px(38.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .px_4()
                .h(px(34.))
                .rounded_2xl()
                .bg(gpui_kit::rgb(0xFFFFFF))
                .border_1()
                .border_color(gpui_kit::rgb(0xE2E8F0))
                .child(Label::new("电脑鼠标直接操作手机"))
                .child(Label::new(
                    "移动鼠标指向 App，单击打开；拖动和滚轮可继续操作",
                )),
        )
        .into_any_element();
    crate::logging::startup_checkpoint("workspace: dock built");

    let mut workspace = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .gap_1()
        .child(stage)
        .child(dock);
    if app.pending_airplay_controller.is_some() || !app.airplay_approval_status.is_empty() {
        let approval = pending_airplay_approval_panel(app, cx).into_any_element();
        workspace = workspace.child(approval);
    }
    crate::logging::startup_checkpoint("workspace: complete");
    workspace.into_any_element()
}

fn render_wireless_controls(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> AnyElement {
    crate::logging::startup_checkpoint("sidebar: wireless controls helper entered");
    let selected_device = app.selected_apple_device.clone();
    crate::logging::startup_checkpoint("sidebar: before wireless button");
    let wireless_icon_data: &'static [u8] =
        include_bytes!("../assets/fluent/phone-desktop-24-regular.svg");
    crate::logging::startup_checkpoint("sidebar: wireless icon bytes ready");

    let wireless_icon = fluent_icon(wireless_icon_data);
    crate::logging::startup_checkpoint("sidebar: wireless icon parsed");

    let wireless_button = Button::new("mirroring-wireless-control");
    crate::logging::startup_checkpoint("sidebar: wireless button created");

    let wireless_button = wireless_button
        .icon(wireless_icon)
        .label("无线控制")
        .tooltip("启动所选 iPhone 的无线触控")
        .ghost()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.apple_driver_status = match selected_device.clone() {
                Some(udid) => match crate::apple_touch::start(udid) {
                    Ok(()) => "Wi-Fi 触控正在连接".to_owned(),
                    Err(error) => format!("Wi-Fi 触控启动失败：{error}"),
                },
                None => "请先到设备列表选择已配对的 iPhone".to_owned(),
            };
            cx.notify();
        }));
    crate::logging::startup_checkpoint("sidebar: wireless button configured");

    crate::logging::startup_checkpoint("sidebar: wireless button configured");

    crate::logging::startup_checkpoint("sidebar: before USB button");
    let usb_icon_data: &'static [u8] =
        include_bytes!("../assets/fluent/usb-plug-24-regular.svg");
    crate::logging::startup_checkpoint("sidebar: USB icon bytes ready");

    let usb_icon = fluent_icon(usb_icon_data);
    crate::logging::startup_checkpoint("sidebar: USB icon parsed");

    let usb_button = Button::new("mirroring-usb-control");
    crate::logging::startup_checkpoint("sidebar: USB button created");

    let usb_button = usb_button
        .icon(usb_icon)
        .label("USB 控制")
        .tooltip("当前投屏链路不需要 USB 数据线")
        .ghost();
    crate::logging::startup_checkpoint("sidebar: USB button configured");

    let usb_button = usb_button
        .on_click(cx.listener(|this, _, _, cx| {
            this.apple_driver_status = "无线投屏与蓝牙控制不需要连接 USB 数据线".to_owned();
            cx.notify();
        }));
    crate::logging::startup_checkpoint("sidebar: USB button callback configured");

    let usb_button = usb_button.into_any_element();
    crate::logging::startup_checkpoint("sidebar: USB button built");

    let bluetooth_button = Button::new("mirroring-bluetooth-control")
        .icon(fluent_icon(include_bytes!("../assets/fluent/cursor-20-regular.svg")))
        .label("蓝牙鼠标控制")
        .tooltip("启动 iPhoneMirror BLE HID 控制")
        .ghost()
        .on_click(|_, _, _| start_ble())
        .into_any_element();
    crate::logging::startup_checkpoint("sidebar: Bluetooth button built");

    let wireless_controls = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(wireless_button)
        .child(usb_button)
        .child(bluetooth_button)
        .into_any_element();
    crate::logging::startup_checkpoint("sidebar: wireless controls built");
    wireless_controls
}

fn render_media_controls(cx: &Context<PhoneControlApp>) -> AnyElement {
    let media_output_button = Button::new("mirroring-media-output")
        .icon(fluent_icon(include_bytes!("../assets/fluent/video-recording-20-regular.svg")))
        .label("媒体输出")
        .tooltip("媒体输出设置")
        .ghost()
        .on_click(cx.listener(|this, _, _, cx| {
            this.external_receiver_status = "媒体输出设置正在迁移".to_owned();
            cx.notify();
        }))
        .into_any_element();
    let image_settings_button = Button::new("mirroring-image-settings")
        .icon(fluent_icon(include_bytes!("../assets/fluent/image-edit-20-regular.svg")))
        .label("图像设置")
        .tooltip("调整投屏画面")
        .ghost()
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_settings = true;
            this.active_navigation = 3;
            cx.notify();
        }))
        .into_any_element();
    let separate_window_button = Button::new("mirroring-separate-window")
        .icon(fluent_icon(include_bytes!("../assets/fluent/window-new-20-regular.svg")))
        .label("独立预览窗口")
        .tooltip("在独立窗口显示投屏")
        .ghost()
        .on_click(cx.listener(|this, _, _, cx| {
            this.preview_status = "独立预览窗口功能正在迁移".to_owned();
            cx.notify();
        }))
        .into_any_element();
    let media_controls = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(media_output_button)
        .child(image_settings_button)
        .child(separate_window_button)
        .into_any_element();
    crate::logging::startup_checkpoint("sidebar: media controls built");
    media_controls
}

fn render_utility_controls(cx: &Context<PhoneControlApp>) -> AnyElement {
    let screenshot_button = Button::new("mirroring-screenshot")
        .icon(fluent_icon(include_bytes!("../assets/fluent/screenshot-20-regular.svg")))
        .label("截图")
        .tooltip("保存当前投屏画面")
        .ghost()
        .on_click(cx.listener(|this, _, _, cx| {
            this.preview_status = "截图功能正在迁移".to_owned();
            cx.notify();
        }))
        .into_any_element();
    let copy_text_button = Button::new("mirroring-copy-screen-text")
        .icon(fluent_icon(include_bytes!("../assets/fluent/copy-20-regular.svg")))
        .label("复制屏幕文字")
        .tooltip("识别并复制屏幕文字")
        .ghost()
        .on_click(cx.listener(|this, _, _, cx| {
            this.preview_status = "屏幕文字识别功能正在迁移".to_owned();
            cx.notify();
        }))
        .into_any_element();
    let refresh_button = Button::new("mirroring-refresh-preview")
        .icon(fluent_icon(include_bytes!("../assets/fluent/arrow-clockwise-20-regular.svg")))
        .label("刷新设备")
        .tooltip("刷新已识别的设备")
        .ghost()
        .on_click(cx.listener(|this, _, _, cx| {
            match crate::apple_driver::scan_devices() {
                Ok(devices) => {
                    let previous = this.selected_apple_device.clone();
                    this.apple_devices = devices;
                    this.selected_apple_device = previous
                        .filter(|id| this.apple_devices.iter().any(|device| &device.id == id))
                        .or_else(|| this.apple_devices.first().map(|device| device.id.clone()));
                    this.apple_driver_status = format!("已识别 {} 台设备", this.apple_devices.len());
                }
                Err(error) => this.apple_driver_status = error,
            }
            cx.notify();
        }))
        .into_any_element();
    let send_files_button = Button::new("mirroring-send-files")
        .icon(fluent_icon(include_bytes!("../assets/fluent/folder-open-20-regular.svg")))
        .label("发送文件")
        .tooltip("向 iPhone 发送文件")
        .ghost()
        .on_click(cx.listener(|this, _, _, cx| {
            this.preview_status = "文件发送功能正在迁移".to_owned();
            cx.notify();
        }))
        .into_any_element();
    let fullscreen_button = Button::new("mirroring-fullscreen")
        .icon(fluent_icon(include_bytes!("../assets/fluent/full-screen-maximize-20-regular.svg")))
        .label("全屏预览")
        .tooltip("全屏预览")
        .ghost()
        .on_click(cx.listener(|this, _, _, cx| {
            this.preview_status = "全屏预览功能正在迁移".to_owned();
            cx.notify();
        }))
        .into_any_element();
    let utility_controls = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(screenshot_button)
        .child(copy_text_button)
        .child(refresh_button)
        .child(send_files_button)
        .child(fullscreen_button)
        .into_any_element();
    crate::logging::startup_checkpoint("sidebar: utility controls built");
    utility_controls
}

fn render_mirroring_actions_panel(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> AnyElement {
    crate::logging::startup_checkpoint("sidebar: mirroring panel entered");

    let header_icon = fluent_icon(include_bytes!("../assets/fluent/projection-screen-24-regular.svg"));
    let header_button = Button::new("mirroring-open-devices")
        .icon(header_icon)
        .tooltip("打开设备列表")
        .ghost()
        .compact()
        .on_click(cx.listener(|this, _, _, cx| {
            this.active_navigation = 1;
            cx.notify();
        }));
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .h(px(36.))
        .child(Label::new("投屏操作"))
        .child(header_button)
        .into_any_element();

    let wireless_controls = render_wireless_controls(app, cx);
    let media_controls = render_media_controls(cx);
    let utility_controls = render_utility_controls(cx);

    let separator = div()
        .w_full()
        .h(px(1.))
        .my_1()
        .bg(gpui_kit::rgb(0xE5E7EB))
        .into_any_element();
    let footer = Label::new(if app.ble_connection_status.is_empty() {
        "蓝牙 HID：未启动"
    } else {
        app.ble_connection_status.as_str()
    })
    .into_any_element();

    div()
        .flex()
        .flex_col()
        .w(px(300.))
        .h_full()
        .min_h(px(0.))
        .overflow_y_scrollbar()
        .p_3()
        .gap_2()
        .rounded_xl()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(header)
        .child(Label::new("无线镜像、蓝牙控制与预览工具"))
        .child(wireless_controls)
        .child(separator)
        .child(media_controls)
        .child(utility_controls)
        .child(div().flex_1().into_any_element())
        .child(footer)
        .into_any_element()
}
fn render_left_sidebar(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    if app.active_navigation == 0 {
        render_mirroring_actions_panel(app, cx).into_any_element()
    } else {
        render_devices_sidebar(app, cx).into_any_element()
    }
}

fn render_devices_sidebar(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    let mut rail = div()
        .flex()
        .flex_col()
        .id("device-sidebar")
        .w(px(300.))
        .h_full()
        .min_h(px(0.))
        .overflow_y_scrollbar()
        .p_3()
        .gap_2()
        .rounded_xl()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::rgb(0xE5EAF1))
        .child(
            div()
                .flex()
                .items_center()
                .h(px(32.))
                .px_2()
                .child(Label::new("主页")),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h(px(26.))
                .px_2()
                .child(Label::new("已识别设备"))
                .child(
                    Button::new("refresh-apple-devices")
                        .icon(fluent_icon(include_bytes!("../assets/fluent/arrow-clockwise-20-regular.svg")))
                        .label("刷新设备")
                        .on_click(cx.listener(|this, _, _, cx| {
                            match crate::apple_driver::scan_devices() {
                                Ok(devices) => {
                                    let previous = this.selected_apple_device.clone();
                                    this.apple_devices = devices;
                                    this.selected_apple_device = previous
                                        .filter(|id| {
                                            this.apple_devices.iter().any(|device| &device.id == id)
                                        })
                                        .or_else(|| {
                                            this.apple_devices
                                                .first()
                                                .map(|device| device.id.clone())
                                        });
                                    this.apple_driver_status =
                                        format!("已识别 {} 台设备", this.apple_devices.len());
                                }
                                Err(error) => this.apple_driver_status = error,
                            }
                            cx.notify();
                        })),
                ),
        );

    if app.apple_devices.is_empty() {
        rail = rail.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_3()
                .rounded_lg()
                .bg(gpui_kit::rgb(0xF8FAFC))
                .child(Label::new("尚未发现设备"))
                .child(Label::new("连接 iPhone，或使用已配对的 Wi-Fi 设备")),
        );
    } else {
        rail = rail.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(app.apple_devices.iter().map(|device| {
                    let id = device.id.clone();
                    let selected = app.selected_apple_device.as_deref() == Some(device.id.as_str());
                    let title = device.title.clone();
                    let subtitle = device.subtitle.clone();
                    let state = device.state.clone();
                    Button::new(format!("apple-device-{id}"))
                        .label(format!(
                            "{}  {}\\n{} · {}",
                            if selected { "●" } else { "▣" },
                            title,
                            subtitle,
                            state
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_apple_device = Some(id.clone());
                            this.apple_driver_status =
                                format!("当前选中：{title}。投屏与蓝牙状态独立管理。");
                            cx.notify();
                        }))
                })),
        );
    }

    if let Some(udid) = app.selected_apple_device.clone() {
        rail = rail.child(
            Button::new("apple-wifi-touch-connect")
                .label("连接 Wi-Fi 触控（隐藏手机鼠标指针）")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.apple_driver_status = match crate::apple_touch::start(udid.clone()) {
                        Ok(()) => "Wi-Fi 触控正在连接；请保持手机与电脑在同一网络".into(),
                        Err(error) => format!("Wi-Fi 触控启动失败：{error}"),
                    };
                    cx.notify();
                })),
        );
    }
    rail = rail.child(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(Label::new(crate::apple_touch::status()))
            .child(
                Button::new("apple-wifi-touch-stop")
                    .label("断开 Wi-Fi 触控")
                    .on_click(cx.listener(|_, _, _, cx| {
                        crate::apple_touch::stop();
                        cx.notify();
                    })),
            ),
    );

    rail = rail.child(
        Button::new("connect-device")
            .label(if app.show_connect_panel {
                "收起连接设备"
            } else {
                "＋ 连接设备"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_connect_panel = !this.show_connect_panel;
                cx.notify();
            })),
    );

    rail = rail.child(
        div()
            .flex()
            .flex_col()
            .gap_2()
            .pt_2()
            .child(Label::new("蓝牙鼠标控制"))
            .child(Label::new(
                "蓝牙 HID 同时只接受一台手机连接；投屏设备切换不会主动停止蓝牙",
            ))
            .child(Label::new(if app.ble_connection_status.is_empty() {
                "蓝牙控制尚未启动"
            } else {
                app.ble_connection_status.as_str()
            }))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("ble-start")
                            .primary()
                            .label("启动蓝牙")
                            .on_click(|_, _, _| start_ble()),
                    )
                    .child(
                        Button::new("ble-stop")
                            .label("停止蓝牙")
                            .on_click(|_, _, _| stop_ble()),
                    ),
            ),
    );

    rail = rail.child(
        Button::new("connect-device")
            .label(if app.show_connect_panel {
                "收起 USB 连接"
            } else {
                "＋ USB 数据线（后续完善）"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_connect_panel = !this.show_connect_panel;
                cx.notify();
            })),
    );

    if app.show_connect_panel {
        rail = rail.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_lg()
                .bg(gpui_kit::rgb(0xF8FAFC))
                .border_1()
                .border_color(gpui_kit::rgb(0xE2E8F0))
                .child(Label::new("USB 有线连接"))
                .child(Label::new(
                    "用于设备识别和首次信任配对；有线投屏能力后续接入",
                ))
                .child(
                    Button::new("apple-driver-scan")
                        .label("扫描 USB / 已配对设备")
                        .on_click(cx.listener(|this, _, _, cx| {
                            match crate::apple_driver::scan_devices() {
                                Ok(devices) => {
                                    let previous = this.selected_apple_device.clone();
                                    this.apple_devices = devices;
                                    this.selected_apple_device = previous
                                        .filter(|id| {
                                            this.apple_devices.iter().any(|device| &device.id == id)
                                        })
                                        .or_else(|| {
                                            this.apple_devices
                                                .first()
                                                .map(|device| device.id.clone())
                                        });
                                    this.apple_driver_status =
                                        format!("已识别 {} 台设备", this.apple_devices.len());
                                }
                                Err(error) => this.apple_driver_status = error,
                            }
                            cx.notify();
                        })),
                )
                .child(Label::new(if app.apple_driver_status.is_empty() {
                    "连接数据线、解锁 iPhone，并在手机上确认“信任此电脑”。"
                } else {
                    app.apple_driver_status.as_str()
                })),
        );
    }
    rail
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
        .gap_2()
        .child(render_preview_toolbar(cx))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .rounded_xl()
                .bg(gpui_kit::rgb(0xF4F5F7))
                .border_1()
                .border_color(gpui_kit::rgb(0xE1E3E6))
                .child(preview_panel_for_app(app))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| {
                    this.preview_pointer_position =
                        Some((event.position.x.as_f32(), event.position.y.as_f32()));
                    queue_ble(rust_phone_control::input::ble::desktop::dispatch_event(
                        InputEvent::PointerButtons(MouseButtons::LEFT),
                    ));
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, _| {
                if !event.dragging() {
                    return;
                }
                let current = (event.position.x.as_f32(), event.position.y.as_f32());
                if let Some(previous) = this.preview_pointer_position {
                    let dx = (current.0 - previous.0)
                        .round()
                        .clamp(i16::MIN as f32, i16::MAX as f32)
                        as i16;
                    let dy = (current.1 - previous.1)
                        .round()
                        .clamp(i16::MIN as f32, i16::MAX as f32)
                        as i16;
                    if dx != 0 || dy != 0 {
                        queue_ble(rust_phone_control::input::ble::desktop::dispatch_event(
                            InputEvent::PointerMove { dx, dy },
                        ));
                    }
                }
                this.preview_pointer_position = Some(current);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, _| {
                    this.preview_pointer_position = None;
                    queue_ble(rust_phone_control::input::ble::desktop::dispatch_event(
                        InputEvent::PointerButtons(MouseButtons::NONE),
                    ));
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &gpui::MouseUpEvent, _, _| {
                    this.preview_pointer_position = None;
                    queue_ble(rust_phone_control::input::ble::desktop::dispatch_event(
                        InputEvent::PointerButtons(MouseButtons::NONE),
                    ));
                }),
            )
            .on_mouse_exit(cx.listener(|this, _: &MouseExitEvent, _, _| {
                if this.preview_pointer_position.take().is_some() {
                    queue_ble(rust_phone_control::input::ble::desktop::dispatch_event(
                        InputEvent::PointerButtons(MouseButtons::NONE),
                    ));
                }
            })),
        )
}

fn render_preview_toolbar(
    cx: &Context<PhoneControlApp>,
) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .h(px(44.))
        .px_2()
        .rounded_lg()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            Button::new("preview-bluetooth-control")
                .icon(fluent_icon(include_bytes!("../assets/fluent/cursor-20-regular.svg")))
                .label("蓝牙控制")
                .tooltip("蓝牙鼠标与键盘控制")
                .ghost()
                .compact()
                .on_click(|_, _, _| start_ble()),
        )
        .child(
            Button::new("preview-media-output")
                .icon(fluent_icon(include_bytes!("../assets/fluent/video-recording-20-regular.svg")))
                .label("媒体输出")
                .tooltip("媒体输出设置")
                .ghost()
                .compact()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.external_receiver_status = "媒体输出设置正在迁移".to_owned();
                    cx.notify();
                })),
        )
        .child(
            Button::new("preview-image-settings")
                .icon(fluent_icon(include_bytes!("../assets/fluent/image-edit-20-regular.svg")))
                .label("图像设置")
                .tooltip("调整投屏画面")
                .ghost()
                .compact()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_settings = true;
                    this.active_navigation = 3;
                    cx.notify();
                })),
        )
        .child(
            Button::new("preview-separate-window")
                .icon(fluent_icon(include_bytes!("../assets/fluent/window-new-20-regular.svg")))
                .label("独立窗口")
                .tooltip("在独立窗口显示投屏")
                .ghost()
                .compact()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.preview_status = "独立预览窗口功能正在迁移".to_owned();
                    cx.notify();
                })),
        )
        .child(
            Button::new("preview-screenshot")
                .icon(fluent_icon(include_bytes!("../assets/fluent/screenshot-20-regular.svg")))
                .label("截图")
                .tooltip("保存当前投屏画面")
                .ghost()
                .compact()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.preview_status = "截图功能正在迁移".to_owned();
                    cx.notify();
                })),
        )
        .child(
            Button::new("preview-copy-screen-text")
                .icon(fluent_icon(include_bytes!("../assets/fluent/copy-20-regular.svg")))
                .label("复制文字")
                .tooltip("识别并复制屏幕文字")
                .ghost()
                .compact()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.preview_status = "屏幕文字识别功能正在迁移".to_owned();
                    cx.notify();
                })),
        )
        .child(
            Button::new("preview-refresh")
                .icon(fluent_icon(include_bytes!("../assets/fluent/arrow-clockwise-20-regular.svg")))
                .label("刷新")
                .tooltip("刷新设备列表")
                .ghost()
                .compact()
                .on_click(cx.listener(|this, _, _, cx| {
                    match crate::apple_driver::scan_devices() {
                        Ok(devices) => {
                            let previous = this.selected_apple_device.clone();
                            this.apple_devices = devices;
                            this.selected_apple_device = previous
                                .filter(|id| this.apple_devices.iter().any(|device| &device.id == id))
                                .or_else(|| this.apple_devices.first().map(|device| device.id.clone()));
                            this.apple_driver_status = format!("已识别 {} 台设备", this.apple_devices.len());
                        }
                        Err(error) => this.apple_driver_status = error,
                    }
                    cx.notify();
                })),
        )
        .child(
            Button::new("preview-send-files")
                .icon(fluent_icon(include_bytes!("../assets/fluent/folder-open-20-regular.svg")))
                .label("发送文件")
                .tooltip("向 iPhone 发送文件")
                .ghost()
                .compact()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.preview_status = "文件发送功能正在迁移".to_owned();
                    cx.notify();
                })),
        )
        .child(
            Button::new("preview-fullscreen")
                .icon(fluent_icon(include_bytes!("../assets/fluent/full-screen-maximize-20-regular.svg")))
                .label("全屏")
                .tooltip("全屏预览")
                .ghost()
                .compact()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.preview_status = "全屏预览功能正在迁移".to_owned();
                    cx.notify();
                })),
        )
}

fn render_settings_panel(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scrollbar()
        .gap_3()
        .p_4()
        .rounded_xl()
        .bg(cx.theme().sidebar)
        .border_1()
        .border_color(cx.theme().border)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(Label::new("设置"))
                        .child(Label::new("调整投屏画质、预览尺寸和接收器")),
                )
                .child(
                    Button::new("close-settings")
                        .label("返回投屏")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_settings = false;
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_4()
                .rounded_lg()
                .bg(cx.theme().background)
                .border_1()
                .border_color(cx.theme().border)
                .child(Label::new("投屏画质"))
                .child(Label::new("选择接收端能力档位；更改后对下一次连接生效"))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("settings-quality-smooth")
                                .primary()
                                .label(if app.mirroring_quality == 0 {
                                    "✓ 流畅 720p"
                                } else {
                                    "流畅 720p"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.mirroring_quality = 0;
                                    crate::airplay::set_mirroring_quality(0);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("settings-quality-standard")
                                .primary()
                                .label(if app.mirroring_quality == 1 {
                                    "✓ 标准 1080p"
                                } else {
                                    "标准 1080p"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.mirroring_quality = 1;
                                    crate::airplay::set_mirroring_quality(1);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("settings-quality-high")
                                .primary()
                                .label(if app.mirroring_quality == 2 {
                                    "✓ 高清 1440p"
                                } else {
                                    "高清 1440p"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.mirroring_quality = 2;
                                    crate::airplay::set_mirroring_quality(2);
                                    cx.notify();
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_4()
                .rounded_lg()
                .bg(cx.theme().background)
                .border_1()
                .border_color(cx.theme().border)
                .child(Label::new("外部接收器"))
                .child(Label::new("用于兼容性排查；日常无线投屏仍使用内置接收器"))
                .child(
                    if let Some(input) = app.external_receiver_executable.as_ref() {
                        div().child(Input::new(input).w_full())
                    } else {
                        div().child(Label::new("外部接收器路径输入未初始化"))
                    },
                )
                .child(if let Some(input) = app.external_receiver_args.as_ref() {
                    div().child(Input::new(input).w_full())
                } else {
                    div().child(Label::new("外部接收器参数输入未初始化"))
                })
                .child(
                    Button::new("settings-start-external-receiver")
                        .primary()
                        .label("启动外部接收器")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let executable = this
                                .external_receiver_executable
                                .as_ref()
                                .map(|input| input.read(cx).value().to_string())
                                .unwrap_or_default();
                            let args = this
                                .external_receiver_args
                                .as_ref()
                                .map(|input| input.read(cx).value().to_string())
                                .unwrap_or_default();
                            this.external_receiver_status =
                                start_external_receiver_status(executable, args);
                            cx.notify();
                        })),
                )
                .child(Label::new(if app.external_receiver_status.is_empty() {
                    "外部接收器尚未启动"
                } else {
                    app.external_receiver_status.as_str()
                })),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_4()
                .rounded_lg()
                .bg(cx.theme().background)
                .border_1()
                .border_color(cx.theme().border)
                .child(Label::new("诊断"))
                .child(Label::new(
                    "可展开主界面右侧的传输诊断，查看视频接收、解码和渲染状态",
                ))
                .child(
                    Button::new("settings-toggle-diagnostics")
                        .label(if app.show_debug_details {
                            "收起传输诊断"
                        } else {
                            "显示传输诊断"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_debug_details = !this.show_debug_details;
                            this.show_settings = false;
                            cx.notify();
                        })),
                ),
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
        .rounded_xl()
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
    // The ZenLink VideoView owns its own decoder and swap chain. Its visibility
    // must follow frames decoded by that pipeline, not the legacy GPUI/D3D11
    // presenter or its asynchronous bitmap fallback. Otherwise the VideoView
    // stays hidden, its render loop skips Present, and presented_fps remains 0.
    let zenlink_has_decoded_frame = app
        .zenlink_video_view
        .lock()
        .ok()
        .and_then(|slot| {
            slot.as_ref().map(|view| {
                let (width, height) = view.source_size();
                width > 0 && height > 0
            })
        })
        .unwrap_or(false);
    let show_zenlink_video_view = !app.iphonemirror_active
        && (zenlink_has_decoded_frame
            || (app.preview_has_presented_frame && app.preview_image.is_none()));

    preview_panel(
        app.preview_image.clone(),
        show_zenlink_video_view,
        app.iphonemirror_active,
        Arc::clone(&app.preview_surface_bounds),
        Arc::clone(&app.zenlink_video_view),
        Arc::clone(&app.iphonemirror_preview_window),
    )
}

#[cfg(not(windows))]
fn preview_panel_for_app(_: &PhoneControlApp) -> impl IntoElement {
    Label::new("实时投屏预览仅支持 Windows")
}

#[cfg(windows)]
fn preview_panel(
    image: Option<Arc<Image>>,
    has_presented_frame: bool,
    iphonemirror_active: bool,
    preview_surface_bounds: Arc<Mutex<Option<PreviewSurfaceBounds>>>,
    zenlink_video_view: Arc<Mutex<Option<zenlink_video::VideoView>>>,
    iphonemirror_preview_window: Arc<Mutex<Option<crate::video_renderer::IPhoneMirrorPreviewWindow>>>,
) -> impl IntoElement {
    // ZenLink-style stage: the workspace owns the surface; the phone picture
    // is fitted to its source aspect ratio and leaves the stage visible around it.
    let screen = if let Some(image) = image {
        div()
            .flex()
            .items_center()
            .justify_center()
            .w_full()
            .h_full()
            .bg(gpui_kit::rgb(0xF7F8FC))
            .child(img(image).w_full().h_full().object_fit(ObjectFit::Contain))
    } else {
        div()
            .flex()
            .items_center()
            .justify_center()
            .w_full()
            .h_full()
            .bg(gpui_kit::rgb(0xF7F8FC))
            .child(
                div()
                    // The native VideoView uses this child's measured bounds.
                    // Keep the placeholder full-stage just like the bitmap child,
                    // otherwise its text-sized bounds shrink the live phone screen.
                    .flex()
                    .flex_col()
                    .w_full()
                    .h_full()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .text_color(gpui_kit::rgb(0x475569))
                    .child(Label::new("等待 iPhone 连接"))
                    .child(Label::new("在 iPhone 控制中心打开「屏幕镜像」")),
            )
    };

    let preview_surface_bounds_for_layout = Arc::clone(&preview_surface_bounds);
    let zenlink_video_view_for_layout = Arc::clone(&zenlink_video_view);
    let iphonemirror_preview_for_layout = Arc::clone(&iphonemirror_preview_window);
    screen.on_children_prepainted(move |children, window, _cx| {
        let scale = window.scale_factor();
        let stage = children.first().map(|bounds| PreviewSurfaceBounds {
            x: (bounds.origin.x.as_f32() * scale).round() as i32,
            y: (bounds.origin.y.as_f32() * scale).round() as i32,
            width: (bounds.size.width.as_f32() * scale).round() as i32,
            height: (bounds.size.height.as_f32() * scale).round() as i32,
        });

        if let Ok(mut current) = preview_surface_bounds_for_layout.lock() {
            if *current != stage {
                *current = stage;
                if let Some(bounds) = stage {
                    tracing::debug!(
                        x = bounds.x,
                        y = bounds.y,
                        width = bounds.width,
                        height = bounds.height,
                        "Measured ZenLink-style central video stage"
                    );
                }
            }
        }

        // Keep the iPhoneMirror surface aligned with the same GPUI stage,
        // but hidden until the Core session is attached and the backend switch
        // has explicitly transferred BLE input ownership from ZenLink.
        if let Ok(preview) = iphonemirror_preview_for_layout.lock() {
            if let Some(preview) = preview.as_ref() {
                if let Some(stage) = stage {
                    let inset = (6.0 * scale).round() as i32;
                    let _ = preview.set_bounds(
                        stage.x + inset,
                        stage.y + inset,
                        (stage.width - inset * 2).max(1),
                        (stage.height - inset * 2).max(1),
                        iphonemirror_active,
                    );
                } else {
                    let _ = preview.set_bounds(0, 0, 1, 1, false);
                }
            }
        }

        if let Ok(view) = zenlink_video_view_for_layout.lock() {
            if let Some(view) = view.as_ref() {
                if !has_presented_frame {
                    // Do not expose the native child window before its first
                    // successful Present: an uninitialized swap chain appears
                    // as a large black rectangle over the GPUI placeholder.
                    view.set_bounds(0, 0, 1, 1, false, 0);
                } else if let Some(stage) = stage {
                    // ZenLink's PIC_INSET is 6 logical px. Fit the native
                    // child to the actual decoded orientation, not a fixed phone ratio.
                    let inset = (6.0 * scale).round() as i32;
                    let mut x = stage.x + inset;
                    let mut y = stage.y + inset;
                    let mut width = (stage.width - inset * 2).max(1);
                    let mut height = (stage.height - inset * 2).max(1);
                    let (source_width, source_height) = view.source_size();
                    if source_width > 0 && source_height > 0 {
                        let aspect = source_width as f32 / source_height as f32;
                        let (fit_width, fit_height) = if width as f32 / height as f32 > aspect {
                            (height as f32 * aspect, height as f32)
                        } else {
                            (width as f32, width as f32 / aspect)
                        };
                        let fit_width = fit_width.round() as i32;
                        let fit_height = fit_height.round() as i32;
                        x += (width - fit_width) / 2;
                        y += (height - fit_height) / 2;
                        width = fit_width.max(1);
                        height = fit_height.max(1);
                    }
                    view.set_bounds(x, y, width, height, true, (16.0 * scale).round() as i32);
                } else {
                    view.set_bounds(0, 0, 1, 1, false, 0);
                }
            }
        }
    })
}

#[cfg(windows)]
fn decoded_frame_to_bmp(
    frame: &crate::airplay::DecodedVideoFrame,
    is_cancelled: impl Fn() -> bool + Copy,
) -> Result<Vec<u8>, &'static str> {
    if is_cancelled() {
        return Err("frame conversion cancelled");
    }
    match frame {
        crate::airplay::DecodedVideoFrame::Bgra(frame) => bgra_frame_to_bmp(frame, is_cancelled),
        crate::airplay::DecodedVideoFrame::Nv12(frame) => crate::airplay::Nv12Frame {
            width: frame.width,
            height: frame.height,
            y_stride: frame.y_stride,
            uv_stride: frame.uv_stride,
            data: &frame.data,
        }
        .to_bgra_cancellable_with_color_matrix(frame.color_matrix, is_cancelled)
        .map_err(|_| "NV12 fallback conversion failed")
        .and_then(|bgra| bgra_frame_to_bmp(&bgra, is_cancelled)),
    }
}

#[cfg(windows)]
fn bgra_frame_to_bmp(
    frame: &crate::airplay::BgraFrame,
    is_cancelled: impl Fn() -> bool + Copy,
) -> Result<Vec<u8>, &'static str> {
    let width = usize::try_from(frame.width).map_err(|_| "frame width overflow")?;
    let height = usize::try_from(frame.height).map_err(|_| "frame height overflow")?;
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err("frame dimensions are invalid");
    }

    let row_bytes = width.checked_mul(4).ok_or("frame row size overflow")?;
    if frame.stride < row_bytes {
        return Err("BGRA stride is smaller than the pixel row");
    }
    let source_bytes = frame
        .stride
        .checked_mul(height)
        .ok_or("BGRA source size overflow")?;
    if frame.data.len() < source_bytes {
        return Err("BGRA frame buffer is truncated");
    }
    let pixel_bytes = row_bytes
        .checked_mul(height)
        .ok_or("BMP image size overflow")?;
    const MAX_FALLBACK_BITMAP_BYTES: usize = 128 * 1024 * 1024;
    if pixel_bytes > MAX_FALLBACK_BITMAP_BYTES {
        return Err("fallback bitmap exceeds 128 MiB");
    }
    let file_bytes = 54usize
        .checked_add(pixel_bytes)
        .ok_or("BMP file size overflow")?;
    let file_bytes_u32 = u32::try_from(file_bytes).map_err(|_| "BMP file exceeds 4 GiB")?;
    let width_i32 = i32::try_from(width).map_err(|_| "BMP width overflow")?;
    let height_i32 = i32::try_from(height).map_err(|_| "BMP height overflow")?;

    let mut bmp = Vec::with_capacity(file_bytes);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_bytes_u32.to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&width_i32.to_le_bytes());
    bmp.extend_from_slice(&(-height_i32).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    bmp.extend_from_slice(&2835i32.to_le_bytes());
    bmp.extend_from_slice(&2835i32.to_le_bytes());
    bmp.extend_from_slice(&[0; 8]);

    for row in 0..height {
        if is_cancelled() {
            return Err("frame conversion cancelled");
        }
        let start = row
            .checked_mul(frame.stride)
            .ok_or("BGRA row offset overflow")?;
        bmp.extend_from_slice(&frame.data[start..start + row_bytes]);
    }
    Ok(bmp)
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
    match rust_phone_control::input::ble::desktop::type_text(text) {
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
fn refresh_external_receiver_status() -> String {
    let process = match crate::airplay::external_receiver_status() {
        Ok(Some(status)) => status,
        Ok(None) => return "外部接收器未启动".to_owned(),
        Err(error) => return format!("状态读取失败：{error:#}"),
    };
    let process_label = if process.running {
        "外部接收器运行中"
    } else if process.restart_exhausted {
        "外部接收器重启次数已耗尽"
    } else if process.restart_pending {
        "外部接收器已退出，等待自动重启"
    } else {
        "外部接收器进程已退出"
    };
    let pid_label = process
        .process_id
        .map(|process_id| process_id.to_string())
        .unwrap_or_else(|| "—".to_owned());
    let restart_label = format!(
        "自动重启 {}/{} 次",
        process.restart_attempts, process.restart_limit
    );
    let rtp_label = match crate::airplay::external_rtp_stats() {
        Ok(stats) => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(u64::MAX as u128) as u64;
            let last_packet_age = if stats.last_packet_unix_ms == 0 {
                "无".to_owned()
            } else {
                format!("{} ms 前", now_ms.saturating_sub(stats.last_packet_unix_ms))
            };
            format!(
                "RTP 流#{} · {} 包 / {} 字节 · 最近包 {} · {} AU 入队 · {} 丢包恢复 · {} 队列丢弃 · {} RTP 错误 · {} H.264 错误",
                stats.stream_generation,
                stats.packets_received,
                stats.bytes_received,
                last_packet_age,
                stats.access_units_forwarded,
                stats.recovery_events,
                stats.queue_drops,
                stats.malformed_rtp_packets,
                stats.malformed_h264_packets,
            )
        }
        Err(error) => format!("RTP 统计不可用：{error:#}"),
    };
    let decode = crate::airplay::external_decode_stats();
    let first_frame = if decode.first_frame_ms == 0 {
        "等待".to_owned()
    } else {
        decode.first_frame_ms.to_string()
    };
    let last_frame_age = if decode.last_frame_unix_ms == 0 {
        "无".to_owned()
    } else {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        format!("{} ms 前", now_ms.saturating_sub(decode.last_frame_unix_ms))
    };
    let decode_label = format!(
        "解码 AU {} / {} 字节 · SPS/PPS/IDR {}/{}/{} · 等待 IDR 丢弃 {} AU · 提交解码器 {} AU（暂无输出 {} AU，连续 {} AU） · 初始化 {} 次（重建 {} 次，失败 {} 次） · MFT 输入/输入失败/需更多/输出/空输出/输出失败/流变更 {}/{}/{}/{}/{}/{}/{} · 输出 {} 帧 · {} 错误 · {} × {} · 首帧 {} ms · 最后一帧 {}",
        decode.access_units_received,
        decode.bytes_received,
        decode.sps_nals_seen,
        decode.pps_nals_seen,
        decode.idr_access_units_seen,
        decode.access_units_waiting_for_idr,
        decode.decoder_input_access_units,
        decode.decoder_access_units_without_output,
        decode.decoder_consecutive_access_units_without_output,
        decode.mft_input_accepted,
        decode.mft_need_more_input,
        decode.mft_output_samples,
        decode.mft_output_without_sample,
        decode.mft_input_failures,
        decode.mft_output_failures,
        decode.mft_stream_changes,
        decode.decoder_initializations,
        decode.decoder_reinitializations,
        decode.decoder_initialization_failures,
        decode.decoded_frames,
        decode.decode_errors,
        decode.output_width,
        decode.output_height,
        first_frame,
        last_frame_age,
    );
    // Decoding and presentation are separate stages: these counters show
    // whether decoded frames are actually reaching the UI consumer.
    let preview_label = match crate::airplay::video_frame_mailbox_stats() {
        Ok(Some(stats)) => format!(
            "预览帧邮箱 · 发布 {} · UI 取走 {} · 未消费帧被覆盖 {} · 清理 {} · 待取走 {}",
            stats.published,
            stats.consumed,
            stats.replaced_before_consumption,
            stats.cleared,
            if stats.pending { "是" } else { "否" },
        ),
        Ok(None) => "预览帧邮箱不可用".to_owned(),
        Err(error) => format!("预览帧邮箱统计不可用：{error:#}"),
    };
    format!(
        "{process_label} · PID {pid_label} · {restart_label} · {}\n{rtp_label}\n{decode_label}\n{preview_label}",
        process.executable
    )
}

#[cfg(not(windows))]
fn refresh_external_receiver_status() -> String {
    "Unavailable · Windows only".to_owned()
}

#[cfg(windows)]
fn start_airplay_status() -> String {
    match crate::airplay::start() {
        Ok(()) => {
            tracing::info!("AirPlay start button completed successfully");
            "接收服务运行中".to_owned()
        }
        Err(error) => {
            let message = format!("{error:#}");
            tracing::error!(error = %message, "Could not start AirPlay receiver");
            format!("启动失败：{message}")
        }
    }
}

#[cfg(not(windows))]
fn start_airplay_status() -> String {
    "Unavailable · Windows only".to_owned()
}

#[cfg(windows)]
fn start_legacy_airplay_from_ui(app: &mut PhoneControlApp) -> String {
    if app.iphonemirror_preview_claimed {
        return "iPhoneMirror 已接管原生预览输入；切回旧后端请重启应用".to_owned();
    }
    app.iphonemirror_devices.clear();
    app.iphonemirror_status.clear();
    start_airplay_status()
}

#[cfg(not(windows))]
fn start_legacy_airplay_from_ui(_: &mut PhoneControlApp) -> String {
    start_airplay_status()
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
            let message = format!("{error:#}");
            tracing::error!(error = %message, "Could not stop AirPlay receiver");
            format!("停止失败：{message}")
        }
    }
}

#[cfg(not(windows))]
fn stop_airplay_status() -> String {
    "Unavailable · Windows only".to_owned()
}

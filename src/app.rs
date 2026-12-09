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
    /// Selected subsection in the settings workspace.
    active_settings_section: u8,
    app_settings: crate::app_settings::AppSettings,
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
    quit_subscription: Option<Subscription>,
}

impl PhoneControlApp {
    /// Creates the application view with its persistent keyboard input state.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut app = Self::default();
        app.app_settings = crate::app_settings::AppSettings::load();
        #[cfg(windows)]
        {
            app.mirroring_quality = app.app_settings.mirroring_quality;
            app.show_debug_details = app.app_settings.show_debug_details;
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
                                                let _ = this.update(cx, |app, cx| {
                                                    app.iphonemirror_busy = false;
                                                    match result {
                                                        Ok(()) => {
                                                            app.iphonemirror_preview_claimed = true;
                                                            let activated = app.iphonemirror_preview_window.lock().ok()
                                                                .and_then(|slot| slot.as_ref().map(|preview| preview.activate_input()));
                                                            match activated {
                                                                Some(Ok(())) => {
                                                                    app.iphonemirror_active = true;
                                                                    app.preview_has_presented_frame = false;
                                                                    app.preview_status = "iPhoneMirror 等待视频帧".to_owned();
                                                                    app.iphonemirror_status = format!("{device_name} 已自动连接，正在等待视频帧");
                                                                }
                                                                Some(Err(error)) => {
                                                                    app.iphonemirror_status = format!("预览输入切换失败：{error:#}");
                                                                }
                                                                None => {
                                                                    app.iphonemirror_status = "预览窗口不可用".to_owned();
                                                                }
                                                            }
                                                        }
                                                        Err(error) => {
                                                            app.iphonemirror_status = format!("自动连接失败：{error:#}");
                                                            tracing::error!(error = %error, "Automatic iPhoneMirror session start failed");
                                                        }
                                                    }
                                                    cx.notify();
                                                });

                                                if session_started {
                                                    for _ in 0..240 {
                                                        cx.background_executor().timer(Duration::from_millis(500)).await;
                                                        let status = cx.background_executor().spawn(async move {
                                                            crate::airplay::iphonemirror_session_status()
                                                        }).await;
                                                        let Ok(status) = status else { break; };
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
                        match connected_name {
                            Some(name) => format!("蓝牙连接成功：{name} · {ble_label}"),
                            None => format!("蓝牙已连接 · {ble_label} · 正在读取设备名称"),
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
        let root = div()
            .flex()
            .flex_col()
            .size_full()
            .bg(gpui_kit::rgb(0xFFFFFF))
            .text_color(cx.theme().foreground)
            .child(header)
            .child(body);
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
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(40.))
                .rounded_xl()
                .bg(gpui_kit::rgb(0x2563EB))
                .text_color(gpui_kit::rgb(0xFFFFFF))
                .child(Label::new("R")),
        )
        .child(div().w_full().h(px(1.)).bg(gpui_kit::rgb(0xE5E7EB)))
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
        .child(div().flex_1())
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
                        .child(Label::new("Rust Phone Control"))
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
                .bg(gpui_kit::rgb(0xF8FAFC))
                .border_1()
                .border_color(gpui_kit::rgb(0xE2E8F0))
                .child(
                    div()
                        .w(px(8.))
                        .h(px(8.))
                        .rounded_full()
                        .bg(gpui_kit::rgb(connection_color)),
                )
                .child(Label::new(connection_label)),
        )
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
                        .label("启动接收器")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.airplay_status = start_legacy_airplay_from_ui(this);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("airplay-stop-header")
                        .icon(fluent_icon(include_bytes!("../assets/fluent/dismiss-20-regular.svg")))
                        .label("停止接收器")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.airplay_status = stop_airplay_status();
                            reset_iphonemirror_ui_state(this);
                            cx.notify();
                        })),
                )

        )
}

#[cfg(windows)]
fn render_iphonemirror_controls(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .w_full()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_col()
                .w_full()
                .gap_2()
                .child(Label::new(app.iphonemirror_status.clone()))
                .children(app.iphonemirror_devices.iter().map(|device| {
                    let device_id = device.id.clone();
                    let device_name = if device.name.is_empty() { "iPhone（未提供名称）".to_owned() } else { device.name.clone() };
                    let product_type = if device.product_type.is_empty() {
                        "型号：暂不可获取".to_owned()
                    } else {
                        format!("型号：{}", iphone_model_name(&device.product_type))
                    };
                    let os_version = if device.os_version.is_empty() { "iOS：暂不可获取".to_owned() } else { format!("iOS：{}", device.os_version) };
                    let connection_type = if device.connection_type.is_empty() { "连接方式：AirPlay".to_owned() } else { format!("连接方式：{}", device.connection_type) };
                    let device_status = if device.status.is_empty() { "状态：已发现".to_owned() } else { format!("状态：{}", device.status) };
                    let selected_product_type = product_type.clone();
                    let selected_os_version = os_version.clone();
                    let selected_connection_type = connection_type.clone();
                    let selected_device_status = device_status.clone();
                    div().flex().flex_col().gap_1().p_2().rounded_lg()
                        .bg(gpui_kit::rgb(0xFFFFFF))
                        .border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                        .child(Button::new(format!("iphonemirror-device-{device_id}"))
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
                            let selected_product_type = selected_product_type.clone();
                            let selected_os_version = selected_os_version.clone();
                            let selected_connection_type = selected_connection_type.clone();
                            let selected_device_status = selected_device_status.clone();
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
                                let mut audio_log_tick = 0u8;
                                let mut previous_audio_packets = 0u64;
                                let mut previous_video_frames = 0u64;
                                for _ in 0..240 {
                                    cx.background_executor().timer(Duration::from_millis(500)).await;
                                    let status = cx.background_executor().spawn(async move {
                                        crate::airplay::iphonemirror_session_status()
                                    }).await;
                                    let Ok(status) = status else {
                                        tracing::warn!("iPhoneMirror session status query failed; stopping media diagnostics polling");
                                        break;
                                    };

                                    // The pinned Core ABI currently exposes aggregate audio packet
                                    // count and negotiated PCM format, but not WASAPI underrun data.
                                    // Log deltas every two seconds so audio stalls are visible.
                                    audio_log_tick = audio_log_tick.wrapping_add(1);
                                    if audio_log_tick >= 4 {
                                        audio_log_tick = 0;
                                        let audio_packet_delta = status.audio_packets.saturating_sub(previous_audio_packets);
                                        let video_frame_delta = status.video_frames.saturating_sub(previous_video_frames);
                                        tracing::info!(
                                            session_state = status.state,
                                            audio_packets_total = status.audio_packets,
                                            audio_packets_delta_2s = audio_packet_delta,
                                            audio_sample_rate = status.audio_sample_rate,
                                            audio_channels = status.audio_channels,
                                            video_frames_total = status.video_frames,
                                            video_frames_delta_2s = video_frame_delta,
                                            width = status.width,
                                            height = status.height,
                                            fps = status.fps,
                                            latency_ms = status.latency_ms,
                                            core_message = %status.message,
                                            "iPhoneMirror media diagnostics"
                                        );
                                        if status.audio_packets > 0 && audio_packet_delta == 0 {
                                            tracing::warn!(
                                                audio_packets_total = status.audio_packets,
                                                audio_sample_rate = status.audio_sample_rate,
                                                audio_channels = status.audio_channels,
                                                "iPhoneMirror audio packet counter has not advanced in the last two seconds"
                                            );
                                        }
                                        previous_audio_packets = status.audio_packets;
                                        previous_video_frames = status.video_frames;
                                    }
                                    let _ = this.update(cx, |this, cx| {
                                        if this.iphonemirror_active {
                                            if status.video_frames > 0 {
                                                this.preview_status = "iPhoneMirror 原生预览".to_owned();
                                            } else {
                                                this.preview_status = "iPhoneMirror 等待视频帧".to_owned();
                                            }
                                            this.iphonemirror_status = format!(
                                                "{}\n{} · {} · {} · {}\n投屏：{}x{} · {:.1} FPS · {:.1} ms · 视频帧 {} · 音频包 {} · {} Hz · {} 声道",
                                                selected_name,
                                                selected_product_type,
                                                selected_os_version,
                                                selected_connection_type,
                                                selected_device_status,
                                                status.width,
                                                status.height,
                                                status.fps,
                                                status.latency_ms,
                                                status.video_frames,
                                                status.audio_packets,
                                                status.audio_sample_rate,
                                                status.audio_channels
                                            );
                                            cx.notify();
                                        }
                                    });
                                }
                            });
                            this.iphonemirror_task = Some(task);
                            cx.notify();
                        })))
                        .child(Label::new(product_type))
                        .child(Label::new(os_version))
                        .child(Label::new(connection_type))
                        .child(Label::new(device_status))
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
}

#[cfg(not(windows))]
fn render_iphonemirror_controls(
    _: &PhoneControlApp,
    _: &Context<PhoneControlApp>,
) -> impl IntoElement {
    div()
}

fn render_workspace(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    let content = if app.show_settings {
        render_settings_panel(app, cx).into_any_element()
    } else {
        let sidebar = render_left_sidebar(app, cx).into_any_element();
        let preview = render_preview_column(app, cx).into_any_element();
        div()
            .flex()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap_0()
            .child(sidebar)
            .child(preview)
            .into_any_element()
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

fn render_wireless_controls(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> AnyElement {
    let selected_device = app.selected_apple_device.clone();

    let wireless_button = Button::new("mirroring-wireless-control")
        .icon(fluent_icon(include_bytes!("../assets/fluent/phone-desktop-24-regular.svg")))
        .label("无线触控")
        .tooltip("启动所选 iPhone 的 Wi-Fi 触控")
        .ghost()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.apple_driver_status = match selected_device.clone() {
                Some(udid) => match crate::apple_touch::start(udid) {
                    Ok(()) => "Wi-Fi 触控正在连接".to_owned(),
                    Err(error) => format!("Wi-Fi 触控启动失败：{error}"),
                },
                None => "请先到设备页选择已配对的 iPhone".to_owned(),
            };
            cx.notify();
        }));

    let bluetooth_button = Button::new("mirroring-bluetooth-control")
        .icon(fluent_icon(include_bytes!("../assets/fluent/cursor-20-regular.svg")))
        .label("启动蓝牙 HID")
        .tooltip("启动蓝牙鼠标与键盘控制")
        .ghost()
        .on_click(|_, _, _| start_ble());

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(wireless_button)
        .child(bluetooth_button)
        .child(
            Button::new("mirroring-bluetooth-stop")
                .icon(fluent_icon(include_bytes!("../assets/fluent/dismiss-20-regular.svg")))
                .label("停止蓝牙 HID")
                .tooltip("停止蓝牙鼠标与键盘控制")
                .ghost()
                .on_click(|_, _, _| stop_ble()),
        )
        .into_any_element()
}

fn render_mirroring_actions_panel(
    app: &PhoneControlApp,
    cx: &Context<PhoneControlApp>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .w(px(228.))
        .h_full()
        .min_h(px(0.))
        .gap_3()
        .p_3()
        .bg(gpui_kit::rgb(0xFFFFFF))
        .border_r_1()
        .border_color(gpui_kit::rgb(0xE5E7EB))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .h(px(32.))
                .child(Label::new("投屏来源"))
                .child(Label::new(format!("{} 个来源", app.iphonemirror_devices.len()))),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .gap_2()
                .child(Label::new(if app.iphonemirror_devices.is_empty() {
                    "当前设备".to_owned()
                } else {
                    "可用设备".to_owned()
                }))
                .child(render_iphonemirror_controls(app, cx)),
        )
        .child(div().flex_1())
        .child(Label::new("连接后请保持 Apple 设备解锁"))
        .into_any_element()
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
    format!("{marketing_name}（{product_type}）")
}

fn render_iphonemirror_status_bar(app: &PhoneControlApp) -> impl IntoElement {
    let lines: Vec<&str> = app.iphonemirror_status.lines().collect();
    let device_name = if app.iphonemirror_active {
        lines.first().copied().unwrap_or("iPhone 已连接").to_owned()
    } else {
        crate::airplay::connected_device_name()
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
        .rounded_xl()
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
                .child(Label::new(if app.iphonemirror_active { "无线 AirPlay · 已连接" } else { "无线 AirPlay · 等待连接" })),
        )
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
        .w(px(248.))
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
                .child(Label::new("设备管理")),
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
        .gap_0()
        .child(render_preview_toolbar(cx))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .bg(gpui_kit::rgb(0xF5F6FA))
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
        .justify_between()
        .gap_2()
        .h(px(42.))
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
                .child(Label::new("无线镜像")),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    Button::new("preview-image-settings")
                        .icon(fluent_icon(include_bytes!("../assets/fluent/image-edit-20-regular.svg")))
                        .label("画质")
                        .tooltip("调整投屏画质")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_settings = true;
                            this.active_navigation = 3;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("preview-refresh")
                        .icon(fluent_icon(include_bytes!("../assets/fluent/arrow-clockwise-20-regular.svg")))
                        .label("刷新设备")
                        .tooltip("刷新已识别设备")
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
                ),
        )
}

fn render_settings_panel(app: &PhoneControlApp, cx: &Context<PhoneControlApp>) -> impl IntoElement {
    let navigation = div()
        .flex().flex_col().w(px(208.)).min_w(px(208.)).gap_1().p_2()
        .rounded_xl().bg(gpui_kit::rgb(0xFFFFFF)).border_1()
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
                .child(div().flex().flex_col().gap_3().p_4().rounded_xl()
                    .bg(gpui_kit::rgb(0xFFFFFF)).border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                    .child(Label::new("蓝牙 HID"))
                    .child(Label::new(bluetooth_status))
                    .child(Label::new("请先在 Windows 蓝牙设置中完成 iPhone 配对。配对完成后，再到投屏页面启动蓝牙 HID；未就绪时不会发送鼠标或键盘输入。"))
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
            .child(div().flex().flex_col().gap_3().p_4().rounded_xl()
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
            .child(div().flex().flex_col().gap_3().p_4().rounded_xl()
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
            .child(div().flex().flex_col().gap_3().p_4().rounded_xl()
                .bg(gpui_kit::rgb(0xFFFFFF)).border_1().border_color(gpui_kit::rgb(0xE5E7EB))
                .child(Label::new("接收画质"))
                .child(Label::new("选择接收端能力档位"))
                .child(div().flex().gap_2()
                    .child(Button::new("settings-quality-smooth").primary()
                        .label(if app.mirroring_quality == 0 { "✓ 流畅 720p" } else { "流畅 720p" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mirroring_quality = 0;
                            this.app_settings.mirroring_quality = 0;
                            crate::airplay::set_mirroring_quality(0);
                            if let Err(error) = this.app_settings.save() { tracing::warn!(error = %format!("{error:#}"), "Could not persist application settings"); }
                            cx.notify();
                        })))
                    .child(Button::new("settings-quality-standard").primary()
                        .label(if app.mirroring_quality == 1 { "✓ 标准 1080p" } else { "标准 1080p" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mirroring_quality = 1;
                            this.app_settings.mirroring_quality = 1;
                            crate::airplay::set_mirroring_quality(1);
                            if let Err(error) = this.app_settings.save() { tracing::warn!(error = %format!("{error:#}"), "Could not persist application settings"); }
                            cx.notify();
                        })))
                    .child(Button::new("settings-quality-high").primary()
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
        .child(div().flex().flex_1().min_h(px(0.)).gap_3().child(navigation).child(section))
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
    let preview_surface_bounds = Arc::clone(&app.preview_surface_bounds);
    let preview_window = Arc::clone(&app.iphonemirror_preview_window);
    let visible = app.iphonemirror_active;
    div()
        .flex()
        .items_center()
        .justify_center()
        .w_full()
        .h_full()
        .bg(gpui_kit::rgb(0xF7F8FC))
        .child(
            div()
                .flex()
                .flex_col()
                .w_full()
                .h_full()
                .items_center()
                .justify_center()
                .gap_3()
                .text_color(gpui_kit::rgb(0x475569))
                .child(Label::new(if visible { "iPhoneMirror 正在呈现画面" } else { "等待 iPhone 连接" }))
                .child(Label::new("在 iPhone 控制中心打开「屏幕镜像」")),
        )
        .on_children_prepainted(move |children, window, _cx| {
            let scale = window.scale_factor();
            let stage = children.first().map(|bounds| PreviewSurfaceBounds {
                x: (bounds.origin.x.as_f32() * scale).round() as i32,
                y: (bounds.origin.y.as_f32() * scale).round() as i32,
                width: (bounds.size.width.as_f32() * scale).round() as i32,
                height: (bounds.size.height.as_f32() * scale).round() as i32,
            });
            if let Ok(mut current) = preview_surface_bounds.lock() {
                *current = stage;
            }
            if let Ok(preview) = preview_window.lock() {
                if let Some(preview) = preview.as_ref() {
                    if let Some(stage) = stage {
                        let inset = (6.0 * scale).round() as i32;
                        let _ = preview.set_bounds(
                            stage.x + inset,
                            stage.y + inset,
                            (stage.width - inset * 2).max(1),
                            (stage.height - inset * 2).max(1),
                            visible,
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
            "iPhoneMirror 接收服务运行中".to_owned()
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
    app.iphonemirror_devices.clear();
    app.iphonemirror_status = "正在启动 iPhoneMirror 接收服务…".to_owned();
    let status = start_airplay_status();
    if status.starts_with("iPhoneMirror 接收服务运行中") {
        match crate::airplay::iphonemirror_wireless_devices() {
            Ok(devices) => {
                app.iphonemirror_status = format!(
                    "iPhoneMirror 接收服务运行中，发现 {} 台设备；请在 iPhone 控制中心打开屏幕镜像",
                    devices.len()
                );
                app.iphonemirror_devices = devices;
            }
            Err(error) => {
                app.iphonemirror_status = format!("接收服务已启动，设备刷新失败：{error:#}");
            }
        }
    } else {
        app.iphonemirror_status = status.clone();
    }
    status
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

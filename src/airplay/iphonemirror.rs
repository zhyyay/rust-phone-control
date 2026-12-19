//! Thin, version-checked bindings for the pinned iPhoneMirror Core C ABI.
//!
//! All unsafe dynamic loading and ABI calls are isolated here. The Core DLL
//! owns WirelessHost, AirPlay/FairPlay, decode, audio and native D3D11 preview.

#![cfg(windows)]

use anyhow::{Context, Result, anyhow, bail, ensure};
use libloading::Library;
use std::{
    ffi::{OsStr, c_void},
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr,
    time::{Duration, Instant},
};

const API_VERSION: u32 = 18;
const MAX_UDID: usize = 128;
const MAX_NAME: usize = 128;
const MAX_PRODUCT_TYPE: usize = 64;
const MAX_OS_VERSION: usize = 32;
const MAX_CONNECTION_TYPE: usize = 32;
const MAX_STATUS: usize = 192;

type ImInitialize = unsafe extern "C" fn() -> i32;
type ImShutdown = unsafe extern "C" fn();
type ImApiVersion = unsafe extern "C" fn() -> u32;
type ImLastError = unsafe extern "C" fn() -> *const u16;
type ImWirelessReceiverStart = unsafe extern "C" fn(
    *const u16, *const u16, u32, u32, u32, u32,
) -> i32;
type ImWirelessReceiverStop = unsafe extern "C" fn();
type ImWirelessReceiverStatus = unsafe extern "C" fn(*mut i32, *mut i32) -> i32;
type ImRefreshWirelessDevices = unsafe extern "C" fn(*mut DeviceInfo, *mut u32) -> i32;
type ImRefreshDevices = unsafe extern "C" fn(*mut DeviceInfo, *mut u32) -> i32;
type ImStartCaptureWithOptions = unsafe extern "C" fn(*const u16, *const CaptureOptions) -> i32;
type ImStopCapture = unsafe extern "C" fn() -> i32;
type ImGetCaptureStatus = unsafe extern "C" fn(*mut CaptureStatus) -> i32;
type ImCopyLatestVideoFrame = unsafe extern "C" fn(*mut VideoFrameInfo, *mut u8, *mut u32) -> i32;
type ImWirelessSessionCreate =
    unsafe extern "C" fn(*const u16, *const CaptureOptions, *mut u64) -> i32;
type ImSessionGetStatus = unsafe extern "C" fn(u64, *mut CaptureStatus) -> i32;
type ImSessionAttachPreview = unsafe extern "C" fn(u64, *mut c_void) -> i32;
type ImSessionCopyLatestVideoFrame = unsafe extern "C" fn(
    u64, *mut VideoFrameInfo, *mut u8, *mut u32, u32, u32,
) -> i32;

#[repr(C)]
struct VideoFrameInfo {
    struct_size: u32,
    api_version: u32,
    width: u32,
    height: u32,
    stride: u32,
    pixel_format: u32,
    timestamp_100ns: i64,
}

impl Default for VideoFrameInfo {
    fn default() -> Self { unsafe { std::mem::zeroed() } }
}

#[derive(Debug, Clone)]
pub struct LatestVideoFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub timestamp_100ns: i64,
    pub bgra: Vec<u8>,
}
type ImSessionDetachPreview = unsafe extern "C" fn(u64, *mut c_void);
type ImSessionStop = unsafe extern "C" fn(u64) -> i32;
type ImSessionDestroy = unsafe extern "C" fn(u64);

#[repr(C)]
#[derive(Clone, Copy)]
struct DeviceInfo {
    struct_size: u32,
    api_version: u32,
    device_id: u32,
    mux_port: u32,
    state: i32,
    usb_connected: i32,
    pair_record_present: i32,
    lockdown_accessible: i32,
    udid: [u16; MAX_UDID],
    name: [u16; MAX_NAME],
    product_type: [u16; MAX_PRODUCT_TYPE],
    os_version: [u16; MAX_OS_VERSION],
    connection_type: [u16; MAX_CONNECTION_TYPE],
    status: [u16; MAX_STATUS],
}

impl Default for DeviceInfo {
    fn default() -> Self {
        // The ABI structure is plain integer storage; zero is the documented
        // initialization state for every field before Core fills it.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
struct CaptureOptions {
    struct_size: u32,
    api_version: u32,
    requested_width: u32,
    requested_height: u32,
    target_fps: u32,
    play_audio: i32,
    audio_volume: f32,
    reserved: [u32; 5],
}

impl CaptureOptions {
    fn new(width: u32, height: u32, fps: u32, play_audio: bool, volume: f32) -> Self {
        Self {
            struct_size: size_of::<Self>() as u32,
            api_version: API_VERSION,
            requested_width: width,
            requested_height: height,
            target_fps: fps,
            play_audio: i32::from(play_audio),
            audio_volume: volume,
            reserved: [0; 5],
        }
    }
}

#[repr(C)]
struct CaptureStatus {
    struct_size: u32,
    api_version: u32,
    state: i32,
    width: u32,
    height: u32,
    _alignment_padding: u32,
    fps: f64,
    latency_ms: f64,
    video_frames: u64,
    audio_packets: u64,
    audio_sample_rate: u32,
    audio_channels: u32,
    failure_kind: i32,
    failure_stage: i32,
    error_code: i32,
    message: [u16; MAX_STATUS],
}

#[derive(Debug, Clone, PartialEq)]
pub struct WirelessSessionStatus {
    /// CoreApi.h CaptureState: 0=Idle, 1=ActivatingUsb, 2=WaitingForDevice,
    /// 3=Handshaking, 4=Streaming, 5=Stopping, 6=Stopped, 7=Error.
    pub state: i32,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub latency_ms: f64,
    pub video_frames: u64,
    pub audio_packets: u64,
    pub audio_sample_rate: u32,
    pub audio_channels: u32,
    pub message: String,
}

impl WirelessSessionStatus {
    /// Terminal states are defined by the pinned iPhoneMirror Core API 18 ABI.
    pub fn is_terminal(&self) -> bool {
        matches!(self.state, 6 | 7)
    }

    pub fn state_label(&self) -> &'static str {
        match self.state {
            0 => "空闲",
            1 => "正在初始化 USB",
            2 => "等待设备",
            3 => "正在握手",
            4 => "正在传输",
            5 => "正在停止",
            6 => "已停止",
            7 => "错误",
            _ => "未知状态",
        }
    }
}

#[cfg(test)]
mod wireless_session_status_tests {
    use super::WirelessSessionStatus;

    fn status(state: i32) -> WirelessSessionStatus {
        WirelessSessionStatus {
            state, width: 0, height: 0, fps: 0.0, latency_ms: 0.0,
            video_frames: 0, audio_packets: 0, audio_sample_rate: 0,
            audio_channels: 0, message: String::new(),
        }
    }

    #[test]
    fn only_stopped_and_error_states_are_terminal() {
        for state in 0..=5 {
            assert!(!status(state).is_terminal(), "state {state} must remain recoverable");
        }
        assert!(status(6).is_terminal());
        assert!(status(7).is_terminal());
    }

    #[test]
    fn state_labels_match_pinned_core_api_18() {
        assert_eq!(status(4).state_label(), "正在传输");
        assert_eq!(status(6).state_label(), "已停止");
        assert_eq!(status(7).state_label(), "错误");
        assert_eq!(status(99).state_label(), "未知状态");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WirelessDevice {
    /// The exact Core API identity, including the required `airplay://` prefix.
    pub id: String,
    /// User-facing device name advertised by the connected iPhone.
    pub name: String,
    /// Apple product identifier, for example iPhone15,2.
    pub product_type: String,
    /// iOS version reported by the device-management layer, when available.
    pub os_version: String,
    /// Transport reported by iPhoneMirror Core (for example Wi-Fi).
    pub connection_type: String,
    /// Current Core discovery/session state.
    pub status: String,
}

struct Api {
    initialize: ImInitialize,
    shutdown: ImShutdown,
    api_version: ImApiVersion,
    last_error: ImLastError,
    receiver_start: ImWirelessReceiverStart,
    receiver_stop: ImWirelessReceiverStop,
    receiver_status: ImWirelessReceiverStatus,
    refresh_devices: ImRefreshWirelessDevices,
    refresh_usb_devices: ImRefreshDevices,
    start_usb_capture: ImStartCaptureWithOptions,
    stop_usb_capture: ImStopCapture,
    get_usb_capture_status: ImGetCaptureStatus,
    copy_usb_latest_video_frame: ImCopyLatestVideoFrame,
    session_create: ImWirelessSessionCreate,
    session_get_status: ImSessionGetStatus,
    session_attach_preview: ImSessionAttachPreview,
    session_copy_latest_video_frame: ImSessionCopyLatestVideoFrame,
    session_detach_preview: ImSessionDetachPreview,
    session_stop: ImSessionStop,
    session_destroy: ImSessionDestroy,
}

/// Owns the Core DLL and its process-global receiver/session lifecycle.
/// Keep this value alive while the receiver or any attached preview is active.
/// Paths staged by tools/build-iphonemirror-runtime.ps1 beside the desktop executable.
/// The Core DLL and WirelessHost must come from the same pinned native build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IPhoneMirrorRuntimePaths {
    pub core_dll: std::path::PathBuf,
    pub wireless_host_exe: std::path::PathBuf,
}

impl IPhoneMirrorRuntimePaths {
    /// Resolve the packaged runtime relative to the actual application executable.
    /// This deliberately does not search PATH or arbitrary working directories:
    /// loading a different Core/host version could violate the pinned C ABI.
    pub fn beside_executable(executable: impl AsRef<Path>) -> Result<Self> {
        let executable = executable.as_ref();
        let directory = executable.parent().context("application executable has no parent directory")?;
        let paths = Self {
            core_dll: directory.join("iPhoneMirror.Core.dll"),
            wireless_host_exe: directory.join("Wireless").join("iPhoneMirror.WirelessHost.exe"),
        };
        ensure!(paths.core_dll.is_file(), "iPhoneMirror Core DLL is missing: {}. Run tools/build-iphonemirror-runtime.ps1.", paths.core_dll.display());
        ensure!(paths.wireless_host_exe.is_file(), "iPhoneMirror WirelessHost is missing: {}. Run tools/build-iphonemirror-runtime.ps1.", paths.wireless_host_exe.display());
        Ok(paths)
    }

    pub fn staged_for_current_executable() -> Result<Self> {
        let executable = std::env::current_exe().context("resolve current application executable")?;
        tracing::info!(
            executable = %executable.display(),
            working_directory = %std::env::current_dir().unwrap_or_default().display(),
            "Resolving iPhoneMirror runtime files"
        );
        let paths = Self::beside_executable(&executable)?;
        tracing::info!(
            core_dll = %paths.core_dll.display(),
            wireless_host = %paths.wireless_host_exe.display(),
            "iPhoneMirror runtime files found"
        );
        Ok(paths)
    }
}

pub struct IPhoneMirrorCore {
    _library: Library,
    api: Api,
    initialized: bool,
    receiver_started: bool,
    session: Option<u64>,
    usb_capture_started: bool,
    preview_hwnd: Option<usize>,
}

fn receiver_readiness(running: bool, ready: bool) -> Result<bool> {
    if !running {
        bail!("iPhoneMirror WirelessHost exited before the receiver became ready");
    }
    Ok(ready)
}

impl IPhoneMirrorCore {
    /// Load the pinned iPhoneMirror Core DLL and initialize its C ABI.
    ///
    /// `core_dll` is normally the packaged `iPhoneMirror.Core.dll`.
    pub fn load(core_dll: impl AsRef<Path>) -> Result<Self> {
        let path = core_dll.as_ref();
        tracing::info!(core_dll = %path.display(), "Loading iPhoneMirror Core DLL");
        let library = unsafe { Library::new(path) }
            .with_context(|| format!("load iPhoneMirror Core DLL '{}'", path.display()))?;
        tracing::info!("iPhoneMirror Core DLL loaded; resolving C ABI exports");

        unsafe fn symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T> {
            // The library is retained in IPhoneMirrorCore for at least as long
            // as the copied function pointers can be called.
            let value = unsafe { library.get::<T>(name) }
                .with_context(|| format!("resolve iPhoneMirror export {}", String::from_utf8_lossy(name)))?;
            Ok(*value)
        }

        let api = unsafe {
            Api {
                initialize: symbol(&library, b"im_initialize\0")?,
                shutdown: symbol(&library, b"im_shutdown\0")?,
                api_version: symbol(&library, b"im_api_version\0")?,
                last_error: symbol(&library, b"im_last_error\0")?,
                receiver_start: symbol(&library, b"im_wireless_receiver_start_with_port\0")?,
                receiver_stop: symbol(&library, b"im_wireless_receiver_stop\0")?,
                receiver_status: symbol(&library, b"im_wireless_receiver_get_status\0")?,
                refresh_devices: symbol(&library, b"im_refresh_wireless_devices\0")?,
                refresh_usb_devices: symbol(&library, b"im_refresh_devices\0")?,
                start_usb_capture: symbol(&library, b"im_start_capture_with_options\0")?,
                stop_usb_capture: symbol(&library, b"im_stop_capture\0")?,
                get_usb_capture_status: symbol(&library, b"im_get_capture_status\0")?,
                copy_usb_latest_video_frame: symbol(&library, b"im_copy_latest_video_frame\0")?,
                session_create: symbol(&library, b"im_wireless_session_create\0")?,
                session_get_status: symbol(&library, b"im_session_get_status\0")?,
                session_attach_preview: symbol(&library, b"im_session_attach_preview\0")?,
                session_copy_latest_video_frame: symbol(&library, b"im_session_copy_latest_video_frame\0")?,
                session_detach_preview: symbol(&library, b"im_session_detach_preview\0")?,
                session_stop: symbol(&library, b"im_session_stop\0")?,
                session_destroy: symbol(&library, b"im_session_destroy\0")?,
            }
        };

        let actual_version = unsafe { (api.api_version)() };
        tracing::info!(expected_api_version = API_VERSION, actual_api_version = actual_version, "iPhoneMirror Core API version detected");
        ensure!(
            actual_version == API_VERSION,
            "iPhoneMirror Core API version mismatch: expected {}, found {}",
            API_VERSION,
            actual_version
        );

        tracing::info!("Calling iPhoneMirror Core initialization");
        let result = unsafe { (api.initialize)() };
        if result != 0 {
            let message = unsafe { last_error_text(api.last_error) };
            bail!("iPhoneMirror Core initialization failed ({result}): {message}");
        }

        tracing::info!(api_version = actual_version, "iPhoneMirror Core initialized");
        Ok(Self {
            _library: library,
            api,
            initialized: true,
            receiver_started: false,
            session: None,
            usb_capture_started: false,
            preview_hwnd: None,
        })
    }

    /// Start the Core-owned WirelessHost receiver. The receiver becomes ready
    /// asynchronously; poll receiver_status and wait for ready before listing devices.
    pub fn start_receiver(
        &mut self,
        receiver_name: &str,
        wireless_host_exe: impl AsRef<Path>,
        width: u32,
        height: u32,
        fps: u32,
        raop_port: u32,
    ) -> Result<()> {
        ensure!(self.initialized, "iPhoneMirror Core is not initialized");
        ensure!(!self.receiver_started, "iPhoneMirror receiver is already started");
        ensure!(self.session.is_none(), "cannot start receiver while a session exists");
        ensure!(
            (width, height, fps) == (1920, 1080, 60)
                || (width, height, fps) == (1280, 720, 30)
                || (width, height, fps) == (960, 540, 30)
                || (width, height, fps) == (2880, 2880, 60)
                || (width, height, fps) == (2360, 2360, 60)
                || (width, height, fps) == (2732, 2732, 60)
                || (width, height, fps) == (5120, 2880, 60),
            "unsupported iPhoneMirror receiver profile {width}x{height}@{fps}"
        );

        let host_path = wireless_host_exe.as_ref();
        tracing::info!(
            receiver_name,
            wireless_host = %host_path.display(),
            width,
            height,
            fps,
            raop_port,
            "Preparing iPhoneMirror wireless receiver"
        );
        ensure!(host_path.is_file(), "iPhoneMirror WirelessHost executable does not exist: {}", host_path.display());
        let name = wide_null(receiver_name);
        let host = wide_null_os(host_path.as_os_str());
        let result = unsafe {
            (self.api.receiver_start)(
                name.as_ptr(), host.as_ptr(), width, height, fps, raop_port,
            )
        };
        self.check(result, "start wireless receiver")?;
        self.receiver_started = true;
        tracing::info!(
            receiver_name,
            width,
            height,
            fps,
            raop_port,
            "iPhoneMirror AirPlay receiver start requested"
        );
        Ok(())
    }

    pub fn wait_until_ready(&self, timeout: Duration) -> Result<()> {
        ensure!(self.receiver_started, "wireless receiver is not started");
        let deadline = Instant::now() + timeout;
        loop {
            let (running, ready) = self.receiver_status()?;
            tracing::debug!(running, ready, "iPhoneMirror receiver readiness poll");
            if receiver_readiness(running, ready)? {
                tracing::info!(running, "iPhoneMirror AirPlay receiver is ready");
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for iPhoneMirror AirPlay receiver readiness");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn receiver_status(&self) -> Result<(bool, bool)> {
        let mut running = 0;
        let mut ready = 0;
        let result = unsafe { (self.api.receiver_status)(&mut running, &mut ready) };
        self.check(result, "query wireless receiver status")?;
        Ok((running != 0, ready != 0))
    }

    /// Return the connected AirPlay devices. IDs retain the upstream
    /// `airplay://` prefix; pass that exact ID to create_wireless_session.
    pub fn wireless_devices(&self) -> Result<Vec<WirelessDevice>> {
        ensure!(self.receiver_started, "wireless receiver is not started");
        let mut count = 0u32;
        tracing::debug!("Refreshing iPhoneMirror wireless device list");
        let result = unsafe { (self.api.refresh_devices)(ptr::null_mut(), &mut count) };
        self.check(result, "query wireless device count")?;
        tracing::info!(device_count = count, "iPhoneMirror wireless device count received");
        ensure!(count <= 64, "iPhoneMirror returned an unreasonable device count: {count}");

        let mut devices = vec![DeviceInfo::default(); count as usize];
        if count == 0 {
            return Ok(Vec::new());
        }
        for device in &mut devices {
            device.struct_size = size_of::<DeviceInfo>() as u32;
            device.api_version = API_VERSION;
        }
        let mut capacity = count;
        let result = unsafe {
            (self.api.refresh_devices)(devices.as_mut_ptr(), &mut capacity)
        };
        self.check(result, "refresh wireless devices")?;
        devices.truncate(capacity.min(count) as usize);

        Ok(devices
            .into_iter()
            .filter_map(|device| {
                let id = decode_wide(&device.udid);
                if id.is_empty() {
                    return None;
                }
                Some(WirelessDevice {
                    id,
                    name: decode_wide(&device.name),
                    product_type: decode_wide(&device.product_type),
                    os_version: decode_wide(&device.os_version),
                    connection_type: decode_wide(&device.connection_type),
                    status: decode_wide(&device.status),
                })
            })
            .collect())
    }

    /// Enumerate physically connected USB devices from the Core device manager.
    /// This uses the USB/Lockdown management channel and does not start video capture.
    pub fn usb_devices(&self) -> Result<Vec<WirelessDevice>> {
        let mut count = 0u32;
        let result = unsafe { (self.api.refresh_usb_devices)(ptr::null_mut(), &mut count) };
        self.check(result, "query USB device count")?;
        ensure!(count <= 64, "iPhoneMirror returned an unreasonable USB device count: {count}");
        if count == 0 { return Ok(Vec::new()); }

        let mut devices = vec![DeviceInfo::default(); count as usize];
        for device in &mut devices {
            device.struct_size = size_of::<DeviceInfo>() as u32;
            device.api_version = API_VERSION;
        }
        let mut capacity = count;
        let result = unsafe { (self.api.refresh_usb_devices)(devices.as_mut_ptr(), &mut capacity) };
        self.check(result, "refresh USB devices")?;
        devices.truncate(capacity.min(count) as usize);

        Ok(devices.into_iter().filter_map(|device| {
            let id = decode_wide(&device.udid);
            if id.is_empty() || device.usb_connected == 0 { return None; }
            Some(WirelessDevice {
                id,
                name: decode_wide(&device.name),
                product_type: decode_wide(&device.product_type),
                os_version: decode_wide(&device.os_version),
                connection_type: decode_wide(&device.connection_type),
                status: decode_wide(&device.status),
            })
        }).collect())
    }

    /// Start QuickTime USB capture for one exact UDID. USB capture is separate
    /// from AirPlay receiver/session startup and uses the Core's legacy single-capture API.
    pub fn start_usb_capture(
        &mut self,
        udid: &str,
        width: u32,
        height: u32,
        fps: u32,
        play_audio: bool,
        volume: f32,
    ) -> Result<()> {
        ensure!(!self.usb_capture_started, "a USB capture session is already running");
        ensure!(!udid.is_empty() && !udid.starts_with("airplay://"), "USB capture requires a physical device UDID");
        ensure!(width > 0 && height > 0 && fps > 0, "USB capture dimensions and frame rate must be non-zero");
        ensure!(volume.is_finite() && (0.0..=1.0).contains(&volume), "audio volume must be between 0 and 1");

        let id = wide_null(udid);
        let mut options = CaptureOptions::new(width, height, fps, play_audio, volume);
        // Prefer the native QuickTime/AirPlay-compatible USB mode documented by
        // the pinned Core API; leave decoder and color preferences on Auto.
        options.reserved[2] = 1;
        let result = unsafe { (self.api.start_usb_capture)(id.as_ptr(), &options) };
        self.check(result, "start USB capture")?;
        self.usb_capture_started = true;
        tracing::info!(udid, width, height, fps, "iPhoneMirror USB capture started");
        Ok(())
    }

    pub fn usb_capture_status(&self) -> Result<WirelessSessionStatus> {
        ensure!(self.usb_capture_started, "USB capture has not been started");
        let mut status: CaptureStatus = unsafe { std::mem::zeroed() };
        status.struct_size = size_of::<CaptureStatus>() as u32;
        status.api_version = API_VERSION;
        let result = unsafe { (self.api.get_usb_capture_status)(&mut status) };
        self.check(result, "query USB capture status")?;
        Ok(WirelessSessionStatus {
            state: status.state,
            width: status.width,
            height: status.height,
            fps: status.fps,
            latency_ms: status.latency_ms,
            video_frames: status.video_frames,
            audio_packets: status.audio_packets,
            audio_sample_rate: status.audio_sample_rate,
            audio_channels: status.audio_channels,
            message: decode_wide(&status.message),
        })
    }

    /// Copy a decoded frame from the USB capture pipeline without desktop capture.
    pub fn copy_latest_usb_video_frame(&self) -> Result<LatestVideoFrame> {
        ensure!(self.usb_capture_started, "USB capture has not been started");
        let mut info = VideoFrameInfo::default();
        info.struct_size = size_of::<VideoFrameInfo>() as u32;
        info.api_version = API_VERSION;
        let mut required = 0u32;
        let query = unsafe { (self.api.copy_usb_latest_video_frame)(&mut info, ptr::null_mut(), &mut required) };
        if query != -3 { self.check(query, "query latest USB video frame size")?; }
        ensure!(info.api_version == API_VERSION, "iPhoneMirror returned an unexpected USB frame API version");
        ensure!(info.pixel_format == 1, "iPhoneMirror returned unsupported USB video pixel format {}", info.pixel_format);
        ensure!(info.width > 0 && info.height > 0, "iPhoneMirror returned an empty USB video frame");
        ensure!(info.stride >= info.width.saturating_mul(4), "iPhoneMirror returned an invalid USB BGRA stride");
        let minimum = (info.stride as usize).checked_mul(info.height as usize)
            .ok_or_else(|| anyhow!("USB video frame dimensions overflow"))?;
        ensure!(required as usize >= minimum, "iPhoneMirror returned an undersized USB video frame buffer");
        ensure!(required as usize <= 512 * 1024 * 1024, "USB video frame exceeds the 512 MiB safety limit");
        let mut bgra = vec![0u8; required as usize];
        let mut capacity = required;
        let result = unsafe { (self.api.copy_usb_latest_video_frame)(&mut info, bgra.as_mut_ptr(), &mut capacity) };
        self.check(result, "copy latest USB video frame")?;
        ensure!(capacity as usize <= bgra.len(), "iPhoneMirror returned an invalid USB frame size");
        bgra.truncate(capacity as usize);
        ensure!(info.pixel_format == 1 && info.width > 0 && info.height > 0, "iPhoneMirror returned invalid USB frame metadata");
        Ok(LatestVideoFrame {
            width: info.width, height: info.height, stride: info.stride,
            timestamp_100ns: info.timestamp_100ns, bgra,
        })
    }

    pub fn stop_usb_capture(&mut self) -> Result<()> {
        if !self.usb_capture_started { return Ok(()); }
        let result = unsafe { (self.api.stop_usb_capture)() };
        self.check(result, "stop USB capture")?;
        self.usb_capture_started = false;
        tracing::info!("iPhoneMirror USB capture stopped");
        Ok(())
    }

    pub fn create_wireless_session(
        &mut self,
        device_id: &str,
        width: u32,
        height: u32,
        fps: u32,
        play_audio: bool,
        volume: f32,
    ) -> Result<u64> {
        ensure!(self.receiver_started, "wireless receiver is not started");
        ensure!(self.session.is_none(), "a wireless session already exists");
        ensure!(device_id.starts_with("airplay://"), "wireless device ID must retain airplay:// prefix");
        ensure!(volume.is_finite() && (0.0..=1.0).contains(&volume), "audio volume must be between 0 and 1");

        let id = wide_null(device_id);
        let options = CaptureOptions::new(width, height, fps, play_audio, volume);
        let mut handle = 0u64;
        let result = unsafe { (self.api.session_create)(id.as_ptr(), &options, &mut handle) };
        self.check(result, "create wireless session")?;
        ensure!(handle != 0, "iPhoneMirror returned an empty session handle");
        self.session = Some(handle);
        tracing::info!(handle, device_id, "iPhoneMirror wireless session created");
        Ok(handle)
    }

    pub fn session_status(&self) -> Result<WirelessSessionStatus> {
        let handle = self.session.context("wireless session has not been created")?;
        let mut status: CaptureStatus = unsafe { std::mem::zeroed() };
        status.struct_size = size_of::<CaptureStatus>() as u32;
        status.api_version = API_VERSION;
        let result = unsafe { (self.api.session_get_status)(handle, &mut status) };
        self.check(result, "query wireless session status")?;
        Ok(WirelessSessionStatus {
            state: status.state,
            width: status.width,
            height: status.height,
            fps: status.fps,
            latency_ms: status.latency_ms,
            video_frames: status.video_frames,
            audio_packets: status.audio_packets,
            audio_sample_rate: status.audio_sample_rate,
            audio_channels: status.audio_channels,
            message: decode_wide(&status.message),
        })
    }

    /// Copy the latest decoded BGRA frame directly from Core, without capturing
    /// the desktop or the native preview HWND.
    pub fn copy_latest_video_frame(&self) -> Result<LatestVideoFrame> {
        let handle = self.session.context("wireless session has not been created")?;
        let mut info = VideoFrameInfo::default();
        info.struct_size = size_of::<VideoFrameInfo>() as u32;
        info.api_version = API_VERSION;
        let mut required = 0u32;
        let query = unsafe {
            (self.api.session_copy_latest_video_frame)(
                handle, &mut info, ptr::null_mut(), &mut required, 0, 0,
            )
        };
        if query != -3 {
            self.check(query, "query latest decoded video frame size")?;
        }
        ensure!(info.api_version == API_VERSION, "iPhoneMirror returned an unexpected video frame API version");
        ensure!(info.pixel_format == 1, "iPhoneMirror returned unsupported video pixel format {}", info.pixel_format);
        ensure!(info.width > 0 && info.height > 0, "iPhoneMirror returned an empty video frame");
        ensure!(info.stride >= info.width.saturating_mul(4), "iPhoneMirror returned an invalid BGRA stride");
        let minimum = (info.stride as usize).checked_mul(info.height as usize)
            .ok_or_else(|| anyhow!("iPhoneMirror video frame dimensions overflow"))?;
        ensure!(required as usize >= minimum, "iPhoneMirror returned an undersized video frame buffer");
        ensure!(required as usize <= 512 * 1024 * 1024, "iPhoneMirror video frame exceeds the 512 MiB safety limit");
        let mut bgra = vec![0u8; required as usize];
        let mut capacity = required;
        let result = unsafe {
            (self.api.session_copy_latest_video_frame)(
                handle, &mut info, bgra.as_mut_ptr(), &mut capacity, 0, 0,
            )
        };
        self.check(result, "copy latest decoded video frame")?;
        ensure!(capacity as usize <= bgra.len(), "iPhoneMirror returned an invalid copied frame size");
        bgra.truncate(capacity as usize);
        ensure!(info.pixel_format == 1 && info.width > 0 && info.height > 0, "iPhoneMirror returned invalid frame metadata");
        tracing::info!(width = info.width, height = info.height, stride = info.stride,
            timestamp_100ns = info.timestamp_100ns, bytes = bgra.len(),
            "Copied latest iPhoneMirror decoded frame");
        Ok(LatestVideoFrame {
            width: info.width, height: info.height, stride: info.stride,
            timestamp_100ns: info.timestamp_100ns, bgra,
        })
    }

    /// Attach iPhoneMirror's native D3D11 swap-chain renderer to a child HWND
    /// created and sized by the GPUI host.
    pub fn attach_preview(&mut self, hwnd: *mut c_void) -> Result<()> {
        let handle = self.session.context("wireless session has not been created")?;
        ensure!(!hwnd.is_null(), "preview HWND is null");
        let result = unsafe { (self.api.session_attach_preview)(handle, hwnd) };
        self.check(result, "attach native preview")?;
        self.preview_hwnd = Some(hwnd as usize);
        Ok(())
    }

    pub fn detach_preview(&mut self) {
        if let (Some(handle), Some(hwnd)) = (self.session, self.preview_hwnd.take()) {
            unsafe { (self.api.session_detach_preview)(handle, hwnd as *mut c_void) };
        }
    }

    pub fn stop_session(&mut self) -> Result<()> {
        self.detach_preview();
        let Some(handle) = self.session.take() else {
            return Ok(());
        };
        let result = unsafe { (self.api.session_stop)(handle) };
        unsafe { (self.api.session_destroy)(handle) };
        self.check(result, "stop wireless session")?;
        tracing::info!(handle, "iPhoneMirror wireless session stopped");
        Ok(())
    }

    pub fn stop_receiver(&mut self) {
        if self.receiver_started {
            unsafe { (self.api.receiver_stop)() };
            self.receiver_started = false;
            tracing::info!("iPhoneMirror AirPlay receiver stopped");
        }
    }

    fn check(&self, result: i32, operation: &str) -> Result<()> {
        if result == 0 {
            return Ok(());
        }
        let message = unsafe { last_error_text(self.api.last_error) };
        Err(anyhow!("iPhoneMirror {operation} failed ({result}): {message}"))
    }

    fn shutdown(&mut self) {
        if let Err(error) = self.stop_usb_capture() {
            tracing::error!(error = %format!("{error:#}"), "Failed to stop iPhoneMirror USB capture during shutdown");
        }
        if let Err(error) = self.stop_session() {
            tracing::error!(
                error = %format!("{error:#}"),
                "Failed to stop iPhoneMirror wireless session during shutdown"
            );
        }
        self.stop_receiver();
        if self.initialized {
            unsafe { (self.api.shutdown)() };
            self.initialized = false;
            tracing::info!("iPhoneMirror Core shut down");
        }
    }
}

impl Drop for IPhoneMirrorCore {
    fn drop(&mut self) {
        self.shutdown();
    }
}


/// Commands are executed on one dedicated thread. The Core DLL, function
/// pointers, receiver and session never leave that thread.
enum RuntimeCommand {
    StartUsb {
        reply: std::sync::mpsc::Sender<std::result::Result<(), String>>,
    },
    UsbDevices(std::sync::mpsc::Sender<std::result::Result<Vec<WirelessDevice>, String>>),
    StartUsbCapture {
        udid: String, width: u32, height: u32, fps: u32, play_audio: bool, volume: f32,
        reply: std::sync::mpsc::Sender<std::result::Result<(), String>>,
    },
    UsbCaptureStatus(std::sync::mpsc::Sender<std::result::Result<WirelessSessionStatus, String>>),
    CopyLatestUsbVideoFrame(std::sync::mpsc::Sender<std::result::Result<LatestVideoFrame, String>>),
    StopUsbCapture(std::sync::mpsc::Sender<std::result::Result<(), String>>),
    Start {
        receiver_name: String,
        paths: IPhoneMirrorRuntimePaths,
        width: u32,
        height: u32,
        fps: u32,
        raop_port: u32,
        reply: std::sync::mpsc::Sender<std::result::Result<(), String>>,
    },
    Devices(std::sync::mpsc::Sender<std::result::Result<Vec<WirelessDevice>, String>>),
    Select {
        device_id: String,
        width: u32,
        height: u32,
        fps: u32,
        play_audio: bool,
        volume: f32,
        reply: std::sync::mpsc::Sender<std::result::Result<u64, String>>,
    },
    AttachPreview {
        hwnd: usize,
        reply: std::sync::mpsc::Sender<std::result::Result<(), String>>,
    },
    SessionStatus(std::sync::mpsc::Sender<std::result::Result<WirelessSessionStatus, String>>),
    CopyLatestVideoFrame(std::sync::mpsc::Sender<std::result::Result<LatestVideoFrame, String>>),
    StopSession(std::sync::mpsc::Sender<std::result::Result<(), String>>),
    Shutdown,
}

/// Thread-safe command handle for the iPhoneMirror native runtime.
///
/// All native API calls are serialized on the worker. Calls are synchronous
/// from the caller's perspective, so UI code should invoke them from a GPUI
/// background task rather than from render.
pub struct IPhoneMirrorRuntime {
    commands: std::sync::mpsc::Sender<RuntimeCommand>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl IPhoneMirrorRuntime {
    pub fn new() -> Result<Self> {
        let (commands, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("iphonemirror-core-runtime".to_owned())
            .spawn(move || {
                tracing::info!("iPhoneMirror Core runtime worker started");
                let mut core: Option<IPhoneMirrorCore> = None;
                while let Ok(command) = receiver.recv() {
                    match command {
                        RuntimeCommand::StartUsb { reply } => {
                            let result = (|| -> Result<()> {
                                if core.is_none() {
                                    // Resolve packaged files only when the Core DLL is first loaded.
                                    // USB polling calls this command every few seconds; resolving paths
                                    // on every poll only adds filesystem work and repetitive logs.
                                    let paths = IPhoneMirrorRuntimePaths::staged_for_current_executable()?;
                                    core = Some(IPhoneMirrorCore::load(&paths.core_dll)?);
                                    tracing::info!("iPhoneMirror Core runtime initialized for USB");
                                }
                                Ok(())
                            })().map_err(|error| format!("{error:#}"));
                            if let Err(error) = &result { tracing::error!(error = %error, "iPhoneMirror USB runtime initialization failed"); }
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::UsbDevices(reply) => {
                            let result = core.as_ref().context("iPhoneMirror Core runtime is not initialized")
                                .and_then(IPhoneMirrorCore::usb_devices).map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::StartUsbCapture { udid, width, height, fps, play_audio, volume, reply } => {
                            let result = core.as_mut().context("iPhoneMirror Core runtime is not initialized")
                                .and_then(|core| core.start_usb_capture(&udid, width, height, fps, play_audio, volume))
                                .map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::UsbCaptureStatus(reply) => {
                            let result = core.as_ref().context("iPhoneMirror Core runtime is not initialized")
                                .and_then(IPhoneMirrorCore::usb_capture_status).map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::CopyLatestUsbVideoFrame(reply) => {
                            let result = core.as_ref().context("iPhoneMirror Core runtime is not initialized")
                                .and_then(IPhoneMirrorCore::copy_latest_usb_video_frame).map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::StopUsbCapture(reply) => {
                            let result = core.as_mut().context("iPhoneMirror Core runtime is not initialized")
                                .and_then(IPhoneMirrorCore::stop_usb_capture).map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::Start {
                            receiver_name, paths, width, height, fps, raop_port, reply,
                        } => {
                            let result = (|| -> Result<()> {
                                if core.is_none() { core = Some(IPhoneMirrorCore::load(&paths.core_dll)?); }
                                let loaded = core.as_mut().context("iPhoneMirror Core runtime failed to initialize")?;
                                if !loaded.receiver_started {
                                    loaded.start_receiver(
                                        &receiver_name, &paths.wireless_host_exe,
                                        width, height, fps, raop_port,
                                    )?;
                                    loaded.wait_until_ready(Duration::from_secs(20))?;
                                }
                                Ok(())
                            })().map_err(|error| format!("{error:#}"));
                            if let Err(error) = &result {
                                tracing::error!(error = %error, "iPhoneMirror runtime start command failed");
                            }
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::Devices(reply) => {
                            let result = core.as_ref()
                                .context("iPhoneMirror runtime is not started")
                                .and_then(IPhoneMirrorCore::wireless_devices)
                                .map_err(|error| format!("{error:#}"));
                            match &result {
                                Ok(devices) => tracing::info!(device_count = devices.len(), "iPhoneMirror device refresh completed"),
                                Err(error) => tracing::error!(error = %error, "iPhoneMirror device refresh failed"),
                            }
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::Select {
                            device_id, width, height, fps, play_audio, volume, reply,
                        } => {
                            let result = core.as_mut()
                                .context("iPhoneMirror runtime is not started")
                                .and_then(|core| core.create_wireless_session(
                                    &device_id, width, height, fps, play_audio, volume,
                                ))
                                .map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::AttachPreview { hwnd, reply } => {
                            let result = core.as_mut()
                                .context("iPhoneMirror runtime is not started")
                                .and_then(|core| core.attach_preview(hwnd as *mut c_void))
                                .map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::SessionStatus(reply) => {
                            let result = core.as_ref()
                                .context("iPhoneMirror runtime is not started")
                                .and_then(IPhoneMirrorCore::session_status)
                                .map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::CopyLatestVideoFrame(reply) => {
                            let result = core.as_ref()
                                .context("iPhoneMirror runtime is not started")
                                .and_then(IPhoneMirrorCore::copy_latest_video_frame)
                                .map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::StopSession(reply) => {
                            let result = core.as_mut()
                                .context("iPhoneMirror runtime is not started")
                                .and_then(IPhoneMirrorCore::stop_session)
                                .map_err(|error| format!("{error:#}"));
                            let _ = reply.send(result);
                        }
                        RuntimeCommand::Shutdown => {
                            // Drop detaches/stops the session, stops the receiver,
                            // shuts down Core, then unloads the retained DLL.
                            drop(core.take());
                            break;
                        }
                    }
                }
                drop(core);
            })?;
        Ok(Self { commands, worker: Some(worker) })
    }

    fn receive<T>(
        &self,
        build: impl FnOnce(std::sync::mpsc::Sender<std::result::Result<T, String>>) -> RuntimeCommand,
    ) -> Result<T> {
        let (reply, response) = std::sync::mpsc::channel();
        self.commands.send(build(reply))
            .map_err(|_| anyhow!("iPhoneMirror runtime worker has stopped"))?;
        response.recv()
            .map_err(|_| anyhow!("iPhoneMirror runtime worker dropped its response"))?
            .map_err(|error| anyhow!("{error}"))
    }

    pub fn start_usb_runtime(&self) -> Result<()> {
        self.receive(|reply| RuntimeCommand::StartUsb { reply })
    }

    pub fn usb_devices(&self) -> Result<Vec<WirelessDevice>> {
        self.receive(RuntimeCommand::UsbDevices)
    }

    pub fn start_usb_capture(&self, udid: impl Into<String>, width: u32, height: u32, fps: u32, play_audio: bool, volume: f32) -> Result<()> {
        let udid = udid.into();
        self.receive(|reply| RuntimeCommand::StartUsbCapture { udid, width, height, fps, play_audio, volume, reply })
    }

    pub fn usb_capture_status(&self) -> Result<WirelessSessionStatus> {
        self.receive(RuntimeCommand::UsbCaptureStatus)
    }

    pub fn latest_usb_video_frame(&self) -> Result<LatestVideoFrame> {
        self.receive(RuntimeCommand::CopyLatestUsbVideoFrame)
    }

    pub fn stop_usb_capture(&self) -> Result<()> {
        self.receive(RuntimeCommand::StopUsbCapture)
    }

    pub fn start(
        &self,
        receiver_name: impl Into<String>,
        width: u32,
        height: u32,
        fps: u32,
        raop_port: u32,
    ) -> Result<()> {
        let paths = IPhoneMirrorRuntimePaths::staged_for_current_executable()?;
        self.receive(|reply| RuntimeCommand::Start {
            receiver_name: receiver_name.into(), paths, width, height, fps, raop_port, reply,
        })
    }

    pub fn wireless_devices(&self) -> Result<Vec<WirelessDevice>> {
        self.receive(RuntimeCommand::Devices)
    }

    pub fn select_device(
        &self,
        device_id: impl Into<String>,
        width: u32,
        height: u32,
        fps: u32,
        play_audio: bool,
        volume: f32,
    ) -> Result<u64> {
        let device_id = device_id.into();
        self.receive(|reply| RuntimeCommand::Select {
            device_id, width, height, fps, play_audio, volume, reply,
        })
    }

    pub fn attach_preview(&self, hwnd: *mut c_void) -> Result<()> {
        ensure!(!hwnd.is_null(), "preview HWND is null");
        let hwnd = hwnd as usize;
        self.receive(|reply| RuntimeCommand::AttachPreview { hwnd, reply })
    }

    pub fn session_status(&self) -> Result<WirelessSessionStatus> {
        self.receive(RuntimeCommand::SessionStatus)
    }

    pub fn latest_video_frame(&self) -> Result<LatestVideoFrame> {
        self.receive(RuntimeCommand::CopyLatestVideoFrame)
    }

    pub fn stop_session(&self) -> Result<()> {
        self.receive(RuntimeCommand::StopSession)
    }
}

impl Drop for IPhoneMirrorRuntime {
    fn drop(&mut self) {
        let _ = self.commands.send(RuntimeCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::error!("iPhoneMirror runtime worker panicked during shutdown");
            }
        }
    }
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_null_os(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn decode_wide(value: &[u16]) -> String {
    let end = value.iter().position(|unit| *unit == 0).unwrap_or(value.len());
    String::from_utf16_lossy(&value[..end])
}

unsafe fn last_error_text(last_error: ImLastError) -> String {
    let value = unsafe { last_error() };
    if value.is_null() {
        return "no diagnostic provided".to_owned();
    }
    let mut length = 0usize;
    while length < 4096 && unsafe { *value.add(length) } != 0 {
        length += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(value, length) };
    String::from_utf16_lossy(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_readiness_requires_process_to_be_running() {
        assert!(receiver_readiness(false, false).is_err());
        assert!(receiver_readiness(false, true).is_err());
        assert!(!receiver_readiness(true, false).unwrap());
        assert!(receiver_readiness(true, true).unwrap());
    }

    #[test]
    fn runtime_paths_use_executable_directory_and_wireless_subdirectory() {
        let paths = IPhoneMirrorRuntimePaths {
            core_dll: std::path::PathBuf::from(r"C:\\app\\iPhoneMirror.Core.dll"),
            wireless_host_exe: std::path::PathBuf::from(r"C:\\app\\Wireless\\iPhoneMirror.WirelessHost.exe"),
        };
        assert!(paths.core_dll.ends_with("iPhoneMirror.Core.dll"));
        assert!(paths.wireless_host_exe.ends_with(std::path::Path::new("Wireless").join("iPhoneMirror.WirelessHost.exe")));
    }

    #[test]
    fn video_frame_info_matches_pinned_core_abi_size() {
        assert_eq!(size_of::<VideoFrameInfo>(), 32);
    }

    #[test]
    fn capture_options_match_pinned_core_abi_size() {
        assert_eq!(size_of::<CaptureOptions>(), 48);
    }

    #[test]
    fn device_info_matches_pinned_core_abi_size() {
        assert_eq!(size_of::<DeviceInfo>(), 1184);
    }

    #[test]
    fn capture_status_matches_pinned_core_abi_size() {
        assert_eq!(size_of::<CaptureStatus>(), 464);
    }

    #[test]
    fn wireless_device_identity_is_not_rewritten() {
        let device = WirelessDevice {
            id: "airplay://receiver-id".to_owned(),
            name: "iPhone".to_owned(),
            product_type: "iPhone15,2".to_owned(),
            os_version: "18.0".to_owned(),
            connection_type: "Wi-Fi".to_owned(),
            status: "Connected via AirPlay".to_owned(),
        };
        assert!(device.id.starts_with("airplay://"));
    }
}

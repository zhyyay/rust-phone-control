//! Windows AirPlay receiver orchestration.
//!
//! AirPlay orchestration.
//!
//! The normal desktop Start action starts the pinned iPhoneMirror Core runtime
//! through `start_iphonemirror`. The in-tree RTSP/FairPlay implementation and
//! external-receiver bridge below are legacy/experimental compatibility paths;
//! they are not the default desktop mirroring pipeline. Keep them until their
//! UI, tests, pairing dependencies and external integrations have been audited.

mod audio;
#[cfg(windows)]
pub mod iphonemirror;
mod config;
#[cfg(windows)]
#[allow(dead_code)]
mod decoder;
mod discovery;
#[allow(dead_code)]
mod event;
#[cfg(windows)]
pub mod external_receiver;
#[allow(dead_code)]
mod fairplay;
#[cfg(windows)]
pub mod fairplay_sdk;
#[cfg(windows)]
pub mod h264_ipc;
pub mod h264_rtp;
#[cfg(windows)]
mod rtp_decode;
#[cfg(windows)]
pub use rtp_decode::ExternalDecodeStats;
#[cfg(windows)]
pub mod rtp_ipc;
use fairplay::{
    FairPlayChallenge, FairPlayKeys, FairPlayMessage, FairPlayParseError, FairPlayProviderBackend,
    FairPlayProviderError, FairPlayProviderFailureClass, FairPlayProviderReadiness,
    FairPlayProviderRuntime, FairPlaySapProvider, MessagePhase,
};
mod latest_slot;
pub mod media;
#[allow(dead_code)]
mod mirror_crypto;
mod pair_setup;
mod pair_verify;
mod pairing;
pub(crate) use latest_slot::LatestPendingSlot;
#[cfg(windows)]
mod pairing_store;
mod plist;
mod rtsp;

/// Select the receiver display profile advertised to iOS on the next
/// screen-mirroring negotiation: 0=720p, 1=1080p, 2=1440p.
pub fn set_mirroring_quality(profile: u8) {
    config::set_mirroring_quality(profile);
}
mod server;
#[allow(dead_code)]
mod setup;
mod srp;
#[allow(dead_code)]
mod srp_ct;
#[allow(dead_code)]
mod timing;
mod tlv8;
#[allow(dead_code)]
mod video;
pub(crate) use video::AvcColorMatrix;

#[cfg(windows)]
use sha2::Digest;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
#[cfg(windows)]
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(windows)]
pub use video::{
    BgraFrame, DecodedVideoFrame, FrameSnapshot, LatestFrameMailboxStats, Nv12Frame,
    VideoFrameMetadata, VideoPixelFormat,
};

#[cfg(windows)]
pub struct ExternalReceiverStatus {
    pub process_id: Option<u32>,
    pub executable: String,
    pub running: bool,
    pub restart_attempts: u8,
    pub restart_limit: u8,
    pub restart_pending: bool,
    pub restart_exhausted: bool,
}

#[cfg(windows)]
#[derive(Clone)]
struct ExternalReceiverLaunch {
    executable: std::path::PathBuf,
    args: Vec<String>,
}

#[cfg(windows)]
struct ReceiverRuntime {
    server: Option<server::ControlServer>,
    // Keep a dynamically loaded SDK backend alive until the control server has
    // stopped every RTSP session that may still call into it.
    fairplay_provider_runtime: Option<FairPlayProviderRuntime>,
    advertisement: Option<discovery::Advertisement>,
    external_receiver: Option<external_receiver::ExternalReceiver>,
    external_receiver_launch: Option<ExternalReceiverLaunch>,
    external_receiver_restart_attempts: u8,
    external_receiver_next_restart: Option<std::time::Instant>,
    external_receiver_monitor: Option<Arc<AtomicBool>>,
    _media_foundation: Option<Arc<decoder::MediaFoundationRuntime>>,
    video_frames: Arc<video::LatestFrameMailbox>,
    external_video_ipc: h264_ipc::H264IpcReceiver,
    external_rtp_ipc: rtp_ipc::H264RtpIpcReceiver,
    external_decode_running: Arc<std::sync::atomic::AtomicBool>,
    external_decode_worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
static RECEIVER: OnceLock<Mutex<Option<ReceiverRuntime>>> = OnceLock::new();
#[cfg(windows)]
static PIPELINE_STAGE: AtomicU8 = AtomicU8::new(0);
#[cfg(windows)]
static PIPELINE_FRAME_SEQUENCE: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static VIDEO_PREVIEW_CLEAR_EVENTS: AtomicU64 = AtomicU64::new(0);

/// Monotonic process-wide preview teardown signal, independent of runtime ownership.
#[cfg(windows)]
pub fn video_preview_clear_events() -> u64 {
    VIDEO_PREVIEW_CLEAR_EVENTS.load(Ordering::Acquire)
}

/// Current observed RTSP pipeline stage; this reports protocol events, not inferred readiness.
#[cfg(windows)]
pub(super) fn set_pipeline_stage(stage: u8) {
    if stage <= 8 {
        PIPELINE_FRAME_SEQUENCE.store(0, Ordering::Release);
    }
    PIPELINE_STAGE.store(stage, Ordering::Release);
}

/// Advance an observed media milestone without regressing when AirPlay
/// delivers RECORD and media-channel events in a different order.
#[cfg(windows)]
pub(super) fn advance_pipeline_stage(stage: u8) {
    let mut current = PIPELINE_STAGE.load(Ordering::Acquire);
    while current < stage {
        match PIPELINE_STAGE.compare_exchange_weak(
            current,
            stage,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}

/// Record the newest decoded frame sequence for this receiver runtime.
#[cfg(windows)]
pub(super) fn mark_video_decoded(sequence: u64) {
    // Decoder and presentation work may complete on different workers. Never
    // let a delayed older completion replace the sequence of a newer frame.
    PIPELINE_FRAME_SEQUENCE.fetch_max(sequence, Ordering::AcqRel);
    // A decoded frame proves that media transport reached the decoder even if
    // the RTSP/media-worker status callback was observed slightly later.
    // Advance monotonically instead of requiring the exact previous stage.
    advance_pipeline_stage(11);
}

/// Mark a frame as submitted to the desktop preview path only if it is still
/// the newest decoded frame. This does not claim that the OS compositor has
/// physically displayed the frame; it records successful D3D11 Present or
/// publication of a GPUI fallback image.
#[cfg(windows)]
pub fn mark_video_preview_submitted(sequence: u64) {
    if PIPELINE_FRAME_SEQUENCE.load(Ordering::Acquire) != sequence {
        return;
    }
    // Successful presentation is stronger evidence than the intermediate
    // "decoded" milestone, so tolerate out-of-order status notifications.
    advance_pipeline_stage(12);
}

// Serialize start/stop transitions without holding the receiver data lock
// while network workers are joined. RTSP workers only need RECEIVER, never
// this lifecycle mutex.
#[cfg(windows)]
static RECEIVER_LIFECYCLE: OnceLock<Mutex<()>> = OnceLock::new();

#[cfg(windows)]
fn receiver_lifecycle() -> &'static Mutex<()> {
    RECEIVER_LIFECYCLE.get_or_init(|| Mutex::new(()))
}

#[cfg(windows)]
static PAIRING_CODE: OnceLock<String> = OnceLock::new();

#[cfg(windows)]
static PENDING_CONTROLLERS: OnceLock<Mutex<Vec<[u8; 32]>>> = OnceLock::new();

#[cfg(windows)]
fn pending_controllers() -> &'static Mutex<Vec<[u8; 32]>> {
    PENDING_CONTROLLERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Queue a cryptographically verified but not yet approved controller.
#[cfg(windows)]
pub(super) fn queue_pending_controller(public_key: [u8; 32]) -> Result<(), String> {
    if pair_setup::is_controller_public_key_paired(&public_key)? {
        return Ok(());
    }
    let mut pending = pending_controllers()
        .lock()
        .map_err(|_| "pending AirPlay controller lock is poisoned")?;
    if !pending.contains(&public_key) {
        if pending.len() >= 8 {
            return Err("too many pending AirPlay controller approvals".into());
        }
        pending.push(public_key);
        tracing::info!(
            fingerprint = %controller_fingerprint_label(&public_key),
            "AirPlay controller is waiting for local approval"
        );
    }
    Ok(())
}

#[cfg(windows)]
fn controller_fingerprint_label(public_key: &[u8; 32]) -> String {
    let digest = sha2::Sha256::digest(public_key);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(windows)]
pub fn pending_controller_approval() -> Option<String> {
    let pending = pending_controllers().lock().ok()?;
    pending.first().map(controller_fingerprint_label)
}

#[cfg(windows)]
pub fn approve_pending_controller() -> Result<bool, String> {
    let _lifecycle = receiver_lifecycle()
        .lock()
        .map_err(|_| "AirPlay lifecycle lock is poisoned")?;
    let public_key = {
        let pending = pending_controllers()
            .lock()
            .map_err(|_| "pending AirPlay controller lock is poisoned")?;
        let Some(key) = pending.first() else {
            return Ok(false);
        };
        *key
    };
    pair_setup::trust_legacy_controller(public_key)?;
    let mut pending = pending_controllers()
        .lock()
        .map_err(|_| "pending AirPlay controller lock is poisoned")?;
    if pending.first() == Some(&public_key) {
        pending.remove(0);
    }
    tracing::info!(
        fingerprint = %controller_fingerprint_label(&public_key),
        "AirPlay controller approved and persisted"
    );

    // The first unauthenticated attempt may have caused iOS to remove this
    // receiver from its picker. Re-announce the same DNS-SD identity so the
    // approved receiver becomes discoverable again without requiring an app
    // restart. Approval remains persisted even if re-announcement fails.
    let mut runtime = receiver_slot()
        .lock()
        .map_err(|_| "AirPlay runtime lock is poisoned")?;
    if let Some(runtime) = runtime.as_mut() {
        if let Some(advertisement) = runtime.advertisement.as_mut()
            && let Err(error) = advertisement.refresh()
        {
            tracing::error!(
                error = %format!("{error:#}"),
                "Controller was approved, but AirPlay DNS-SD refresh failed"
            );
        }
    }

    Ok(true)
}

#[cfg(windows)]
pub fn reject_pending_controller() -> Result<bool, String> {
    let rejected = {
        let pending = pending_controllers()
            .lock()
            .map_err(|_| "pending AirPlay controller lock is poisoned")?;
        let Some(key) = pending.first() else {
            return Ok(false);
        };
        *key
    };
    pair_setup::deny_legacy_controller(rejected)?;
    let mut pending = pending_controllers()
        .lock()
        .map_err(|_| "pending AirPlay controller lock is poisoned")?;
    if pending.first() == Some(&rejected) {
        pending.remove(0);
    }
    tracing::info!(
        fingerprint = %controller_fingerprint_label(&rejected),
        "AirPlay controller denial persisted"
    );
    Ok(true)
}

#[cfg(windows)]
fn receiver_slot() -> &'static Mutex<Option<ReceiverRuntime>> {
    RECEIVER.get_or_init(|| Mutex::new(None))
}

/// Return the approved AirPlay controller fingerprints shown in the desktop UI.
#[cfg(windows)]
pub fn trusted_controller_fingerprints() -> Result<Vec<String>, String> {
    pair_setup::trusted_controller_fingerprints()
}

/// Revoke a previously approved controller using its public-key fingerprint.
#[cfg(windows)]
pub fn revoke_trusted_controller(fingerprint: &str) -> Result<bool, String> {
    pair_setup::revoke_legacy_controller(fingerprint)
}

/// Return denied controller fingerprints shown in the desktop device-management UI.
#[cfg(windows)]
pub fn denied_controller_fingerprints() -> Result<Vec<String>, String> {
    pair_setup::denied_controller_fingerprints()
}

/// Remove a denial; the controller must still pass first-time approval before connecting.
#[cfg(windows)]
pub fn clear_denied_controller(fingerprint: &str) -> Result<bool, String> {
    pair_setup::clear_legacy_denial(fingerprint)
}

#[cfg(windows)]
pub fn setup_code() -> String {
    PAIRING_CODE
        .get_or_init(pairing::generate_setup_code)
        .clone()
}

#[cfg(windows)]
fn iphonemirror_runtime_slot(
) -> &'static Mutex<Option<iphonemirror::IPhoneMirrorRuntime>> {
    static RUNTIME: OnceLock<Mutex<Option<iphonemirror::IPhoneMirrorRuntime>>> = OnceLock::new();
    RUNTIME.get_or_init(|| Mutex::new(None))
}

/// Returns (receiver capability width/height/fps, local session render cap width/height/fps).
#[cfg(windows)]
fn iphonemirror_quality_profile() -> (u32, u32, u32, u32, u32, u32) {
    match config::mirroring_quality() {
        2 => (5120, 2880, 60, 2560, 1440, 60),
        1 => (1920, 1080, 60, 1920, 1080, 60),
        _ => (1280, 720, 30, 1280, 720, 30),
    }
}

/// Start iPhoneMirror as the exclusive AirPlay receiver backend.
/// The legacy receiver is stopped first; the two backends are never run together.
#[cfg(windows)]
pub fn start_iphonemirror() -> anyhow::Result<()> {
    tracing::info!("User requested iPhoneMirror Core receiver start");
    let mut slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    if slot.is_some() {
        tracing::debug!("iPhoneMirror receiver is already running");
        return Ok(());
    }

    let runtime = iphonemirror::IPhoneMirrorRuntime::new()
        .map_err(|error| anyhow::anyhow!("create iPhoneMirror runtime worker: {error:#}"))?;
    // Keep the native AirPlay receiver capability aligned with the selected
    // quality. The Core's supported high-resolution receiver profile is
    // 5120x2880@60; the per-session render cap below limits preview output to
    // the selected 1440p tier.
    let (width, height, fps, _, _, _) = iphonemirror_quality_profile();
    tracing::info!(receiver_name = "Rust Phone Control", width, height, fps, raop_port = 7000, "Starting iPhoneMirror Core receiver");
    runtime.start("Rust Phone Control", width, height, fps, 7000)
        .map_err(|error| {
            tracing::error!(error = %format!("{error:#}"), "iPhoneMirror Core receiver startup failed");
            anyhow::anyhow!("start iPhoneMirror receiver: {error:#}")
        })?;
    *slot = Some(runtime);
    tracing::info!(width, height, fps, "iPhoneMirror receiver started as exclusive AirPlay backend");
    Ok(())
}

/// Stop and unload the iPhoneMirror backend, if it is active.
#[cfg(windows)]
pub fn stop_iphonemirror() -> anyhow::Result<()> {
    let runtime = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?
        .take();
    drop(runtime);
    Ok(())
}

/// Initialize the shared iPhoneMirror Core runtime for USB device discovery/capture.
/// This does not start the AirPlay receiver and does not begin capture automatically.
#[cfg(windows)]
pub fn start_iphonemirror_usb_runtime() -> anyhow::Result<()> {
    let mut slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    if slot.is_none() {
        *slot = Some(iphonemirror::IPhoneMirrorRuntime::new()?);
    }
    slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror runtime is unavailable"))?
        .start_usb_runtime()
}

/// List physical USB-connected iPhones without requiring the AirPlay receiver.
#[cfg(windows)]
pub fn iphonemirror_usb_devices() -> anyhow::Result<Vec<iphonemirror::WirelessDevice>> {
    start_iphonemirror_usb_runtime()?;
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror runtime is not initialized"))?
        .usb_devices()
}

/// Start QuickTime USB capture for the exact selected UDID.
#[cfg(windows)]
pub fn start_iphonemirror_usb_capture(device_id: &str) -> anyhow::Result<()> {
    start_iphonemirror_usb_runtime()?;
    let (_, _, _, width, height, fps) = iphonemirror_quality_profile();
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror runtime is not initialized"))?
        .start_usb_capture(device_id, width, height, fps, true, 1.0)
}

/// Return the latest decoded USB frame as RGBA for OCR and automation.
#[cfg(windows)]
pub fn iphonemirror_latest_usb_video_frame() -> anyhow::Result<image::RgbaImage> {
    let started = std::time::Instant::now();
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    let frame = slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror runtime is not initialized"))?
        .latest_usb_video_frame()?;
    anyhow::ensure!(frame.stride >= frame.width.saturating_mul(4), "iPhoneMirror returned an invalid USB BGRA stride");
    let required = (frame.stride as usize)
        .checked_mul(frame.height as usize)
        .ok_or_else(|| anyhow::anyhow!("USB frame dimensions overflow"))?;
    anyhow::ensure!(frame.bgra.len() >= required, "iPhoneMirror returned an incomplete USB frame");
    let pixel_count = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .ok_or_else(|| anyhow::anyhow!("USB frame dimensions overflow"))?;
    let mut rgba = Vec::with_capacity(pixel_count.checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("USB frame allocation overflow"))?);
    for y in 0..frame.height as usize {
        let row = &frame.bgra[y * frame.stride as usize..y * frame.stride as usize + frame.width as usize * 4];
        for pixel in row.chunks_exact(4) {
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    let image = image::RgbaImage::from_raw(frame.width, frame.height, rgba)
        .ok_or_else(|| anyhow::anyhow!("Could not construct RGBA image from USB frame"))?;
    tracing::debug!(width = frame.width, height = frame.height,
        timestamp_100ns = frame.timestamp_100ns, elapsed_ms = started.elapsed().as_millis(),
        "Copied decoded iPhoneMirror USB frame");
    Ok(image)
}

/// Read status for the active USB capture.
#[cfg(windows)]
pub fn iphonemirror_usb_capture_status() -> anyhow::Result<iphonemirror::WirelessSessionStatus> {
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror runtime is not initialized"))?
        .usb_capture_status()
}

/// Stop USB capture but keep the shared Core runtime and AirPlay receiver alive.
#[cfg(windows)]
pub fn stop_iphonemirror_usb_capture() -> anyhow::Result<()> {
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    if let Some(runtime) = slot.as_ref() {
        runtime.stop_usb_capture()?;
    }
    Ok(())
}

/// Query the currently discovered iPhoneMirror wireless devices.
#[cfg(windows)]
pub fn iphonemirror_wireless_devices() -> anyhow::Result<Vec<iphonemirror::WirelessDevice>> {
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    let devices = slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror receiver is not running"))?
        .wireless_devices()?;
    tracing::info!(device_count = devices.len(), "iPhoneMirror AirPlay device discovery snapshot");
    for device in &devices {
        tracing::info!(device_name = %device.name, device_id = %device.id, device_status = %device.status, "iPhoneMirror discovered AirPlay device");
    }
    Ok(devices)
}

/// Create a wireless mirroring session for the exact discovered Core device ID.
#[cfg(windows)]
pub fn select_iphonemirror_device(device_id: &str) -> anyhow::Result<u64> {
    let (_, _, _, width, height, fps) = iphonemirror_quality_profile();
    tracing::info!(
        device_id,
        width,
        height,
        fps,
        play_audio = true,
        audio_volume = 1.0f32,
        "Starting iPhoneMirror wireless session"
    );
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror receiver is not running"))?
        .select_device(device_id, width, height, fps, true, 1.0)
}

/// Copy the latest decoded video frame from the iPhoneMirror Core worker.
/// The Core DLL remains confined to its dedicated runtime thread.
#[cfg(windows)]
pub fn iphonemirror_latest_video_frame() -> anyhow::Result<image::RgbaImage> {
    let started = std::time::Instant::now();
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    let frame = slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror receiver is not running"))?
        .latest_video_frame()?;
    anyhow::ensure!(frame.stride >= frame.width.saturating_mul(4), "iPhoneMirror returned an invalid BGRA stride");
    let required = (frame.stride as usize)
        .checked_mul(frame.height as usize)
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror frame dimensions overflow"))?;
    anyhow::ensure!(frame.bgra.len() >= required, "iPhoneMirror returned an incomplete BGRA frame");
    let pixel_count = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror frame dimensions overflow"))?;
    let mut rgba = Vec::with_capacity(pixel_count.checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror frame allocation overflow"))?);
    for y in 0..frame.height as usize {
        let row = &frame.bgra[y * frame.stride as usize..y * frame.stride as usize + frame.width as usize * 4];
        for pixel in row.chunks_exact(4) {
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    let image = image::RgbaImage::from_raw(frame.width, frame.height, rgba)
        .ok_or_else(|| anyhow::anyhow!("Could not construct RGBA image from iPhoneMirror frame"))?;
    tracing::info!(
        width = frame.width,
        height = frame.height,
        timestamp_100ns = frame.timestamp_100ns,
        elapsed_ms = started.elapsed().as_millis(),
        source = "iphonemirror_core_decoded_frame",
        "Captured direct iPhoneMirror screenshot frame"
    );
    Ok(image)
}

/// Read live state for the currently selected iPhoneMirror session.
#[cfg(windows)]
pub fn iphonemirror_session_status() -> anyhow::Result<iphonemirror::WirelessSessionStatus> {
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror receiver is not running"))?
        .session_status()
}

/// Stop only the selected mirroring session while keeping AirPlay discovery active.
#[cfg(windows)]
pub fn stop_iphonemirror_session() -> anyhow::Result<()> {
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror receiver is not running"))?
        .stop_session()
}

/// Attach the active iPhoneMirror session to its dedicated native preview HWND.
#[cfg(windows)]
pub fn attach_iphonemirror_preview(hwnd: *mut std::ffi::c_void) -> anyhow::Result<()> {
    let slot = iphonemirror_runtime_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("iPhoneMirror runtime slot is poisoned"))?;
    slot.as_ref()
        .ok_or_else(|| anyhow::anyhow!("iPhoneMirror receiver is not running"))?
        .attach_preview(hwnd)
}

/// Start the application's single supported wireless AirPlay receiver.
#[cfg(windows)]
pub fn start() -> anyhow::Result<()> {
    start_iphonemirror()
}

/// Start the experimental in-tree RTSP receiver with a configured FairPlay SAP provider.
/// The normal desktop entry point uses iPhoneMirror Core; this API is retained only
/// for explicit legacy-receiver use and compatibility tests.
#[cfg(windows)]
fn start_with_fairplay_provider(provider: Arc<dyn FairPlaySapProvider>) -> anyhow::Result<()> {
    start_inner(Some(provider), true, None)
}

/// Initialize and retain an authorized native SDK backend for the full
/// lifetime of the built-in receiver. The backend is shut down only after
/// the RTSP server has stopped all client workers.
#[cfg(windows)]
fn start_with_fairplay_backend(
    backend: Arc<dyn FairPlayProviderBackend>,
) -> anyhow::Result<()> {
    let provider_runtime = FairPlayProviderRuntime::initialize_with_backend(backend)
        .map_err(|error| anyhow::anyhow!("FairPlay SDK backend initialization failed: {error}"))?;
    let provider = provider_runtime.provider();
    start_inner(Some(provider), true, Some(provider_runtime))
}

/// Start a separately installed AirPlay receiver and pass it a loopback
/// RTP/H.264 output endpoint. Arguments may use {rtp_host}, {rtp_port}, and
/// {rtp_url}; equivalent RUST_PHONE_CONTROL_RTP_* variables are also supplied.
#[cfg(windows)]
pub fn start_external_receiver(
    executable: impl AsRef<std::path::Path>,
    args: &[String],
) -> anyhow::Result<std::net::SocketAddr> {
    start_inner(None, false, None)?;

    let _lifecycle = receiver_lifecycle()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay lifecycle lock is poisoned"))?;
    let mut slot = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let runtime = slot
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("external receiver runtime stopped during startup"))?;
    if runtime.server.is_some() || runtime.advertisement.is_some() {
        anyhow::bail!(
            "built-in AirPlay mode is active; stop it before starting an external receiver"
        );
    }
    let previous_process_exited = match runtime.external_receiver.as_mut() {
        Some(process) => process.try_wait()?.is_some(),
        None => true,
    };
    if !previous_process_exited {
        anyhow::bail!("an external AirPlay receiver process is already running");
    }
    if previous_process_exited {
        runtime.external_receiver.take();
    }
    if runtime._media_foundation.is_none() {
        anyhow::bail!(
            "Windows Media Foundation is unavailable; external H.264 preview cannot start"
        );
    }

    let address = runtime.external_rtp_ipc.local_addr();
    let launch = ExternalReceiverLaunch {
        executable: executable.as_ref().to_path_buf(),
        args: args.to_vec(),
    };
    let mut process = match spawn_external_receiver(&launch, address) {
        Ok(process) => process,
        Err(error) => {
            drop(runtime);
            drop(slot);
            drop(_lifecycle);
            let _ = stop();
            return Err(error);
        }
    };
    match process.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => {
            drop(process);
            drop(runtime);
            drop(slot);
            drop(_lifecycle);
            let _ = stop();
            anyhow::bail!("external receiver exited immediately after launch: {status}");
        }
        Err(error) => {
            drop(process);
            drop(runtime);
            drop(slot);
            drop(_lifecycle);
            let _ = stop();
            return Err(error);
        }
    }
    tracing::info!(
        pid = process.process_id(),
        %address,
        "External AirPlay receiver connected to the H.264 RTP ingest endpoint"
    );
    runtime.external_receiver = Some(process);
    runtime.external_receiver_launch = Some(launch);
    runtime.external_receiver_restart_attempts = 0;
    runtime.external_receiver_next_restart = None;
    let monitor_running = Arc::new(AtomicBool::new(true));
    runtime.external_receiver_monitor = Some(Arc::clone(&monitor_running));
    drop(slot);
    drop(_lifecycle);
    if let Err(error) = std::thread::Builder::new()
        .name("airplay-external-receiver-monitor".to_owned())
        .spawn(move || {
            while monitor_running.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(500));
                if !monitor_running.load(Ordering::Acquire) {
                    break;
                }
                if let Err(error) = restart_external_receiver_if_needed() {
                    tracing::warn!(%error, "External AirPlay receiver restart monitor failed");
                }
            }
        })
    {
        // Status polling also drives the restart state machine, so a failed
        // monitor thread must not leave a successfully launched receiver in
        // a half-started state.
        tracing::warn!(%error, "Could not start external receiver monitor; restart checks will run during status refresh");
    }
    Ok(address)
}

#[cfg(windows)]
fn spawn_external_receiver(
    launch: &ExternalReceiverLaunch,
    address: std::net::SocketAddr,
) -> anyhow::Result<external_receiver::ExternalReceiver> {
    let host = address.ip().to_string();
    let port = address.port().to_string();
    let url = format!("udp://{host}:{port}");
    let expanded_args: Vec<String> = launch
        .args
        .iter()
        .map(|argument| {
            argument
                .replace("{rtp_host}", &host)
                .replace("{rtp_port}", &port)
                .replace("{rtp_url}", &url)
        })
        .collect();
    let environment = [
        ("RUST_PHONE_CONTROL_RTP_HOST", host.as_str()),
        ("RUST_PHONE_CONTROL_RTP_PORT", port.as_str()),
        ("RUST_PHONE_CONTROL_RTP_URL", url.as_str()),
        ("RUST_PHONE_CONTROL_RTP_PAYLOAD", "H264"),
        ("RUST_PHONE_CONTROL_RTP_BIND", "127.0.0.1"),
    ];
    external_receiver::ExternalReceiver::start_with_env(
        &launch.executable,
        expanded_args,
        environment,
    )
}

#[cfg(windows)]
fn restart_external_receiver_if_needed() -> anyhow::Result<()> {
    let mut slot = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let Some(runtime) = slot.as_mut() else {
        return Ok(());
    };
    let process_running = match runtime.external_receiver.as_mut() {
        Some(process) => process.try_wait()?.is_none(),
        None => false,
    };
    if process_running {
        return Ok(());
    }
    if runtime.external_receiver_next_restart.is_none() {
        runtime.external_receiver_next_restart =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
        tracing::warn!("External AirPlay receiver exited; automatic restart scheduled");
        return Ok(());
    }
    if std::time::Instant::now() < runtime.external_receiver_next_restart.unwrap() {
        return Ok(());
    }
    if runtime.external_receiver_restart_attempts >= 5 {
        tracing::error!("External AirPlay receiver reached the automatic restart limit");
        return Ok(());
    }

    let launch = runtime
        .external_receiver_launch
        .clone()
        .ok_or_else(|| anyhow::anyhow!("external receiver restart configuration is missing"))?;
    let address = runtime.external_rtp_ipc.local_addr();
    runtime.external_receiver.take();
    runtime.external_receiver_restart_attempts += 1;
    let attempt = runtime.external_receiver_restart_attempts;
    let delay_seconds = 1u64 << (attempt - 1);
    match spawn_external_receiver(&launch, address) {
        Ok(mut process) => match process.try_wait()? {
            None => {
                tracing::info!(
                    attempt,
                    pid = process.process_id(),
                    "External AirPlay receiver automatically restarted"
                );
                runtime.external_receiver = Some(process);
                runtime.external_receiver_next_restart = None;
            }
            Some(status) => {
                tracing::warn!(
                    attempt,
                    ?status,
                    "External AirPlay receiver exited immediately after restart"
                );
                runtime.external_receiver = Some(process);
                runtime.external_receiver_next_restart =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(delay_seconds));
            }
        },
        Err(error) => {
            tracing::warn!(attempt, %error, "Could not restart external AirPlay receiver");
            runtime.external_receiver_next_restart =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(delay_seconds));
        }
    }
    Ok(())
}

/// Return the current external receiver process state without blocking.
#[cfg(windows)]
pub fn external_receiver_status() -> anyhow::Result<Option<ExternalReceiverStatus>> {
    restart_external_receiver_if_needed()?;
    let mut slot = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let Some(runtime) = slot.as_mut() else {
        return Ok(None);
    };
    let Some(launch) = runtime.external_receiver_launch.as_ref() else {
        return Ok(None);
    };
    let (process_id, executable, running) = match runtime.external_receiver.as_mut() {
        Some(process) => {
            let process_id = Some(process.process_id());
            let executable = process.executable().display().to_string();
            let running = process.try_wait()?.is_none();
            (process_id, executable, running)
        }
        None => (None, launch.executable.display().to_string(), false),
    };
    Ok(Some(ExternalReceiverStatus {
        process_id,
        executable,
        running,
        restart_attempts: runtime.external_receiver_restart_attempts,
        restart_limit: 5,
        restart_pending: runtime.external_receiver_next_restart.is_some(),
        restart_exhausted: !running && runtime.external_receiver_restart_attempts >= 5,
    }))
}

#[cfg(windows)]
fn start_inner(
    fairplay_provider: Option<Arc<dyn FairPlaySapProvider>>,
    start_builtin_receiver: bool,
    fairplay_provider_runtime: Option<FairPlayProviderRuntime>,
) -> anyhow::Result<()> {
    let _lifecycle = receiver_lifecycle()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay lifecycle lock is poisoned"))?;
    {
        let runtime = receiver_slot()
            .lock()
            .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
        if let Some(runtime) = runtime.as_ref() {
            if runtime.server.is_some() != start_builtin_receiver {
                anyhow::bail!(
                    "another AirPlay receiver mode is already running; stop it before switching modes"
                );
            }
            if fairplay_provider.is_some() {
                anyhow::bail!(
                    "AirPlay receiver is already running; stop it before enabling or replacing the FairPlay provider"
                );
            }
            tracing::info!("Requested AirPlay receiver mode is already running");
            return Ok(());
        }
    }

    // Do slow platform initialization and start worker-owning services without
    // holding the runtime data lock. A newly accepted RTSP client may need to
    // inspect the runtime while startup is still completing.
    let _pairing_code = setup_code();
    let media_foundation = match decoder::MediaFoundationRuntime::startup() {
        Ok(runtime) => Some(Arc::new(runtime)),
        Err(error) => {
            tracing::warn!(%error, "Media Foundation unavailable; AirPlay control remains available");
            None
        }
    };
    if !start_builtin_receiver && media_foundation.is_none() {
        anyhow::bail!(
            "Windows Media Foundation is unavailable; external H.264 preview cannot start"
        );
    }
    if let Some(runtime) = media_foundation.as_ref() {
        let inventory_runtime = Arc::clone(runtime);
        match std::thread::spawn(move || inventory_runtime.decoder_inventory()).join() {
            Ok(Ok(inventory)) => tracing::info!(
                h264_decoders = inventory.h264,
                hevc_decoders = inventory.hevc,
                "Media Foundation video decoder inventory"
            ),
            Ok(Err(error)) => {
                tracing::warn!(%error, "Could not enumerate Media Foundation decoders")
            }
            Err(_) => tracing::warn!("Media Foundation inventory worker panicked"),
        }
    }
    let video_frames = Arc::new(video::LatestFrameMailbox::new());
    let external_decode_running = Arc::new(AtomicBool::new(true));
    // Bind a loopback-only H.264 ingest endpoint for a separately installed
    // receiver backend. The selected backend can be configured with this
    // ephemeral address without exposing a media ingest port to the LAN.
    let external_video_ipc = h264_ipc::H264IpcReceiver::bind()?;
    let external_rtp_ipc = rtp_ipc::H264RtpIpcReceiver::bind()?;
    if !start_builtin_receiver && fairplay_provider.is_some() {
        anyhow::bail!("FairPlay provider mode cannot be combined with the external receiver");
    }
    let server = if start_builtin_receiver {
        Some(match fairplay_provider {
            Some(provider) => server::ControlServer::start_with_fairplay_provider(provider)?,
            None => server::ControlServer::start()?,
        })
    } else {
        None
    };
    let advertisement = if start_builtin_receiver {
        Some(discovery::Advertisement::start()?)
    } else {
        None
    };

    let mut runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    PIPELINE_STAGE.store(1, Ordering::Release);
    *runtime = Some(ReceiverRuntime {
        server,
        fairplay_provider_runtime,
        advertisement,
        external_receiver: None,
        external_receiver_launch: None,
        external_receiver_restart_attempts: 0,
        external_receiver_next_restart: None,
        external_receiver_monitor: None,
        _media_foundation: media_foundation.clone(),
        video_frames,
        external_video_ipc,
        external_rtp_ipc,
        external_decode_running: Arc::clone(&external_decode_running),
        external_decode_worker: None,
    });
    drop(runtime);
    let external_decode_worker = media_foundation
        .clone()
        .map(|media_foundation| {
            let worker_running = Arc::clone(&external_decode_running);
            std::thread::Builder::new()
                .name("airplay-external-h264-decode".to_owned())
                .spawn(move || rtp_decode::run(media_foundation, worker_running))
        })
        .transpose()?;
    if let Some(worker) = external_decode_worker {
        if let Ok(mut slot) = receiver_slot().lock() {
            if let Some(runtime) = slot.as_mut() {
                runtime.external_decode_worker = Some(worker);
            }
        }
    }
    if start_builtin_receiver {
        tracing::info!(
            "Built-in AirPlay discovery/control endpoint started; video mirroring requires an authorized FairPlay SAP provider"
        );
    } else {
        tracing::info!(
            "External AirPlay receiver mode started; built-in DNS-SD and RTSP listeners remain disabled"
        );
    }
    Ok(())
}

/// Address for a separately installed receiver to stream H.264 access units.
#[cfg(windows)]
pub fn external_video_ipc_addr() -> anyhow::Result<std::net::SocketAddr> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let runtime = runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("AirPlay receiver is not running"))?;
    Ok(runtime.external_video_ipc.local_addr())
}

/// Loopback UDP address for an external GStreamer/RTP video pipeline.
#[cfg(windows)]
pub fn external_rtp_ipc_addr() -> anyhow::Result<std::net::SocketAddr> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let runtime = runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("AirPlay receiver is not running"))?;
    Ok(runtime.external_rtp_ipc.local_addr())
}

/// Snapshot loopback RTP ingest counters for diagnostics and UI status.
#[cfg(windows)]
/// Snapshot counters from the dedicated external H.264 decode worker.
#[cfg(windows)]
pub fn external_decode_stats() -> ExternalDecodeStats {
    rtp_decode::stats()
}

pub fn external_rtp_stats() -> anyhow::Result<rtp_ipc::H264RtpIpcStats> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let runtime = runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("AirPlay receiver is not running"))?;
    Ok(runtime.external_rtp_ipc.stats())
}

/// Take the next fully reassembled Annex-B H.264 access unit from RTP IPC.
#[cfg(windows)]
pub fn try_take_external_rtp_access_unit() -> anyhow::Result<Option<rtp_ipc::H264RtpAccessUnit>> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let runtime = runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("AirPlay receiver is not running"))?;
    match runtime.external_rtp_ipc.try_recv() {
        Ok(access_unit) => Ok(Some(access_unit)),
        Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!(
            "external H.264 RTP IPC consumer disconnected"
        )),
    }
}

/// Take the next compressed H.264 access unit from the external receiver IPC queue.
#[cfg(windows)]
pub fn try_take_external_h264_access_unit() -> anyhow::Result<Option<h264_ipc::H264AccessUnit>> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let runtime = runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("AirPlay receiver is not running"))?;
    match runtime.external_video_ipc.try_recv() {
        Ok(access_unit) => Ok(Some(access_unit)),
        Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            Err(anyhow::anyhow!("external H.264 IPC consumer disconnected"))
        }
    }
}

/// Clone the resources needed by a newly negotiated mirror media worker.
#[cfg(windows)]
pub(super) fn media_pipeline_context() -> anyhow::Result<(
    Option<Arc<decoder::MediaFoundationRuntime>>,
    Arc<video::LatestFrameMailbox>,
)> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let runtime = runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("AirPlay receiver is not running"))?;
    Ok((
        runtime._media_foundation.clone(),
        Arc::clone(&runtime.video_frames),
    ))
}

/// Publish a decoded BGRA frame for the desktop presentation layer.
#[cfg(windows)]
pub fn publish_video_frame(frame: BgraFrame) -> anyhow::Result<u64> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let runtime = runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("AirPlay receiver is not running"))?;
    runtime
        .video_frames
        .publish(frame)
        .map_err(|error| anyhow::anyhow!(error))
}

/// Take the newest decoded frame for presentation. Older pending frames are
/// replaced by the mailbox, so consumers never build up an unbounded backlog.
#[cfg(windows)]
pub fn take_latest_video_frame() -> anyhow::Result<Option<FrameSnapshot>> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let Some(runtime) = runtime.as_ref() else {
        return Ok(None);
    };
    runtime
        .video_frames
        .take_latest()
        .map_err(|error| anyhow::anyhow!(error))
}

/// Check whether a consumed frame snapshot still belongs to the active stream.
#[cfg(windows)]
pub fn is_video_frame_generation_current(generation: u64) -> anyhow::Result<bool> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let Some(runtime) = runtime.as_ref() else {
        return Ok(false);
    };
    Ok(runtime.video_frames.is_generation_current(generation))
}

/// Check whether a newer decoded frame is waiting for presentation.
///
/// The preview uses this after an asynchronous fallback conversion to avoid
/// publishing an image that was already superseded while conversion ran.
#[cfg(windows)]
pub fn has_pending_video_frame() -> anyhow::Result<bool> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let Some(runtime) = runtime.as_ref() else {
        return Ok(false);
    };
    runtime
        .video_frames
        .has_pending_frame()
        .map_err(|error| anyhow::anyhow!(error))
}

/// Read decoded-frame mailbox counters for preview diagnostics.
#[cfg(windows)]
pub fn video_frame_mailbox_stats() -> anyhow::Result<Option<LatestFrameMailboxStats>> {
    let runtime = receiver_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
    let Some(runtime) = runtime.as_ref() else {
        return Ok(None);
    };
    runtime
        .video_frames
        .stats()
        .map(Some)
        .map_err(|error| anyhow::anyhow!(error))
}

#[cfg(windows)]
pub fn stop() -> anyhow::Result<()> {
    // The desktop application uses iPhoneMirror as its only AirPlay backend.
    stop_iphonemirror()?;
    let _lifecycle = receiver_lifecycle()
        .lock()
        .map_err(|_| anyhow::anyhow!("AirPlay lifecycle lock is poisoned"))?;
    // Signal the desktop preview before detaching the runtime. The UI cannot
    // read the mailbox's own clear counter after receiver_slot becomes empty.
    VIDEO_PREVIEW_CLEAR_EVENTS.fetch_add(1, Ordering::AcqRel);
    // Detach the runtime while holding the global lock, then release the lock
    // before joining network workers. A client may still be finishing a
    // request that needs to inspect the runtime; joining while locked could
    // otherwise deadlock shutdown.
    let runtime = {
        let mut slot = receiver_slot()
            .lock()
            .map_err(|_| anyhow::anyhow!("AirPlay runtime lock is poisoned"))?;
        slot.take()
    };

    PIPELINE_STAGE.store(0, Ordering::Release);
    PIPELINE_FRAME_SEQUENCE.store(0, Ordering::Release);
    let Some(runtime) = runtime else {
        tracing::debug!("AirPlay stop requested while receiver is already stopped");
        return Ok(());
    };

    tracing::info!("AirPlay shutdown: clearing pending video frame");
    let frame_clear_error = runtime.video_frames.clear().err();

    let ReceiverRuntime {
        server,
        fairplay_provider_runtime,
        advertisement,
        external_receiver,
        external_receiver_launch: _,
        external_receiver_restart_attempts: _,
        external_receiver_next_restart: _,
        external_receiver_monitor,
        _media_foundation,
        video_frames: _,
        external_video_ipc: _,
        external_rtp_ipc: _,
        external_decode_running,
        external_decode_worker,
    } = runtime;

    if let Some(monitor) = external_receiver_monitor {
        monitor.store(false, Ordering::Release);
    }
    if let Some(mut external_receiver) = external_receiver {
        if let Err(error) = external_receiver.stop() {
            tracing::warn!(%error, "Could not stop external AirPlay receiver cleanly");
        }
    }

    external_decode_running.store(false, Ordering::Release);
    if let Some(worker) = external_decode_worker {
        if worker.join().is_err() {
            tracing::warn!("External H.264 decode worker panicked during shutdown");
        }
    }

    tracing::info!("AirPlay shutdown: stopping control server and client workers");
    drop(server);
    // The SDK backend must outlive every RTSP worker and provider session.
    drop(fairplay_provider_runtime);
    // Client-session guards may restore the waiting label while workers exit.
    // Publish the stopped state only after every RTSP worker has been joined.
    PIPELINE_STAGE.store(0, Ordering::Release);
    tracing::info!("AirPlay shutdown: control server stopped");

    drop(advertisement);
    tracing::info!("AirPlay shutdown: built-in DNS-SD advertisement stopped");

    drop(_media_foundation);
    tracing::info!("AirPlay shutdown: Media Foundation runtime released");
    tracing::info!("Built-in AirPlay control endpoint stopped");

    if let Some(error) = frame_clear_error {
        return Err(anyhow::anyhow!(
            "could not clear the pending AirPlay video frame during shutdown: {error}"
        ));
    }
    Ok(())
}

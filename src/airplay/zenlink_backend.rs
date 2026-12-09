use anyhow::{Context, anyhow};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

type StartResult = Result<u16, String>;

struct ZenLinkSink {
    hevc: AtomicBool,
    audio: Mutex<Option<SyncSender<Vec<u8>>>>,
}

static AUDIO_QUEUE_DROPS: AtomicU64 = AtomicU64::new(0);

static CONNECTED_DEVICE_NAME: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn connected_device_name_slot() -> &'static Mutex<Option<String>> {
    CONNECTED_DEVICE_NAME.get_or_init(|| Mutex::new(None))
}

pub(super) fn connected_device_name() -> Option<String> {
    connected_device_name_slot().lock().ok().and_then(|name| name.clone())
}


impl zenlink_airplay::Sink for ZenLinkSink {
    fn state(&self, state: zenlink_airplay::State) {
        tracing::info!(?state, "ZenLink AirPlay receiver state changed");
        match state {
            zenlink_airplay::State::Waiting => {
                if let Ok(mut name) = connected_device_name_slot().lock() {
                    *name = None;
                }
                tracing::info!("ZenLink AirPlay state: waiting for iPhone");
                if let Ok(mut audio) = self.audio.lock() {
                    // Dropping the last sender ends the per-session decoder and
                    // WASAPI worker after it has drained the bounded queue.
                    *audio = None;
                }
                let previous = super::zenlink_video_source::set_receiver_state(0);
                super::set_pipeline_stage(1);
                if previous != 0 {
                    with_video_view(|view| view.stop());
                    super::zenlink_video_source::end_session();
                }
            }
            zenlink_airplay::State::Connected(name) => {
                if let Ok(mut connected_name) = connected_device_name_slot().lock() {
                    *connected_name = Some(name.clone());
                }
                tracing::info!(device = %name, "ZenLink AirPlay device connected; starting VideoSource");
                super::zenlink_video_source::set_receiver_state(1);
                super::set_pipeline_stage(2);
                with_video_view(|view| {
                    view.start_source(super::zenlink_video_source::source());
                });
            }
            zenlink_airplay::State::Streaming => {
                tracing::info!("ZenLink AirPlay received its first decrypted video access unit");
                super::zenlink_video_source::set_receiver_state(2);
                super::set_pipeline_stage(10);
            }
        }
    }

    fn config(&self, description: Vec<u8>, hevc: bool, width: u32, height: u32) {
        self.hevc.store(hevc, Ordering::Release);
        super::zenlink_video_source::send_config(description, hevc, width, height);
    }

    fn frame(&self, access_unit: Vec<u8>) {
        super::zenlink_video_source::send_frame(access_unit, self.hevc.load(Ordering::Acquire));
    }

    fn audio(&self, access_unit: Vec<u8>) {
        let Ok(mut slot) = self.audio.lock() else {
            tracing::warn!("AirPlay audio queue lock is poisoned; dropping audio packet");
            return;
        };

        let access_unit = if let Some(sender) = slot.as_ref() {
            match sender.try_send(access_unit) {
                Ok(()) => return,
                Err(TrySendError::Full(_)) => {
                    let dropped = AUDIO_QUEUE_DROPS.fetch_add(1, Ordering::Relaxed) + 1;
                    if dropped == 1 || dropped % 100 == 0 {
                        tracing::warn!(
                            dropped,
                            "AirPlay audio decoder is behind; dropping queued AAC-ELD packet"
                        );
                    }
                    return;
                }
                Err(TrySendError::Disconnected(access_unit)) => {
                    *slot = None;
                    access_unit
                }
            }
        } else {
            access_unit
        };

        // Keep audio processing off ZenLink's Tokio UDP task. The bounded
        // queue caps latency if decoding or the Windows output is delayed.
        let (sender, receiver) = sync_channel(8);
        match thread::Builder::new()
            .name("airplay-audio-worker".into())
            .spawn(move || super::zenlink_audio::play(receiver))
        {
            Ok(_) => {
                if sender.try_send(access_unit).is_ok() {
                    *slot = Some(sender);
                }
            }
            Err(error) => {
                tracing::warn!(%error, "could not start AirPlay audio worker");
            }
        }
    }
}

struct ZenLinkRuntime {
    stop_server: Option<tokio::sync::oneshot::Sender<()>>,
    server_thread: Option<JoinHandle<()>>,
}

static RUNTIME: OnceLock<Mutex<Option<ZenLinkRuntime>>> = OnceLock::new();
static FAIRPLAY_LOADED: AtomicBool = AtomicBool::new(false);
pub(super) type SharedVideoView = Arc<Mutex<Option<zenlink_video::VideoView>>>;
static VIDEO_VIEW: OnceLock<Mutex<Option<SharedVideoView>>> = OnceLock::new();

fn video_view_slot() -> &'static Mutex<Option<SharedVideoView>> {
    VIDEO_VIEW.get_or_init(|| Mutex::new(None))
}

pub(super) fn register_video_view(view: SharedVideoView) {
    if let Ok(mut slot) = video_view_slot().lock() {
        *slot = Some(view);
    }
}

fn with_video_view(f: impl FnOnce(&mut zenlink_video::VideoView)) {
    let shared = video_view_slot().lock().ok().and_then(|slot| slot.clone());
    if let Some(shared) = shared {
        if let Ok(mut slot) = shared.lock() {
            if let Some(view) = slot.as_mut() {
                f(view);
            }
        }
    }
}

struct StartupGuard {
    armed: bool,
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Err(error) = super::stop() {
                tracing::warn!(%error, "could not roll back a failed ZenLink startup");
            }
        }
    }
}

fn runtime_slot() -> &'static Mutex<Option<ZenLinkRuntime>> {
    RUNTIME.get_or_init(|| Mutex::new(None))
}

fn playfair_dll_path() -> anyhow::Result<PathBuf> {
    let beside_exe = std::env::current_exe()?
        .parent()
        .map(|p| p.join("playfair.dll"))
        .ok_or_else(|| anyhow!("executable directory is unavailable"))?;
    if beside_exe.is_file() {
        return Ok(beside_exe);
    }
    Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("vendor/zenlink/ZenshiroDev/resources/windows/native/playfair/playfair.dll"))
}

pub(super) fn start() -> anyhow::Result<()> {
    {
        let slot = runtime_slot()
            .lock()
            .map_err(|_| anyhow!("ZenLink runtime lock is poisoned"))?;
        if slot.is_some() {
            return Ok(());
        }
    }

    // This path no longer initializes the in-tree Media Foundation decoder,
    // RTP mailboxes, or the legacy RTSP/mDNS receiver.
    let mut startup_guard = StartupGuard { armed: true };

    let dll = playfair_dll_path()?;
    zenlink_airplay::fairplay::load(&dll).map_err(|error| {
        anyhow!(
            "could not load ZenLink PlayFair DLL at {}: {error}",
            dll.display()
        )
    })?;
    FAIRPLAY_LOADED.store(true, Ordering::Release);

    let data_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("RustPhoneControl")
        .join("zenlink-airplay");
    std::fs::create_dir_all(&data_dir).context("could not create ZenLink identity directory")?;

    // Surface the exact addresses ZenLink will publish in its native mDNS
    // records. This makes an empty or ambiguous Windows adapter selection
    // visible in the startup log instead of looking like an RTSP failure.
    let lan_ips = zenlink_airplay::mdns::lan_ips();
    if lan_ips.is_empty() {
        anyhow::bail!(
            "ZenLink mDNS found no usable LAN addresses; check that the Wi-Fi adapter is connected"
        );
    }
    tracing::info!(
        ?lan_ips,
        port = zenlink_airplay::server::DEFAULT_PORT,
        "ZenLink native mDNS will advertise AirPlay on these LAN addresses"
    );

    let sink: Arc<dyn zenlink_airplay::Sink> = Arc::new(ZenLinkSink {
        hevc: AtomicBool::new(false),
        audio: Mutex::new(None),
    });
    let config = zenlink_airplay::server::Config {
        name: "Rust Phone Control".to_owned(),
        hevc: zenlink_video::decoder_available(&zenlink_core::api::Codec::Hevc),
        data_dir,
        port: zenlink_airplay::server::DEFAULT_PORT,
        advertise: true,
    };
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel::<StartResult>(1);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_thread = match thread::Builder::new()
        .name("zenlink-airplay-server".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = started_tx.send(Err(error.to_string()));
                    return;
                }
            };
            runtime.block_on(async move {
                let server = match zenlink_airplay::server::Server::start(config, sink).await {
                    Ok(server) => server,
                    Err(error) => {
                        let _ = started_tx.send(Err(error));
                        return;
                    }
                };
                let _ = started_tx.send(Ok(server.port));
                let _ = stop_rx.await;
                server.stop();
            });
        }) {
        Ok(thread) => thread,
        Err(error) => {
            let _ = super::stop();
            return Err(error.into());
        }
    };

    let port = match started_rx.recv() {
        Ok(Ok(port)) => port,
        Ok(Err(error)) => {
            let _ = stop_tx.send(());
            let _ = server_thread.join();
            let _ = super::stop();
            return Err(anyhow!("ZenLink AirPlay server failed to start: {error}"));
        }
        Err(error) => {
            let _ = stop_tx.send(());
            let _ = server_thread.join();
            let _ = super::stop();
            return Err(anyhow!(
                "ZenLink AirPlay server exited before startup completed: {error}"
            ));
        }
    };

    let runtime = ZenLinkRuntime {
        stop_server: Some(stop_tx),
        server_thread: Some(server_thread),
    };
    let mut slot = runtime_slot()
        .lock()
        .map_err(|_| anyhow!("ZenLink runtime lock is poisoned"))?;
    *slot = Some(runtime);
    super::PIPELINE_STAGE.store(1, Ordering::Release);
    super::FAIRPLAY_PROVIDER_CONFIGURED
        .store(FAIRPLAY_LOADED.load(Ordering::Acquire), Ordering::Release);
    super::PIPELINE_FRAME_SEQUENCE.store(0, Ordering::Release);
    startup_guard.armed = false;
    tracing::info!(
        port,
        hevc = config_hevc_enabled(),
        "ZenLink AirPlay receiver started; ZenLink VideoSource owns the decode input"
    );
    Ok(())
}

fn config_hevc_enabled() -> bool {
    zenlink_video::decoder_available(&zenlink_core::api::Codec::Hevc)
}

pub(super) fn is_running() -> bool {
    runtime_slot()
        .lock()
        .map(|slot| slot.is_some())
        .unwrap_or(false)
}

pub(super) fn fairplay_loaded() -> bool {
    FAIRPLAY_LOADED.load(Ordering::Acquire)
}

pub(super) fn stop() -> anyhow::Result<()> {
    let runtime = runtime_slot()
        .lock()
        .map_err(|_| anyhow!("ZenLink runtime lock is poisoned"))?
        .take();
    let Some(mut runtime) = runtime else {
        with_video_view(|view| view.stop());
        super::zenlink_video_source::end_session();
        super::PIPELINE_STAGE.store(0, Ordering::Release);
        FAIRPLAY_LOADED.store(false, Ordering::Release);
        super::FAIRPLAY_PROVIDER_CONFIGURED.store(false, Ordering::Release);
        super::PIPELINE_FRAME_SEQUENCE.store(0, Ordering::Release);
        return Ok(());
    };
    if let Some(stop) = runtime.stop_server.take() {
        let _ = stop.send(());
    }
    if let Some(thread) = runtime.server_thread.take() {
        if thread.join().is_err() {
            tracing::warn!("ZenLink AirPlay server thread panicked during shutdown");
        }
    }
    with_video_view(|view| view.stop());
    super::zenlink_video_source::end_session();
    super::PIPELINE_STAGE.store(0, Ordering::Release);
    FAIRPLAY_LOADED.store(false, Ordering::Release);
    super::FAIRPLAY_PROVIDER_CONFIGURED.store(false, Ordering::Release);
    super::PIPELINE_FRAME_SEQUENCE.store(0, Ordering::Release);
    Ok(())
}

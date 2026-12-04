use anyhow::{Context, anyhow};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

type StartResult = Result<u16, String>;

enum DecodeEvent {
    Configuration {
        description: Vec<u8>,
        hevc: bool,
        width: u32,
        height: u32,
    },
    Frame(Vec<u8>),
    Stop,
}

struct ZenLinkSink {
    tx: SyncSender<DecodeEvent>,
    dropped_frames: AtomicU64,
}

impl zenlink_airplay::Sink for ZenLinkSink {
    fn state(&self, state: zenlink_airplay::State) {
        tracing::info!(?state, "ZenLink AirPlay receiver state changed");
    }

    fn config(&self, description: Vec<u8>, hevc: bool, width: u32, height: u32) {
        if let Err(error) = self.tx.send(DecodeEvent::Configuration {
            description,
            hevc,
            width,
            height,
        }) {
            tracing::error!(%error, "ZenLink video configuration could not reach the decoder worker");
        }
    }

    fn frame(&self, access_unit: Vec<u8>) {
        match self.tx.try_send(DecodeEvent::Frame(access_unit)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                let dropped = self.dropped_frames.fetch_add(1, Ordering::Relaxed) + 1;
                if dropped == 1 || dropped % 120 == 0 {
                    tracing::warn!(
                        dropped,
                        "ZenLink frame queue is full; dropping newest access unit"
                    );
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                tracing::warn!("ZenLink decoder worker has stopped");
            }
        }
    }
}

struct ZenLinkRuntime {
    stop_server: Option<tokio::sync::oneshot::Sender<()>>,
    server_thread: Option<JoinHandle<()>>,
    decoder_tx: SyncSender<DecodeEvent>,
    decoder_thread: Option<JoinHandle<()>>,
    decoder_running: Arc<AtomicBool>,
}

static RUNTIME: OnceLock<Mutex<Option<ZenLinkRuntime>>> = OnceLock::new();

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

    // Initialize the existing Media Foundation runtime and GPUI frame mailbox,
    // but do not start the old in-tree RTSP listener or its mDNS advertisement.
    super::start_inner(None, false, None)?;
    let mut startup_guard = StartupGuard { armed: true };
    let (media_foundation, frames) = super::media_pipeline_context()?;
    let Some(media_foundation) = media_foundation else {
        return Err(anyhow!(
            "Media Foundation is unavailable; ZenLink H.264 mirroring cannot be displayed"
        ));
    };

    let dll = playfair_dll_path()?;
    zenlink_airplay::fairplay::load(&dll).map_err(|error| {
        anyhow!(
            "could not load ZenLink PlayFair DLL at {}: {error}",
            dll.display()
        )
    })?;

    let data_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("RustPhoneControl")
        .join("zenlink-airplay");
    std::fs::create_dir_all(&data_dir).context("could not create ZenLink identity directory")?;

    let decoder_running = Arc::new(AtomicBool::new(true));
    let (decoder_tx, decoder_rx) = mpsc::sync_channel(3);
    let worker_running = Arc::clone(&decoder_running);
    let worker_frames = Arc::clone(&frames);
    let worker_mf = Arc::clone(&media_foundation);
    let decoder_thread = thread::Builder::new()
        .name("zenlink-h264-decoder".into())
        .spawn(move || decode_worker(decoder_rx, worker_mf, worker_frames, worker_running))
        .context("could not start ZenLink H.264 decoder worker")?;

    let sink: Arc<dyn zenlink_airplay::Sink> = Arc::new(ZenLinkSink {
        tx: decoder_tx.clone(),
        dropped_frames: AtomicU64::new(0),
    });
    let config = zenlink_airplay::server::Config {
        name: "Rust Phone Control".to_owned(),
        hevc: false, // The current target PC exposes H.264, but no HEVC decoder.
        data_dir,
        port: zenlink_airplay::server::DEFAULT_PORT,
        advertise: true,
    };
    let (started_tx, started_rx) = mpsc::sync_channel::<StartResult>(1);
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
            decoder_running.store(false, Ordering::Release);
            let _ = decoder_tx.send(DecodeEvent::Stop);
            let _ = decoder_thread.join();
            let _ = super::stop();
            return Err(error.into());
        }
    };

    let port = match started_rx.recv() {
        Ok(Ok(port)) => port,
        Ok(Err(error)) => {
            let _ = stop_tx.send(());
            let _ = server_thread.join();
            decoder_running.store(false, Ordering::Release);
            let _ = decoder_tx.send(DecodeEvent::Stop);
            let _ = decoder_thread.join();
            let _ = super::stop();
            return Err(anyhow!("ZenLink AirPlay server failed to start: {error}"));
        }
        Err(error) => {
            let _ = stop_tx.send(());
            let _ = server_thread.join();
            decoder_running.store(false, Ordering::Release);
            let _ = decoder_tx.send(DecodeEvent::Stop);
            let _ = decoder_thread.join();
            let _ = super::stop();
            return Err(anyhow!(
                "ZenLink AirPlay server exited before startup completed: {error}"
            ));
        }
    };

    let runtime = ZenLinkRuntime {
        stop_server: Some(stop_tx),
        server_thread: Some(server_thread),
        decoder_tx,
        decoder_thread: Some(decoder_thread),
        decoder_running,
    };
    let mut slot = runtime_slot()
        .lock()
        .map_err(|_| anyhow!("ZenLink runtime lock is poisoned"))?;
    *slot = Some(runtime);
    startup_guard.armed = false;
    tracing::info!(
        port,
        "ZenLink legacy AirPlay receiver started; H.264 frames feed Media Foundation and GPUI"
    );
    Ok(())
}

pub(super) fn stop() -> anyhow::Result<()> {
    let runtime = runtime_slot()
        .lock()
        .map_err(|_| anyhow!("ZenLink runtime lock is poisoned"))?
        .take();
    let Some(mut runtime) = runtime else {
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
    runtime.decoder_running.store(false, Ordering::Release);
    let _ = runtime.decoder_tx.send(DecodeEvent::Stop);
    if let Some(thread) = runtime.decoder_thread.take() {
        if thread.join().is_err() {
            tracing::warn!("ZenLink decoder thread panicked during shutdown");
        }
    }
    Ok(())
}

fn decode_worker(
    rx: Receiver<DecodeEvent>,
    media_foundation: Arc<super::decoder::MediaFoundationRuntime>,
    frames: Arc<super::video::LatestFrameMailbox>,
    running: Arc<AtomicBool>,
) {
    use super::decoder::H264FramePipeline;
    use super::video::AvcConfiguration;

    let mut configuration: Option<AvcConfiguration> = None;
    let mut pipeline: Option<H264FramePipeline<'_>> = None;
    while let Ok(event) = rx.recv() {
        match event {
            DecodeEvent::Stop => break,
            DecodeEvent::Configuration {
                description,
                hevc,
                width,
                height,
            } => {
                if hevc {
                    tracing::warn!(
                        width,
                        height,
                        "ZenLink negotiated HEVC, but this PC has no HEVC decoder; refusing to feed HEVC into H.264"
                    );
                    configuration = None;
                    pipeline = None;
                    continue;
                }
                let parsed = match AvcConfiguration::parse(&description) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        tracing::error!(%error, "ZenLink supplied an invalid H.264 avcC configuration");
                        configuration = None;
                        pipeline = None;
                        continue;
                    }
                };
                match H264FramePipeline::from_avc_configuration(
                    &media_foundation,
                    &parsed,
                    Arc::clone(&frames),
                    Arc::clone(&running),
                ) {
                    Ok(next) => {
                        tracing::info!(width, height, "ZenLink H.264 decoder pipeline initialized");
                        configuration = Some(parsed);
                        pipeline = Some(next);
                    }
                    Err(error) => {
                        tracing::error!(%error, "could not initialize Media Foundation for ZenLink H.264 stream");
                        configuration = None;
                        pipeline = None;
                    }
                }
            }
            DecodeEvent::Frame(access_unit) => {
                let (Some(config), Some(decoder)) = (configuration.as_ref(), pipeline.as_mut())
                else {
                    continue;
                };
                let annex_b = match config.access_unit_to_annex_b(&access_unit) {
                    Ok(data) => data,
                    Err(error) => {
                        tracing::warn!(%error, "dropping malformed ZenLink H.264 access unit");
                        continue;
                    }
                };
                if let Err(error) = decoder.submit_access_unit(&annex_b) {
                    tracing::warn!(%error, "Media Foundation rejected a ZenLink H.264 access unit");
                }
            }
        }
    }
    running.store(false, Ordering::Release);
    tracing::info!("ZenLink H.264 decoder worker stopped");
}

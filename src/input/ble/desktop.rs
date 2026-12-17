//! Background worker that owns the Windows BLE HID controller for the desktop UI.
//!
//! Keeping WinRT GATT objects on one dedicated Tokio runtime avoids blocking the GPUI
//! event loop and keeps callback tasks alive while the UI is idle.

use std::{
    collections::VecDeque,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

use super::{BleInputController, controller::MAX_TEXT_CHARACTERS};
use crate::input::{InputEvent, MouseButtons};
use anyhow::{Context, Result};

#[derive(Debug)]
enum Command {
    Start,
    Stop,
    SetBoundDevice(Option<String>),
    ReleaseAll(u64, u64),
    PointerMove(u64),
    AbsolutePointerMove(f64, f64, u64, u64),
    AbsolutePointerClick(f64, f64, u64, u64, SyncSender<std::result::Result<(), String>>),
    Dispatch(InputEvent, u64, u64),
    LeftClick(u64, u64),
    TypeText(String, u64, u64),
}

struct WorkerSenders {
    normal: SyncSender<Command>,
    control: mpsc::Sender<Command>,
    worker: thread::JoinHandle<()>,
}

#[derive(Debug)]
struct PointerMoveBatch {
    id: u64,
    generation: u64,
    worker_epoch: u64,
    dx: i64,
    dy: i64,
}

#[derive(Default)]
struct PointerMoveQueue {
    next_id: u64,
    open_batch: Option<u64>,
    batches: VecDeque<PointerMoveBatch>,
}

static POINTER_MOVES: OnceLock<Mutex<PointerMoveQueue>> = OnceLock::new();

fn pointer_moves() -> &'static Mutex<PointerMoveQueue> {
    POINTER_MOVES.get_or_init(|| Mutex::new(PointerMoveQueue::default()))
}

static COMMANDS: OnceLock<std::sync::Mutex<Option<WorkerSenders>>> = OnceLock::new();
const COMMAND_QUEUE_CAPACITY: usize = 256;
// Bound coalesced motion backlog to roughly 17 signed-7-bit HID reports per axis.
const POINTER_MOVE_BATCH_LIMIT: i64 = 2_048;
static CONNECTION_STATE: AtomicU8 = AtomicU8::new(0);
static CONNECTED_DEVICE_NAME: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static CONNECTED_DEVICE_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static CONNECTED_DEVICE_IDS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
static BOUND_DEVICE_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static SUBSCRIPTION_GENERATION: AtomicU64 = AtomicU64::new(0);
static WORKER_STATE: AtomicU8 = AtomicU8::new(0);
static WORKER_EPOCH: AtomicU64 = AtomicU64::new(0);

static INPUT_NOT_READY_DROPS: AtomicU64 = AtomicU64::new(0);

fn log_input_not_ready(source: &'static str) {
    let count = INPUT_NOT_READY_DROPS.fetch_add(1, Ordering::Relaxed) + 1;
    if count == 1 || count % 120 == 0 {
        tracing::warn!(
            count,
            source,
            worker_state = WORKER_STATE.load(Ordering::Acquire),
            connection_state = CONNECTION_STATE.load(Ordering::Acquire),
            generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire),
            "Dropped preview input because BLE HID subscriptions are not ready"
        );
    }
}

const WORKER_STOPPED: u8 = 0;
const WORKER_STARTING: u8 = 1;
const WORKER_ADVERTISING: u8 = 2;
const WORKER_STOPPING: u8 = 3;
const WORKER_ERROR: u8 = 4;

/// HID input is accepted only after the worker is advertising and the phone has
/// subscribed to every required report. UI pointer events can occur while the
/// preview is visible even when BLE is stopped; those events must be harmless.
fn input_is_ready(worker_state: u8, connection_state: u8) -> bool {
    worker_state == WORKER_ADVERTISING && connection_state == 3
}

/// Return an error instead of silently ignoring input when BLE is not bound and ready.
pub fn ensure_input_ready() -> Result<()> {
    if input_ready() { Ok(()) } else { anyhow::bail!("蓝牙未连接、未完成 HID 订阅或设备未绑定") }
}

/// Queue a relative pointer movement, splitting large deltas into HID-sized reports.
pub fn move_pointer_by(dx: i32, dy: i32) -> Result<()> {
    ensure_input_ready()?;
    let mut remaining_x = dx;
    let mut remaining_y = dy;
    while remaining_x != 0 || remaining_y != 0 {
        let step_x = remaining_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let step_y = remaining_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        dispatch_event(InputEvent::PointerMove { dx: step_x, dy: step_y })?;
        remaining_x -= step_x as i32;
        remaining_y -= step_y as i32;
    }
    Ok(())
}

/// Queue an absolute pointer target using normalized screen coordinates.
pub fn move_pointer_to_normalized(x: f64, y: f64) -> Result<()> {
    ensure_input_ready()?;
    if !x.is_finite() || !y.is_finite() {
        anyhow::bail!("absolute pointer coordinates must be finite");
    }
    let generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire);
    let worker_epoch = WORKER_EPOCH.load(Ordering::Acquire);
    send(Command::AbsolutePointerMove(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), generation, worker_epoch))
}

/// Move to an absolute phone-screen position, wait for the pointer to settle, then click.
pub fn move_pointer_to_normalized_and_click(x: f64, y: f64) -> Result<()> {
    ensure_input_ready()?;
    if !x.is_finite() || !y.is_finite() {
        anyhow::bail!("absolute pointer coordinates must be finite");
    }
    let generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire);
    let worker_epoch = WORKER_EPOCH.load(Ordering::Acquire);
    let (completion_tx, completion_rx) = mpsc::sync_channel(1);
    send(Command::AbsolutePointerClick(
        x.clamp(0.0, 1.0),
        y.clamp(0.0, 1.0),
        generation,
        worker_epoch,
        completion_tx,
    ))?;
    match completion_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(anyhow::anyhow!(error)).context("执行 BLE 定位点击"),
        Err(RecvTimeoutError::Timeout) => Err(anyhow::anyhow!("等待 BLE 点击完成超时（10 秒）")),
        Err(RecvTimeoutError::Disconnected) => Err(anyhow::anyhow!("BLE 工作线程未返回点击执行结果")),
    }
}

fn input_ready() -> bool {
    if !input_is_ready(
        WORKER_STATE.load(Ordering::Acquire),
        CONNECTION_STATE.load(Ordering::Acquire),
    ) {
        return false;
    }
    let active = CONNECTED_DEVICE_ID.get_or_init(|| Mutex::new(None))
        .lock().unwrap_or_else(|p| p.into_inner()).clone();
    let bound = BOUND_DEVICE_ID.get_or_init(|| Mutex::new(None))
        .lock().unwrap_or_else(|p| p.into_inner()).clone();
    active.is_some() && active == bound
}

fn shutdown_worker_state(release_succeeded: bool, stop_succeeded: bool) -> u8 {
    if release_succeeded && stop_succeeded {
        WORKER_STOPPED
    } else {
        WORKER_ERROR
    }
}

fn worker_state_after_recovery(current_state: u8, release_succeeded: bool) -> u8 {
    if release_succeeded {
        current_state
    } else {
        WORKER_ERROR
    }
}

fn reset_worker_observables_after_disconnect() {
    WORKER_EPOCH.fetch_add(1, Ordering::AcqRel);
    CONNECTION_STATE.store(0, Ordering::Release);
    *CONNECTED_DEVICE_ID.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()) = None;
    *CONNECTED_DEVICE_NAME.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()) = None;
    CONNECTED_DEVICE_IDS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap_or_else(|p| p.into_inner()).clear();
    SUBSCRIPTION_GENERATION.store(0, Ordering::Release);
    WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
}

/// Returns the latest BLE worker lifecycle state for the desktop status panel.
pub fn lifecycle_status() -> &'static str {
    match WORKER_STATE.load(Ordering::Acquire) {
        WORKER_STARTING => "蓝牙正在启动",
        WORKER_ADVERTISING => "蓝牙广播中，等待 iPhone HID 订阅",
        WORKER_STOPPING => "蓝牙正在停止",
        WORKER_ERROR => "蓝牙操作失败，请查看日志后重试",
        _ => "蓝牙已停止",
    }
}

fn publish_connection_state(controller: &Option<BleInputController>) {
    let generation = controller
        .as_ref()
        .map(BleInputController::subscription_generation)
        .unwrap_or(0);
    SUBSCRIPTION_GENERATION.store(generation, Ordering::Release);
    let state = controller
        .as_ref()
        .map(BleInputController::connection_state)
        .unwrap_or(crate::input::ble::BleConnectionState::Disconnected);
    let encoded = match state {
        crate::input::ble::BleConnectionState::Disconnected => 0,
        crate::input::ble::BleConnectionState::PartiallySubscribed => 1,
        crate::input::ble::BleConnectionState::Suspended => 2,
        crate::input::ble::BleConnectionState::Ready => 3,
    };
    CONNECTION_STATE.store(encoded, Ordering::Release);
    let device_id = controller.as_ref().and_then(BleInputController::connected_device_id);
    *CONNECTED_DEVICE_ID.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()) = device_id;
    let device_ids = controller.as_ref().map(BleInputController::subscribed_device_ids).unwrap_or_default();
    *CONNECTED_DEVICE_IDS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap_or_else(|p| p.into_inner()) = device_ids;
}

/// Returns the friendly name of the connected BLE host, when available.
pub fn connected_device_id() -> Option<String> {
    CONNECTED_DEVICE_ID.get_or_init(|| Mutex::new(None))
        .lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Returns all distinct Windows device IDs observed in HID report subscriptions.
pub fn connected_device_ids() -> Vec<String> {
    CONNECTED_DEVICE_IDS.get_or_init(|| Mutex::new(Vec::new()))
        .lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Returns the explicitly bound Windows BLE host device ID, if any.
pub fn bound_device_id() -> Option<String> {
    BOUND_DEVICE_ID.get_or_init(|| Mutex::new(None))
        .lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Updates the trusted HID peer. Input remains blocked unless the active peer matches.
pub fn set_bound_device_id(device_id: Option<String>) {
    let previous = bound_device_id();
    if previous != device_id {
        if previous.is_some() { let _ = release_all_inputs(); }
        *BOUND_DEVICE_ID.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()) = device_id.clone();
        if let Err(error) = send(Command::SetBoundDevice(device_id)) {
            tracing::error!(error = %format!("{error:#}"), "Could not apply selected BLE HID target");
            CONNECTION_STATE.store(0, Ordering::Release);
        }
    }
}

/// Returns whether the currently connected HID host is the explicitly bound device.
pub fn active_device_is_bound() -> bool {
    let active = connected_device_id();
    active.is_some() && active == bound_device_id()
}

pub fn connected_device_name() -> Option<String> {
    CONNECTED_DEVICE_NAME
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// Returns the most recently observed HID report subscription generation.
/// The native preview uses this to discard per-connection pointer and wheel state.
pub fn subscription_generation() -> u64 {
    SUBSCRIPTION_GENERATION.load(Ordering::Acquire)
}

/// Returns the most recently observed HID report subscription state without blocking the UI.
pub fn connection_state() -> crate::input::ble::BleConnectionState {
    match CONNECTION_STATE.load(Ordering::Acquire) {
        1 => crate::input::ble::BleConnectionState::PartiallySubscribed,
        2 => crate::input::ble::BleConnectionState::Suspended,
        3 => crate::input::ble::BleConnectionState::Ready,
        _ => crate::input::ble::BleConnectionState::Disconnected,
    }
}

fn command_sender() -> &'static std::sync::Mutex<Option<WorkerSenders>> {
    COMMANDS.get_or_init(|| std::sync::Mutex::new(None))
}

fn join_exited_worker(worker: WorkerSenders) {
    if worker.worker.join().is_err() {
        tracing::error!("BLE controller worker thread panicked");
    }
}

fn spawn_worker() -> Result<WorkerSenders> {
    let (tx, rx) = mpsc::sync_channel(COMMAND_QUEUE_CAPACITY);
    let (control_tx, control_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<std::result::Result<(), String>>(1);
    let worker = thread::Builder::new()
        .name("ble-hid-controller".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let message = error.to_string();
                    let _ = ready_tx.send(Err(message.clone()));
                    tracing::error!("Could not start BLE controller runtime: {message}");
                    return;
                }
            };

            if ready_tx.send(Ok(())).is_err() {
                return;
            }

            let mut controller: Option<BleInputController> = None;
            let mut last_name_lookup = Instant::now();
            publish_connection_state(&controller);
            loop {
                // Control commands use a separate reserved channel and are checked first,
                // so Stop and ReleaseAll are not trapped behind pointer-motion traffic.
                let command = match try_recv_control_first(&control_rx, &rx) {
                    Some(command) => command,
                    None => match rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(command) => command,
                        Err(RecvTimeoutError::Timeout) => {
                            publish_connection_state(&controller);
                            if last_name_lookup.elapsed() >= Duration::from_secs(1) {
                                last_name_lookup = Instant::now();
                                let name = runtime.block_on(async {
                                    match controller.as_ref() {
                                        Some(active) if active.connection_state() != crate::input::ble::BleConnectionState::Disconnected => active.connected_device_name().await,
                                        _ => Ok(None),
                                    }
                                });
                                match name {
                                    Ok(name) => *CONNECTED_DEVICE_NAME.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()) = name,
                                    Err(error) => tracing::debug!(error = %format!("{error:#}"), "Could not resolve connected BLE device name"),
                                }
                            }
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    },
                };
                // Refresh the generation immediately before consuming a queued command.
                // Commands tagged by an earlier HID subscription must never leak into a
                // newly connected phone.
                publish_connection_state(&controller);
                // A queued event can outlive a UI unbind action. Re-check the
                // explicitly bound peer on the worker immediately before dispatch.
                if !matches!(&command, Command::Start | Command::Stop | Command::SetBoundDevice(_) | Command::ReleaseAll(_, _)) && !input_ready() {
                    if let Command::AbsolutePointerClick(_, _, _, _, completion) = &command {
                        let _ = completion.send(Err("蓝牙连接或 HID 订阅已失效，点击未执行".to_owned()));
                    }
                    continue;
                }
                let result: Result<()> = runtime.block_on(async {
                    match command {
                        Command::Start => {
                            if controller.is_some() {
                                WORKER_STATE.store(WORKER_ADVERTISING, Ordering::Release);
                                tracing::info!("BLE HID controller is already running");
                                return Ok(());
                            }
                            WORKER_STATE.store(WORKER_STARTING, Ordering::Release);
                            let started = match BleInputController::start().await {
                                Ok(started) => started,
                                Err(error) => {
                                    WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                                    return Err(error).context("starting BLE HID controller");
                                }
                            };
                            let status = match started.advertising_status() {
                                Ok(status) => status,
                                Err(error) => {
                                    WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                                    return Err(error).context("reading BLE advertising status after start");
                                }
                            };
                            let initial_target = bound_device_id();
                            started.set_target_device_id(initial_target.clone());
                            controller = Some(started);
                            WORKER_STATE.store(WORKER_ADVERTISING, Ordering::Release);
                            tracing::info!(
                                status = %status,
                                "BLE HID controller started; connect from iPhone AssistiveTouch"
                            );
                        }
                        Command::SetBoundDevice(device_id) => {
                            if let Some(running) = controller.as_ref() {
                                running.set_target_device_id(device_id.clone());
                                tracing::info!(target_device_id = ?device_id, "BLE HID target phone selection updated");
                            }
                        }
                        Command::ReleaseAll(expected_generation, expected_worker_epoch) => {
                            if let Some(running) = controller.as_ref() {
                                if input_command_epoch_matches(&Command::ReleaseAll(expected_generation, expected_worker_epoch), WORKER_EPOCH.load(Ordering::Acquire))
                                    && running.subscription_generation() == expected_generation
                                {
                                    running.release_all().await?;
                                } else {
                                    tracing::debug!(expected_generation, actual_generation = running.subscription_generation(), expected_worker_epoch, actual_worker_epoch = WORKER_EPOCH.load(Ordering::Acquire), "Discarded stale BLE release command");
                                }
                            }
                        }
                        Command::Stop => {
                            *CONNECTED_DEVICE_NAME.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()) = None;
                            *CONNECTED_DEVICE_ID.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|p| p.into_inner()) = None;
                            CONNECTED_DEVICE_IDS.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap_or_else(|p| p.into_inner()).clear();
                            WORKER_STATE.store(WORKER_STOPPING, Ordering::Release);
                            if let Some(running) = controller.take() {
                                let release_result = running
                                    .release_all()
                                    .await
                                    .context("releasing BLE inputs before stop");
                                let stop_result =
                                    running.stop().context("stopping BLE HID advertising");

                                match (release_result, stop_result) {
                                    (Ok(()), Ok(())) => {
                                        tracing::info!("BLE HID advertising stopped");
                                        WORKER_STATE.store(WORKER_STOPPED, Ordering::Release);
                                    }
                                    (Err(release_error), Ok(())) => {
                                        // Advertising stopped, but a failed release means
                                        // held HID state could not be confirmed cleared.
                                        WORKER_STATE.store(
                                            shutdown_worker_state(false, true),
                                            Ordering::Release,
                                        );
                                        return Err(release_error);
                                    }
                                    (Ok(()), Err(stop_error)) => {
                                        WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                                        return Err(stop_error);
                                    }
                                    (Err(release_error), Err(stop_error)) => {
                                        WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                                        return Err(anyhow::anyhow!(
                                            "{release_error:#}; BLE stop also failed: {stop_error:#}"
                                        ));
                                    }
                                }
                            } else {
                                WORKER_STATE.store(WORKER_STOPPED, Ordering::Release);
                            }

                            // Stop is prioritized over normal input. Drop anything that
                            // accumulated behind it so a rapid restart cannot replay old input.
                            let discarded = discard_pending_commands(&rx);
                            clear_pointer_moves();
                            if discarded > 0 {
                                tracing::debug!(
                                    discarded,
                                    "Discarded queued BLE input commands after stop"
                                );
                            }
                        }
                        Command::PointerMove(batch_id) => {
                            if let Some(batch) = take_pointer_move(batch_id) {
                                let running = active(&controller)?;
                                if batch.worker_epoch == WORKER_EPOCH.load(Ordering::Acquire)
                                    && running.subscription_generation() == batch.generation
                                {
                                    let (mut dx, mut dy) = (batch.dx, batch.dy);
                                    while dx != 0 || dy != 0 {
                                        let step_x = dx.clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                                        let step_y = dy.clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                                        running.dispatch(InputEvent::PointerMove { dx: step_x, dy: step_y }).await?;
                                        dx -= step_x as i64;
                                        dy -= step_y as i64;
                                    }
                                } else {
                                    tracing::debug!(
                                        expected_generation = batch.generation,
                                        actual_generation = running.subscription_generation(),
                                        expected_worker_epoch = batch.worker_epoch,
                                        actual_worker_epoch = WORKER_EPOCH.load(Ordering::Acquire),
                                        "Discarded stale coalesced BLE pointer movement"
                                    );
                                }
                            }
                        }
                        Command::AbsolutePointerMove(x, y, expected_generation, expected_worker_epoch) => {
                            let running = active(&controller)?;
                            if input_command_epoch_matches(
                                &Command::AbsolutePointerMove(x, y, expected_generation, expected_worker_epoch),
                                WORKER_EPOCH.load(Ordering::Acquire),
                            ) && running.subscription_generation() == expected_generation {
                                let started_at = Instant::now();
                                running.move_mouse_absolute(x, y).await?;
                                tracing::info!(
                                    target_x = x,
                                    target_y = y,
                                    generation = expected_generation,
                                    elapsed_ms = started_at.elapsed().as_millis() as u64,
                                    "BLE absolute pointer command delivered"
                                );
                            } else {
                                tracing::warn!(
                                    expected_generation,
                                    actual_generation = running.subscription_generation(),
                                    expected_worker_epoch,
                                    actual_worker_epoch = WORKER_EPOCH.load(Ordering::Acquire),
                                    "Discarded stale absolute BLE pointer command"
                                );
                            }
                        }
                        Command::AbsolutePointerClick(x, y, expected_generation, expected_worker_epoch, completion) => {
                            let click_result: Result<()> = async {
                                let running = active(&controller)?;
                                if !input_command_epoch_matches(
                                    &Command::AbsolutePointerClick(
                                        x,
                                        y,
                                        expected_generation,
                                        expected_worker_epoch,
                                        completion.clone(),
                                    ),
                                    WORKER_EPOCH.load(Ordering::Acquire),
                                ) || running.subscription_generation() != expected_generation {
                                    anyhow::bail!("BLE browse click discarded because worker or subscription generation changed");
                                }
                                let move_started_at = Instant::now();
                                running.move_mouse_absolute(x, y).await?;
                                tracing::info!(
                                    target_x = x,
                                    target_y = y,
                                    generation = expected_generation,
                                    elapsed_ms = move_started_at.elapsed().as_millis() as u64,
                                    "BLE browse click pointer position delivered"
                                );
                                // Keep the pointer stable before pressing, then await the
                                // complete press-and-release GATT sequence before reporting success.
                                thread::sleep(Duration::from_millis(250));
                                if expected_worker_epoch != WORKER_EPOCH.load(Ordering::Acquire)
                                    || running.subscription_generation() != expected_generation
                                {
                                    anyhow::bail!("BLE click cancelled because the task or HID subscription changed");
                                }
                                running.click_for_generation(MouseButtons::LEFT, expected_generation).await?;
                                tracing::info!(
                                    target_x = x,
                                    target_y = y,
                                    generation = expected_generation,
                                    "BLE browse click press and release completed"
                                );
                                Ok(())
                            }.await;
                            let completion_result = click_result
                                .as_ref()
                                .map(|_| ())
                                .map_err(|error| format!("{error:#}"));
                            let _ = completion.send(completion_result);
                            click_result?;
                        }
                        Command::Dispatch(event, expected_generation, expected_worker_epoch) => {
                            let running = active(&controller)?;
                            if input_command_epoch_matches(&Command::Dispatch(event.clone(), expected_generation, expected_worker_epoch), WORKER_EPOCH.load(Ordering::Acquire))
                                && running.subscription_generation() == expected_generation
                            {
                                running
                                    .dispatch_for_generation(event, expected_generation)
                                    .await?;
                            } else {
                                tracing::debug!(expected_generation, actual_generation = running.subscription_generation(), expected_worker_epoch, actual_worker_epoch = WORKER_EPOCH.load(Ordering::Acquire), "Discarded stale BLE input command");
                            }
                        }
                        Command::LeftClick(expected_generation, expected_worker_epoch) => {
                            let running = active(&controller)?;
                            if input_command_epoch_matches(&Command::LeftClick(expected_generation, expected_worker_epoch), WORKER_EPOCH.load(Ordering::Acquire))
                                && running.subscription_generation() == expected_generation
                            {
                                running
                                    .click_for_generation(
                                        MouseButtons::LEFT,
                                        expected_generation,
                                    )
                                    .await?;
                            } else {
                                tracing::debug!(expected_generation, actual_generation = running.subscription_generation(), expected_worker_epoch, actual_worker_epoch = WORKER_EPOCH.load(Ordering::Acquire), "Discarded stale BLE click command");
                            }
                        }
                        Command::TypeText(value, expected_generation, expected_worker_epoch) => {
                            let running = active(&controller)?;
                            if input_command_epoch_matches(&Command::TypeText(value.clone(), expected_generation, expected_worker_epoch), WORKER_EPOCH.load(Ordering::Acquire))
                                && running.subscription_generation() == expected_generation
                            {
                                running.type_text_for_generation(&value, expected_generation).await?;
                            } else {
                                tracing::debug!(expected_generation, actual_generation = running.subscription_generation(), expected_worker_epoch, actual_worker_epoch = WORKER_EPOCH.load(Ordering::Acquire), "Discarded stale BLE text command");
                            }
                        }
                    }
                    Ok(())
                });

                publish_connection_state(&controller);
                if let Err(error) = result {
                    tracing::error!(error = %format!("{error:#}"), "BLE desktop command failed");
                    if let Some(active) = controller.as_ref() {
                        let release_succeeded =
                            match runtime.block_on(active.dispatch(InputEvent::ReleaseAll)) {
                                Ok(()) => true,
                                Err(release_error) => {
                                    tracing::error!(
                                        error = %format!("{release_error:#}"),
                                        "Could not release BLE inputs after command failure"
                                    );
                                    false
                                }
                            };
                        WORKER_STATE.store(
                            worker_state_after_recovery(
                                WORKER_STATE.load(Ordering::Acquire),
                                release_succeeded,
                            ),
                            Ordering::Release,
                        );
                    }
                }
            }

            let (release_succeeded, stop_succeeded) = if let Some(running) = controller {
                let release_succeeded = match runtime.block_on(running.release_all()) {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!(
                            error = %format!("{error:#}"),
                            "Could not release BLE inputs while shutting down worker"
                        );
                        false
                    }
                };
                let stop_succeeded = match running.stop() {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!(
                            error = %format!("{error:#}"),
                            "Could not stop BLE advertising while shutting down worker"
                        );
                        false
                    }
                };
                (release_succeeded, stop_succeeded)
            } else {
                (true, true)
            };
            publish_connection_state(&None);
            WORKER_STATE.store(
                shutdown_worker_state(release_succeeded, stop_succeeded),
                Ordering::Release,
            );
        })
        .context("starting BLE controller worker thread")?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(WorkerSenders {
            normal: tx,
            control: control_tx,
            worker,
        }),
        Ok(Err(error)) => {
            let _ = worker.join();
            Err(anyhow::anyhow!(
                "BLE controller worker could not initialize its Tokio runtime: {error}"
            ))
        }
        Err(error) => {
            let _ = worker.join();
            Err(error).context("BLE controller worker exited before initialization")
        }
    }
}

fn take_pointer_move(batch_id: u64) -> Option<PointerMoveBatch> {
    let mut queue = pointer_moves()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = queue
        .batches
        .iter()
        .position(|batch| batch.id == batch_id)?;
    let batch = queue.batches.remove(index);
    if queue.open_batch == Some(batch_id) {
        queue.open_batch = None;
    }
    batch
}

fn clear_pointer_move_queue(queue: &mut PointerMoveQueue) {
    queue.open_batch = None;
    queue.batches.clear();
}

fn retain_pointer_moves_for_worker_epoch(queue: &mut PointerMoveQueue, worker_epoch: u64) {
    queue
        .batches
        .retain(|batch| batch.worker_epoch == worker_epoch);
    if queue.open_batch.is_some_and(|open_id| {
        !queue
            .batches
            .iter()
            .any(|batch| batch.id == open_id && batch.worker_epoch == worker_epoch)
    }) {
        queue.open_batch = None;
    }
}

fn clear_pointer_moves() {
    let mut queue = pointer_moves()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_pointer_move_queue(&mut queue);
}

fn try_recv_control_first(
    control: &mpsc::Receiver<Command>,
    normal: &mpsc::Receiver<Command>,
) -> Option<Command> {
    match control.try_recv() {
        Ok(command) => Some(command),
        Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => normal.try_recv().ok(),
    }
}

fn discard_pending_commands(receiver: &mpsc::Receiver<Command>) -> usize {
    let mut discarded = 0;
    while receiver.try_recv().is_ok() {
        discarded += 1;
    }
    discarded
}

fn accumulate_pointer_move(batch: &mut PointerMoveBatch, dx: i16, dy: i16) {
    batch.dx = batch
        .dx
        .saturating_add(dx as i64)
        .clamp(-POINTER_MOVE_BATCH_LIMIT, POINTER_MOVE_BATCH_LIMIT);
    batch.dy = batch
        .dy
        .saturating_add(dy as i64)
        .clamp(-POINTER_MOVE_BATCH_LIMIT, POINTER_MOVE_BATCH_LIMIT);
}

fn queue_pointer_move(dx: i16, dy: i16) -> Result<()> {
    if !input_ready() {
        log_input_not_ready("pointer_move");
        return Ok(());
    }
    let mut queue = pointer_moves()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Read readiness and epoch while holding the queue lock. This prevents
    // a caller from publishing a batch using an epoch sampled before a restart.
    if !input_ready() {
        log_input_not_ready("pointer_move_locked");
        return Ok(());
    }
    let generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire);
    let worker_epoch = WORKER_EPOCH.load(Ordering::Acquire);

    // A worker restart invalidates queued batch IDs even if the new phone
    // subscription later reuses the same generation number.
    retain_pointer_moves_for_worker_epoch(&mut queue, worker_epoch);

    if let Some(open_id) = queue.open_batch
        && let Some(batch) = queue.batches.iter_mut().find(|batch| batch.id == open_id)
        && batch.generation == generation
        && batch.worker_epoch == worker_epoch
    {
        accumulate_pointer_move(batch, dx, dy);
        return Ok(());
    }

    queue.next_id = queue.next_id.wrapping_add(1).max(1);
    let id = queue.next_id;
    queue.batches.push_back(PointerMoveBatch {
        id,
        generation,
        worker_epoch,
        dx: dx as i64,
        dy: dy as i64,
    });
    queue.open_batch = Some(id);

    if let Err(error) = send(Command::PointerMove(id)) {
        // A disconnected worker invalidates every queued batch, not just this one.
        // Clear while the queue guard is already held (send() must not relock it).
        clear_pointer_move_queue(&mut queue);
        return Err(error);
    }
    Ok(())
}

fn active(controller: &Option<BleInputController>) -> Result<&BleInputController> {
    controller
        .as_ref()
        .context("BLE is not started; click Connect first")
}

fn send_to_worker(
    sender: &WorkerSenders,
    command: Command,
) -> std::result::Result<(), TrySendError<Command>> {
    if is_control_command(&command) {
        sender
            .control
            .send(command)
            .map_err(|error| TrySendError::Disconnected(error.0))
    } else {
        sender.normal.try_send(command)
    }
}

fn worker_epoch_matches(expected: u64, actual: u64) -> bool {
    expected == actual
}

fn input_command_epoch_matches(command: &Command, actual_epoch: u64) -> bool {
    match command {
        Command::ReleaseAll(_, expected_epoch)
        | Command::Dispatch(_, _, expected_epoch)
        | Command::LeftClick(_, expected_epoch)
        | Command::TypeText(_, _, expected_epoch) => {
            worker_epoch_matches(*expected_epoch, actual_epoch)
        }
        Command::AbsolutePointerMove(_, _, _, expected_epoch)
        | Command::AbsolutePointerClick(_, _, _, expected_epoch, _) => {
            worker_epoch_matches(*expected_epoch, actual_epoch)
        }
        Command::PointerMove(_) => false,
        Command::Start | Command::Stop | Command::SetBoundDevice(_) => true,
    }
}

fn is_control_command(command: &Command) -> bool {
    // ReleaseAll must bypass queued input so teardown cannot sit behind stale motion.
    matches!(command, Command::Start | Command::Stop | Command::SetBoundDevice(_) | Command::ReleaseAll(_, _))
}

fn command_survives_worker_restart(command: &Command) -> bool {
    // Input commands carry a subscription generation local to their service instance.
    // Replaying one into a replacement worker could accidentally match a new instance's
    // generation (an ABA collision), so only lifecycle intent may cross worker restart.
    matches!(command, Command::Start | Command::Stop | Command::SetBoundDevice(_))
}

fn send(command: Command) -> Result<()> {
    let mut slot = command_sender()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        match spawn_worker() {
            Ok(sender) => *slot = Some(sender),
            Err(error) => {
                CONNECTION_STATE.store(0, Ordering::Release);
                WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                return Err(error).context("initializing BLE controller worker");
            }
        }
    }

    // A panicked worker may leave both channel senders alive in this slot's owner
    // until the next UI command. Detect that case without waiting for a send failure.
    let worker_finished = slot
        .as_ref()
        .is_some_and(|sender| sender.worker.is_finished());
    if worker_finished {
        reset_worker_observables_after_disconnect();
        if let Some(previous) = slot.take() {
            join_exited_worker(previous);
        }
        let replacement = match spawn_worker() {
            Ok(replacement) => replacement,
            Err(error) => {
                WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                return Err(error).context("restarting exited BLE controller worker");
            }
        };
        let should_requeue = command_survives_worker_restart(&command);
        if should_requeue {
            if let Err(error) = send_to_worker(&replacement, command) {
                WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                return Err(anyhow::anyhow!(
                    "replacement BLE controller worker could not accept the lifecycle command: {error}"
                ));
            }
        } else {
            tracing::warn!(
                "Discarded BLE input command because its worker exited; reconnect before sending more input"
            );
        }
        *slot = Some(replacement);
        return if should_requeue {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "BLE worker exited and restarted; discarded input from the previous worker"
            ))
        };
    }

    let sender = slot.as_ref().expect("worker sender initialized");
    match send_to_worker(sender, command) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(_command)) => Err(anyhow::anyhow!(
            "BLE command queue is full ({COMMAND_QUEUE_CAPACITY}); retry after pending input is processed"
        )),
        Err(TrySendError::Disconnected(command)) => {
            // The old worker can no longer publish authoritative subscription state.
            // Reset every UI-visible connection field before a replacement is exposed.
            reset_worker_observables_after_disconnect();
            // A disconnected receiver can be observed while its thread is still
            // unwinding. Join it before creating the replacement so two workers
            // never overlap during teardown.
            if let Some(previous) = slot.take() {
                join_exited_worker(previous);
            }
            let replacement = match spawn_worker() {
                Ok(replacement) => replacement,
                Err(spawn_error) => {
                    WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                    return Err(spawn_error).context("restarting failed BLE controller worker");
                }
            };

            let should_requeue = command_survives_worker_restart(&command);
            if should_requeue {
                if let Err(send_error) = send_to_worker(&replacement, command) {
                    WORKER_STATE.store(WORKER_ERROR, Ordering::Release);
                    return Err(anyhow::anyhow!(
                        "replacement BLE controller worker could not accept the lifecycle command: {send_error}"
                    ));
                }
            } else {
                tracing::warn!(
                    "Discarded BLE input command because its originating worker stopped; reconnect before sending more input"
                );
            }

            *slot = Some(replacement);
            if should_requeue {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "BLE worker restarted; discarded input command from the previous service instance"
                ))
            }
        }
    }
}

/// Start Windows BLE HID advertising. Connect the iPhone from AssistiveTouch.
pub fn start() -> Result<()> {
    send(Command::Start).context("queue BLE start")
}

/// Stop advertising and release any held inputs.
pub fn stop() -> Result<()> {
    clear_pointer_moves();
    send(Command::Stop).context("queue BLE stop")
}

/// Move the relative pointer by the requested number of HID units.
pub fn move_mouse(dx: i32, dy: i32) -> Result<()> {
    let mut remaining_x = dx;
    let mut remaining_y = dy;
    while remaining_x != 0 || remaining_y != 0 {
        let step_x = remaining_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let step_y = remaining_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        dispatch_event(InputEvent::PointerMove {
            dx: step_x,
            dy: step_y,
        })?;
        remaining_x -= step_x as i32;
        remaining_y -= step_y as i32;
    }
    Ok(())
}

/// Queue one platform-independent HID input event for the active BLE controller.
pub fn dispatch_event(event: InputEvent) -> Result<()> {
    // ReleaseAll remains allowed during teardown; ordinary input is ignored until
    // the iPhone has completed the HID report subscription handshake.
    let event = match event {
        InputEvent::PointerMove { dx, dy } => return queue_pointer_move(dx, dy),
        other => other,
    };

    if matches!(&event, InputEvent::ReleaseAll) {
        clear_pointer_moves();
        let generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire);
        let worker_epoch = WORKER_EPOCH.load(Ordering::Acquire);
        return send(Command::ReleaseAll(generation, worker_epoch));
    }

    if !input_ready() {
        log_input_not_ready("dispatch_event");
        return Ok(());
    }

    let mut queue = pointer_moves()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    queue.open_batch = None;
    let generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire);
    let worker_epoch = WORKER_EPOCH.load(Ordering::Acquire);
    send(Command::Dispatch(event, generation, worker_epoch))
}

/// Press or release the requested keyboard modifier keys.
pub fn set_key_modifiers(modifiers: crate::input::KeyModifiers) -> Result<()> {
    dispatch_event(InputEvent::KeyModifiers(modifiers))
}

/// Tap one USB HID keyboard usage, preserving currently held modifiers.
pub fn tap_key_usage(usage: u8) -> Result<()> {
    dispatch_event(InputEvent::KeyUsage(usage))
}

/// Release every held mouse button and keyboard key without invalidating queued input.
pub fn release_all_inputs() -> Result<()> {
    dispatch_event(InputEvent::ReleaseAll)
}

/// Invalidate every input command queued by the previous automation run, then release
/// all held HID state on the worker's priority control lane. BLE stays connected.
pub fn invalidate_pending_inputs_and_release_all() -> Result<()> {
    let new_epoch = WORKER_EPOCH.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    clear_pointer_moves();
    let generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire);
    tracing::info!(
        input_epoch = new_epoch,
        generation,
        "Invalidated queued HID input and requested ReleaseAll"
    );
    send(Command::ReleaseAll(generation, new_epoch))
        .context("queue HID release after invalidating pending input")
}

/// Send a left mouse click.
pub fn left_click() -> Result<()> {
    // Never report a click as successful when the phone is disconnected or
    // the active HID device is not the one explicitly bound by the user.
    ensure_input_ready()?;
    let mut queue = pointer_moves()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    queue.open_batch = None;
    let generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire);
    let worker_epoch = WORKER_EPOCH.load(Ordering::Acquire);
    send(Command::LeftClick(generation, worker_epoch))
}

/// Drag the phone pointer while holding the left mouse button, then always release it.
/// Positive dy moves the pointer downward on the phone screen.
pub fn drag_pointer_by(dx: i32, dy: i32) -> Result<()> {
    ensure_input_ready()?;
    dispatch_event(InputEvent::PointerButtons(MouseButtons::LEFT))?;
    let movement = move_pointer_by(dx, dy);
    let release = dispatch_event(InputEvent::PointerButtons(MouseButtons::NONE));
    match (movement, release) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error.context("鼠标拖动失败，已释放左键")),
        (Ok(()), Err(error)) => Err(error.context("鼠标拖动完成，但释放左键失败")),
        (Err(move_error), Err(release_error)) => Err(anyhow::anyhow!(
            "鼠标拖动失败：{move_error:#}；释放左键也失败：{release_error:#}"
        )),
    }
}

/// Scroll vertically. Positive values scroll down; negative values scroll up.
pub fn scroll(amount: i32) -> Result<()> {
    let mut remaining = amount;
    while remaining != 0 {
        let step = remaining.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        dispatch_event(InputEvent::Scroll {
            horizontal: 0,
            vertical: step,
        })?;
        remaining -= step as i32;
    }
    Ok(())
}

/// Scroll horizontally. Positive values pan right; negative values pan left.
pub fn scroll_horizontal(amount: i32) -> Result<()> {
    let mut remaining = amount;
    while remaining != 0 {
        let step = remaining.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        dispatch_event(InputEvent::Scroll {
            horizontal: step,
            vertical: 0,
        })?;
        remaining -= step as i32;
    }
    Ok(())
}

/// Type basic ASCII text on the connected HID host.
////
//// The complete payload is validated by the controller before the first key is sent.
//// Keep the queue bounded so an accidental huge paste cannot monopolize the worker.
pub fn type_text(text: impl Into<String>) -> Result<()> {
    if !input_ready() {
        return Ok(());
    }
    let text = text.into();
    if text.chars().count() > MAX_TEXT_CHARACTERS {
        anyhow::bail!("BLE text input is limited to {MAX_TEXT_CHARACTERS} characters per command");
    }
    let mut queue = pointer_moves()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    queue.open_batch = None;
    let generation = SUBSCRIPTION_GENERATION.load(Ordering::Acquire);
    let worker_epoch = WORKER_EPOCH.load(Ordering::Acquire);
    send(Command::TypeText(text, generation, worker_epoch))
}

/// Type a short basic ASCII sample string.
pub fn type_sample() -> Result<()> {
    type_text("BLE OK")
}

#[cfg(test)]
mod tests {
    use super::{Command, InputEvent, PointerMoveBatch, PointerMoveQueue};

    #[test]
    fn worker_shutdown_reports_error_when_release_or_stop_fails() {
        assert_eq!(
            super::shutdown_worker_state(true, true),
            super::WORKER_STOPPED
        );
        assert_eq!(
            super::shutdown_worker_state(false, true),
            super::WORKER_ERROR
        );
        assert_eq!(
            super::shutdown_worker_state(true, false),
            super::WORKER_ERROR
        );
        assert_eq!(
            super::shutdown_worker_state(false, false),
            super::WORKER_ERROR
        );
    }

    #[test]
    fn failed_input_recovery_marks_worker_error_and_blocks_more_input() {
        assert_eq!(
            super::worker_state_after_recovery(super::WORKER_ADVERTISING, true),
            super::WORKER_ADVERTISING
        );
        let state = super::worker_state_after_recovery(super::WORKER_ADVERTISING, false);
        assert_eq!(state, super::WORKER_ERROR);
        assert!(!super::input_is_ready(state, 3));
    }

    #[test]
    fn worker_disconnect_resets_connection_observables() {
        super::CONNECTION_STATE.store(3, super::Ordering::Release);
        super::SUBSCRIPTION_GENERATION.store(42, super::Ordering::Release);
        super::WORKER_STATE.store(super::WORKER_ADVERTISING, super::Ordering::Release);

        super::reset_worker_observables_after_disconnect();

        assert_eq!(
            super::connection_state(),
            crate::input::ble::BleConnectionState::Disconnected
        );
        assert_eq!(super::subscription_generation(), 0);
        assert_eq!(super::lifecycle_status(), "蓝牙操作失败，请查看日志后重试");
    }

    #[test]
    fn lifecycle_and_release_commands_use_unbounded_control_lane() {
        assert!(super::is_control_command(&Command::Start));
        assert!(super::is_control_command(&Command::Stop));
        assert!(super::is_control_command(&Command::ReleaseAll(7, 0)));
        assert!(!super::is_control_command(&Command::PointerMove(1)));
    }

    #[test]
    fn queued_input_from_previous_worker_epoch_is_rejected() {
        let current_epoch = 8;
        for command in [
            Command::ReleaseAll(3, current_epoch),
            Command::Dispatch(
                InputEvent::Scroll {
                    horizontal: 0,
                    vertical: 1,
                },
                3,
                current_epoch,
            ),
            Command::LeftClick(3, current_epoch),
            Command::TypeText("fresh".into(), 3, current_epoch),
        ] {
            assert!(super::input_command_epoch_matches(&command, current_epoch));
        }
        for command in [
            Command::ReleaseAll(3, 7),
            Command::Dispatch(
                InputEvent::Scroll {
                    horizontal: 0,
                    vertical: 1,
                },
                3,
                7,
            ),
            Command::LeftClick(3, 7),
            Command::TypeText("stale".into(), 3, 7),
        ] {
            assert!(!super::input_command_epoch_matches(&command, current_epoch));
        }
        assert!(!super::input_command_epoch_matches(
            &Command::PointerMove(1),
            current_epoch
        ));
        assert!(super::input_command_epoch_matches(
            &Command::Start,
            current_epoch
        ));
        assert!(super::input_command_epoch_matches(
            &Command::Stop,
            current_epoch
        ));
    }

    #[test]
    fn only_lifecycle_commands_survive_worker_restart() {
        assert!(super::command_survives_worker_restart(&Command::Start));
        assert!(super::command_survives_worker_restart(&Command::Stop));
        assert!(!super::command_survives_worker_restart(
            &Command::ReleaseAll(3, 0)
        ));
        assert!(!super::command_survives_worker_restart(
            &Command::PointerMove(1)
        ));
        assert!(!super::command_survives_worker_restart(
            &Command::LeftClick(3, 0)
        ));
        assert!(!super::command_survives_worker_restart(&Command::TypeText(
            "stale".into(),
            3,
            0,
        )));
        assert!(!super::command_survives_worker_restart(&Command::Dispatch(
            InputEvent::ReleaseAll,
            3,
            0,
        )));
    }

    #[test]
    fn input_is_ignored_until_worker_and_phone_hid_are_ready() {
        assert!(!super::input_is_ready(super::WORKER_STOPPED, 0));
        assert!(!super::input_is_ready(super::WORKER_ADVERTISING, 0));
        assert!(!super::input_is_ready(super::WORKER_ADVERTISING, 1));
        assert!(!super::input_is_ready(super::WORKER_ADVERTISING, 2));
        assert!(super::input_is_ready(super::WORKER_ADVERTISING, 3));
        assert!(!super::input_is_ready(super::WORKER_ERROR, 3));
    }

    #[test]
    fn worker_selects_control_commands_before_waiting_normal_input() {
        let (control_tx, control_rx) = std::sync::mpsc::channel();
        let (normal_tx, normal_rx) = std::sync::mpsc::channel();
        normal_tx.send(Command::PointerMove(1)).unwrap();
        control_tx.send(Command::Stop).unwrap();
        control_tx.send(Command::Start).unwrap();

        assert!(matches!(
            super::try_recv_control_first(&control_rx, &normal_rx),
            Some(Command::Stop)
        ));
        assert!(matches!(
            super::try_recv_control_first(&control_rx, &normal_rx),
            Some(Command::Start)
        ));
        assert!(matches!(
            super::try_recv_control_first(&control_rx, &normal_rx),
            Some(Command::PointerMove(1))
        ));
    }

    #[test]
    fn stopping_does_not_consume_a_queued_restart_command() {
        let (control_tx, control_rx) = std::sync::mpsc::channel();
        let (normal_tx, normal_rx) = std::sync::mpsc::channel();
        control_tx.send(Command::Stop).unwrap();
        control_tx.send(Command::Start).unwrap();
        normal_tx.send(Command::PointerMove(9)).unwrap();

        assert!(matches!(
            super::try_recv_control_first(&control_rx, &normal_rx),
            Some(Command::Stop)
        ));
        assert_eq!(super::discard_pending_commands(&normal_rx), 1);
        assert!(matches!(
            super::try_recv_control_first(&control_rx, &normal_rx),
            Some(Command::Start)
        ));
    }

    #[test]
    fn stopping_discards_commands_waiting_in_the_normal_queue() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        sender.send(Command::Start).unwrap();
        sender.send(Command::Stop).unwrap();

        assert_eq!(super::discard_pending_commands(&receiver), 2);
        assert!(matches!(
            receiver.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn pointer_move_batches_from_previous_worker_epoch_are_discarded() {
        let mut queue = PointerMoveQueue {
            next_id: 2,
            open_batch: Some(2),
            batches: std::collections::VecDeque::from([
                PointerMoveBatch {
                    id: 1,
                    generation: 9,
                    worker_epoch: 4,
                    dx: 100,
                    dy: 100,
                },
                PointerMoveBatch {
                    id: 2,
                    generation: 9,
                    worker_epoch: 5,
                    dx: 3,
                    dy: 4,
                },
            ]),
        };
        super::retain_pointer_moves_for_worker_epoch(&mut queue, 5);
        assert_eq!(queue.batches.len(), 1);
        assert_eq!(queue.batches[0].id, 2);
        assert_eq!(queue.open_batch, Some(2));
    }

    #[test]
    fn adjacent_pointer_moves_coalesce_with_bounded_accumulation() {
        let mut queue = PointerMoveQueue {
            next_id: 1,
            open_batch: Some(1),
            batches: std::collections::VecDeque::from([PointerMoveBatch {
                id: 1,
                generation: 7,
                worker_epoch: 0,
                dx: i16::MAX as i64,
                dy: -4,
            }]),
        };
        let batch = queue
            .batches
            .iter_mut()
            .find(|batch| batch.id == 1)
            .unwrap();
        super::accumulate_pointer_move(batch, 12, 9);
        assert_eq!(queue.batches[0].dx, 2_048);
        assert_eq!(queue.batches[0].dy, 5);
    }

    #[test]
    fn coalesced_pointer_motion_has_a_bounded_backlog() {
        let mut batch = PointerMoveBatch {
            id: 1,
            generation: 1,
            worker_epoch: 0,
            dx: 2_040,
            dy: -2_040,
        };
        super::accumulate_pointer_move(&mut batch, 100, -100);
        assert_eq!(batch.dx, 2_048);
        assert_eq!(batch.dy, -2_048);
    }

    #[test]
    fn clearing_pointer_moves_discards_batches_and_closes_open_batch() {
        let mut queue = PointerMoveQueue {
            next_id: 2,
            open_batch: Some(2),
            batches: std::collections::VecDeque::from([
                PointerMoveBatch {
                    id: 1,
                    generation: 4,
                    worker_epoch: 0,
                    dx: 12,
                    dy: -8,
                },
                PointerMoveBatch {
                    id: 2,
                    generation: 4,
                    worker_epoch: 0,
                    dx: 5,
                    dy: 3,
                },
            ]),
        };

        super::clear_pointer_move_queue(&mut queue);

        assert!(queue.batches.is_empty());
        assert_eq!(queue.open_batch, None);
    }

    #[test]
    fn sealed_pointer_batch_is_not_reused_for_later_motion() {
        let mut queue = PointerMoveQueue {
            next_id: 1,
            open_batch: Some(1),
            batches: std::collections::VecDeque::from([PointerMoveBatch {
                id: 1,
                generation: 3,
                worker_epoch: 0,
                dx: 10,
                dy: 5,
            }]),
        };
        queue.open_batch = None;
        queue.next_id += 1;
        queue.batches.push_back(PointerMoveBatch {
            id: queue.next_id,
            generation: 3,
            worker_epoch: 0,
            dx: 2,
            dy: 1,
        });
        assert_eq!(queue.batches.len(), 2);
        assert_ne!(queue.batches[0].id, queue.batches[1].id);
    }
}

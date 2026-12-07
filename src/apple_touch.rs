//! Wi-Fi RemotePairing touchscreen input. This replaces BLE mouse reports while active,
//! so iOS does not draw its AssistiveTouch/Bluetooth mouse pointer into the mirrored frames.

use std::{
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU8, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone, Copy, Debug)]
struct Touch {
    contact: bool,
    x: u16,
    y: u16,
}

static COMMANDS: OnceLock<Mutex<Option<UnboundedSender<Touch>>>> = OnceLock::new();
static STATE: AtomicU8 = AtomicU8::new(0); // 0=stopped, 1=connecting, 2=ready, 3=failed

fn commands() -> &'static Mutex<Option<UnboundedSender<Touch>>> {
    COMMANDS.get_or_init(|| Mutex::new(None))
}

/// Start the Wi-Fi RemotePairing touchscreen channel for a previously paired device.
pub fn start(udid: String) -> Result<(), String> {
    let mut slot = commands().lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_some() {
        return Err("触控通道已经启动；请先断开后再切换设备".into());
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    *slot = Some(tx);
    STATE.store(1, Ordering::Release);
    std::thread::Builder::new()
        .name("apple-wifi-touch".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    STATE.store(3, Ordering::Release);
                    tracing::error!(%error, "Could not create Apple touch runtime");
                    return;
                }
            };
            if let Err(error) = runtime.block_on(run(udid, rx)) {
                STATE.store(3, Ordering::Release);
                tracing::error!(%error, "Apple Wi-Fi touchscreen channel stopped");
            }
        })
        .map_err(|error| {
            *slot = None;
            STATE.store(3, Ordering::Release);
            format!("无法启动触控线程：{error}")
        })?;
    Ok(())
}

/// Returns true only after the RemotePairing tunnel and iOS HID touchscreen service are ready.
pub fn is_connected() -> bool {
    STATE.load(Ordering::Acquire) == 2
}

/// Queue an absolute touchscreen contact in the current mirrored-frame coordinate space.
pub fn dispatch(contact: bool, x: u16, y: u16) -> bool {
    if !is_connected() {
        return false;
    }
    let queued = commands()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .is_some_and(|tx| tx.send(Touch { contact, x, y }).is_ok());
    if queued {
        tracing::debug!(contact, x, y, "Queued Apple touchscreen event");
    } else {
        tracing::warn!(contact, x, y, "Apple touchscreen event could not be queued");
    }
    queued
}

pub fn status() -> &'static str {
    match STATE.load(Ordering::Acquire) {
        1 => "Wi-Fi 触控正在连接",
        2 => "Wi-Fi 触控已连接",
        3 => "Wi-Fi 触控连接失败，请查看日志",
        _ => "Wi-Fi 触控未连接",
    }
}

pub fn stop() {
    let mut slot = commands().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(tx) = slot.as_ref() {
        let _ = tx.send(Touch {
            contact: false,
            x: 0,
            y: 0,
        });
    }
    *slot = None;
    STATE.store(0, Ordering::Release);
}

async fn run(
    udid: String,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Touch>,
) -> Result<(), String> {
    use zenlink_apple::{hid, link::Link, wifi};

    let dir = wifi::record_dir().ok_or("当前 Windows 用户目录不可用")?;
    let mut records = wifi::records(&dir);
    if !records.iter().any(|record| record.udid == udid) {
        // RemotePairing's Wi-Fi credentials are provisioned once over USB.
        // If the phone is not cabled, this returns a clear setup error and leaves BLE untouched.
        match wifi::prepare(&udid).await {
            Ok(true) => {
                tracing::info!(udid = %udid, "Created iPhone Wi-Fi RemotePairing record over USB");
                records = wifi::records(&dir);
            }
            Ok(false) => {
                return Err(
                    "iPhone 未完成 Wi-Fi 配对；请用数据线连接并在手机上确认信任，再重试".into(),
                );
            }
            Err(error) => {
                return Err(format!(
                    "缺少 Wi-Fi 配对记录；请先用数据线连接 iPhone 并确认信任：{error}"
                ));
            }
        }
    }
    let record = records
        .into_iter()
        .find(|record| record.udid == udid)
        .ok_or("Wi-Fi 配对记录仍不可用；请重新连接数据线完成配对")?;
    let found = tokio::time::timeout(
        Duration::from_secs(8),
        wifi::browse(std::slice::from_ref(&record), Duration::from_secs(6)),
    )
    .await
    .map_err(|_| "搜索 iPhone Wi-Fi 配对服务超时")??;
    let device = found
        .into_iter()
        .find(|device| device.udid == udid)
        .ok_or("未在当前 Wi-Fi 网络发现已配对的 iPhone；请确认电脑和手机在同一网络")?;

    let mut link = tokio::time::timeout(Duration::from_secs(30), Link::wifi(device.addr, &record))
        .await
        .map_err(|_| "建立 iPhone RemotePairing 隧道超时")??;
    let info = link.info().await?;
    if !link.display_offered() {
        link.ensure_ddi(&info.version, |_| {})
            .await
            .map_err(|error| {
                if error == zenlink_apple::link::DEV_MODE_OFF {
                    "iPhone 尚未开启开发者模式：请在“设置-隐私与安全性-开发者模式”开启并重启手机"
                        .to_owned()
                } else {
                    format!("iPhone 触控服务尚未就绪：{error}")
                }
            })?;
    }

    let rotation = std::sync::Arc::new(AtomicU32::new(0));
    let observed_rotation = rotation.clone();
    tokio::spawn(zenlink_apple::watch::orientation(
        link.adapter.clone(),
        link.rsd.clone(),
        move |degrees| observed_rotation.store(degrees, Ordering::Release),
    ));
    let ipad = info.device_class == "iPad";
    let mut hid = hid::Hid::new(link.adapter.clone(), link.rsd.clone(), ipad);
    // iOS shows the system mouse pointer as soon as the BLE HID mouse is connected.
    // The Apple touchscreen path is now authoritative, so stop the combined BLE
    // mouse/keyboard peripheral to make the mirrored video contain no second pointer.
    if let Err(error) = crate::input::ble::desktop::stop() {
        tracing::warn!(%error, "Could not stop BLE HID after Wi-Fi touchscreen became ready");
    }
    STATE.store(2, Ordering::Release);
    tracing::info!(udid = %udid, device = %info.name, ios = %info.version, "Apple Wi-Fi touchscreen input ready");

    while let Some(touch) = rx.recv().await {
        let degrees = rotation.load(Ordering::Acquire);
        let (x, y) = zenlink_core::api::device_point(
            touch.x as f32 / 65535.0,
            touch.y as f32 / 65535.0,
            degrees,
        );
        tracing::debug!(
            contact = touch.contact,
            frame_x = touch.x,
            frame_y = touch.y,
            rotation = degrees,
            device_x = x,
            device_y = y,
            "Sending Apple touchscreen HID event"
        );
        if let Err(error) = hid
            .run(hid::Cmd::Touch {
                contact: touch.contact,
                x,
                y,
            })
            .await
        {
            STATE.store(3, Ordering::Release);
            return Err(format!(
                "发送 iPhone 触摸事件失败（按下={}，坐标={},{}）：{error}",
                touch.contact, x, y
            ));
        }
    }
    Ok(())
}

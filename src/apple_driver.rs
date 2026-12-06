//! Apple Driver USB / Wi-Fi device discovery used by the ZenLink-style device rail.
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct AppleDriverDevice {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub state: String,
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法启动 Apple Driver 运行时：{e}"))
}

/// Discover every USB device and every previously paired device visible over Wi-Fi.
pub fn scan_devices() -> Result<Vec<AppleDriverDevice>, String> {
    let rt = runtime()?;
    rt.block_on(async {
        let usb = match tokio::time::timeout(Duration::from_secs(8), zenlink_apple::link::usb_devices()).await {
            Ok(Ok(devices)) => devices,
            Ok(Err(error)) => return Err(format!("Apple 设备服务不可用：{error}\n请安装 Apple Devices 或 iTunes，并检查 Apple Mobile Device Service。")),
            Err(_) => return Err("扫描 USB 设备超时。请确认 iPhone 已解锁并重新连接。".into()),
        };
        let mut devices = Vec::new();
        for (udid, paired) in usb {
            let info = if paired {
                tokio::time::timeout(Duration::from_secs(5), zenlink_apple::link::info(&udid))
                    .await.ok().and_then(Result::ok)
            } else { None };
            let title = info.as_ref().map(|i| if i.name.is_empty() { "iPhone / iPad".to_owned() } else { i.name.clone() })
                .unwrap_or_else(|| format!("Apple 设备 · {}", &udid[udid.len().saturating_sub(4)..]));
            let subtitle = info.as_ref().map(|i| format!("{} · USB", i.version)).unwrap_or_else(|| "USB".into());
            devices.push(AppleDriverDevice { id: udid, title, subtitle, state: if paired { "已配对".into() } else { "待信任".into() } });
        }
        if let Some(dir) = zenlink_apple::wifi::record_dir() {
            let records = zenlink_apple::wifi::records(&dir);
            if !records.is_empty() {
                match zenlink_apple::wifi::browse(&records, Duration::from_secs(2)).await {
                    Ok(found) => for device in found {
                        if devices.iter().any(|d| d.id == device.udid) { continue; }
                        devices.push(AppleDriverDevice {
                            title: format!("Apple 设备 · {}", &device.udid[device.udid.len().saturating_sub(4)..]),
                            subtitle: "Wi-Fi".into(),
                            state: "已配对".into(),
                            id: device.udid,
                        });
                    },
                    Err(error) => tracing::warn!(%error, "Apple Driver Wi-Fi scan failed"),
                }
            }
        }
        Ok(devices)
    })
}

//! Apple Driver device discovery and one-time USB-to-Wi-Fi preparation.
//! The full Apple display/input session is integrated in a later stage; this module
//! deliberately exposes only capabilities that are wired into this application today.

use std::time::Duration;

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法启动 Apple Driver 运行时：{e}"))
}

/// Enumerate trusted USB devices and previously paired Wi-Fi devices.
pub fn scan_devices() -> String {
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => return e,
    };
    rt.block_on(async {
        let usb = match tokio::time::timeout(Duration::from_secs(8), zenlink_apple::link::usb_devices()).await {
            Ok(Ok(devices)) => devices,
            Ok(Err(error)) => return format!("Apple 设备服务不可用：{error}\n请安装 Apple Devices 或 iTunes，并检查 Apple Mobile Device Service。"),
            Err(_) => return "扫描 USB 设备超时。请确认 iPhone 已解锁并重新连接。".into(),
        };
        let mut lines = Vec::new();
        for (udid, paired) in usb {
            let name = match tokio::time::timeout(Duration::from_secs(5), zenlink_apple::link::info(&udid)).await {
                Ok(Ok(info)) if !info.name.is_empty() => format!("{}（{}）", info.name, info.version),
                _ => "iPhone / iPad".into(),
            };
            lines.push(format!("USB · {} · {}", name, if paired { "已信任" } else { "待信任" }));
        }
        if let Some(dir) = zenlink_apple::wifi::record_dir() {
            let records = zenlink_apple::wifi::records(&dir);
            if !records.is_empty() {
                match zenlink_apple::wifi::browse(&records, Duration::from_secs(2)).await {
                    Ok(found) => for device in found { lines.push(format!("Wi-Fi · {} · 已配对", device.udid)); },
                    Err(error) => tracing::warn!(%error, "Apple Driver Wi-Fi scan failed"),
                }
            }
        }
        if lines.is_empty() {
            "没有发现 Apple 设备。首次使用请用数据线连接 iPhone，解锁后点击“信任此电脑”，再扫描。".into()
        } else {
            format!("发现 {} 台设备：\n{}", lines.len(), lines.join("\n"))
        }
    })
}

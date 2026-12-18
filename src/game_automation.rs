//! Explicit first-stage Legend of Mir NPC locator.
//! Call from a background worker: each OCR pass can take noticeable time.
#[cfg(windows)]
pub fn find_zhenghao_mafa_secret() -> anyhow::Result<mir::games::zhenghao::npc::NpcCandidate> {
    use std::time::Duration;
    use game_common::{find_green_regions, Rect};
    use mir::games::zhenghao::npc::find_target_npc;

    let mut confirmed: Option<mir::games::zhenghao::npc::NpcCandidate> = None;
    for pass in 0..2 {
        let rgba = crate::airplay::iphonemirror_latest_video_frame()?;
        let rgb = image::DynamicImage::ImageRgba8(rgba).to_rgb8();
        let width = rgb.width();
        let height = rgb.height();

        // Use color segmentation as a visual sanity check, while OCR provides
        // the semantic NPC name and its exact text bounds.
        let green_regions = find_green_regions(&rgb, 5);
        let (_backend, text, performance, boxes) =
            rust_phone_control::ocr::recognize_rgb_cached_with_boxes(&rgb)?;
        let candidate = find_target_npc(&boxes, width, height)
            .filter(|target| green_regions.iter().any(|region| {
                let text_area = Rect {
                    left: target.text_bounds.left,
                    top: target.text_bounds.top,
                    width: target.text_bounds.width,
                    height: target.text_bounds.height,
                };
                region.bounds.expand(8.0, 5.0).intersects(text_area)
            }));

        tracing::info!(
            pass,
            width,
            height,
            green_region_count = green_regions.len(),
            ocr_lines = performance.line_count,
            ocr_ms = performance.total_ms,
            recognized_text = %text,
            found = candidate.is_some(),
            "Legend of Mir NPC locator frame processed"
        );

        let Some(candidate) = candidate else {
            anyhow::bail!("第 {} 帧未能确认绿色 NPC 名称「玛法秘境」", pass + 1);
        };
        if let Some(previous) = confirmed.as_ref() {
            let dx = (previous.click_point.x - candidate.click_point.x).abs();
            let dy = (previous.click_point.y - candidate.click_point.y).abs();
            anyhow::ensure!(dx <= 0.03 && dy <= 0.03, "NPC 目标在连续帧之间移动过大，取消本次定位");
        }
        confirmed = Some(candidate);
        if pass == 0 {
            std::thread::sleep(Duration::from_millis(180));
        }
    }
    confirmed.ok_or_else(|| anyhow::anyhow!("NPC 定位未得到连续帧确认"))
}

/// Locate the NPC on two consecutive decoded frames, then issue one atomic HID click.
/// This is an explicit action entry point; it is never started automatically on mirror connect.
#[cfg(windows)]
pub fn click_zhenghao_mafa_secret() -> anyhow::Result<mir::games::zhenghao::npc::NpcCandidate> {
    let candidate = find_zhenghao_mafa_secret()?;
    let x = candidate.click_point.x as f64;
    let y = candidate.click_point.y as f64;
    anyhow::ensure!(x.is_finite() && y.is_finite() && (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y),
        "NPC 点击坐标超出有效屏幕范围，已取消点击");

    tracing::info!(
        npc = %candidate.name,
        normalized_x = x,
        normalized_y = y,
        "Legend of Mir NPC located; sending one HID click"
    );
    rust_phone_control::input::ble::hid_backend::click_at_normalized(x, y)?;
    tracing::info!(npc = %candidate.name, "Legend of Mir NPC HID click dispatched");
    Ok(candidate)
}

#[cfg(not(windows))]
pub fn click_zhenghao_mafa_secret() -> anyhow::Result<mir::games::zhenghao::npc::NpcCandidate> {
    anyhow::bail!("Legend of Mir HID clicking is currently supported on Windows only")
}

#[cfg(not(windows))]
pub fn find_zhenghao_mafa_secret() -> anyhow::Result<mir::games::zhenghao::npc::NpcCandidate> {
    anyhow::bail!("Legend of Mir live-frame recognition is currently supported on Windows only")
}

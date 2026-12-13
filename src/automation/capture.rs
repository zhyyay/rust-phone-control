//! Temporary OCR capture-file lifecycle and failure diagnostics.

use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Run OCR against a temporary capture. On failure, preserve the source image
/// under imags/OCR诊断/原始截图; always attempt to remove the temporary file.
pub fn recognize_capture<T, E, F>(
    path: PathBuf,
    frame_id: u64,
    recognize: F,
) -> Result<T, E>
where
    E: std::fmt::Display,
    F: FnOnce(&Path) -> Result<T, E>,
{
    recognize_capture_with_options(path, frame_id, true, recognize)
}

/// Variant that allows the caller to disable failed-frame image retention.
pub fn recognize_capture_with_options<T, E, F>(
    path: PathBuf,
    frame_id: u64,
    save_failed_screenshot: bool,
    recognize: F,
) -> Result<T, E>
where
    E: std::fmt::Display,
    F: FnOnce(&Path) -> Result<T, E>,
{
    let result = recognize(&path);

    if result.is_err() && save_failed_screenshot {
        if let Err(error) = preserve_failed_capture(&path, frame_id) {
            tracing::warn!("无法保存 OCR 失败截图: {error}");
        }
    }

    if let Err(error) = std::fs::remove_file(&path) {
        tracing::debug!("清理 OCR 临时截图失败 {}: {error}", path.display());
    }

    result
}

fn preserve_failed_capture(path: &Path, frame_id: u64) -> std::io::Result<PathBuf> {
    let bytes = std::fs::read(path)?;
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or("png");
    let project_root = std::env::current_dir()?;
    let store = phone_automation::DebugArtifactStore::new(project_root, "OCR诊断")?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    store.save_raw_image(timestamp, frame_id, extension, &bytes)
}

/// Run OCR on an in-memory RGB frame; save a PNG only after a failed attempt.
pub fn recognize_frame_with_options<T, E, F>(image: image::RgbImage, frame_id: u64, save_failed_screenshot: bool, recognize: F) -> Result<T, E>
where E: std::fmt::Display, F: FnOnce(&image::RgbImage) -> Result<T, E> {
    let result = recognize(&image);
    if result.is_err() && save_failed_screenshot {
        if let Err(error) = preserve_failed_frame(&image, frame_id) {
            tracing::warn!("无法保存 OCR 失败帧: {error}");
        }
    }
    result
}
pub fn recognize_frame<T, E, F>(image: image::RgbImage, frame_id: u64, recognize: F) -> Result<T, E>
where E: std::fmt::Display, F: FnOnce(&image::RgbImage) -> Result<T, E> {
    recognize_frame_with_options(image, frame_id, true, recognize)
}
fn preserve_failed_frame(image: &image::RgbImage, frame_id: u64) -> anyhow::Result<PathBuf> {
    use std::io::Cursor;
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgb8(image.clone()).write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)?;
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    let root = std::env::current_dir()?;
    let store = phone_automation::DebugArtifactStore::new(root, "OCR诊断")?;
    Ok(store.save_raw_image(timestamp, frame_id, "png", &bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn removes_temporary_capture_after_success() {
        let path = std::env::temp_dir().join(format!(
            "rpc-capture-success-{}-{}.png",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, b"test").unwrap();
        let result = recognize_capture(path.clone(), 1, |_| Ok::<_, &'static str>(42));
        assert_eq!(result, Ok(42));
        assert!(!path.exists());
    }
}

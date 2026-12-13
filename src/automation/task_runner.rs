//! Reusable OCR task runner, independent from GPUI and native preview handles.

use std::path::{Path, PathBuf};

use super::{MonitorUpdate, QishuiMonitor};
use phone_automation::OcrTextBox;

/// Result of one OCR frame, including source-phone text geometry.
pub struct TaskFrameResult {
    pub update: MonitorUpdate,
    pub boxes: Vec<OcrTextBox>,
}

/// Owns the stateful page analyzer and processes one captured frame at a time.
/// UI code is responsible only for obtaining a screenshot and scheduling calls.
pub struct TaskRunner {
    monitor: QishuiMonitor,
    processed_frames: u64,
}

impl Default for TaskRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskRunner {
    pub fn new() -> Self {
        Self {
            monitor: QishuiMonitor::new(),
            processed_frames: 0,
        }
    }

    pub fn processed_frames(&self) -> u64 {
        self.processed_frames
    }

    /// Recognize and analyze one in-memory RGB frame.
    pub fn process_frame<F, E>(&mut self, image: image::RgbImage, save_failed_screenshot: bool, recognize: F) -> Result<TaskFrameResult, E>
    where E: std::fmt::Display,
        F: FnOnce(&image::RgbImage) -> Result<(String, String, u128, Vec<OcrTextBox>), E> {
        let (backend, text, inference_ms, boxes) = super::recognize_frame_with_options(
            image, self.processed_frames, save_failed_screenshot, recognize,
        )?;
        self.processed_frames = self.processed_frames.saturating_add(1);
        Ok(TaskFrameResult { update: self.monitor.process_ocr(&backend, &text, inference_ms), boxes })
    }

    /// Recognize and analyze one temporary screenshot. The capture helper
    /// removes the temporary file and optionally preserves failures.
    pub fn process_capture<F, E>(
        &mut self,
        path: PathBuf,
        save_failed_screenshot: bool,
        recognize: F,
    ) -> Result<TaskFrameResult, E>
    where
        E: std::fmt::Display,
        F: FnOnce(&Path) -> Result<(String, String, u128, Vec<OcrTextBox>), E>,
    {
        let (backend, text, inference_ms, boxes) =
            super::recognize_capture_with_options(path, self.processed_frames, save_failed_screenshot, recognize)?;
        self.processed_frames = self.processed_frames.saturating_add(1);
        Ok(TaskFrameResult {
            update: self.monitor.process_ocr(&backend, &text, inference_ms),
            boxes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::TaskRunner;
    use phone_automation::OcrTextBox;
    use std::{path::Path, sync::atomic::{AtomicU64, Ordering}};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn processes_and_counts_successful_frames() {
        let path = std::env::temp_dir().join(format!(
            "rpc-runner-{}-{}.png",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, b"test").unwrap();

        let mut runner = TaskRunner::new();
        let update = runner.process_capture(path.clone(), false, |_: &Path| {
            Ok::<_, &'static str>((
                "test-ocr".to_owned(),
                "汽水音乐\n任务中心\n每日任务".to_owned(),
                12,
                vec![OcrTextBox { text: "任务中心".into(), confidence: 0.98, left: 10.0, top: 20.0, width: 80.0, height: 24.0 }],
            ))
        }).unwrap();

        assert!(update.update.summary.contains("TaskCenter"));
        assert_eq!(update.boxes.len(), 1);
        assert_eq!(runner.processed_frames(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn failed_recognition_does_not_increment_frame_count() {
        let path = std::env::temp_dir().join(format!(
            "rpc-runner-fail-{}-{}.png",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, b"test").unwrap();

        let mut runner = TaskRunner::new();
        let result = runner.process_capture(path, false, |_: &Path| {
            Err::<(String, String, u128, Vec<OcrTextBox>), _>("recognition failed")
        });

        assert!(result.is_err());
        assert_eq!(runner.processed_frames(), 0);
    }
}

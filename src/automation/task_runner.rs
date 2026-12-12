//! Reusable OCR task runner, independent from GPUI and native preview handles.

use std::path::{Path, PathBuf};

use super::{MonitorUpdate, QishuiMonitor};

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

    /// Recognize and analyze one temporary screenshot. The capture helper
    /// removes the temporary file and optionally preserves failures.
    pub fn process_capture<F, E>(
        &mut self,
        path: PathBuf,
        save_failed_screenshot: bool,
        recognize: F,
    ) -> Result<MonitorUpdate, E>
    where
        E: std::fmt::Display,
        F: FnOnce(&Path) -> Result<(String, String, u128), E>,
    {
        let (backend, text, inference_ms) =
            super::recognize_capture_with_options(path, self.processed_frames, save_failed_screenshot, recognize)?;
        self.processed_frames = self.processed_frames.saturating_add(1);
        Ok(self.monitor.process_ocr(&backend, &text, inference_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::TaskRunner;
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
                "汽水音乐\\n任务中心\\n每日任务".to_owned(),
                12,
            ))
        }).unwrap();

        assert!(update.summary.contains("TaskCenter"));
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
            Err::<(String, String, u128), _>("recognition failed")
        });

        assert!(result.is_err());
        assert_eq!(runner.processed_frames(), 0);
    }
}

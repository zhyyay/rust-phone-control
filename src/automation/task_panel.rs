//! Shared task-panel state, lifecycle and runtime statistics.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use phone_automation::{RuntimeState, TaskRuntime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFailureStage { Capture, Ocr, Other }

#[derive(Default)]
pub struct TaskPanelState {
    status: String,
    logs: Vec<String>,
    runtime: TaskRuntime,
    started_at: Option<Instant>,
    elapsed_before_stop_ms: u128,
    recognized_frames: u64,
    failed_frames: u64,
    capture_failures: u64,
    ocr_failures: u64,
    other_failures: u64,
    consecutive_failures: u32,
    log_limit: usize,
    persistent_log: Option<File>,
}

impl TaskPanelState {

    pub fn status(&self) -> &str { &self.status }
    pub fn set_log_limit(&mut self, limit: usize) { self.log_limit = limit.clamp(50, 1000); self.trim_logs(); }
    pub fn logs(&self) -> &[String] { &self.logs }
    pub fn runtime_state(&self) -> RuntimeState { self.runtime.state() }
    pub fn recognized_frames(&self) -> u64 { self.recognized_frames }
    pub fn failed_frames(&self) -> u64 { self.failed_frames }
    pub fn capture_failures(&self) -> u64 { self.capture_failures }
    pub fn ocr_failures(&self) -> u64 { self.ocr_failures }
    pub fn other_failures(&self) -> u64 { self.other_failures }
    pub fn consecutive_failures(&self) -> u32 { self.consecutive_failures }

    /// Persistent Qishui Music task log. APPDATA is stable across launch locations.
    pub fn persistent_log_path() -> PathBuf {
        let root = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        root.join("RustPhoneControl").join("logs").join("汽水音乐任务.log")
    }

    pub fn elapsed_ms(&self) -> u128 {
        self.elapsed_before_stop_ms + self.started_at.map(|start| start.elapsed().as_millis()).unwrap_or(0)
    }

    pub fn start(&mut self) -> Result<(), phone_automation::RuntimeError> {
        self.runtime.start()?;
        self.started_at = Some(Instant::now());
        self.elapsed_before_stop_ms = 0;
        self.recognized_frames = 0;
        self.failed_frames = 0;
        self.capture_failures = 0;
        self.ocr_failures = 0;
        self.other_failures = 0;
        self.consecutive_failures = 0;

        let path = Self::persistent_log_path();
        self.persistent_log = (|| -> std::io::Result<File> {
            let parent = path.parent().ok_or_else(|| std::io::Error::other("任务日志目录无效"))?;
            fs::create_dir_all(parent)?;
            OpenOptions::new().create(true).append(true).open(path)
        })().map_err(|error| {
            tracing::warn!(%error, "Unable to open Qishui task log file");
            error
        }).ok();
        self.write_persistent_log("========== 汽水音乐任务启动 ==========");
        Ok(())
    }

    pub fn pause(&mut self) -> Result<(), phone_automation::RuntimeError> {
        self.runtime.pause()?;
        if let Some(started_at) = self.started_at.take() {
            self.elapsed_before_stop_ms = self.elapsed_before_stop_ms.saturating_add(started_at.elapsed().as_millis());
        }
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), phone_automation::RuntimeError> {
        self.runtime.resume()?;
        self.started_at = Some(Instant::now());
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), phone_automation::RuntimeError> {
        self.runtime.stop()?;
        if let Some(started_at) = self.started_at.take() {
            self.elapsed_before_stop_ms = self.elapsed_before_stop_ms.saturating_add(started_at.elapsed().as_millis());
        }
        self.write_persistent_log("========== 汽水音乐任务停止 ==========");
        self.persistent_log = None;
        Ok(())
    }

    pub fn record_frame(&mut self) {
        self.recognized_frames = self.recognized_frames.saturating_add(1);
        self.consecutive_failures = 0;
    }

    /// Returns true once the caller should stop after repeated consecutive failures.
    pub fn record_failure(&mut self, stage: TaskFailureStage) -> bool {
        self.failed_frames = self.failed_frames.saturating_add(1);
        match stage {
            TaskFailureStage::Capture => self.capture_failures = self.capture_failures.saturating_add(1),
            TaskFailureStage::Ocr => self.ocr_failures = self.ocr_failures.saturating_add(1),
            TaskFailureStage::Other => self.other_failures = self.other_failures.saturating_add(1),
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.consecutive_failures >= 5
    }

    pub fn fail(&mut self) {
        if let Some(started_at) = self.started_at.take() {
            self.elapsed_before_stop_ms = self.elapsed_before_stop_ms.saturating_add(started_at.elapsed().as_millis());
        }
        let _ = self.runtime.fail();
        self.write_persistent_log("========== 汽水音乐任务失败并停止 ==========");
        self.persistent_log = None;
    }

    pub fn set_status(&mut self, status: impl Into<String>) { self.status = status.into(); }

    pub fn push_log(&mut self, entry: impl Into<String>) {
        let entry = entry.into();
        self.write_persistent_log(&entry);
        self.logs.push(entry);
        self.trim_logs();
    }

    pub fn push_logs<I, S>(&mut self, entries: I)
    where I: IntoIterator<Item = S>, S: Into<String> {
        for entry in entries { self.push_log(entry); }
    }

    fn write_persistent_log(&mut self, entry: &str) {
        let Some(file) = self.persistent_log.as_mut() else { return; };
        let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let timestamp = format!("{}.{:03}Z", elapsed.as_secs(), elapsed.subsec_millis());
        if let Err(error) = writeln!(file, "[{timestamp}] {entry}").and_then(|()| file.flush()) {
            tracing::warn!(%error, "Unable to append Qishui task log");
            self.persistent_log = None;
        }
    }

    fn trim_logs(&mut self) {
        let excess = self.logs.len().saturating_sub(if self.log_limit == 0 { 200 } else { self.log_limit });
        if excess > 0 { self.logs.drain(0..excess); }
    }
}

#[cfg(test)]
mod tests {
    use super::TaskPanelState;
    use phone_automation::RuntimeState;
    use std::{fs, fs::OpenOptions, io::Read, path::PathBuf, sync::atomic::{AtomicU64, Ordering}};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    fn temp_log_path() -> PathBuf {
        std::env::temp_dir().join(format!("rpc-qishui-log-{}-{}.log", std::process::id(), NEXT_ID.fetch_add(1, Ordering::Relaxed)))
    }

    #[test]
    fn keeps_only_the_newest_log_entries() {
        let mut panel = TaskPanelState::default();
        panel.push_logs((0..205).map(|n| n.to_string()));
        assert_eq!(panel.logs().len(), 200);
        assert_eq!(panel.logs().first().map(String::as_str), Some("5"));
        assert_eq!(panel.logs().last().map(String::as_str), Some("204"));
    }

    #[test]
    fn persists_task_logs_and_closes_file_when_stopped() {
        let path = temp_log_path();
        let mut panel = TaskPanelState::default();
        panel.start().unwrap();
        panel.persistent_log = Some(OpenOptions::new().create(true).append(true).open(&path).unwrap());
        panel.push_log("识别到领时长按钮");
        panel.push_logs(["OpenCV 鼠标检测：中心 (37, 555)", "BLE mouse-move"]);
        panel.stop().unwrap();
        let mut contents = String::new();
        fs::File::open(&path).unwrap().read_to_string(&mut contents).unwrap();
        assert!(contents.contains("识别到领时长按钮"));
        assert!(contents.contains("OpenCV 鼠标检测"));
        assert!(contents.contains("BLE mouse-move"));
        assert!(contents.contains("任务停止"));
        assert!(panel.persistent_log.is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn supports_pause_and_resume() {
        let mut panel = TaskPanelState::default();
        panel.start().unwrap();
        panel.pause().unwrap();
        assert_eq!(panel.runtime_state(), RuntimeState::Paused);
        panel.resume().unwrap();
        assert_eq!(panel.runtime_state(), RuntimeState::Running);
        panel.stop().unwrap();
    }

    #[test]
    fn stops_after_five_consecutive_failures_and_preserves_failed_state() {
        let mut panel = TaskPanelState::default();
        panel.start().unwrap();
        for _ in 0..4 { assert!(!panel.record_failure(super::TaskFailureStage::Ocr)); }
        assert!(panel.record_failure(super::TaskFailureStage::Capture));
        panel.fail();
        assert_eq!(panel.runtime_state(), RuntimeState::Failed);
        assert_eq!(panel.failed_frames(), 5);
        assert_eq!(panel.capture_failures(), 1);
        assert_eq!(panel.ocr_failures(), 4);
        assert_eq!(panel.consecutive_failures(), 5);
    }

    #[test]
    fn tracks_task_lifecycle_and_frame_statistics() {
        let mut panel = TaskPanelState::default();
        panel.start().unwrap();
        assert_eq!(panel.runtime_state(), RuntimeState::Running);
        panel.record_frame();
        panel.record_frame();
        panel.record_failure(super::TaskFailureStage::Other);
        assert_eq!(panel.recognized_frames(), 2);
        assert_eq!(panel.failed_frames(), 1);
        assert_eq!(panel.consecutive_failures(), 1);
        panel.record_frame();
        assert_eq!(panel.consecutive_failures(), 0);
        panel.stop().unwrap();
        assert_eq!(panel.runtime_state(), RuntimeState::Stopped);
        assert!(panel.elapsed_ms() <= 10_000);
    }
}

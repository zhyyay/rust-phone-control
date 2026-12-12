//! Shared task-panel state, lifecycle and runtime statistics.

use std::time::Instant;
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
    }

    pub fn set_status(&mut self, status: impl Into<String>) { self.status = status.into(); }

    pub fn push_log(&mut self, entry: impl Into<String>) {
        self.logs.push(entry.into());
        self.trim_logs();
    }

    pub fn push_logs<I, S>(&mut self, entries: I)
    where I: IntoIterator<Item = S>, S: Into<String> {
        self.logs.extend(entries.into_iter().map(Into::into));
        self.trim_logs();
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

    #[test]
    fn keeps_only_the_newest_log_entries() {
        let mut panel = TaskPanelState::default();
        panel.push_logs((0..205).map(|n| n.to_string()));
        assert_eq!(panel.logs().len(), 200);
        assert_eq!(panel.logs().first().map(String::as_str), Some("5"));
        assert_eq!(panel.logs().last().map(String::as_str), Some("204"));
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
        for _ in 0..4 { assert!(!panel.record_failure(TaskFailureStage::Ocr)); }
        assert!(panel.record_failure(TaskFailureStage::Capture));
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
        panel.record_failure(TaskFailureStage::Other);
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

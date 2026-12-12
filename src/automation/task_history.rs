//! Persistent, bounded history for completed generic phone-monitoring runs.
//!
//! Only operational counters and a short status summary are stored. OCR text and
//! screenshots are deliberately excluded from this history.

use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use super::TaskPanelState;

const MAX_HISTORY_RECORDS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHistoryRecord {
    pub task_name: String,
    pub ended_at_unix_secs: u64,
    pub state: String,
    pub elapsed_ms: u128,
    pub recognized_frames: u64,
    pub failed_frames: u64,
    pub capture_failures: u64,
    pub ocr_failures: u64,
    pub other_failures: u64,
    pub summary: String,
}

impl TaskHistoryRecord {
    pub fn from_panel(task_name: impl Into<String>, panel: &TaskPanelState, state: impl Into<String>, summary: impl Into<String>) -> Self {
        let ended_at_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default();
        Self {
            task_name: task_name.into(),
            ended_at_unix_secs,
            state: state.into(),
            elapsed_ms: panel.elapsed_ms(),
            recognized_frames: panel.recognized_frames(),
            failed_frames: panel.failed_frames(),
            capture_failures: panel.capture_failures(),
            ocr_failures: panel.ocr_failures(),
            other_failures: panel.other_failures(),
            summary: summary.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskHistoryStore {
    path: PathBuf,
}

impl Default for TaskHistoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskHistoryStore {
    pub fn new() -> Self {
        let root = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        Self { path: root.join("RustPhoneControl").join("task-history.json") }
    }

    #[cfg(test)]
    pub fn at_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn load(&self) -> anyhow::Result<Vec<TaskHistoryRecord>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let contents = fs::read_to_string(&self.path)?;
        let records = serde_json::from_str::<Vec<TaskHistoryRecord>>(&contents)?;
        Ok(records.into_iter().rev().take(MAX_HISTORY_RECORDS).collect::<Vec<_>>().into_iter().rev().collect())
    }

    pub fn append(&self, record: TaskHistoryRecord) -> anyhow::Result<()> {
        let mut records = self.load()?;
        records.push(record);
        if records.len() > MAX_HISTORY_RECORDS {
            records.drain(0..records.len() - MAX_HISTORY_RECORDS);
        }
        let parent = self.path.parent().ok_or_else(|| anyhow::anyhow!("task history path has no parent"))?;
        fs::create_dir_all(parent)?;
        // Write directly: Windows rename does not replace an existing target
        // file, so a temp-file rename would fail on the second task run.
        fs::write(&self.path, serde_json::to_vec_pretty(&records)?)?;
        Ok(())
    }

    pub fn latest(&self) -> anyhow::Result<Option<TaskHistoryRecord>> {
        Ok(self.load()?.pop())
    }
}

#[cfg(test)]
mod tests {
    use super::{TaskHistoryRecord, TaskHistoryStore};
    use std::{path::PathBuf, sync::atomic::{AtomicU64, Ordering}};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    fn test_store() -> TaskHistoryStore {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rpc-task-history-{}-{id}.json", std::process::id()));
        TaskHistoryStore::at_path(PathBuf::from(path))
    }

    fn record(index: usize) -> TaskHistoryRecord {
        TaskHistoryRecord {
            task_name: format!("任务 {index}"),
            ended_at_unix_secs: index as u64,
            state: "Stopped".into(),
            elapsed_ms: 1234,
            recognized_frames: 10,
            failed_frames: 2,
            capture_failures: 1,
            ocr_failures: 1,
            other_failures: 0,
            summary: "测试结束".into(),
        }
    }

    #[test]
    fn persists_and_loads_latest_record() {
        let store = test_store();
        store.append(record(1)).unwrap();
        store.append(record(2)).unwrap();
        assert_eq!(store.latest().unwrap().unwrap().task_name, "任务 2");
        let _ = std::fs::remove_file(store.path);
    }

    #[test]
    fn keeps_only_the_newest_fifty_records() {
        let store = test_store();
        for index in 0..55 { store.append(record(index)).unwrap(); }
        let records = store.load().unwrap();
        assert_eq!(records.len(), 50);
        assert_eq!(records.first().unwrap().task_name, "任务 5");
        assert_eq!(records.last().unwrap().task_name, "任务 54");
        let _ = std::fs::remove_file(store.path);
    }
}

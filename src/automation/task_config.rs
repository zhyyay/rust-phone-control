//! User-adjustable, persisted settings for the generic OCR page monitor.

use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskConfig {
    pub task_name: String,
    pub interval_seconds: u64,
    pub log_limit: usize,
    pub save_failed_screenshots: bool,
}

impl Default for TaskConfig {
    fn default() -> Self {
        Self {
            task_name: "汽水音乐页面监控".to_owned(),
            interval_seconds: 3,
            log_limit: 200,
            save_failed_screenshots: true,
        }
    }
}

impl TaskConfig {
    fn path() -> PathBuf {
        let root = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        root.join("RustPhoneControl").join("task-settings.json")
    }

    pub fn load() -> Self {
        let loaded = fs::read_to_string(Self::path())
            .ok()
            .and_then(|contents| serde_json::from_str::<Self>(&contents).ok())
            .unwrap_or_default();
        let mut config = loaded;
        config.set_interval_seconds(config.interval_seconds);
        config.set_log_limit(config.log_limit);
        config
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::path();
        let parent = path.parent().ok_or_else(|| anyhow::anyhow!("task settings path has no parent"))?;
        fs::create_dir_all(parent)?;
        fs::write(path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn set_interval_seconds(&mut self, seconds: u64) {
        self.interval_seconds = seconds.clamp(1, 30);
    }

    pub fn set_log_limit(&mut self, limit: usize) {
        self.log_limit = limit.clamp(50, 1000);
    }
}

#[cfg(test)]
mod tests {
    use super::TaskConfig;

    #[test]
    fn clamps_interval_and_log_limit() {
        let mut config = TaskConfig::default();
        config.set_interval_seconds(0);
        config.set_log_limit(1);
        assert_eq!(config.interval_seconds, 1);
        assert_eq!(config.log_limit, 50);
        config.set_interval_seconds(99);
        config.set_log_limit(5000);
        assert_eq!(config.interval_seconds, 30);
        assert_eq!(config.log_limit, 1000);
    }
}

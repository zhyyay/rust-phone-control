//! User-adjustable settings for the generic OCR page monitor.

#[derive(Debug, Clone, PartialEq, Eq)]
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

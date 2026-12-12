//! OCR-driven page monitoring, independent from the GPUI view.

use qishui_automation::{QishuiAnalyzer, TaskTracker};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorUpdate {
    pub summary: String,
    pub entries: Vec<String>,
}

/// Stateful analyzer for successive OCR frames.
pub struct QishuiMonitor {
    analyzer: QishuiAnalyzer,
    tracker: TaskTracker,
}

impl Default for QishuiMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl QishuiMonitor {
    pub fn new() -> Self {
        Self {
            analyzer: QishuiAnalyzer::new(),
            tracker: TaskTracker::new(),
        }
    }

    pub fn process_ocr(&mut self, backend: &str, text: &str, inference_ms: u128) -> MonitorUpdate {
        let analysis = self.analyzer.analyze(text);
        let events = self.tracker.update(analysis.clone());
        let summary = format!(
            "页面状态：{:?} · 任务状态：{:?} · 置信度：{:.0}% · {} 推理 {} ms",
            analysis.page,
            analysis.task_status,
            analysis.confidence * 100.0,
            backend,
            inference_ms
        );

        let state_changed = !events.is_empty();
        let mut entries = events
            .into_iter()
            .map(|event| format!("状态变化：{event:?}"))
            .collect::<Vec<_>>();
        if state_changed {
            entries.extend(analysis.evidence.iter().cloned().map(|item| format!("OCR证据：{item}")));
        }
        if let Some(balance) = analysis.coin_balance {
            entries.push(format!("识别金币余额：{balance}"));
        }
        if entries.is_empty() {
            entries.push("页面状态无变化".to_owned());
        }

        MonitorUpdate { summary, entries }
    }
}

#[cfg(test)]
mod tests {
    use super::QishuiMonitor;

    #[test]
    fn reports_page_and_status_changes_from_ocr() {
        let mut monitor = QishuiMonitor::new();
        let update = monitor.process_ocr("test-ocr", "汽水音乐\n任务中心\n每日任务", 12);
        assert!(update.summary.contains("TaskCenter"));
        assert!(update.entries.iter().any(|entry| entry.contains("PageChanged")));
        assert!(update.entries.iter().any(|entry| entry.contains("StatusChanged")));
    }

    #[test]
    fn repeated_page_does_not_emit_duplicate_state_events() {
        let mut monitor = QishuiMonitor::new();
        monitor.process_ocr("test-ocr", "汽水音乐\n任务中心\n每日任务", 12);
        let update = monitor.process_ocr("test-ocr", "汽水音乐\n任务中心\n每日任务", 10);
        assert_eq!(update.entries, vec!["页面状态无变化"]);
    }
}

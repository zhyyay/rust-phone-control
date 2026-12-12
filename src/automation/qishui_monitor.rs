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
            "页面：{:?} · 状态：{:?} · 置信度：{:.0}% · {} 推理 {} ms",
            analysis.page,
            analysis.task_status,
            analysis.confidence * 100.0,
            backend,
            inference_ms
        );

        let mut entries = events
            .into_iter()
            .map(|event| format!("状态变化：{event:?}"))
            .collect::<Vec<_>>();
        if let Some(balance) = analysis.coin_balance {
            entries.push(format!("识别金币余额：{balance}"));
        }
        if entries.is_empty() {
            entries.push("页面状态无变化".to_owned());
        }

        MonitorUpdate { summary, entries }
    }
}

//! OCR-driven page monitoring, independent from the GPUI view.

use qishui_automation::{QishuiAnalyzer, TaskTracker};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorUpdate {
    pub summary: String,
    pub entries: Vec<String>,
    pub metrics: HomeMetrics,
}

/// 主页收益数据。仅在 OCR 同时识别到对应标签和值时更新，避免把页面其他数字误当收益。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomeMetrics {
    pub coin_income: Option<String>,
    pub cash_income: Option<String>,
    pub free_listen_duration: Option<String>,
    pub free_listen_days: Option<u32>,
}

impl HomeMetrics {
    pub fn from_ocr(text: &str) -> Self {
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>();
        let coin_income = metric_value(&lines, &["金币收益值", "金币收益", "金币收入"]);
        let cash_income = metric_value(&lines, &["现金收益", "现金收入"]);
        let free_listen_duration = metric_value(&lines, &["免费听时长", "免费时长", "免费听"]);
        let free_listen_days = free_listen_duration.as_deref().and_then(parse_days);
        Self { coin_income, cash_income, free_listen_duration, free_listen_days }
    }

    /// 从 OCR 文字框中按空间位置配对标签和值，不依赖 OCR 文本的换行/排序方式。
    pub fn from_ocr_boxes(boxes: &[phone_automation::OcrTextBox]) -> Self {
        let coin_income = metric_from_boxes(boxes, &["金币收益值", "金币收益", "金币收入"], MetricKind::Number);
        let cash_income = metric_from_boxes(boxes, &["现金收益", "现金收入"], MetricKind::Number);
        let free_listen_duration = metric_from_boxes(boxes, &["免费听时长", "免费时长"], MetricKind::Duration);
        let free_listen_days = free_listen_duration.as_deref().and_then(parse_days);
        Self { coin_income, cash_income, free_listen_duration, free_listen_days }
    }

    pub fn free_listen_limit_reached(&self) -> bool {
        self.free_listen_days.is_some_and(|days| days >= 30)
    }

    /// Merge only freshly recognized values so the monitor keeps the last homepage snapshot
    /// while the phone navigates through ads and reward dialogs.
    pub fn update_from(&mut self, next: &Self) {
        if next.coin_income.is_some() { self.coin_income = next.coin_income.clone(); }
        if next.cash_income.is_some() { self.cash_income = next.cash_income.clone(); }
        if next.free_listen_duration.is_some() {
            self.free_listen_duration = next.free_listen_duration.clone();
            self.free_listen_days = next.free_listen_days;
        }
    }
}

#[derive(Clone, Copy)]
enum MetricKind { Number, Duration }

fn metric_from_boxes(
    boxes: &[phone_automation::OcrTextBox],
    labels: &[&str],
    kind: MetricKind,
) -> Option<String> {
    let label = boxes.iter()
        .filter(|item| item.confidence >= 0.55 && labels.iter().any(|label| item.text.contains(label)))
        .max_by(|a, b| a.confidence.total_cmp(&b.confidence))?;
    let label_center_x = label.left + label.width / 2.0;
    boxes.iter()
        .filter(|item| {
            if std::ptr::eq(*item, label) || item.confidence < 0.55 { return false; }
            let vertical_gap = item.top - (label.top + label.height);
            if !(-4.0..=90.0).contains(&vertical_gap) { return false; }
            let overlap = (label.left + label.width).min(item.left + item.width)
                - label.left.max(item.left);
            let overlap_ratio = overlap.max(0.0) / label.width.min(item.width).max(1.0);
            if overlap_ratio < 0.35 { return false; }
            let value = item.text.trim();
            match kind {
                MetricKind::Number => !value.is_empty()
                    && value.chars().any(|ch| ch.is_ascii_digit())
                    && value.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | ',' | '元' | '¥' | '￥')),
                MetricKind::Duration => parse_days(value).is_some(),
            }
        })
        .min_by(|a, b| {
            let da = (a.top - (label.top + label.height)).abs()
                + ((a.left + a.width / 2.0) - label_center_x).abs() * 0.15;
            let db = (b.top - (label.top + label.height)).abs()
                + ((b.left + b.width / 2.0) - label_center_x).abs() * 0.15;
            da.total_cmp(&db)
        })
        .map(|item| item.text.trim().to_owned())
}

fn metric_value(lines: &[&str], labels: &[&str]) -> Option<String> {
    for (index, line) in lines.iter().enumerate() {
        for label in labels {
            if let Some(position) = line.find(label) {
                let value = line[position + label.len()..]
                    .trim()
                    .trim_start_matches(|ch: char| ch.is_whitespace() || matches!(ch, ':' | '：' | '-' | '—' | '·'));
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
                if let Some(next) = lines.get(index + 1) {
                    let next = next.trim();
                    if !next.is_empty() && !labels.iter().any(|candidate| next.contains(candidate)) {
                        return Some(next.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn parse_days(value: &str) -> Option<u32> {
    let compact = value.chars().filter(|ch| !ch.is_whitespace()).collect::<String>();
    let chars = compact.chars().collect::<Vec<_>>();
    for (index, ch) in chars.iter().enumerate() {
        if ch.is_ascii_digit() {
            let digits = chars[index..].iter().copied().take_while(|c| c.is_ascii_digit()).collect::<String>();
            let end = index + digits.chars().count();
            if chars.get(end).is_some_and(|unit| matches!(*unit, '天' | '日' | 'd' | 'D')) {
                return digits.parse().ok();
            }
        }
    }
    None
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

        let metrics = HomeMetrics::from_ocr(text);
        MonitorUpdate { summary, entries, metrics }
    }
}

#[cfg(test)]
mod tests {
    use super::QishuiMonitor;

    #[test]
    fn extracts_homepage_metrics_without_confusing_unrelated_numbers() {
        let metrics = super::HomeMetrics::from_ocr(
            "金币收益值 1280\n现金收益：3.50元\n免费听时长 29天\n每日可完成10/15"
        );
        assert_eq!(metrics.coin_income.as_deref(), Some("1280"));
        assert_eq!(metrics.cash_income.as_deref(), Some("3.50元"));
        assert_eq!(metrics.free_listen_duration.as_deref(), Some("29天"));
        assert_eq!(metrics.free_listen_days, Some(29));
        assert!(!metrics.free_listen_limit_reached());
    }

    #[test]
    #[test]
    fn extracts_three_homepage_values_from_spatially_aligned_ocr_boxes() {
        use phone_automation::OcrTextBox;
        let make = |text: &str, left, top, width, height| OcrTextBox {
            text: text.to_owned(), confidence: 0.99, left, top, width, height,
        };
        let boxes = vec![
            make("金币收益②", 22.0, 135.0, 69.0, 23.0),
            make("48743", 22.0, 155.0, 78.0, 32.0),
            make("现金收益", 156.0, 135.0, 56.0, 22.0),
            make("10.39", 155.0, 155.0, 69.0, 33.0),
            make("免费听时长", 280.0, 136.0, 64.0, 21.0),
            make("24天", 279.0, 155.0, 61.0, 32.0),
            make("每日可完成11/15", 15.0, 429.0, 248.0, 20.0),
        ];
        let metrics = super::HomeMetrics::from_ocr_boxes(&boxes);
        assert_eq!(metrics.coin_income.as_deref(), Some("48743"));
        assert_eq!(metrics.cash_income.as_deref(), Some("10.39"));
        assert_eq!(metrics.free_listen_duration.as_deref(), Some("24天"));
        assert_eq!(metrics.free_listen_days, Some(24));
        assert!(!metrics.free_listen_limit_reached());
    }

    fn recognizes_thirty_days_as_free_listen_limit() {
        let metrics = super::HomeMetrics::from_ocr("免费听时长\n30天");
        assert!(metrics.free_listen_limit_reached());
    }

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

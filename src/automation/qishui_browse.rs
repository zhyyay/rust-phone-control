//! 汽水音乐福利中心「去逛逛」任务规划。
//! 本模块只解析 OCR 与生成确定性动作；实际 BLE 手势由 UI 任务循环执行。

use phone_automation::OcrTextBox;

pub const QISHUI_BROWSE_DAILY_LIMIT: u32 = 15;
pub const QISHUI_BROWSE_SCROLL_INTERVAL_MS: u64 = 3_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyBrowseProgress {
    pub completed: u32,
    pub total: u32,
}

impl DailyBrowseProgress {
    pub fn is_complete(self) -> bool {
        self.total == 0 || self.completed >= self.total
    }

    pub fn remaining(self) -> u32 {
        self.total.saturating_sub(self.completed)
    }
}

/// 解析「每日可完成 0/15」；仅接受同一 OCR 框内明确的完成数/上限格式。
pub fn parse_daily_browse_progress(boxes: &[OcrTextBox]) -> Option<DailyBrowseProgress> {
    for item in boxes {
        if !item.confidence.is_finite() || item.confidence < 0.50 {
            continue;
        }
        let text = item.text.replace(' ', "").replace('：', ":");
        if !text.contains("每日可完成") && !text.contains("每日完成") {
            continue;
        }
        let tail = text.split_once("每日可完成").map(|(_, v)| v)
            .or_else(|| text.split_once("每日完成").map(|(_, v)| v))?;
        let (done, total) = tail.split_once('/')?;
        let completed = done.trim_matches(|c: char| !c.is_ascii_digit()).parse::<u32>().ok()?;
        let total = total.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok()?;
        if total > 0 && completed <= total {
            return Some(DailyBrowseProgress { completed, total });
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BrowseCountdown {
    pub seconds_remaining: u32,
    pub x: f32,
    pub y: f32,
}

/// 从屏幕右下区域识别倒计时，避免把页面其他数字误认为任务倒计时。
/// 支持「12秒」「00:12」「0:12」和纯数字（纯数字需位于右下 30% 区域）。
pub fn detect_browse_countdown(
    boxes: &[OcrTextBox],
    width: u32,
    height: u32,
) -> Option<BrowseCountdown> {
    if width == 0 || height == 0 { return None; }
    boxes.iter()
        .filter(|b| b.confidence.is_finite() && b.confidence >= 0.50
            && b.left.is_finite() && b.top.is_finite()
            && b.width.is_finite() && b.height.is_finite()
            && b.width > 0.0 && b.height > 0.0
            && b.left >= width as f32 * 0.60
            && b.top >= height as f32 * 0.60
            && b.left + b.width <= width as f32
            && b.top + b.height <= height as f32)
        .filter_map(|b| {
            let raw = b.text.trim();
            let seconds = if let Some((m, s)) = raw.split_once(':') {
                let minutes = m.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok()?;
                let secs = s.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok()?;
                if secs >= 60 { return None; }
                minutes.checked_mul(60)?.checked_add(secs)?
            } else if raw.contains('秒') || raw.ends_with('s') || raw.ends_with('S') {
                let value = raw.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok()?;
                value
            } else if raw.chars().all(|c| c.is_ascii_digit()) {
                raw.parse::<u32>().ok()?
            } else {
                return None;
            };
            (seconds <= 3_600).then_some(BrowseCountdown {
                seconds_remaining: seconds,
                x: b.left + b.width / 2.0,
                y: b.top + b.height / 2.0,
            })
        })
        .min_by_key(|v| v.seconds_remaining)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowsePhase {
    WaitingForTaskCenter,
    ReadyToEnter,
    Browsing,
    ReadyToReturn,
    Finished,
    NeedsAttention,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BrowseAction {
    TapGoBrowse { x: f32, y: f32 },
    ScrollDown,
    TapBack { x: f32, y: f32 },
    Wait,
    StopDailyLimit,
    PauseForReview,
}

#[derive(Debug, Clone)]
pub struct QishuiBrowseFlow {
    phase: BrowsePhase,
    completed_at_start: u32,
    total: u32,
    last_scroll_ms: Option<u64>,
}

impl Default for QishuiBrowseFlow {
    fn default() -> Self {
        Self {
            phase: BrowsePhase::WaitingForTaskCenter,
            completed_at_start: 0,
            total: QISHUI_BROWSE_DAILY_LIMIT,
            last_scroll_ms: None,
        }
    }
}

impl QishuiBrowseFlow {
    pub fn phase(&self) -> BrowsePhase { self.phase }

    pub fn observe_task_center(&mut self, boxes: &[OcrTextBox], width: u32, height: u32) -> BrowseAction {
        let Some(progress) = parse_daily_browse_progress(boxes) else {
            self.phase = BrowsePhase::NeedsAttention;
            return BrowseAction::PauseForReview;
        };
        self.total = progress.total.min(QISHUI_BROWSE_DAILY_LIMIT);
        self.completed_at_start = progress.completed.min(self.total);
        if progress.is_complete() || self.completed_at_start >= QISHUI_BROWSE_DAILY_LIMIT {
            self.phase = BrowsePhase::Finished;
            return BrowseAction::StopDailyLimit;
        }
        if self.phase == BrowsePhase::Browsing || self.phase == BrowsePhase::ReadyToReturn {
            return BrowseAction::Wait;
        }
        let Some(button) = boxes.iter().filter(|b| b.confidence >= 0.50
            && b.text.contains("去逛逛")
            && b.left.is_finite() && b.top.is_finite()
            && b.width > 0.0 && b.height > 0.0
            && b.left >= 0.0 && b.top >= 0.0
            && b.left + b.width <= width as f32
            && b.top + b.height <= height as f32)
            .max_by(|a, b| a.confidence.total_cmp(&b.confidence)) else {
                self.phase = BrowsePhase::NeedsAttention;
                return BrowseAction::PauseForReview;
            };
        self.phase = BrowsePhase::ReadyToEnter;
        BrowseAction::TapGoBrowse { x: button.left + button.width / 2.0, y: button.top + button.height / 2.0 }
    }

    pub fn entered_browse_page(&mut self, now_ms: u64) {
        self.phase = BrowsePhase::Browsing;
        self.last_scroll_ms = Some(now_ms);
    }

    /// 每 3 秒滚动一次；只有右下角倒计时明确归零才准备返回。
    pub fn observe_browse_page(
        &mut self,
        boxes: &[OcrTextBox],
        width: u32,
        height: u32,
        now_ms: u64,
    ) -> BrowseAction {
        if self.phase != BrowsePhase::Browsing { return BrowseAction::Wait; }
        if let Some(countdown) = detect_browse_countdown(boxes, width, height) {
            if countdown.seconds_remaining == 0 {
                self.phase = BrowsePhase::ReadyToReturn;
                return self.back_action(boxes, width, height);
            }
        } else {
            // 倒计时短暂漏识别时不提前返回，继续等待下一帧。
            return BrowseAction::Wait;
        }
        if self.last_scroll_ms.is_none_or(|last| now_ms.saturating_sub(last) >= QISHUI_BROWSE_SCROLL_INTERVAL_MS) {
            self.last_scroll_ms = Some(now_ms);
            return BrowseAction::ScrollDown;
        }
        BrowseAction::Wait
    }

    pub fn back_action(&mut self, boxes: &[OcrTextBox], width: u32, height: u32) -> BrowseAction {
        let back = boxes.iter().filter(|b| b.confidence >= 0.50
            && (b.text.trim() == "返回" || b.text.trim() == "‹" || b.text.trim() == "〈" || b.text.trim() == "←")
            && b.left >= 0.0 && b.top >= 0.0
            && b.left + b.width <= width as f32
            && b.top + b.height <= height as f32
            && b.left + b.width / 2.0 <= width as f32 * 0.25
            && b.top <= height as f32 * 0.25)
            .max_by(|a, b| a.confidence.total_cmp(&b.confidence));
        if let Some(b) = back {
            BrowseAction::TapBack { x: b.left + b.width / 2.0, y: b.top + b.height / 2.0 }
        } else {
            self.phase = BrowsePhase::NeedsAttention;
            BrowseAction::PauseForReview
        }
    }

    pub fn returned_to_task_center(&mut self) {
        self.phase = BrowsePhase::WaitingForTaskCenter;
        self.last_scroll_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(text: &str, left: f32, top: f32) -> OcrTextBox {
        OcrTextBox { text: text.into(), confidence: 0.96, left, top, width: 70.0, height: 24.0 }
    }

    #[test]
    fn parses_daily_counter_and_stops_at_fifteen() {
        let boxes = vec![b("每日可完成 14/15", 10.0, 10.0)];
        assert_eq!(parse_daily_browse_progress(&boxes), Some(DailyBrowseProgress { completed: 14, total: 15 }));
        let mut flow = QishuiBrowseFlow::default();
        assert_eq!(flow.observe_task_center(&[b("每日可完成 15/15", 10.0, 10.0)], 400, 800), BrowseAction::StopDailyLimit);
    }

    #[test]
    fn enters_only_when_counter_and_button_are_both_visible() {
        let mut flow = QishuiBrowseFlow::default();
        let action = flow.observe_task_center(&[
            b("每日可完成 0/15", 10.0, 10.0),
            b("去逛逛", 120.0, 500.0),
        ], 400, 800);
        assert_eq!(action, BrowseAction::TapGoBrowse { x: 155.0, y: 512.0 });
    }

    #[test]
    fn zero_countdown_returns_only_when_top_left_back_is_detected() {\n        let mut flow = QishuiBrowseFlow::default();\n        flow.entered_browse_page(1_000);\n        let action = flow.observe_browse_page(&[\n            b("0秒", 300.0, 700.0),\n            b("返回", 8.0, 20.0),\n        ], 400, 800, 4_100);\n        assert_eq!(action, BrowseAction::TapBack { x: 43.0, y: 32.0 });\n        assert_eq!(flow.phase(), BrowsePhase::ReadyToReturn);\n    }\n\n    #[test]\n    fn scrolls_at_three_second_intervals_and_waits_for_zero_countdown() {
        let mut flow = QishuiBrowseFlow::default();
        flow.entered_browse_page(1_000);
        assert_eq!(flow.observe_browse_page(&[b("12秒", 300.0, 700.0)], 400, 800, 3_999), BrowseAction::Wait);
        assert_eq!(flow.observe_browse_page(&[b("9秒", 300.0, 700.0)], 400, 800, 4_000), BrowseAction::ScrollDown);
        assert_eq!(flow.observe_browse_page(&[b("0秒", 300.0, 700.0)], 400, 800, 4_100), BrowseAction::PauseForReview);
    }
}

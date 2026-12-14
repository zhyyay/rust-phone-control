//! 汽水音乐福利中心「去逛街」任务规划。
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

/// 从 OCR 框中提取 n/15。汽水音乐可能把「每日可完」与「成0/15次」拆成不同框，
/// 因此不再要求进度数字必须和「每日可完成」处于同一个 OCR 框。
pub fn parse_daily_browse_progress(boxes: &[OcrTextBox]) -> Option<DailyBrowseProgress> {
    let mut candidates = boxes.iter()
        .filter(|item| item.confidence.is_finite() && item.confidence >= 0.50)
        .filter_map(|item| {
            let text: String = item.text.chars().filter(|c| !c.is_whitespace()).collect();
            let (done, tail) = text.split_once('/')?;
            let completed = done.chars().rev().take_while(|c| c.is_ascii_digit())
                .collect::<String>().chars().rev().collect::<String>().parse::<u32>().ok()?;
            let total_text = tail.chars().take_while(|c| c.is_ascii_digit()).collect::<String>();
            let total = total_text.parse::<u32>().ok()?;
            (total == QISHUI_BROWSE_DAILY_LIMIT && completed <= total)
                .then_some(DailyBrowseProgress { completed, total })
        });
    if let Some(progress) = candidates.next() {
        return Some(progress);
    }

    // 数字本身也可能被 OCR 拆成多框/多行（例如「成0/」+「15次」）。
    let mut ordered: Vec<&OcrTextBox> = boxes.iter()
        .filter(|item| item.confidence.is_finite() && item.confidence >= 0.50)
        .collect();
    ordered.sort_by(|a, b| a.top.total_cmp(&b.top).then_with(|| a.left.total_cmp(&b.left)));
    let merged = ordered.iter()
        .map(|item| item.text.chars().filter(|c| !c.is_whitespace()).collect::<String>())
        .collect::<String>();
    let (before_slash, tail) = merged.split_once('/')?;
    let completed_text = before_slash.chars().rev().take_while(|c| c.is_ascii_digit())
        .collect::<String>().chars().rev().collect::<String>();
    let completed = completed_text.parse::<u32>().ok()?;
    let total_text = tail.chars().take_while(|c| c.is_ascii_digit()).collect::<String>();
    let total = total_text.parse::<u32>().ok()?;
    (total == QISHUI_BROWSE_DAILY_LIMIT && completed <= total)
        .then_some(DailyBrowseProgress { completed, total })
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
    AwaitingBrowsePage,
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
    browse_click_ms: Option<u64>,
    awaiting_progress_confirmation: bool,
}

impl Default for QishuiBrowseFlow {
    fn default() -> Self {
        Self {
            phase: BrowsePhase::WaitingForTaskCenter,
            completed_at_start: 0,
            total: QISHUI_BROWSE_DAILY_LIMIT,
            last_scroll_ms: None,
            browse_click_ms: None,
            awaiting_progress_confirmation: false,
        }
    }
}

impl QishuiBrowseFlow {
    pub fn phase(&self) -> BrowsePhase { self.phase }

    pub fn observe_task_center(&mut self, boxes: &[OcrTextBox], width: u32, height: u32) -> BrowseAction {
        // 先用任务标题锁定「逛街赚金币」卡片，再只在该卡片的纵向范围内找进度和按钮。
        let Some(title) = boxes.iter().filter(|b| b.confidence >= 0.50
            && b.text.replace(' ', "").contains("逛街赚金币")
            && b.left.is_finite() && b.top.is_finite() && b.width > 0.0 && b.height > 0.0)
            .min_by(|a, b| a.top.total_cmp(&b.top)) else {
                return if self.awaiting_progress_confirmation { BrowseAction::Wait } else {
                    self.phase = BrowsePhase::NeedsAttention;
                    BrowseAction::PauseForReview
                };
            };
        let card_bottom = boxes.iter()
            .filter(|b| b.top > title.top
                && (b.text.contains("看广告赚金币") || b.text.contains("连续刷视频赚金币")))
            .map(|b| b.top)
            .min_by(|a, b| a.total_cmp(b))
            .unwrap_or(height as f32);
        let in_card = |b: &&OcrTextBox| b.confidence.is_finite() && b.confidence >= 0.50
            && b.left.is_finite() && b.top.is_finite()
            && b.width.is_finite() && b.height.is_finite()
            && b.width > 0.0 && b.height > 0.0
            && b.left >= 0.0 && b.top >= title.top
            && b.top < card_bottom
            && b.left + b.width <= width as f32
            && b.top + b.height <= height as f32;
        let card_boxes: Vec<OcrTextBox> = boxes.iter().filter(in_card).cloned().collect();
        let Some(progress) = parse_daily_browse_progress(&card_boxes) else {
            return if self.awaiting_progress_confirmation { BrowseAction::Wait } else {
                self.phase = BrowsePhase::NeedsAttention;
                BrowseAction::PauseForReview
            };
        };
        self.total = progress.total;
        if self.awaiting_progress_confirmation {
            // 返回任务中心后，必须看到页面进度增加才允许下一轮点击，绝不本地自增。
            if progress.completed <= self.completed_at_start {
                return BrowseAction::Wait;
            }
            self.awaiting_progress_confirmation = false;
        }
        self.completed_at_start = progress.completed;
        if progress.is_complete() || progress.completed >= QISHUI_BROWSE_DAILY_LIMIT {
            self.phase = BrowsePhase::Finished;
            return BrowseAction::StopDailyLimit;
        }
        if self.phase == BrowsePhase::Browsing || self.phase == BrowsePhase::ReadyToReturn {
            return BrowseAction::Wait;
        }
        let Some(button) = card_boxes.iter().filter(|b| b.text.replace(' ', "").contains("去逛街"))
            .max_by(|a, b| a.confidence.total_cmp(&b.confidence)) else {
                self.phase = BrowsePhase::NeedsAttention;
                return BrowseAction::PauseForReview;
            };
        self.phase = BrowsePhase::ReadyToEnter;
        BrowseAction::TapGoBrowse { x: button.left + button.width / 2.0, y: button.top + button.height / 2.0 }
    }

    pub fn entered_browse_page(&mut self, now_ms: u64) {
        // 点击后先等待 2 秒，再通过「逛街得金币」确认广告浏览页；确认前绝不滑动。
        self.phase = BrowsePhase::AwaitingBrowsePage;
        self.browse_click_ms = Some(now_ms);
        self.last_scroll_ms = None;
    }

    /// 每 3 秒滚动一次；只有右下角倒计时明确归零才准备返回。
    pub fn observe_browse_page(
        &mut self,
        boxes: &[OcrTextBox],
        width: u32,
        height: u32,
        now_ms: u64,
    ) -> BrowseAction {
        if self.phase == BrowsePhase::AwaitingBrowsePage {
            let clicked_at = self.browse_click_ms.unwrap_or(now_ms);
            if now_ms.saturating_sub(clicked_at) < 2_000 {
                return BrowseAction::Wait;
            }
            // 「逛街得金币」可能被 OCR 拆成多个框，按 OCR 顺序拼接后再判断。
            let page_text = boxes.iter().map(|b| b.text.chars()
                .filter(|c| !c.is_whitespace()).collect::<String>())
                .collect::<String>();
            if !page_text.contains("逛街得金币") {
                return BrowseAction::Wait;
            }
            self.phase = BrowsePhase::Browsing;
            self.browse_click_ms = None;
            self.last_scroll_ms = Some(now_ms);
            if detect_browse_countdown(boxes, width, height)
                .is_some_and(|countdown| countdown.seconds_remaining == 0) {
                self.phase = BrowsePhase::ReadyToReturn;
                return self.back_action(boxes, width, height);
            }
            return BrowseAction::Wait;
        }
        if self.phase != BrowsePhase::Browsing { return BrowseAction::Wait; }
        if let Some(countdown) = detect_browse_countdown(boxes, width, height) {
            if countdown.seconds_remaining == 0 {
                self.phase = BrowsePhase::ReadyToReturn;
                return self.back_action(boxes, width, height);
            }
        } else {
            // 浏览过程中倒计时短暂漏识别时不执行拖动，也不提前返回。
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
        self.browse_click_ms = None;
        self.awaiting_progress_confirmation = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(text: &str, left: f32, top: f32) -> OcrTextBox {
        OcrTextBox { text: text.into(), confidence: 0.96, left, top, width: 70.0, height: 24.0 }
    }

    #[test]
    fn parses_daily_progress_when_description_is_split_across_ocr_boxes() {
        let boxes = vec![b("每日可完", 10.0, 335.0), b("成0/15次", 10.0, 360.0)];
        assert_eq!(parse_daily_browse_progress(&boxes), Some(DailyBrowseProgress { completed: 0, total: 15 }));
    }

    #[test]
    fn parses_progress_when_counter_itself_is_split_between_ocr_boxes() {
        let boxes = vec![
            b("逛街赚金币", 10.0, 300.0),
            b("每日可完", 10.0, 335.0),
            b("成0/", 10.0, 360.0),
            b("15次", 10.0, 385.0),
        ];
        assert_eq!(parse_daily_browse_progress(&boxes), Some(DailyBrowseProgress { completed: 0, total: 15 }));
    }

    #[test]
    fn parses_daily_counter_and_stops_at_fifteen() {
        let boxes = vec![b("每日可完成 14/15", 10.0, 10.0)];
        assert_eq!(parse_daily_browse_progress(&boxes), Some(DailyBrowseProgress { completed: 14, total: 15 }));
        let mut flow = QishuiBrowseFlow::default();
        assert_eq!(flow.observe_task_center(&[
            b("逛街赚金币最高5000", 10.0, 300.0),
            b("成15/15次", 10.0, 390.0),
        ], 400, 800), BrowseAction::StopDailyLimit);
    }

    #[test]
    fn enters_only_when_counter_and_button_are_both_visible() {
        let mut flow = QishuiBrowseFlow::default();
        let action = flow.observe_task_center(&[
            b("逛街赚金币最高5000", 10.0, 300.0),
            b("浏览低价商品30秒即得232金币，每日可完", 10.0, 335.0),
            b("去逛街", 260.0, 365.0),
            b("成0/15次", 10.0, 390.0),
            b("看广告赚金币●442", 10.0, 440.0),
            b("去完成", 260.0, 470.0),
            b("本次得442金币，已完成0次", 10.0, 500.0),
        ], 400, 800);
        assert_eq!(action, BrowseAction::TapGoBrowse { x: 295.0, y: 377.0 });
    }

    #[test]
    fn waits_for_page_counter_to_increase_after_return() {
        let mut flow = QishuiBrowseFlow::default();
        let initial = [
            b("逛街赚金币最高5000", 10.0, 300.0),
            b("去逛街", 260.0, 365.0),
            b("成0/15次", 10.0, 390.0),
        ];
        assert!(matches!(flow.observe_task_center(&initial, 400, 800), BrowseAction::TapGoBrowse { .. }));
        flow.entered_browse_page(1_000);
        flow.returned_to_task_center();
        assert_eq!(flow.observe_task_center(&initial, 400, 800), BrowseAction::Wait);
        let updated = [
            b("逛街赚金币最高5000", 10.0, 300.0),
            b("去逛街", 260.0, 365.0),
            b("成1/15次", 10.0, 390.0),
        ];
        assert!(matches!(flow.observe_task_center(&updated, 400, 800), BrowseAction::TapGoBrowse { .. }));
    }

    #[test]
    fn zero_countdown_returns_only_after_ad_page_confirmation_and_top_left_back() {
        let mut flow = QishuiBrowseFlow::default();
        flow.entered_browse_page(1_000);
        let _ = flow.observe_browse_page(&[b("逛街得金币", 10.0, 20.0)], 400, 800, 1_500);
        let action = flow.observe_browse_page(&[
            b("逛街得金币", 10.0, 20.0),
            b("0秒", 300.0, 700.0),
            b("返回", 8.0, 20.0),
        ], 400, 800, 3_100);
        assert_eq!(action, BrowseAction::TapBack { x: 43.0, y: 32.0 });
        assert_eq!(flow.phase(), BrowsePhase::ReadyToReturn);
    }

    #[test]
    fn waits_two_seconds_and_confirms_browse_ad_page_before_scrolling() {
        let mut flow = QishuiBrowseFlow::default();
        flow.entered_browse_page(1_000);
        assert_eq!(flow.observe_browse_page(&[b("逛街得金币", 10.0, 20.0)], 400, 800, 2_999), BrowseAction::Wait);
        assert_eq!(flow.phase(), BrowsePhase::AwaitingBrowsePage);
        assert_eq!(flow.observe_browse_page(&[b("福利中心", 10.0, 20.0)], 400, 800, 3_000), BrowseAction::Wait);
        assert_eq!(flow.phase(), BrowsePhase::AwaitingBrowsePage);
        assert_eq!(flow.observe_browse_page(&[
            b("逛街得", 10.0, 20.0), b("金币", 90.0, 20.0), b("12秒", 300.0, 700.0)
        ], 400, 800, 3_100), BrowseAction::Wait);
        assert_eq!(flow.phase(), BrowsePhase::Browsing);
        assert_eq!(flow.observe_browse_page(&[b("9秒", 300.0, 700.0)], 400, 800, 6_099), BrowseAction::Wait);
        assert_eq!(flow.observe_browse_page(&[b("6秒", 300.0, 700.0)], 400, 800, 6_100), BrowseAction::ScrollDown);
    }
}

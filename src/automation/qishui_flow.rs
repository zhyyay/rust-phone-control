//! 汽水音乐广告状态机与 OCR 动作规划。
//! 只根据当前手机截图中的 OCR 框规划动作；执行仍由已绑定的 BLE HID 完成。

use phone_automation::OcrTextBox;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QishuiAdState {
    RetentionPopup,
    LiveCancelPrompt,
    RewardSuccess,
    RewardClaim,
    Entry,
    AdPlaying,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QishuiActionKind {
    ContinueWatching,
    RetentionClaimReward,
    CancelLiveEntry,
    ExitLiveRoom,
    ConfirmExitLiveRoom,
    CloseRewardSuccess,
    ClaimReward,
    EnterAd,
    GoSignIn,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QishuiAction {
    pub state: QishuiAdState,
    pub kind: QishuiActionKind,
    pub label: String,
    pub x: f32,
    pub y: f32,
    pub confidence: f32,
}

fn valid(item: &OcrTextBox, width: u32, height: u32) -> bool {
    item.confidence.is_finite()
        && item.confidence >= 0.55
        && item.left.is_finite()
        && item.top.is_finite()
        && item.width.is_finite()
        && item.height.is_finite()
        && item.width > 0.0
        && item.height > 0.0
        && item.left >= 0.0
        && item.top >= 0.0
        && item.left + item.width <= width as f32
        && item.top + item.height <= height as f32
}

fn find<'a>(boxes: &'a [OcrTextBox], label: &str, width: u32, height: u32) -> Option<&'a OcrTextBox> {
    boxes.iter()
        .filter(|item| valid(item, width, height) && item.text.contains(label))
        .max_by(|a, b| a.confidence.total_cmp(&b.confidence))
}

fn center(item: &OcrTextBox) -> (f32, f32) {
    (item.left + item.width / 2.0, item.top + item.height / 2.0)
}

fn action(item: &OcrTextBox, label: &str, state: QishuiAdState, kind: QishuiActionKind, x: f32, y: f32) -> QishuiAction {
    QishuiAction { state, kind, label: label.to_owned(), x, y, confidence: item.confidence }
}

/// 按参考 qishui-ad-watcher 的优先级规划当前帧唯一动作：
/// 坚持退出 > 直播取消 > 领取成功关闭 > 领取奖励 > 领时长入口。
pub fn plan_qishui_action(boxes: &[OcrTextBox], width: u32, height: u32) -> Option<QishuiAction> {
    if width == 0 || height == 0 { return None; }

    // The retention offer can be OCR'd as several boxes, e.g.
    // “再看2个视频提前得” + “第28日免费听”. Do not rely only on the
    // “坚持退出” button being recognized: otherwise “领取奖励” is mistaken
    // for a normal ad reward and the return-to-ad transition is not tracked.
    let retention_text = boxes.iter()
        .filter(|item| valid(item, width, height))
        .map(|item| item.text.as_str())
        .collect::<String>();
    let has_retention_offer = retention_text.contains("再看")
        && retention_text.contains("视频")
        && retention_text.contains("免费听");
    if find(boxes, "坚持退出", width, height).is_some() || has_retention_offer {
        if let Some(item) = find(boxes, "继续观看", width, height) {
            let (x, y) = center(item);
            return Some(action(item, "继续观看", QishuiAdState::RetentionPopup, QishuiActionKind::ContinueWatching, x, y));
        }
        if let Some(item) = find(boxes, "领取奖励", width, height) {
            let (x, y) = center(item);
            return Some(action(item, "领取奖励", QishuiAdState::RetentionPopup, QishuiActionKind::RetentionClaimReward, x, y));
        }
        return None;
    }

    if let Some(item) = find(boxes, "退出不看了", width, height)
        .or_else(|| find(boxes, "不看了", width, height))
    {
        let (x, y) = center(item);
        return Some(action(item, "退出不看了", QishuiAdState::LiveCancelPrompt, QishuiActionKind::ConfirmExitLiveRoom, x, y));
    }

    // Live prompt may be two OCR boxes or one merged string such as
    // “4s后进入直播间取消”. Only click Cancel when the live-entry prompt is present.
    let live_prompt = boxes.iter().find(|item| valid(item, width, height)
        && (item.text.contains("进入直播间") || item.text.contains("直播间")));
    if let Some(prompt) = live_prompt {
        if let Some(cancel) = find(boxes, "取消", width, height) {
            let (x, y) = if cancel.text.contains("进入直播间") || cancel.text.contains("后进入") {
                let chars = cancel.text.chars().count().max(1) as f32;
                let cancel_pos = cancel.text.rfind("取消").map(|s| cancel.text[..s].chars().count()).unwrap_or(0) as f32;
                (
                    cancel.left + cancel.width * (cancel_pos + 1.0) / chars,
                    cancel.top + cancel.height / 2.0,
                )
            } else {
                center(cancel)
            };
            return Some(action(cancel, "取消", QishuiAdState::LiveCancelPrompt, QishuiActionKind::CancelLiveEntry, x, y));
        }
        if prompt.text.contains("取消") {
            let chars = prompt.text.chars().count().max(1) as f32;
            let cancel_pos = prompt.text.rfind("取消").map(|s| prompt.text[..s].chars().count()).unwrap_or(0) as f32;
            let x = prompt.left + prompt.width * (cancel_pos + 1.0) / chars;
            let y = prompt.top + prompt.height / 2.0;
            return Some(action(prompt, "取消（合并识别）", QishuiAdState::LiveCancelPrompt, QishuiActionKind::CancelLiveEntry, x, y));
        }
    }

    // If already inside a live room, prefer an OCR-detected close glyph.
    // Otherwise use the right edge of the visible Follow control as the same
    // visual anchor used by the reference watcher; never use a screen constant.
    let has_reward_success = boxes.iter().any(|item| valid(item, width, height)
        && (item.text.contains("领取成功") || item.text.contains("奖励已到账") || item.text.contains("金币已到账")));
    let has_live_chat_marker = boxes.iter().any(|item| valid(item, width, height)
        && (item.text.contains("说点什么") || item.text.contains("本场点赞")));
    let has_follow_and_live_marker = find(boxes, "关注", width, height).is_some()
        && boxes.iter().any(|item| valid(item, width, height)
            && (item.text.contains("本场点赞") || item.text.contains("直播中")));
    let in_live_room = !has_reward_success && (has_live_chat_marker || has_follow_and_live_marker);
    if in_live_room {
        if let Some(item) = boxes.iter().filter(|item| valid(item, width, height)
            && item.left / width as f32 >= 0.68
            && item.top / height as f32 <= 0.42
            && matches!(item.text.trim(), "×" | "x" | "X" | "✕" | "✖"))
            .max_by(|a, b| a.confidence.total_cmp(&b.confidence))
        {
            let (x, y) = center(item);
            return Some(action(item, "直播间关闭", QishuiAdState::LiveCancelPrompt, QishuiActionKind::ExitLiveRoom, x, y));
        }
        // Method 1: viewer count (3-5 digits) in the top 15%, then +40px.
        if let Some(item) = boxes.iter().filter(|item| valid(item, width, height)
            && item.text.chars().all(|ch| ch.is_ascii_digit())
            && (3..=5).contains(&item.text.len())
            && item.top + item.height / 2.0 < height as f32 * 0.15)
            .max_by(|a, b| a.confidence.total_cmp(&b.confidence))
        {
            let x = (item.left + item.width + 40.0).clamp(0.0, width as f32 - 1.0);
            let y = item.top + item.height / 2.0;
            return Some(action(item, "直播间退出区域（观众数右侧）", QishuiAdState::LiveCancelPrompt, QishuiActionKind::ExitLiveRoom, x, y));
        }
        // Method 2: follow button right side +200px.
        if let Some(item) = find(boxes, "关注", width, height) {
            let x = (item.left + item.width + 200.0).clamp(0.0, width as f32 - 1.0);
            let y = item.top + item.height / 2.0;
            return Some(action(item, "直播间退出区域（关注按钮右侧）", QishuiAdState::LiveCancelPrompt, QishuiActionKind::ExitLiveRoom, x, y));
        }
        // Method 3: same fallback ratio as the reference watcher.
        return Some(QishuiAction {
            state: QishuiAdState::LiveCancelPrompt,
            kind: QishuiActionKind::ExitLiveRoom,
            label: "直播间退出区域（右上角兜底）".to_owned(),
            x: width as f32 * 0.90,
            y: height as f32 * 0.10,
            confidence: 0.0,
        });
    }

    if let Some(item) = boxes.iter().filter(|item| valid(item, width, height)
        && (item.text.contains("领取成功") || item.text.contains("奖励已到账") || item.text.contains("金币已到账")))
        .max_by(|a, b| a.confidence.total_cmp(&b.confidence))
    {
        // The user only needs the pointer to land inside the success banner.
        // Aim at the center of the OCR-detected “领取成功” region rather than
        // guessing the close glyph position at the edge of the text box.
        let (x, y) = center(item);
        return Some(action(item, "领取成功区域", QishuiAdState::RewardSuccess, QishuiActionKind::CloseRewardSuccess, x, y));
    }

    if let Some(item) = find(boxes, "领取奖励", width, height) {
        let (x, y) = center(item);
        return Some(action(item, "领取奖励", QishuiAdState::RewardClaim, QishuiActionKind::ClaimReward, x, y));
    }

    for label in ["领时长", "领取时长", "继续领"] {
        if let Some(item) = find(boxes, label, width, height) {
            let (x, y) = center(item);
            return Some(action(item, label, QishuiAdState::Entry, QishuiActionKind::EnterAd, x, y));
        }
    }
    None
}

/// 任务一达到免费听 30 天后，只寻找明确的「去签到」按钮；不再执行广告/领时长动作。
pub fn plan_qishui_sign_in_action(
    boxes: &[OcrTextBox],
    width: u32,
    height: u32,
) -> Option<QishuiAction> {
    if width == 0 || height == 0 { return None; }
    let item = find(boxes, "去签到", width, height)?;
    let (x, y) = center(item);
    Some(action(item, "去签到", QishuiAdState::Entry, QishuiActionKind::GoSignIn, x, y))
}

/// 判断广告最后 5 秒的倒计时。此阶段汽水音乐可能隐藏 iOS 鼠标圆点，
/// 自动化应保留上一次有效指针坐标，不再把圆点检测失败视为校准失败。
pub fn qishui_final_countdown_active(boxes: &[OcrTextBox]) -> bool {
    boxes.iter().any(|item| {
        let text = item.text.to_ascii_lowercase();
        if text.contains('秒') || text.contains("sec") || text.ends_with('s') {
            let mut value = 0u32;
            let mut in_number = false;
            for ch in text.chars() {
                if let Some(digit) = ch.to_digit(10) {
                    value = value.saturating_mul(10).saturating_add(digit);
                    in_number = true;
                } else if in_number {
                    if value <= 5 {
                        return true;
                    }
                    value = 0;
                    in_number = false;
                }
            }
            if in_number && value <= 5 {
                return true;
            }
        }
        text.split_once(':')
            .and_then(|(_, seconds)| {
                let digits: String = seconds.chars().take_while(|ch| ch.is_ascii_digit()).collect();
                digits.parse::<u32>().ok()
            })
            .is_some_and(|seconds| seconds <= 5)
    })
}

/// 快速扫描只用于直播入口倒计时，避免普通广告一直高频 OCR。
pub fn qishui_scan_interval_ms(boxes: &[OcrTextBox], normal_ms: u64) -> u64 {
    if boxes.iter().any(|item| item.text.contains("进入直播间") && item.text.chars().any(|ch| ch.is_ascii_digit()))
        || boxes.iter().any(|item| item.text.contains("直播间") && item.text.contains("取消"))
    {
        300
    } else {
        normal_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(text: &str, left: f32) -> OcrTextBox {
        OcrTextBox { text: text.into(), confidence: 0.96, left, top: 80.0, width: 100.0, height: 30.0 }
    }

    #[test]
    fn retention_dialog_has_global_priority_and_prefers_continue() {
        let boxes = vec![b("领时长", 10.0), b("坚持退出", 120.0), b("继续观看", 240.0), b("领取奖励", 360.0)];
        let plan = plan_qishui_action(&boxes, 500, 900).unwrap();
        assert_eq!(plan.kind, QishuiActionKind::ContinueWatching);
    }

    #[test]
    fn retention_dialog_falls_back_to_claim_reward() {
        let boxes = vec![b("坚持退出", 120.0), b("领取奖励", 240.0)];
        assert_eq!(plan_qishui_action(&boxes, 500, 900).unwrap().kind, QishuiActionKind::RetentionClaimReward);
    }

    #[test]
    fn retention_offer_is_detected_without_the_exit_button_text() {
        let boxes = vec![
            b("再看2个视频提前得", 80.0),
            b("第28日免费听", 190.0),
            b("领取奖励", 300.0),
        ];
        let plan = plan_qishui_action(&boxes, 500, 900).unwrap();
        assert_eq!(plan.kind, QishuiActionKind::RetentionClaimReward);
        assert_eq!(plan.label, "领取奖励");
    }

    #[test]
    fn live_cancel_precedes_reward_success() {
        let boxes = vec![b("5s后进入直播间取消", 100.0), b("领取成功×", 300.0)];
        let plan = plan_qishui_action(&boxes, 500, 900).unwrap();
        assert_eq!(plan.kind, QishuiActionKind::CancelLiveEntry);
        assert!(plan.x > 180.0, "merged cancel target should be on the right side: {}", plan.x);
    }

    #[test]
    fn live_room_exit_confirmation_is_clicked_before_normal_controls() {
        let boxes = vec![b("退出不看了", 300.0), b("领时长", 10.0)];
        assert_eq!(plan_qishui_action(&boxes, 500, 900).unwrap().kind, QishuiActionKind::ConfirmExitLiveRoom);
    }

    #[test]
    fn reward_success_precedes_claim_button() {
        let boxes = vec![b("领取成功×", 100.0), b("领取奖励", 300.0)];
        assert_eq!(plan_qishui_action(&boxes, 500, 900).unwrap().kind, QishuiActionKind::CloseRewardSuccess);
    }

    #[test]
    fn reward_claim_precedes_entry() {
        let boxes = vec![b("领时长", 10.0), b("领取奖励", 200.0)];
        assert_eq!(plan_qishui_action(&boxes, 500, 900).unwrap().kind, QishuiActionKind::ClaimReward);
    }

    #[test]
    fn sign_in_is_only_planned_for_a_valid_go_sign_in_ocr_box() {
        let boxes = vec![b("去签到", 180.0)];
        let action = plan_qishui_sign_in_action(&boxes, 500, 900).unwrap();
        assert_eq!(action.kind, QishuiActionKind::GoSignIn);
        assert_eq!(action.label, "去签到");
        assert_eq!(action.x, 230.0);
        assert_eq!(action.y, 95.0);
    }

    #[test]
    fn sign_in_planner_does_not_click_unrelated_or_out_of_bounds_text() {
        assert!(plan_qishui_sign_in_action(&[b("签到提醒", 180.0)], 500, 900).is_none());
        let mut outside = b("去签到", 480.0);
        outside.width = 100.0;
        assert!(plan_qishui_sign_in_action(&[outside], 500, 900).is_none());
    }

    #[test]
    fn final_ad_countdown_suppresses_visual_cursor_tracking_only_at_five_seconds_or_less() {
        assert!(qishui_final_countdown_active(&[b("剩余 5 秒", 0.0)]));
        assert!(qishui_final_countdown_active(&[b("4s", 0.0)]));
        assert!(qishui_final_countdown_active(&[b("00:05", 0.0)]));
        assert!(qishui_final_countdown_active(&[b("00:00", 0.0)]));
        assert!(!qishui_final_countdown_active(&[b("剩余 6 秒", 0.0)]));
        assert!(!qishui_final_countdown_active(&[b("广告播放中 25 秒", 0.0)]));
    }

    #[test]
    fn countdown_uses_fast_polling_only_for_live_prompt() {
        assert_eq!(qishui_scan_interval_ms(&[b("4s后进入直播间取消", 0.0)], 3000), 300);
        assert_eq!(qishui_scan_interval_ms(&[b("广告播放中 12 秒", 0.0)], 3000), 3000);
    }
}

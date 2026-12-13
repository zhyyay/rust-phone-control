use crate::{PageAnalysis, PageKind, TaskStatus};

/// 将现有 OCR 识别出的页面文字转换为汽水音乐任务状态。
#[derive(Debug, Default, Clone, Copy)]
pub struct QishuiAnalyzer;

impl QishuiAnalyzer {
    pub fn new() -> Self {
        Self
    }

    pub fn analyze(&self, ocr_text: &str) -> PageAnalysis {
        let normalized = normalize(ocr_text);
        if normalized.is_empty() {
            return PageAnalysis::default();
        }

        let mut evidence = Vec::new();
        // Keep the same four page-state branches as qishui-ad-watcher:
        // IDLE -> AD_PLAYING / LIVE_ROOM -> REWARD_POPUP.
        // A reward-success label means the reward page is visible; it does
        // not mean this whole task has completed.
        let is_retention_popup = normalized.contains("坚持退出")
            || (normalized.contains("再看")
                && normalized.contains("视频")
                && normalized.contains("免费听"));
        let (page, task_status, confidence) =
            if is_retention_popup {
                // The retention offer may be OCR'd as separate boxes or one merged line:
                // “再看2个视频提前得第28日免费听”. Detect it even if “坚持退出” is missed.
                evidence.push("检测到挽留奖励弹窗：识别「再看…视频…免费听」或「坚持退出」提示".to_owned());
                (PageKind::ContinueWatchingPopup, TaskStatus::AwaitingUserConfirmation, 0.97)
            } else if contains_any(&normalized, &["今日任务已完成", "今日任务完成", "明日再来", "今日收益已领完"])
                && !contains_any(&normalized, &["去逛街", "去完成", "去领取", "继续领", "领时长", "领取时长"])
            {
                evidence.push("检测到今日任务已结束或达到每日上限，且当前画面未发现其他可执行入口".to_owned());
                (PageKind::DailyLimitReached, TaskStatus::DailyLimitReached, 0.96)
            } else if contains_any(&normalized, &["领取成功", "奖励已到账", "金币已到账", "已成功领取"]) {
                evidence.push("检测到领取成功/奖励到账提示；与「领取奖励」按钮分开识别".to_owned());
                (PageKind::RewardSuccessPopup, TaskStatus::AwaitingUserConfirmation, 0.96)
            } else if contains_any(&normalized, &["直播间", "直播中", "进入直播间", "主播正在直播", "直播已开始", "说点什么", "本场点赞"]) {
                evidence.push("检测到直播间页面".to_owned());
                (PageKind::LiveRoom, TaskStatus::InProgress, 0.93)
            } else if contains_any(&normalized, &["领取奖励", "待领取"]) {
                evidence.push("检测到奖励领取按钮/待领取页面，等待用户确认".to_owned());
                (PageKind::RewardActionPopup, TaskStatus::AwaitingUserConfirmation, 0.94)
            } else if contains_any(&normalized, &["广告播放中", "正在观看广告", "正在播放广告", "广告剩余", "跳过广告", "视频广告", "广告倒计时", "秒后可领取"]) {
                evidence.push("检测到广告播放页面".to_owned());
                (PageKind::AdPlaying, TaskStatus::InProgress, 0.91)
            } else if contains_any(&normalized, &["领时长", "领取时长", "继续领", "看广告得金币", "观看广告得金币", "观看视频赚金币", "看视频赚金币", "去完成"]) {
                evidence.push("检测到任务入口，当前处于等待入口/空闲状态".to_owned());
                (PageKind::Idle, TaskStatus::WaitingForUser, 0.88)
            } else if contains_any(&normalized, &["任务中心", "每日任务", "金币任务", "赚金币"]) {
                evidence.push("检测到任务中心页面".to_owned());
                (PageKind::TaskCenter, TaskStatus::NotStarted, 0.84)
            } else if contains_any(&normalized, &["汽水音乐", "推荐", "音乐", "播放"]) {
                evidence.push("检测到汽水音乐主页面文字".to_owned());
                (PageKind::Home, TaskStatus::Unknown, 0.65)
            } else {
                (PageKind::Unknown, TaskStatus::Unknown, 0.0)
            };

        let coin_balance = extract_coin_balance(&normalized);
        if coin_balance.is_some() {
            evidence.push("识别到金币相关数字".to_owned());
        }

        PageAnalysis {
            page,
            task_status,
            coin_balance,
            evidence,
            confidence,
            requires_user_confirmation: matches!(
                task_status,
                TaskStatus::WaitingForUser | TaskStatus::AwaitingUserConfirmation
            ),
        }
    }
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>()
}

fn contains_any(text: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|keyword| text.contains(keyword))
}

/// 从“金币余额 123”“123 金币”等 OCR 文本中提取余额。
/// 只在“金币”附近查找数字，避免把页面上的任意数字误当余额。
fn extract_coin_balance(text: &str) -> Option<u64> {
    for (index, _) in text.match_indices("金币") {
        let after = text.get(index + "金币".len()..)?;
        if let Some(value) = first_number(after.chars().take(18).collect::<String>().as_str()) {
            return Some(value);
        }

        // Count Unicode characters rather than subtracting bytes: OCR text contains
        // Chinese characters, and an arbitrary byte offset could split UTF-8.
        let before = text[..index]
            .chars()
            .rev()
            .take(18)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        if let Some(value) = last_number(&before) {
            return Some(value);
        }
    }
    None
}

fn first_number(text: &str) -> Option<u64> {
    let digits = text.chars().skip_while(|ch| !ch.is_ascii_digit())
        .take_while(|ch| ch.is_ascii_digit()).collect::<String>();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

fn last_number(text: &str) -> Option<u64> {
    let mut groups = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            groups.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups.last()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PageKind, TaskStatus};

    #[test]
    fn detects_task_center() {
        let result = QishuiAnalyzer::new().analyze("汽水音乐\n任务中心\n每日任务");
        assert_eq!(result.page, PageKind::TaskCenter);
        assert_eq!(result.task_status, TaskStatus::NotStarted);
    }

    #[test]
    fn detects_ad_task_without_triggering_it() {
        let result = QishuiAnalyzer::new().analyze("看广告得金币 去完成");
        assert_eq!(result.page, PageKind::Idle);
        assert!(result.requires_user_confirmation);
    }

    #[test]
    fn detects_reward_confirmation() {
        let result = QishuiAnalyzer::new().analyze("今日奖励\n待领取\n金币");
        assert_eq!(result.page, PageKind::RewardActionPopup);
        assert_eq!(result.task_status, TaskStatus::AwaitingUserConfirmation);
    }

    #[test]
    fn detects_completed_and_daily_limit_states() {
        let analyzer = QishuiAnalyzer::new();
        assert_eq!(analyzer.analyze("领取成功，金币已到账").page, PageKind::RewardSuccessPopup);
        assert_eq!(analyzer.analyze("领取成功，金币已到账").task_status, TaskStatus::AwaitingUserConfirmation);
        assert_eq!(analyzer.analyze("今日任务已完成，明日再来").task_status, TaskStatus::DailyLimitReached);
    }

    #[test]
    fn available_task_entries_override_global_daily_limit_detection() {
        let analyzer = QishuiAnalyzer::new();
        let result = analyzer.analyze("今日收益已领完 去逛街 去完成 去领取 每日可完成11/15");
        assert_ne!(result.page, PageKind::DailyLimitReached);
        assert_ne!(result.task_status, TaskStatus::DailyLimitReached);
    }

    #[test]
    fn follows_reference_watcher_page_states() {
        let analyzer = QishuiAnalyzer::new();
        assert_eq!(analyzer.analyze("领时长 继续领").page, PageKind::Idle);
        assert_eq!(analyzer.analyze("广告播放中 还有 12 秒").page, PageKind::AdPlaying);
        assert_eq!(analyzer.analyze("直播间 主播正在直播").page, PageKind::LiveRoom);
        assert_eq!(analyzer.analyze("领取成功").page, PageKind::RewardSuccessPopup);
    }

    #[test]
    fn reward_success_and_reward_action_are_distinct_pages() {
        let analyzer = QishuiAnalyzer::new();
        let success = analyzer.analyze("领取成功，金币已到账");
        assert_eq!(success.page, PageKind::RewardSuccessPopup);
        assert_eq!(success.task_status, TaskStatus::AwaitingUserConfirmation);
        let action = analyzer.analyze("今日奖励 领取奖励");
        assert_eq!(action.page, PageKind::RewardActionPopup);
        assert_eq!(action.task_status, TaskStatus::AwaitingUserConfirmation);
    }

    #[test]
    fn detects_retention_offer_from_free_listen_day_message() {
        let result = QishuiAnalyzer::new()
            .analyze("再看2个视频提前得 第28日免费听 领取奖励 坚持退出");
        assert_eq!(result.page, PageKind::ContinueWatchingPopup);
        assert_eq!(result.task_status, TaskStatus::AwaitingUserConfirmation);
    }

    #[test]
    fn detects_retention_offer_even_when_exit_button_is_missed() {
        let result = QishuiAnalyzer::new()
            .analyze("再看2个视频提前得 第28日免费听 领取奖励");
        assert_eq!(result.page, PageKind::ContinueWatchingPopup);
        assert_eq!(result.task_status, TaskStatus::AwaitingUserConfirmation);
    }

    #[test]
    fn continue_watching_dialog_has_global_priority() {
        let analyzer = QishuiAnalyzer::new();
        let result = analyzer.analyze("广告播放中 坚持退出 继续观看 领取奖励");
        assert_eq!(result.page, PageKind::ContinueWatchingPopup);
        assert_eq!(result.task_status, TaskStatus::AwaitingUserConfirmation);
        assert!(result.requires_user_confirmation);
    }

    #[test]
    fn reward_page_is_not_mistaken_for_whole_task_completion() {
        let result = QishuiAnalyzer::new().analyze("领取成功，金币已到账");
        assert_eq!(result.page, PageKind::RewardSuccessPopup);
        assert_eq!(result.task_status, TaskStatus::AwaitingUserConfirmation);
    }

    #[test]
    fn extracts_balance_near_coin_label() {
        let analyzer = QishuiAnalyzer::new();
        assert_eq!(analyzer.analyze("金币余额：12345").coin_balance, Some(12345));
        assert_eq!(analyzer.analyze("余额 6789 金币").coin_balance, Some(6789));
    }

    #[test]
    fn unknown_text_stays_unknown() {
        let result = QishuiAnalyzer::new().analyze("欢迎使用，请选择歌曲");
        assert_eq!(result.page, PageKind::Unknown);
        assert_eq!(result.confidence, 0.0);
    }
}

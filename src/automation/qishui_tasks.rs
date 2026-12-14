//! 汽水音乐可独立测试的任务入口与 OCR 规划。
//!
//! 监听只产生观察结果，不产生输入动作；领时长与去签到分别使用独立规划器。
//! 真正的 BLE 点击仍由 UI 任务循环在校验投屏与绑定状态后执行。

use phone_automation::OcrTextBox;

use super::{HomeMetrics, QishuiAction, plan_qishui_action, plan_qishui_sign_in_action};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QishuiTaskKind {
    Listen,
    ClaimDuration,
    CheckIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QishuiObservation {
    pub recognized_text: Vec<String>,
    pub free_listen_duration: Option<String>,
    pub free_listen_days: Option<u32>,
    pub claim_entry_detected: bool,
    pub sign_in_entry_detected: bool,
    pub claim_completed: bool,
}

impl QishuiObservation {
    /// 纯观察：只读取 OCR，不规划点击。
    pub fn from_ocr(boxes: &[OcrTextBox], width: u32, height: u32) -> Self {
        let recognized_text = boxes.iter()
            .filter(|item| item.confidence >= 0.55)
            .map(|item| item.text.trim().to_owned())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>();
        let metrics = HomeMetrics::from_ocr_boxes(boxes);
        let claim_entry_detected = super::plan_qishui_action(boxes, width, height)
            .is_some_and(|action| action.kind == super::QishuiActionKind::EnterAd);
        let sign_in_entry_detected = plan_qishui_sign_in_action(boxes, width, height).is_some();
        Self {
            recognized_text,
            free_listen_duration: metrics.free_listen_duration.clone(),
            free_listen_days: metrics.free_listen_days,
            claim_entry_detected,
            sign_in_entry_detected,
            claim_completed: metrics.free_listen_limit_reached(),
        }
    }
}

/// 领时长任务规划。达到 30 天后立即返回 None，不再产生任何点击动作。
pub fn plan_claim_duration_task(
    boxes: &[OcrTextBox],
    width: u32,
    height: u32,
) -> Option<QishuiAction> {
    if HomeMetrics::from_ocr_boxes(boxes).free_listen_limit_reached() {
        return None;
    }
    plan_qishui_action(boxes, width, height)
}

/// 去签到任务规划。只接受 OCR 明确识别到的「去签到」区域。
pub fn plan_check_in_task(
    boxes: &[OcrTextBox],
    width: u32,
    height: u32,
) -> Option<QishuiAction> {
    plan_qishui_sign_in_action(boxes, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::QishuiActionKind;

    fn b(text: &str, left: f32, top: f32) -> OcrTextBox {
        OcrTextBox {
            text: text.to_owned(),
            confidence: 0.96,
            left,
            top,
            width: 100.0,
            height: 30.0,
        }
    }

    #[test]
    fn listen_observation_never_returns_an_action() {
        let boxes = vec![b("领时长", 20.0, 100.0), b("去签到", 140.0, 100.0)];
        let observation = QishuiObservation::from_ocr(&boxes, 500, 900);
        assert!(observation.claim_entry_detected);
        assert!(observation.sign_in_entry_detected);
        assert!(observation.recognized_text.iter().any(|text| text == "领时长"));
    }

    #[test]
    fn claim_duration_only_plans_entry_when_ocr_detects_it() {
        let boxes = vec![b("领时长", 20.0, 100.0)];
        assert_eq!(
            plan_claim_duration_task(&boxes, 500, 900).unwrap().kind,
            QishuiActionKind::EnterAd
        );
        assert!(plan_claim_duration_task(&[], 500, 900).is_none());
    }

    #[test]
    fn claim_duration_stops_at_thirty_days() {
        let boxes = vec![
            b("免费听时长", 20.0, 100.0),
            b("30天", 20.0, 135.0),
            b("领时长", 20.0, 200.0),
        ];
        let observation = QishuiObservation::from_ocr(&boxes, 500, 900);
        assert!(observation.claim_completed);
        assert!(plan_claim_duration_task(&boxes, 500, 900).is_none());
    }

    #[test]
    fn check_in_only_plans_explicit_go_sign_in() {
        assert_eq!(
            plan_check_in_task(&[b("去签到", 20.0, 100.0)], 500, 900).unwrap().kind,
            QishuiActionKind::GoSignIn
        );
        assert!(plan_check_in_task(&[b("签到提醒", 20.0, 100.0)], 500, 900).is_none());
    }
}

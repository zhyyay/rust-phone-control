//! OCR 文本目标定位。只生成待确认的点击候选，不发送 BLE 输入。

use phone_automation::{ActionRequest, ApprovalDecision, ApprovalGate, CoordinateTransform, OcrTextBox};
use crate::input::ble::{PointerMovePlan, RelativePointerCalibration};

#[derive(Debug, Clone, PartialEq)]
pub struct ClickProposal {
    pub text: String,
    pub confidence: f32,
    /// 原始手机画面像素坐标。
    pub source_x: f32,
    pub source_y: f32,
    /// 归一化坐标，范围为 0..=1；仅用于定位与校验，不代表 BLE 相对位移。
    pub normalized_x: f32,
    pub normalized_y: f32,
    /// 可选的预览控件坐标。
    pub preview_position: Option<(f32, f32)>,
}

impl ClickProposal {
    pub fn approval_request(&self, id: u64) -> ActionRequest {
        ActionRequest {
            id,
            summary: format!("请确认点击识别目标「{}」（置信度 {:.0}%）", self.text, self.confidence * 100.0),
        }
    }
}

/// 从 OCR 结果中定位目标文字并生成待确认候选。
/// query 使用不区分大小写的包含匹配；低于阈值、越界或无效的识别框会被忽略。
/// 本函数不会调用 BLE，也不会自动点击。
pub fn propose_text_target(
    boxes: &[OcrTextBox], query: &str, image_width: u32, image_height: u32,
    minimum_confidence: f32, transform: Option<CoordinateTransform>,
) -> Result<Option<ClickProposal>, &'static str> {
    if image_width == 0 || image_height == 0 { return Err("image dimensions must be non-zero"); }
    if query.trim().is_empty() { return Err("target text must not be empty"); }
    if !minimum_confidence.is_finite() || !(0.0..=1.0).contains(&minimum_confidence) {
        return Err("minimum confidence must be between zero and one");
    }
    if let Some(mapping) = transform {
        mapping.validate()?;
        if mapping.source_width != image_width || mapping.source_height != image_height {
            return Err("transform dimensions must match the OCR image");
        }
    }

    let query = query.trim().to_lowercase();
    let selected = boxes.iter().filter(|item| {
        item.confidence.is_finite() && item.confidence >= minimum_confidence
            && item.left.is_finite() && item.top.is_finite()
            && item.width.is_finite() && item.height.is_finite()
            && item.width > 0.0 && item.height > 0.0
            && item.left >= 0.0 && item.top >= 0.0
            && item.left + item.width <= image_width as f32
            && item.top + item.height <= image_height as f32
            && item.text.to_lowercase().contains(&query)
    }).max_by(|a, b| a.confidence.total_cmp(&b.confidence));

    let Some(item) = selected else { return Ok(None); };
    let (source_x, source_y) = item.center();
    let normalized_x = (source_x / image_width as f32).clamp(0.0, 1.0);
    let normalized_y = (source_y / image_height as f32).clamp(0.0, 1.0);
    let preview_position = transform.map(|mapping| mapping.source_to_preview(source_x, source_y)).transpose()?;
    Ok(Some(ClickProposal {
        text: item.text.clone(), confidence: item.confidence, source_x, source_y,
        normalized_x, normalized_y, preview_position,
    }))
}



/// Locate the close glyph in the upper-right of a recognized reward-success popup.
/// The X must be OCR-detected, in the upper-right screen region, and on/near the
/// same row as the "领取成功" title. No coordinates are guessed.
pub fn propose_reward_success_close_x(
    boxes: &[OcrTextBox], image_width: u32, image_height: u32,
) -> Option<ClickProposal> {
    if image_width == 0 || image_height == 0 { return None; }
    let valid = |item: &&OcrTextBox| {
        item.confidence.is_finite() && item.confidence >= 0.45
            && item.left.is_finite() && item.top.is_finite()
            && item.width.is_finite() && item.height.is_finite()
            && item.width > 0.0 && item.height > 0.0
            && item.left >= 0.0 && item.top >= 0.0
            && item.left + item.width <= image_width as f32
            && item.top + item.height <= image_height as f32
    };
    let title = boxes.iter().filter(valid)
        .filter(|item| item.text.contains("领取成功") || item.text.contains("奖励已到账"))
        .max_by(|a, b| a.confidence.total_cmp(&b.confidence))?;
    let title_y = title.top + title.height / 2.0;

    // OCR may return the close glyph as a separate box ("×"), or merge it
    // into the title box ("领取成功×"). Support both without guessing a
    // fixed screen coordinate: for a merged box, target the final glyph's
    // center using the character position within that OCR box.
    let mut candidates: Vec<(&OcrTextBox, f32, f32)> = Vec::new();
    for item in boxes.iter().filter(valid) {
        let normalized = item.text.chars().filter(|ch| !ch.is_whitespace()).collect::<String>();
        let separate_glyph = matches!(normalized.as_str(), "x" | "X" | "×" | "✕" | "✖" | "╳");
        let merged_glyph = normalized.chars().last().is_some_and(|ch| matches!(ch, '×' | '✕' | '✖' | '╳'))
            && (normalized.contains("领取成功") || normalized.contains("奖励已到账"));
        let (x, y) = if separate_glyph {
            (item.left + item.width / 2.0, item.top + item.height / 2.0)
        } else if merged_glyph {
            let chars = normalized.chars().count().max(1) as f32;
            (item.left + item.width * ((chars - 0.5) / chars), item.top + item.height / 2.0)
        } else {
            continue;
        };
        if x / image_width as f32 >= 0.72
            && y / image_height as f32 <= 0.40
            && x > title.left + title.width / 2.0
            && (y - title_y).abs() <= (title.height.max(item.height) * 2.5).max(image_height as f32 * 0.04)
        {
            candidates.push((item, x, y));
        }
    }
    let (candidate, source_x, source_y) = candidates.into_iter()
        .max_by(|a, b| a.0.confidence.total_cmp(&b.0.confidence))?;
    Some(ClickProposal {
        text: if candidate.text.contains("领取成功") { "×".to_owned() } else { candidate.text.clone() },
        confidence: candidate.confidence,
        source_x,
        source_y,
        normalized_x: (source_x / image_width as f32).clamp(0.0, 1.0),
        normalized_y: (source_y / image_height as f32).clamp(0.0, 1.0),
        preview_position: None,
    })
}

/// Locate the Qishui duration-entry control across labels used by app versions.
/// Matches aliases independently because "领时长" is not a contiguous substring of
/// "领取时长". Returns a geometry-validated proposal and never sends input.
pub fn propose_qishui_entry_target(
    boxes: &[OcrTextBox],
    image_width: u32,
    image_height: u32,
    minimum_confidence: f32,
) -> Result<Option<ClickProposal>, &'static str> {
    const LABELS: [&str; 3] = ["领时长", "领取时长", "继续领"];
    let mut candidates = Vec::new();
    for label in LABELS {
        if let Some(proposal) = propose_text_target(
            boxes, label, image_width, image_height, minimum_confidence, None,
        )? {
            candidates.push(proposal);
        }
    }
    Ok(candidates.into_iter().max_by(|a, b| a.confidence.total_cmp(&b.confidence)))
}

/// Select the highest-priority Qishui OCR target for pointer positioning.
/// A retention-dialog action takes priority over reward and entry controls.
/// This only selects a label; it never sends mouse input or clicks.
pub fn select_qishui_pointer_target(boxes: &[OcrTextBox]) -> Option<&'static str> {
    let has_retention_dialog = boxes.iter().any(|item| item.text.contains("坚持退出"));
    if has_retention_dialog {
        if boxes.iter().any(|item| item.text.contains("继续观看")) {
            return Some("继续观看");
        }
        if boxes.iter().any(|item| item.text.contains("领取奖励")) {
            return Some("领取奖励");
        }
        return None;
    }
    if boxes.iter().any(|item| item.text.contains("领取奖励")) {
        return Some("领取奖励");
    }
    if boxes.iter().any(|item| item.text.contains("领时长") || item.text.contains("领取时长") || item.text.contains("继续领")) {
        return Some("领时长");
    }
    None
}

/// 绑定 OCR 候选、BLE 相对鼠标校准和一次性人工确认。
/// approve 只会返回待执行的位移计划；调用方仍需在 BLE 连接有效时发送位移，
/// 并在发送成功后调用 commit_move 更新位置。
#[derive(Debug, Default)]
pub struct OcrClickConfirmation {
    gate: ApprovalGate,
    pending_plan: Option<(u64, PointerMovePlan)>,
}

impl OcrClickConfirmation {
    pub fn request(
        &mut self,
        request_id: u64,
        proposal: &ClickProposal,
        pointer: &RelativePointerCalibration,
    ) -> Result<ActionRequest, &'static str> {
        if self.pending_plan.is_some() || self.gate.pending().is_some() {
            return Err("there is already a click awaiting confirmation");
        }
        let plan = pointer.plan_normalized_target(proposal.normalized_x, proposal.normalized_y)?;
        let request = proposal.approval_request(request_id);
        self.gate.submit(request.clone()).map_err(|_| "there is already a click awaiting confirmation")?;
        self.pending_plan = Some((request_id, plan));
        Ok(request)
    }

    /// 用户明确点击确认后，消费一次性决定并返回相对位移计划。
    pub fn approve(&mut self, request_id: u64) -> Result<PointerMovePlan, &'static str> {
        self.gate.approve(request_id)?;
        match self.gate.take_decision() {
            Some(ApprovalDecision::Approved { request_id }) => {
                let (pending_id, plan) = self.pending_plan.take().ok_or("click plan is missing")?;
                if pending_id != request_id { return Err("click request id does not match"); }
                Ok(plan)
            }
            _ => Err("click approval was not granted"),
        }
    }

    pub fn reject(&mut self, request_id: u64) -> Result<(), &'static str> {
        self.gate.reject(request_id)?;
        match self.gate.take_decision() {
            Some(ApprovalDecision::Rejected { request_id: decided_id }) if decided_id == request_id => {
                self.pending_plan = None;
                Ok(())
            }
            _ => Err("click rejection did not match the pending request"),
        }
    }

    pub fn cancel(&mut self) {
        if let Some(request) = self.gate.pending() {
            let id = request.id;
            let _ = self.gate.reject(id);
            let _ = self.gate.take_decision();
        }
        self.pending_plan = None;
    }

    pub fn pending(&self) -> Option<&ActionRequest> {
        self.gate.pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(text: &str, confidence: f32, left: f32) -> OcrTextBox {
        OcrTextBox { text: text.into(), confidence, left, top: 100.0, width: 100.0, height: 40.0 }
    }
    #[test]
    fn retention_dialog_target_has_global_priority() {
        let boxes = vec![item("领时长", 0.99, 20.0), item("坚持退出", 0.98, 150.0), item("继续观看", 0.91, 250.0), item("领取奖励", 0.95, 300.0)];
        assert_eq!(select_qishui_pointer_target(&boxes), Some("继续观看"));
    }

    #[test]
    fn retention_dialog_can_use_reward_button_as_fallback_target() {
        let boxes = vec![item("坚持退出", 0.98, 150.0), item("领取奖励", 0.93, 250.0)];
        assert_eq!(select_qishui_pointer_target(&boxes), Some("领取奖励"));
    }

    #[test]
    fn reward_button_precedes_duration_entry_outside_retention_dialog() {
        let boxes = vec![item("领时长", 0.99, 20.0), item("领取奖励", 0.90, 250.0)];
        assert_eq!(select_qishui_pointer_target(&boxes), Some("领取奖励"));
    }

    #[test]
    fn entry_aliases_are_selected_when_no_overlay_or_reward_is_present() {
        let boxes = vec![item("继续领", 0.90, 20.0)];
        assert_eq!(select_qishui_pointer_target(&boxes), Some("领时长"));
    }

    #[test]
    fn chooses_highest_confidence_matching_box_and_computes_center() {
        let boxes = vec![item("设置", 0.8, 20.0), item("打开设置", 0.95, 200.0)];
        let result = propose_text_target(&boxes, "设置", 400, 800, 0.7, None).unwrap().unwrap();
        assert_eq!(result.text, "打开设置");
        assert_eq!((result.source_x, result.source_y), (250.0, 120.0));
        assert_eq!((result.normalized_x, result.normalized_y), (0.625, 0.15));
    }
 
    #[test]
    fn finds_close_glyph_merged_into_reward_success_title() {
        let boxes = vec![
            OcrTextBox { text: "领取成功×".into(), confidence: 0.96, left: 250.0, top: 80.0, width: 150.0, height: 32.0 },
            OcrTextBox { text: "今日头条".into(), confidence: 0.99, left: 40.0, top: 300.0, width: 200.0, height: 30.0 },
        ];
        let proposal = propose_reward_success_close_x(&boxes, 400, 800).unwrap();
        assert_eq!(proposal.text, "×");
        assert!(proposal.source_x > 350.0);
        assert_eq!(proposal.source_y, 96.0);
    }


    #[test]
    fn ignores_low_confidence_and_out_of_bounds_boxes() {
        let boxes = vec![item("目标", 0.2, 20.0), item("目标", 0.99, 380.0)];
        assert!(propose_text_target(&boxes, "目标", 400, 800, 0.7, None).unwrap().is_none());
    }
    #[test]
    fn qishui_entry_locator_supports_all_known_button_labels() {
        let boxes = vec![
            item("继续领", 0.82, 30.0),
            item("领取时长", 0.94, 180.0),
        ];
        let proposal = propose_qishui_entry_target(&boxes, 400, 800, 0.70)
            .unwrap().unwrap();
        assert_eq!(proposal.text, "领取时长");
        assert_eq!(proposal.confidence, 0.94);
        assert_eq!((proposal.normalized_x, proposal.normalized_y), (0.575, 0.15));
    }

    #[test]
    fn qishui_entry_locator_returns_none_when_no_alias_is_confident() {
        let boxes = vec![item("领时长", 0.40, 30.0)];
        assert!(propose_qishui_entry_target(&boxes, 400, 800, 0.70)
            .unwrap().is_none());
    }

    #[test]
    fn maps_source_center_to_preview_and_builds_confirmation_request() {
        let mapping = CoordinateTransform { source_width: 400, source_height: 800,
            preview_left: 10.0, preview_top: 20.0, scale: 0.5, crop_x: 0.0, crop_y: 0.0 };
        let proposal = propose_text_target(&[item("设置", 0.9, 20.0)], "设置", 400, 800, 0.7, Some(mapping)).unwrap().unwrap();
        assert_eq!(proposal.preview_position, Some((45.0, 80.0)));
        assert!(proposal.approval_request(3).summary.contains("设置"));
    }
}

/// Execute a plan that has already passed OcrClickConfirmation::approve.
/// The caller must invalidate calibration after any external cursor movement,
/// BLE disconnect, or device re-pair. This function never bypasses binding checks.
#[cfg(windows)]
pub fn execute_confirmed_click(
    plan: PointerMovePlan,
    pointer: &mut RelativePointerCalibration,
) -> Result<(), String> {
    use crate::input::ble::desktop;

    desktop::ensure_input_ready().map_err(|error| error.to_string())?;
    desktop::move_pointer_by(plan.dx, plan.dy).map_err(|error| error.to_string())?;
    pointer.commit_move(plan).map_err(str::to_owned)?;
    desktop::left_click().map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod confirmation_tests {
    use super::*;
    use crate::input::ble::PointerPosition;

    fn proposal() -> ClickProposal {
        ClickProposal { text: "设置".into(), confidence: 0.96, source_x: 500.0, source_y: 500.0,
            normalized_x: 0.5, normalized_y: 0.5, preview_position: None }
    }

    #[test]
    fn approval_returns_only_the_calibrated_move_plan_once() {
        let mut pointer = RelativePointerCalibration::new(1000, 2000).unwrap();
        pointer.calibrate_at(PointerPosition { x: 100, y: 200 }).unwrap();
        let mut confirmation = OcrClickConfirmation::default();
        let request = confirmation.request(42, &proposal(), &pointer).unwrap();
        assert_eq!(request.id, 42);
        let plan = confirmation.approve(42).unwrap();
        assert_eq!((plan.dx, plan.dy), (400, 800));
        assert!(confirmation.approve(42).is_err());
    }

    #[test]
    fn reject_and_cancel_never_return_a_move_plan() {
        let pointer = RelativePointerCalibration::new(1000, 2000).unwrap();
        let mut confirmation = OcrClickConfirmation::default();
        confirmation.request(1, &proposal(), &pointer).unwrap_err();
        let mut pointer = pointer;
        pointer.calibrate_at(PointerPosition { x: 0, y: 0 }).unwrap();
        confirmation.request(2, &proposal(), &pointer).unwrap();
        confirmation.reject(2).unwrap();
        assert!(confirmation.pending().is_none());
        assert!(confirmation.approve(2).is_err());
    }
}

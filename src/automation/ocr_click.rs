//! OCR 文本目标定位。只生成待确认的点击候选，不发送 BLE 输入。

use phone_automation::{ActionRequest, CoordinateTransform, OcrTextBox};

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

#[cfg(test)]
mod tests {
    use super::*;
    fn item(text: &str, confidence: f32, left: f32) -> OcrTextBox {
        OcrTextBox { text: text.into(), confidence, left, top: 100.0, width: 100.0, height: 40.0 }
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
    fn ignores_low_confidence_and_out_of_bounds_boxes() {
        let boxes = vec![item("目标", 0.2, 20.0), item("目标", 0.99, 380.0)];
        assert!(propose_text_target(&boxes, "目标", 400, 800, 0.7, None).unwrap().is_none());
    }
    #[test]
    fn maps_source_center_to_preview_and_builds_confirmation_request() {
        let mapping = CoordinateTransform { source_width: 400, source_height: 800,
            preview_left: 10.0, preview_top: 20.0, scale: 0.5, crop_x: 0.0, crop_y: 0.0 };
        let proposal = propose_text_target(&[item("设置", 0.9, 20.0)], "设置", 400, 800, 0.7, Some(mapping)).unwrap().unwrap();
        assert_eq!(proposal.preview_position, Some((35.0, 90.0)));
        assert!(proposal.approval_request(3).summary.contains("设置"));
    }
}

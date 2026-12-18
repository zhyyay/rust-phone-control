use game_common::{NormalizedPoint, Rect, normalize_point};
use phone_automation::OcrTextBox;
use crate::games::zhenghao::config::{BODY_CLICK_OFFSET_Y_FACTOR, MIN_OCR_CONFIDENCE, TARGET_NPC_NAME};

#[derive(Debug, Clone, PartialEq)]
pub struct NpcCandidate {
    pub name: String,
    pub text_bounds: Rect,
    pub click_point: NormalizedPoint,
}

fn normalize_name(value: &str) -> String {
    value.chars().filter(|c| !c.is_whitespace() && !matches!(c, '：' | ':' | '。' | '，' | ',')).collect()
}

/// Locate the named NPC from OCR boxes. Coordinates are derived from the decoded frame,
/// not the desktop preview. The click point is below the name label, toward the sprite.
pub fn find_target_npc(boxes: &[OcrTextBox], frame_width: u32, frame_height: u32) -> Option<NpcCandidate> {
    boxes.iter().filter(|b| b.confidence >= MIN_OCR_CONFIDENCE)
        .find_map(|b| {
            if !normalize_name(&b.text).contains(TARGET_NPC_NAME) { return None; }
            let text_bounds=Rect { left:b.left, top:b.top, width:b.width, height:b.height };
            let (cx,_) = text_bounds.center();
            let click_y = text_bounds.bottom() + text_bounds.height * BODY_CLICK_OFFSET_Y_FACTOR;
            let click_point=normalize_point(cx, click_y, frame_width, frame_height)?;
            Some(NpcCandidate { name:TARGET_NPC_NAME.to_owned(), text_bounds, click_point })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finds_target_and_clicks_below_label() {
        let boxes=vec![OcrTextBox { text:"玛法秘境".into(), confidence:0.95, left:100.0, top:200.0, width:80.0, height:20.0 }];
        let found=find_target_npc(&boxes,400,400).unwrap();
        assert_eq!(found.name,TARGET_NPC_NAME);
        assert!(found.click_point.y > 0.5);
    }
    #[test]
    fn ignores_low_confidence_and_other_names() {
        let boxes=vec![OcrTextBox { text:"玛法秘境".into(), confidence:0.1, left:1.0, top:1.0, width:20.0, height:10.0 }];
        assert!(find_target_npc(&boxes,100,100).is_none());
    }
}

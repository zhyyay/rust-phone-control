//! OCR text-target pointer movement. This module plans and sends movement only;
//! it never clicks or activates the recognized control.

use crate::input::ble::{PointerMovePlan, RelativePointerCalibration};
use phone_automation::OcrTextBox;

use super::propose_text_target;

/// Find a matching OCR text box and plan a relative BLE pointer move to its center.
/// The pointer must already have a valid, known origin.
pub fn plan_pointer_move_to_text(
    boxes: &[OcrTextBox],
    target_text: &str,
    frame_width: u32,
    frame_height: u32,
    minimum_confidence: f32,
    pointer: &RelativePointerCalibration,
) -> Result<Option<(String, f32, PointerMovePlan)>, &'static str> {
    let Some(proposal) = propose_text_target(
        boxes,
        target_text,
        frame_width,
        frame_height,
        minimum_confidence,
        None,
    )? else {
        return Ok(None);
    };

    let plan = pointer.plan_screen_target(proposal.source_x, proposal.source_y)?;
    Ok(Some((proposal.text, proposal.confidence, plan)))
}

/// Send a previously planned pointer movement. No mouse button event is emitted.
/// The tracked position is updated only after the BLE movement is queued successfully.
#[cfg(windows)]
pub fn execute_pointer_move(
    plan: PointerMovePlan,
    pointer: &mut RelativePointerCalibration,
) -> Result<(), String> {
    use crate::input::ble::desktop;

    desktop::ensure_input_ready().map_err(|error| error.to_string())?;
    desktop::move_pointer_by(plan.dx, plan.dy).map_err(|error| error.to_string())?;
    pointer.commit_move(plan).map_err(str::to_owned)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::ble::PointerPosition;

    fn box_for(text: &str, left: f32, top: f32) -> OcrTextBox {
        OcrTextBox {
            text: text.to_owned(),
            confidence: 0.98,
            left,
            top,
            width: 120.0,
            height: 40.0,
        }
    }

    #[test]
    fn plans_move_to_the_center_of_the_matching_text_without_clicking() {
        let mut pointer = RelativePointerCalibration::new(1170, 2532).unwrap();
        pointer.calibrate_at(PointerPosition { x: 100, y: 200 }).unwrap();
        let boxes = [box_for("设置", 500.0, 1000.0)];

        let (text, confidence, plan) = plan_pointer_move_to_text(
            &boxes, "设置", 1170, 2532, 0.8, &pointer,
        ).unwrap().unwrap();

        assert_eq!(text, "设置");
        assert_eq!(confidence, 0.98);
        assert_eq!(plan.to, PointerPosition { x: 560, y: 1020 });
        assert_eq!((plan.dx, plan.dy), (460, 820));
        // Planning does not mutate the tracked cursor position.
        assert_eq!(pointer.current_position(), Some(PointerPosition { x: 100, y: 200 }));
    }

    #[test]
    fn returns_none_when_target_text_is_not_present() {
        let pointer = RelativePointerCalibration::new(1170, 2532).unwrap();
        let boxes = [box_for("设置", 500.0, 1000.0)];
        assert!(plan_pointer_move_to_text(
            &boxes, "帮助", 1170, 2532, 0.8, &pointer,
        ).unwrap().is_none());
    }

    #[test]
    fn requires_a_known_pointer_origin() {
        let pointer = RelativePointerCalibration::new(1170, 2532).unwrap();
        let boxes = [box_for("设置", 500.0, 1000.0)];
        assert_eq!(
            plan_pointer_move_to_text(&boxes, "设置", 1170, 2532, 0.8, &pointer)
                .unwrap_err(),
            "pointer is not calibrated",
        );
    }
}

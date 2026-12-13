//! Relative BLE mouse position calibration and movement planning.
//!
//! Standard BLE mouse reports carry relative deltas, not absolute screen coordinates.
//! This module therefore requires an explicit known cursor position before it can
//! produce a movement plan. It never sends HID reports itself.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerPosition {
    pub x: u32,
    pub y: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerMovePlan {
    pub from: PointerPosition,
    pub to: PointerPosition,
    /// Total relative delta. The BLE controller can split this into HID-sized reports.
    pub dx: i32,
    pub dy: i32,
    revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelativePointerCalibration {
    screen_width: u32,
    screen_height: u32,
    position: Option<PointerPosition>,
    revision: u64,
}

impl RelativePointerCalibration {
    pub fn new(screen_width: u32, screen_height: u32) -> Result<Self, &'static str> {
        if screen_width == 0 || screen_height == 0 {
            return Err("screen dimensions must be non-zero");
        }
        Ok(Self { screen_width, screen_height, position: None, revision: 0 })
    }

    /// Set the cursor position only after the user has physically positioned it
    /// at a known point on the phone screen.
    pub fn calibrate_at(&mut self, position: PointerPosition) -> Result<(), &'static str> {
        self.validate_position(position)?;
        self.position = Some(position);
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    /// A disconnect, re-pair, or uncertain external cursor movement invalidates calibration.
    pub fn invalidate(&mut self) {
        self.position = None;
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn current_position(&self) -> Option<PointerPosition> {
        self.position
    }

    /// Synchronize the tracked BLE cursor position with a trusted visual detection
    /// from the phone screenshot. The detection must be in decoded source-frame pixels.
    /// This does not send HID input; it only refreshes the position used by the next plan.
    pub fn observe_position(&mut self, x: f32, y: f32) -> Result<(), &'static str> {
        if !x.is_finite() || !y.is_finite()
            || x < 0.0 || y < 0.0
            || x >= self.screen_width as f32 || y >= self.screen_height as f32
        {
            return Err("observed pointer position is outside the decoded phone frame");
        }
        let position = PointerPosition {
            x: x.round() as u32,
            y: y.round() as u32,
        };
        self.validate_position(position)?;
        self.position = Some(position);
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    /// Convert an absolute point from the decoded phone frame directly into a
    /// relative BLE movement plan. No preview-window coordinates are involved.
    pub fn plan_screen_target(&self, x: f32, y: f32) -> Result<PointerMovePlan, &'static str> {
        if !x.is_finite() || !y.is_finite()
            || x < 0.0 || y < 0.0
            || x >= self.screen_width as f32 || y >= self.screen_height as f32
        {
            return Err("screen target is outside the decoded phone frame");
        }
        let from = self.position.ok_or("pointer is not calibrated")?;
        let to = PointerPosition {
            x: x.round() as u32,
            y: y.round() as u32,
        };
        self.validate_position(to)?;
        Ok(PointerMovePlan {
            from,
            to,
            dx: to.x as i32 - from.x as i32,
            dy: to.y as i32 - from.y as i32,
            revision: self.revision,
        })
    }

    /// Convert a normalized OCR target (0..=1) to a relative BLE movement plan.
    pub fn plan_normalized_target(&self, x: f32, y: f32) -> Result<PointerMovePlan, &'static str> {
        let from = self.position.ok_or("pointer is not calibrated")?;
        if !x.is_finite() || !y.is_finite() || !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
            return Err("normalized target must be finite and between zero and one");
        }
        let to = PointerPosition {
            x: (x * self.screen_width.saturating_sub(1) as f32).round() as u32,
            y: (y * self.screen_height.saturating_sub(1) as f32).round() as u32,
        };
        Ok(PointerMovePlan {
            from, to,
            dx: to.x as i32 - from.x as i32,
            dy: to.y as i32 - from.y as i32,
            revision: self.revision,
        })
    }

    /// Commit only after the corresponding BLE movement reports were sent successfully.
    /// Stale plans are rejected if the calibration or cursor state changed in the meantime.
    pub fn commit_move(&mut self, plan: PointerMovePlan) -> Result<(), &'static str> {
        if self.revision != plan.revision || self.position != Some(plan.from) {
            return Err("pointer move plan is stale");
        }
        self.validate_position(plan.to)?;
        self.position = Some(plan.to);
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    fn validate_position(&self, position: PointerPosition) -> Result<(), &'static str> {
        if position.x >= self.screen_width || position.y >= self.screen_height {
            return Err("pointer position is outside the screen");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_explicit_calibration_before_planning() {
        let pointer = RelativePointerCalibration::new(1000, 2000).unwrap();
        assert_eq!(pointer.plan_normalized_target(0.5, 0.5), Err("pointer is not calibrated"));
    }

    #[test]
    fn plans_relative_delta_to_normalized_target_and_commits_after_success() {
        let mut pointer = RelativePointerCalibration::new(1000, 2000).unwrap();
        pointer.calibrate_at(PointerPosition { x: 100, y: 200 }).unwrap();
        let plan = pointer.plan_normalized_target(0.5, 0.25).unwrap();
        assert_eq!(plan.to, PointerPosition { x: 500, y: 500 });
        assert_eq!((plan.dx, plan.dy), (400, 300));
        pointer.commit_move(plan).unwrap();
        assert_eq!(pointer.current_position(), Some(PointerPosition { x: 500, y: 500 }));
    }

    #[test]
    fn invalidation_and_stale_plans_are_rejected() {
        let mut pointer = RelativePointerCalibration::new(100, 200).unwrap();
        pointer.calibrate_at(PointerPosition { x: 10, y: 20 }).unwrap();
        let plan = pointer.plan_normalized_target(0.8, 0.8).unwrap();
        pointer.invalidate();
        assert_eq!(pointer.commit_move(plan), Err("pointer move plan is stale"));
        assert_eq!(pointer.plan_normalized_target(0.2, 0.2), Err("pointer is not calibrated"));
    }

    #[test]
    fn rejects_invalid_dimensions_positions_and_targets() {
        assert!(RelativePointerCalibration::new(0, 10).is_err());
        let mut pointer = RelativePointerCalibration::new(10, 20).unwrap();
        assert!(pointer.calibrate_at(PointerPosition { x: 10, y: 0 }).is_err());
        pointer.calibrate_at(PointerPosition { x: 0, y: 0 }).unwrap();
        assert!(pointer.plan_normalized_target(f32::NAN, 0.5).is_err());
        assert!(pointer.plan_normalized_target(1.1, 0.5).is_err());
    }
    #[test]
    fn visual_observation_synchronizes_the_tracked_cursor_before_planning() {
        let mut pointer = RelativePointerCalibration::new(366, 790).unwrap();
        pointer.calibrate_at(PointerPosition { x: 0, y: 0 }).unwrap();

        // OpenCV screenshot detection reports the actual cursor ring center.
        pointer.observe_position(145.6, 210.4).unwrap();
        assert_eq!(pointer.current_position(), Some(PointerPosition { x: 146, y: 210 }));

        let plan = pointer.plan_screen_target(313.0, 317.0).unwrap();
        assert_eq!((plan.dx, plan.dy), (167, 107));
        assert_eq!(plan.to, PointerPosition { x: 313, y: 317 });
    }

    #[test]
    fn rejects_invalid_visual_pointer_observations() {
        let mut pointer = RelativePointerCalibration::new(366, 790).unwrap();
        assert!(pointer.observe_position(f32::NAN, 10.0).is_err());
        assert!(pointer.observe_position(366.0, 10.0).is_err());
        assert_eq!(pointer.current_position(), None);
    }

    #[test]
    fn converts_absolute_phone_frame_pixels_directly_to_ble_delta() {
        let mut pointer = RelativePointerCalibration::new(1170, 2532).unwrap();
        pointer.calibrate_at(PointerPosition { x: 100, y: 200 }).unwrap();
        let plan = pointer.plan_screen_target(585.0, 1266.0).unwrap();
        assert_eq!(plan.to, PointerPosition { x: 585, y: 1266 });
        assert_eq!((plan.dx, plan.dy), (485, 1066));
    }

    #[test]
    fn rejects_absolute_target_outside_phone_frame() {
        let mut pointer = RelativePointerCalibration::new(1170, 2532).unwrap();
        pointer.calibrate_at(PointerPosition { x: 0, y: 0 }).unwrap();
        assert_eq!(pointer.plan_screen_target(1170.0, 1266.0), Err("screen target is outside the decoded phone frame"));
    }

}

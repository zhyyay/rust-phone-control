use super::descriptor::{HID_INFORMATION_VALUE, HID_REPORT_MAP};
use crate::input::event::{KeyModifiers, MouseButtons};

pub const MOUSE_REPORT_LEN: usize = 5;
pub const KEYBOARD_REPORT_LEN: usize = 8;

/// Five-byte mouse report payload; the Report Reference descriptor carries report ID 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseReport {
    pub buttons: MouseButtons,
    pub dx: i8,
    pub dy: i8,
    pub wheel: i8,
    pub pan: i8,
}

impl MouseReport {
    pub const fn new(buttons: MouseButtons, dx: i16, dy: i16, wheel: i16, pan: i16) -> Self {
        Self {
            buttons,
            dx: clamp_i16_to_i8(dx),
            dy: clamp_i16_to_i8(dy),
            wheel: clamp_i16_to_i8(wheel),
            pan: clamp_i16_to_i8(pan),
        }
    }

    pub const fn release() -> Self {
        Self::new(MouseButtons::NONE, 0, 0, 0, 0)
    }

    pub const fn as_bytes(self) -> [u8; MOUSE_REPORT_LEN] {
        [
            self.buttons.bits(),
            self.dx as u8,
            self.dy as u8,
            self.wheel as u8,
            self.pan as u8,
        ]
    }
}

/// Absolute mouse report payload: buttons + 16-bit X/Y + reserved byte.
/// The Report Reference descriptor supplies the report ID; coordinates use 0..=32767.
pub const ABSOLUTE_MOUSE_REPORT_LEN: usize = 6;
pub const ABSOLUTE_MOUSE_COORDINATE_MAX: u16 = 32_767;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsoluteMouseReport {
    pub buttons: MouseButtons,
    pub x: u16,
    pub y: u16,
}

impl AbsoluteMouseReport {
    pub const fn new(buttons: MouseButtons, x: u16, y: u16) -> Self {
        Self {
            buttons,
            x: clamp_absolute_coordinate(x),
            y: clamp_absolute_coordinate(y),
        }
    }

    /// Convert a normalized screen point into the HID absolute coordinate range.
    /// Values outside the screen are clamped to its nearest edge.
    pub fn from_normalized(buttons: MouseButtons, x: f64, y: f64) -> Self {
        Self::new(
            buttons,
            normalized_to_absolute(x),
            normalized_to_absolute(y),
        )
    }

    pub const fn release(x: u16, y: u16) -> Self {
        Self::new(MouseButtons::NONE, x, y)
    }

    pub const fn as_bytes(self) -> [u8; ABSOLUTE_MOUSE_REPORT_LEN] {
        let x = self.x.to_le_bytes();
        let y = self.y.to_le_bytes();
        [self.buttons.bits(), x[0], x[1], y[0], y[1], 0]
    }
}

pub const fn clamp_absolute_coordinate(value: u16) -> u16 {
    if value > ABSOLUTE_MOUSE_COORDINATE_MAX {
        ABSOLUTE_MOUSE_COORDINATE_MAX
    } else {
        value
    }
}

fn normalized_to_absolute(value: f64) -> u16 {
    if !value.is_finite() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * ABSOLUTE_MOUSE_COORDINATE_MAX as f64).round() as u16
}

/// Eight-byte keyboard report payload; the Report Reference descriptor carries report ID 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardReport {
    pub modifiers: KeyModifiers,
    pub keys: [u8; 6],
}

impl KeyboardReport {
    pub const fn new(modifiers: KeyModifiers, keys: [u8; 6]) -> Self {
        Self { modifiers, keys }
    }

    pub const fn release() -> Self {
        Self::new(KeyModifiers::NONE, [0; 6])
    }

    pub const fn as_bytes(self) -> [u8; KEYBOARD_REPORT_LEN] {
        [
            self.modifiers.bits(),
            0,
            self.keys[0],
            self.keys[1],
            self.keys[2],
            self.keys[3],
            self.keys[4],
            self.keys[5],
        ]
    }
}

/// Seven-byte absolute single-contact digitizer report (Report ID 3).
/// Coordinates use the 0..=10000 logical range advertised by the HID descriptor.
pub const DIGITIZER_REPORT_LEN: usize = 7;
pub const DIGITIZER_COORDINATE_MAX: u16 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigitizerReport {
    pub tip_switch: bool,
    pub in_range: bool,
    pub contact_id: u8,
    pub x: u16,
    pub y: u16,
}

impl DigitizerReport {
    pub const fn new(tip_switch: bool, in_range: bool, contact_id: u8, x: u16, y: u16) -> Self {
        Self {
            tip_switch,
            in_range,
            contact_id,
            x: clamp_coordinate(x),
            y: clamp_coordinate(y),
        }
    }

    /// A released contact retains its last coordinate; sending (0, 0) on lift can
    /// create a spurious jump on hosts that process the final contact position.
    pub const fn release(contact_id: u8, x: u16, y: u16) -> Self {
        Self::new(false, false, contact_id, x, y)
    }

    pub const fn as_bytes(self) -> [u8; DIGITIZER_REPORT_LEN] {
        let flags = (self.tip_switch as u8) | ((self.in_range as u8) << 1);
        let x = self.x.to_le_bytes();
        let y = self.y.to_le_bytes();
        [
            flags,
            self.contact_id,
            x[0],
            x[1],
            y[0],
            y[1],
            if self.tip_switch { 1 } else { 0 },
        ]
    }
}

pub const fn clamp_coordinate(value: u16) -> u16 {
    if value > DIGITIZER_COORDINATE_MAX {
        DIGITIZER_COORDINATE_MAX
    } else {
        value
    }
}

/// Clamp a relative movement value to the signed 8-bit range advertised by the descriptor.
pub const fn clamp_i16_to_i8(value: i16) -> i8 {
    if value > i8::MAX as i16 {
        i8::MAX
    } else if value < -127 {
        -127
    } else {
        value as i8
    }
}

/// Values useful to the future Windows GATT service publisher.
pub const fn report_map() -> &'static [u8] {
    HID_REPORT_MAP
}

pub const fn hid_information() -> [u8; 4] {
    HID_INFORMATION_VALUE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::event::{KeyModifiers, MouseButtons};

    #[test]
    fn absolute_mouse_report_serializes_buttons_and_little_endian_coordinates() {
        let report = AbsoluteMouseReport::new(MouseButtons::LEFT, 12_345, 23_456);
        assert_eq!(report.as_bytes(), [1, 0x39, 0x30, 0xA0, 0x5B, 0]);
        assert_eq!(report.as_bytes().len(), ABSOLUTE_MOUSE_REPORT_LEN);
    }

    #[test]
    fn absolute_mouse_coordinates_clamp_to_descriptor_range() {
        let report = AbsoluteMouseReport::new(MouseButtons::NONE, u16::MAX, 32_768);
        assert_eq!((report.x, report.y), (32_767, 32_767));
    }

    #[test]
    fn normalized_absolute_coordinates_map_screen_corners_and_clamp() {
        assert_eq!(AbsoluteMouseReport::from_normalized(MouseButtons::NONE, 0.0, 0.0).as_bytes(), [0, 0, 0, 0, 0, 0]);
        assert_eq!(AbsoluteMouseReport::from_normalized(MouseButtons::NONE, 1.0, 1.0).as_bytes(), [0, 0xFF, 0x7F, 0xFF, 0x7F, 0]);
        assert_eq!(AbsoluteMouseReport::from_normalized(MouseButtons::NONE, 2.0, -1.0).as_bytes(), [0, 0xFF, 0x7F, 0, 0, 0]);
        assert_eq!(AbsoluteMouseReport::from_normalized(MouseButtons::NONE, f64::NAN, f64::INFINITY).as_bytes(), [0; 6]);
    }

    #[test]
    fn digitizer_report_serializes_absolute_contact_and_release() {
        let pressed = DigitizerReport::new(true, true, 7, 2_500, 7_500);
        assert_eq!(pressed.as_bytes(), [0b0000_0011, 7, 0xC4, 0x09, 0x4C, 0x1D, 1]);

        let released = DigitizerReport::release(7, 2_500, 7_500);
        assert_eq!(released.as_bytes(), [0, 7, 0xC4, 0x09, 0x4C, 0x1D, 0]);
        assert_eq!(released.as_bytes().len(), DIGITIZER_REPORT_LEN);
    }

    #[test]
    fn digitizer_coordinates_are_clamped_to_descriptor_range() {
        let report = DigitizerReport::new(true, true, 0, u16::MAX, 12_000);
        assert_eq!(report.x, 10_000);
        assert_eq!(report.y, 10_000);
        assert_eq!(report.as_bytes()[2..6], [0x10, 0x27, 0x10, 0x27]);
    }

    #[test]
    fn mouse_report_length_matches_report_descriptor_fields() {
        // Buttons + padding form one byte, X/Y/wheel form three bytes,
        // and Consumer AC Pan contributes the fifth byte.
        let map = report_map();
        let five_buttons = [
            0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, 0x95, 0x05,
        ];
        assert!(
            map.windows(five_buttons.len())
                .any(|window| window == five_buttons)
        );
        let relative_axes = [0x75, 0x08, 0x95, 0x03, 0x81, 0x06];
        let horizontal_pan = [
            0x05, 0x0C, 0x0A, 0x38, 0x02, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81,
            0x06,
        ];
        assert!(
            map.windows(relative_axes.len())
                .any(|window| window == relative_axes)
        );
        assert!(
            map.windows(horizontal_pan.len())
                .any(|window| window == horizontal_pan)
        );
        assert_eq!(MouseReport::release().as_bytes().len(), MOUSE_REPORT_LEN);
        assert_eq!(MOUSE_REPORT_LEN, 1 + 3 + 1);
        assert_eq!(
            KeyboardReport::release().as_bytes().len(),
            KEYBOARD_REPORT_LEN
        );
    }

    #[test]
    fn mouse_report_has_expected_layout_and_clamps_motion() {
        let report = MouseReport::new(MouseButtons::LEFT | MouseButtons::RIGHT, 300, -300, 1, -2);
        assert_eq!(report.as_bytes(), [0b0000_0011, 127, 129, 1, 254]);
    }

    #[test]
    fn mouse_report_serializes_horizontal_pan_independently() {
        let report = MouseReport::new(MouseButtons::NONE, 0, 0, 0, 7);
        assert_eq!(report.as_bytes(), [0, 0, 0, 0, 7]);

        let reverse = MouseReport::new(MouseButtons::NONE, 0, 0, 0, -7);
        assert_eq!(reverse.as_bytes(), [0, 0, 0, 0, 249]);
    }

    #[test]
    fn release_report_clears_every_mouse_button_and_axis() {
        assert_eq!(MouseReport::release().as_bytes(), [0, 0, 0, 0, 0]);
    }

    #[test]
    fn keyboard_report_has_standard_eight_byte_layout() {
        let report = KeyboardReport::new(KeyModifiers::LEFT_SHIFT, [0x04, 0, 0, 0, 0, 0]);
        assert_eq!(report.as_bytes(), [0x02, 0, 0x04, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn release_report_clears_modifiers_and_pressed_keys() {
        assert_eq!(KeyboardReport::release().as_bytes(), [0; 8]);
    }

    #[test]
    fn signed_motion_clamping_matches_report_range() {
        assert_eq!(clamp_i16_to_i8(-500), -127);
        assert_eq!(clamp_i16_to_i8(500), 127);
        assert_eq!(clamp_i16_to_i8(12), 12);
    }
}

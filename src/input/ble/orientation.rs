//! iPhoneMirror-compatible orientation mapping for Bluetooth mouse input.
//!
//! This module is deliberately pure: it does not depend on the BLE transport or
//! renderer, so rotation and coordinate transforms can be tested independently.

use std::sync::atomic::{AtomicU32, Ordering};

static RUNTIME_MAPPING: AtomicU32 = AtomicU32::new(4); // portrait=Up, landscape=Right

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceOrientation {
    Unknown,
    Portrait,
    Landscape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseDirection {
    Up = 0,
    Right = 1,
    Down = 2,
    Left = 3,
}

impl MouseDirection {
    fn from_quarter_turns(turns: u8) -> Self {
        match turns % 4 {
            1 => Self::Right,
            2 => Self::Down,
            3 => Self::Left,
            _ => Self::Up,
        }
    }

    fn inverse(self) -> Self {
        Self::from_quarter_turns((4 - self as u8) % 4)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrientationMapping {
    pub portrait_direction: MouseDirection,
    pub landscape_direction: MouseDirection,
    pub reverse_horizontal: bool,
    pub reverse_vertical: bool,
}

pub fn set_runtime_directions(portrait: u8, landscape: u8) {
    let packed = (portrait.min(3) as u32) | ((landscape.min(3) as u32) << 2);
    RUNTIME_MAPPING.store(packed, Ordering::Release);
}

pub fn runtime_mapping() -> OrientationMapping {
    let packed = RUNTIME_MAPPING.load(Ordering::Acquire);
    OrientationMapping {
        portrait_direction: MouseDirection::from_quarter_turns((packed & 3) as u8),
        landscape_direction: MouseDirection::from_quarter_turns(((packed >> 2) & 3) as u8),
        ..OrientationMapping::default()
    }
}

impl Default for OrientationMapping {
    fn default() -> Self {
        Self {
            portrait_direction: MouseDirection::Up,
            landscape_direction: MouseDirection::Up,
            reverse_horizontal: false,
            reverse_vertical: false,
        }
    }
}

pub fn detect_orientation(width: u32, height: u32) -> DeviceOrientation {
    match (width, height) {
        (0, _) | (_, 0) => DeviceOrientation::Unknown,
        (w, h) if w > h => DeviceOrientation::Landscape,
        (w, h) if w < h => DeviceOrientation::Portrait,
        _ => DeviceOrientation::Unknown,
    }
}

fn normalized_turns(rotation: i32) -> u8 {
    rotation.rem_euclid(4) as u8
}

fn orientation_for_rotation(width: u32, height: u32, turns: u8) -> DeviceOrientation {
    if turns % 2 == 0 {
        detect_orientation(width, height)
    } else {
        detect_orientation(height, width)
    }
}

/// Map relative preview movement into device movement.
pub fn map_delta(
    dx: f64,
    dy: f64,
    displayed_width: u32,
    displayed_height: u32,
    display_rotation: i32,
    settings: OrientationMapping,
) -> (f64, f64) {
    let turns = normalized_turns(display_rotation);
    let orientation = orientation_for_rotation(displayed_width, displayed_height, turns);
    let direction = match orientation {
        DeviceOrientation::Landscape => settings.landscape_direction,
        DeviceOrientation::Portrait | DeviceOrientation::Unknown => settings.portrait_direction,
    };
    let (mut x, mut y) = apply_quarter_turn(dx, dy, turns);
    (x, y) = apply_direction(x, y, direction);
    if settings.reverse_horizontal { x = -x; }
    if settings.reverse_vertical { y = -y; }
    (x, y)
}

/// Map a normalized preview position into normalized device coordinates.
pub fn map_normalized(
    x: f64,
    y: f64,
    displayed_width: u32,
    displayed_height: u32,
    display_rotation: i32,
    settings: OrientationMapping,
) -> (f64, f64) {
    let turns = normalized_turns(display_rotation);
    let orientation = orientation_for_rotation(displayed_width, displayed_height, turns);
    let direction = match orientation {
        DeviceOrientation::Landscape => settings.landscape_direction,
        DeviceOrientation::Portrait | DeviceOrientation::Unknown => settings.portrait_direction,
    };
    let (mut x, mut y) = apply_absolute_quarter_turn(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), turns);
    (x, y) = apply_absolute_direction(x, y, direction);
    if settings.reverse_horizontal { x = 1.0 - x; }
    if settings.reverse_vertical { y = 1.0 - y; }
    (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))
}

/// Inverse of map_normalized, useful for rendering the local cursor marker.
pub fn unmap_normalized(
    x: f64,
    y: f64,
    displayed_width: u32,
    displayed_height: u32,
    display_rotation: i32,
    settings: OrientationMapping,
) -> (f64, f64) {
    let turns = normalized_turns(display_rotation);
    let orientation = orientation_for_rotation(displayed_width, displayed_height, turns);
    let direction = match orientation {
        DeviceOrientation::Landscape => settings.landscape_direction,
        DeviceOrientation::Portrait | DeviceOrientation::Unknown => settings.portrait_direction,
    };
    let mut x = x;
    let mut y = y;
    if settings.reverse_horizontal { x = 1.0 - x; }
    if settings.reverse_vertical { y = 1.0 - y; }
    (x, y) = apply_absolute_direction(x, y, direction.inverse());
    apply_absolute_quarter_turn(x, y, (4 - turns) % 4)
}

fn apply_quarter_turn(dx: f64, dy: f64, turns: u8) -> (f64, f64) {
    match turns {
        1 => (dy, -dx),
        2 => (-dx, -dy),
        3 => (-dy, dx),
        _ => (dx, dy),
    }
}

fn apply_direction(dx: f64, dy: f64, direction: MouseDirection) -> (f64, f64) {
    match direction {
        MouseDirection::Right => (-dy, dx),
        MouseDirection::Down => (-dx, -dy),
        MouseDirection::Left => (dy, -dx),
        MouseDirection::Up => (dx, dy),
    }
}

fn apply_absolute_quarter_turn(x: f64, y: f64, turns: u8) -> (f64, f64) {
    match turns {
        1 => (y, 1.0 - x),
        2 => (1.0 - x, 1.0 - y),
        3 => (1.0 - y, x),
        _ => (x, y),
    }
}

fn apply_absolute_direction(x: f64, y: f64, direction: MouseDirection) -> (f64, f64) {
    match direction {
        MouseDirection::Right => (1.0 - y, x),
        MouseDirection::Down => (1.0 - x, 1.0 - y),
        MouseDirection::Left => (y, 1.0 - x),
        MouseDirection::Up => (x, y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_portrait_landscape_and_unknown_frames() {
        assert_eq!(detect_orientation(1206, 2622), DeviceOrientation::Portrait);
        assert_eq!(detect_orientation(2622, 1206), DeviceOrientation::Landscape);
        assert_eq!(detect_orientation(0, 0), DeviceOrientation::Unknown);
        assert_eq!(detect_orientation(100, 100), DeviceOrientation::Unknown);
    }

    #[test]
    fn matches_iphonemirror_landscape_direction_mapping() {
        let settings = OrientationMapping {
            portrait_direction: MouseDirection::Up,
            landscape_direction: MouseDirection::Right,
            ..OrientationMapping::default()
        };
        assert_eq!(map_delta(0.0, -10.0, 1206, 2622, 0, settings), (0.0, -10.0));
        assert_eq!(map_delta(0.0, -10.0, 2622, 1206, 0, settings), (10.0, 0.0));
    }

    #[test]
    fn applies_rotation_and_axis_reversal_in_the_same_order_as_iphonemirror() {
        let settings = OrientationMapping {
            portrait_direction: MouseDirection::Up,
            landscape_direction: MouseDirection::Up,
            reverse_horizontal: true,
            reverse_vertical: true,
        };
        assert_eq!(map_delta(3.0, -4.0, 1206, 2622, 0, settings), (-3.0, 4.0));
        assert_eq!(map_delta(3.0, 4.0, 1206, 2622, 1, OrientationMapping::default()), (4.0, -3.0));
    }

    #[test]
    fn normalized_mapping_round_trips_for_all_directions_and_rotations() {
        for direction in [MouseDirection::Up, MouseDirection::Right, MouseDirection::Down, MouseDirection::Left] {
            for rotation in 0..4 {
                let settings = OrientationMapping {
                    portrait_direction: direction,
                    landscape_direction: direction,
                    reverse_horizontal: true,
                    reverse_vertical: false,
                };
                let mapped = map_normalized(0.23, 0.71, 1206, 2622, rotation, settings);
                let restored = unmap_normalized(mapped.0, mapped.1, 1206, 2622, rotation, settings);
                assert!((restored.0 - 0.23).abs() < 1e-9, "x round trip failed for {direction:?}, rotation {rotation}");
                assert!((restored.1 - 0.71).abs() < 1e-9, "y round trip failed for {direction:?}, rotation {rotation}");
            }
        }
    }
}
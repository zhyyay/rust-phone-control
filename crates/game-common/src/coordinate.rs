#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedPoint { pub x: f32, pub y: f32 }

pub fn normalize_point(x: f32, y: f32, width: u32, height: u32) -> Option<NormalizedPoint> {
    if width == 0 || height == 0 || !x.is_finite() || !y.is_finite() { return None; }
    Some(NormalizedPoint {
        x: (x / width as f32).clamp(0.0, 1.0),
        y: (y / height as f32).clamp(0.0, 1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalize_uses_frame_dimensions() {
        let p = normalize_point(960.0, 444.0, 1920, 888).unwrap();
        assert_eq!(p, NormalizedPoint { x: 0.5, y: 0.5 });
    }
    #[test]
    fn invalid_dimensions_are_rejected() { assert!(normalize_point(1.0, 1.0, 0, 1).is_none()); }
}

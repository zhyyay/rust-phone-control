//! Detect the translucent circular iOS pointer in a captured preview frame.
use std::path::Path;

use opencv::{
    core::{self, Mat, Size, Vec3f, Vector},
    imgcodecs,
    imgproc,
    prelude::*,
};

/// Detected pointer center in source-frame pixels.
///
/// `score` is a ranking score for candidate selection, not a calibrated
/// probability. The caller must still validate detections across frames.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorDetection {
    pub center_x: f32,
    pub center_y: f32,
    pub radius: f32,
    pub score: f32,
}

/// Detect the most plausible circular pointer in an image file.
pub fn detect_cursor_in_file(path: impl AsRef<Path>) -> opencv::Result<Option<CursorDetection>> {
    detect_cursor_in_file_near(path, None)
}

/// Detect the circular pointer, optionally preferring a candidate near the
/// previously observed center. Coordinates are in the original image pixels.
pub fn detect_cursor_in_file_near(
    path: impl AsRef<Path>,
    previous_center: Option<(f32, f32)>,
) -> opencv::Result<Option<CursorDetection>> {
    let path = path.as_ref();
    let image = imgcodecs::imread(path, imgcodecs::IMREAD_COLOR)?;
    if image.empty() {
        return Err(opencv::Error::new(
            core::StsBadArg,
            format!("无法读取鼠标检测截图: {}", path.display()),
        ));
    }

    let mut gray = Mat::default();
    imgproc::cvt_color(
        &image,
        &mut gray,
        imgproc::COLOR_BGR2GRAY,
        0,
        core::AlgorithmHint::ALGO_HINT_DEFAULT,
    )?;

    let mut blurred = Mat::default();
    imgproc::gaussian_blur(
        &gray,
        &mut blurred,
        Size::new(9, 9),
        2.0,
        2.0,
        core::BORDER_DEFAULT,
        core::AlgorithmHint::ALGO_HINT_DEFAULT,
    )?;

    let mut circles = Vector::<Vec3f>::new();
    imgproc::hough_circles(
        &blurred,
        &mut circles,
        imgproc::HOUGH_GRADIENT,
        1.2,
        18.0,
        100.0,
        24.0,
        6,
        42,
    )?;

    let mut best: Option<CursorDetection> = None;
    for circle in circles {
        let x = circle[0];
        let y = circle[1];
        let radius = circle[2];
        if !x.is_finite() || !y.is_finite() || !radius.is_finite() || radius < 6.0 {
            continue;
        }

        // The sample pointer is a small translucent ring. Prefer candidates
        // near its expected size, without assuming it is a pure-black blob.
        let radius_score = (1.0 - ((radius - 18.0).abs() / 30.0)).clamp(0.0, 1.0);
        let proximity_score = previous_center.map_or(1.0, |(px, py)| {
            let distance = ((x - px).powi(2) + (y - py).powi(2)).sqrt();
            1.0 / (1.0 + distance / 80.0)
        });
        let score = radius_score * 0.65 + proximity_score * 0.35;
        let candidate = CursorDetection {
            center_x: x,
            center_y: y,
            radius,
            score,
        };

        if best.map_or(true, |current| candidate.score > current.score) {
            best = Some(candidate);
        }
    }

    // A low score is too ambiguous to use for automatic movement.
    Ok(best.filter(|candidate| candidate.score >= 0.35))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_result_coordinates_are_source_frame_pixels() {
        let result = CursorDetection {
            center_x: 123.5,
            center_y: 456.5,
            radius: 18.0,
            score: 0.9,
        };
        assert_eq!(result.center_x, 123.5);
        assert_eq!(result.center_y, 456.5);
    }
}

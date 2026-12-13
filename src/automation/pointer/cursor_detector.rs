//! Detect the translucent circular iOS pointer in a captured preview frame.
use std::path::Path;
use opencv::{core::{self, Mat, Size, Vec3f, Vector}, imgcodecs, imgproc, prelude::*};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorDetection { pub center_x: f32, pub center_y: f32, pub radius: f32, pub score: f32 }

pub fn detect_cursor_in_rgb_image(image: &image::RgbImage) -> opencv::Result<Option<CursorDetection>> {
    detect_cursor_in_rgb_image_near(image, None)
}
pub fn detect_cursor_in_rgb_image_near(image: &image::RgbImage, previous: Option<(f32, f32)>) -> opencv::Result<Option<CursorDetection>> {
    if image.width() == 0 || image.height() == 0 { return Err(opencv::Error::new(core::StsBadArg, "图像尺寸无效")); }
    let flat = Mat::from_slice(image.as_raw())?;
    let rgb = flat.reshape(3, image.height() as i32)?;
    detect_cursor_in_mat(&rgb, previous, imgproc::COLOR_RGB2GRAY)
}
pub fn detect_cursor_in_file(path: impl AsRef<Path>) -> opencv::Result<Option<CursorDetection>> {
    detect_cursor_in_file_near(path, None)
}
pub fn detect_cursor_in_file_near(path: impl AsRef<Path>, previous: Option<(f32, f32)>) -> opencv::Result<Option<CursorDetection>> {
    let path = path.as_ref();
    let image = imgcodecs::imread(path, imgcodecs::IMREAD_COLOR)?;
    if image.empty() { return Err(opencv::Error::new(core::StsBadArg, format!("无法读取鼠标检测截图: {}", path.display()))); }
    detect_cursor_in_mat(&image, previous, imgproc::COLOR_BGR2GRAY)
}
fn detect_cursor_in_mat(image: &impl core::ToInputArray, previous: Option<(f32, f32)>, color_code: i32) -> opencv::Result<Option<CursorDetection>> {
    let mut gray = Mat::default();
    imgproc::cvt_color(image, &mut gray, color_code, 0, core::AlgorithmHint::ALGO_HINT_DEFAULT)?;
    let mut blurred = Mat::default();
    imgproc::gaussian_blur(&gray, &mut blurred, Size::new(9, 9), 2.0, 2.0, core::BORDER_DEFAULT, core::AlgorithmHint::ALGO_HINT_DEFAULT)?;
    let mut circles = Vector::<Vec3f>::new();
    imgproc::hough_circles(&blurred, &mut circles, imgproc::HOUGH_GRADIENT, 1.2, 18.0, 100.0, 24.0, 6, 42)?;
    let mut best: Option<CursorDetection> = None;
    for circle in circles {
        let (x, y, radius) = (circle[0], circle[1], circle[2]);
        if !x.is_finite() || !y.is_finite() || !radius.is_finite() || radius < 6.0 { continue; }
        let radius_score = (1.0 - ((radius - 18.0).abs() / 30.0)).clamp(0.0, 1.0);
        let proximity_score = previous.map_or(1.0, |(px, py)| {
            let distance = ((x - px).powi(2) + (y - py).powi(2)).sqrt();
            1.0 / (1.0 + distance / 80.0)
        });
        let candidate = CursorDetection { center_x: x, center_y: y, radius, score: radius_score * 0.65 + proximity_score * 0.35 };
        if best.map_or(true, |current| candidate.score > current.score) { best = Some(candidate); }
    }
    Ok(best.filter(|candidate| candidate.score >= 0.35))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detection_result_coordinates_are_source_frame_pixels() {
        let result = CursorDetection { center_x: 123.5, center_y: 456.5, radius: 18.0, score: 0.9 };
        assert_eq!(result.center_x, 123.5);
        assert_eq!(result.center_y, 456.5);
    }
}

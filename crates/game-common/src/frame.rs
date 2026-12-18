use image::{RgbImage, RgbaImage};

/// Owned snapshot copied from the active mirroring decoder.
#[derive(Clone, Debug)]
pub struct GameFrame {
    pub sequence: u64,
    pub captured_at_100ns: i64,
    pub image: RgbImage,
}

impl GameFrame {
    pub fn from_rgba(sequence: u64, captured_at_100ns: i64, image: &RgbaImage) -> Self {
        Self { sequence, captured_at_100ns, image: image::DynamicImage::ImageRgba8(image.clone()).to_rgb8() }
    }

    pub fn width(&self) -> u32 { self.image.width() }
    pub fn height(&self) -> u32 { self.image.height() }
    pub fn is_empty(&self) -> bool { self.width() == 0 || self.height() == 0 }
}

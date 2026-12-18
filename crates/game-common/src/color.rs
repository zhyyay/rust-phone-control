use image::RgbImage;
use crate::geometry::Rect;

/// Inclusive RGB bounds. The default green profile targets saturated game-name text.
#[derive(Debug, Clone, Copy)]
pub struct ColorBounds { pub min_r: u8, pub max_r: u8, pub min_g: u8, pub max_g: u8, pub min_b: u8, pub max_b: u8 }

#[derive(Debug, Clone, Copy)]
pub struct ColorRegion { pub bounds: Rect, pub pixels: u32 }

/// Fast coarse green-pixel regions. OCR remains responsible for reading the text.
pub fn find_green_regions(image: &RgbImage, min_pixels: u32) -> Vec<ColorRegion> {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 { return Vec::new(); }
    let mut rows: Vec<Vec<(u32,u32)>> = Vec::with_capacity(h as usize);
    for y in 0..h {
        let mut runs = Vec::new();
        let mut start = None;
        for x in 0..w {
            let p = image.get_pixel(x,y).0;
            let green = p[1] >= 125 && p[1] > p[0].saturating_mul(13)/10
                && p[1] > p[2].saturating_mul(11)/10 && p[0] <= 190;
            match (start, green) {
                (None, true) => start = Some(x),
                (Some(s), false) => { runs.push((s,x-1)); start=None; },
                _ => {}
            }
        }
        if let Some(s)=start { runs.push((s,w-1)); }
        rows.push(runs);
    }
    // Merge nearby scanline runs into coarse regions; tolerate small glyph gaps.
    let mut regions: Vec<(u32,u32,u32,u32,u32)> = Vec::new();
    for (y,runs) in rows.iter().enumerate() {
        for &(left,right) in runs {
            if let Some(region)=regions.iter_mut().rev().find(|r| y as u32 <= r.3+2 && left <= r.2+3 && right+3 >= r.1) {
                region.0=region.0.min(left); region.1=region.1.max(right);
                region.3=y as u32; region.4 += right-left+1;
            } else { regions.push((left,right,y as u32,y as u32,right-left+1)); }
        }
    }
    regions.into_iter().filter(|r| r.4 >= min_pixels).map(|r| ColorRegion {
        bounds: Rect { left:r.0 as f32, top:r.2 as f32, width:(r.1-r.0+1) as f32, height:(r.3-r.2+1) as f32 },
        pixels:r.4
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_saturated_green_text_region() {
        let mut img=RgbImage::from_pixel(30,12,image::Rgb([20,20,20]));
        for y in 4..8 { for x in 5..20 { img.put_pixel(x,y,image::Rgb([30,220,50])); } }
        assert!(!find_green_regions(&img,8).is_empty());
    }
}

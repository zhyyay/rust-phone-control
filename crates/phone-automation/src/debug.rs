//! 通用 OCR 帧诊断与坐标映射工具。
//!
//! 本模块只保存识别诊断数据并进行坐标换算，不执行屏幕输入操作。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// 调试文件保存位置：项目根目录/imags/任务名称/{原始截图,OCR识别框,诊断记录}。
#[derive(Debug, Clone)]
pub struct DebugArtifactStore {
    task_name: String,
    task_dir: PathBuf,
}

impl DebugArtifactStore {
    /// project_root 应传入项目根目录，而不是当前工作目录。
    pub fn new(project_root: impl AsRef<Path>, task_name: &str) -> io::Result<Self> {
        let task_name = sanitize_task_name(task_name);
        let task_dir = project_root.as_ref().join("imags").join(&task_name);
        for folder in ["原始截图", "OCR识别框", "诊断记录"] {
            fs::create_dir_all(task_dir.join(folder))?;
        }
        Ok(Self { task_name, task_dir })
    }

    pub fn task_name(&self) -> &str {
        &self.task_name
    }

    pub fn task_dir(&self) -> &Path {
        &self.task_dir
    }

    /// 保存已编码的 PNG/JPEG 图片字节。调用方负责提供完整图片数据。
    pub fn save_raw_image(
        &self,
        timestamp_unix_ms: u128,
        frame_id: u64,
        extension: &str,
        encoded_image: &[u8],
    ) -> io::Result<PathBuf> {
        self.save_image("原始截图", timestamp_unix_ms, frame_id, extension, encoded_image)
    }

    /// 保存叠加 OCR 识别框后的图片。
    pub fn save_ocr_image(
        &self,
        timestamp_unix_ms: u128,
        frame_id: u64,
        extension: &str,
        encoded_image: &[u8],
    ) -> io::Result<PathBuf> {
        self.save_image("OCR识别框", timestamp_unix_ms, frame_id, extension, encoded_image)
    }

    /// 保存 OCR 文本、耗时和识别框坐标，便于复现识别问题。
    pub fn save_diagnostics(&self, frame: &FrameDiagnostics) -> io::Result<PathBuf> {
        frame.validate().map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
        let path = self.task_dir.join("诊断记录").join(format!(
            "{}_frame_{:06}.txt",
            frame.captured_at_unix_ms, frame.frame_id
        ));
        let mut report = format!(
            "task={}\nframe_id={}\ncaptured_at_unix_ms={}\nimage={}x{}\ncapture_ms={}\nocr_ms={}\ntotal_ms={}\nrecognized_text={}\n",
            self.task_name,
            frame.frame_id,
            frame.captured_at_unix_ms,
            frame.image_width,
            frame.image_height,
            frame.capture_duration_ms,
            frame.ocr_duration_ms,
            frame.total_processing_ms(),
            frame.recognized_text
        );
        for (index, item) in frame.text_boxes.iter().enumerate() {
            report.push_str(&format!(
                "box[{}] text={:?} confidence={:.4} left={:.2} top={:.2} width={:.2} height={:.2}\n",
                index, item.text, item.confidence, item.left, item.top, item.width, item.height
            ));
        }
        if let Some(mapping) = frame.transform {
            report.push_str(&format!(
                "transform preview_left={:.2} preview_top={:.2} scale={:.5} crop_x={:.2} crop_y={:.2}\n",
                mapping.preview_left, mapping.preview_top, mapping.scale, mapping.crop_x, mapping.crop_y
            ));
        }
        fs::write(&path, report)?;
        Ok(path)
    }

    fn save_image(
        &self,
        folder: &str,
        timestamp_unix_ms: u128,
        frame_id: u64,
        extension: &str,
        encoded_image: &[u8],
    ) -> io::Result<PathBuf> {
        let extension = extension.trim_start_matches('.').to_ascii_lowercase();
        if !matches!(extension.as_str(), "png" | "jpg" | "jpeg") {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "image extension must be png, jpg, or jpeg"));
        }
        if encoded_image.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "image data is empty"));
        }
        let path = self.task_dir.join(folder).join(format!(
            "{}_frame_{:06}.{}",
            timestamp_unix_ms, frame_id, extension
        ));
        fs::write(&path, encoded_image)?;
        Ok(path)
    }
}

/// 清理 Windows 文件名中的非法字符，同时保留中文任务名。
pub fn sanitize_task_name(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|ch| if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\\\' | '|' | '?' | '*') { '_' } else { ch })
        .collect();
    let cleaned = cleaned.trim_matches([' ', '.']);
    if cleaned.is_empty() { "未命名任务".to_string() } else { cleaned.to_string() }
}

/// OCR 识别到的文字区域，坐标以原始手机画面左上角为原点。
#[derive(Debug, Clone, PartialEq)]
pub struct OcrTextBox {
    pub text: String,
    pub confidence: f32,
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl OcrTextBox {
    pub fn center(&self) -> (f32, f32) {
        (self.left + self.width / 2.0, self.top + self.height / 2.0)
    }
}

/// 原始手机画面到预览控件的线性映射。
///
/// crop_x/crop_y 表示原始画面中被裁掉的左侧/顶部像素；
/// preview_left/preview_top 是预览控件中的画面起点。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CoordinateTransform {
    pub source_width: u32,
    pub source_height: u32,
    pub preview_left: f32,
    pub preview_top: f32,
    pub scale: f32,
    pub crop_x: f32,
    pub crop_y: f32,
}

impl CoordinateTransform {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.source_width == 0 || self.source_height == 0 {
            return Err("source dimensions must be non-zero");
        }
        if !self.scale.is_finite() || self.scale <= 0.0 {
            return Err("scale must be finite and greater than zero");
        }
        if !self.preview_left.is_finite()
            || !self.preview_top.is_finite()
            || !self.crop_x.is_finite()
            || !self.crop_y.is_finite()
        {
            return Err("coordinate offsets must be finite");
        }
        Ok(())
    }

    /// 将原始手机画面坐标转换为预览控件坐标。
    pub fn source_to_preview(&self, x: f32, y: f32) -> Result<(f32, f32), &'static str> {
        self.validate()?;
        if !x.is_finite() || !y.is_finite() {
            return Err("source coordinates must be finite");
        }
        Ok((
            self.preview_left + (x - self.crop_x) * self.scale,
            self.preview_top + (y - self.crop_y) * self.scale,
        ))
    }

    /// 将预览控件坐标反算为原始手机画面坐标。
    pub fn preview_to_source(&self, x: f32, y: f32) -> Result<(f32, f32), &'static str> {
        self.validate()?;
        if !x.is_finite() || !y.is_finite() {
            return Err("preview coordinates must be finite");
        }
        Ok((
            (x - self.preview_left) / self.scale + self.crop_x,
            (y - self.preview_top) / self.scale + self.crop_y,
        ))
    }
}

/// 一帧 OCR 诊断记录。时间单位统一为毫秒。
#[derive(Debug, Clone, PartialEq)]
pub struct FrameDiagnostics {
    pub frame_id: u64,
    pub captured_at_unix_ms: u128,
    pub image_width: u32,
    pub image_height: u32,
    pub capture_duration_ms: u64,
    pub ocr_duration_ms: u64,
    pub recognized_text: String,
    pub text_boxes: Vec<OcrTextBox>,
    pub transform: Option<CoordinateTransform>,
}

impl FrameDiagnostics {
    pub fn total_processing_ms(&self) -> u64 {
        self.capture_duration_ms.saturating_add(self.ocr_duration_ms)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.image_width == 0 || self.image_height == 0 {
            return Err("image dimensions must be non-zero");
        }
        if let Some(transform) = self.transform {
            transform.validate()?;
            if transform.source_width != self.image_width
                || transform.source_height != self.image_height
            {
                return Err("transform source dimensions must match the image");
            }
        }
        for text_box in &self.text_boxes {
            if !text_box.confidence.is_finite()
                || !text_box.left.is_finite()
                || !text_box.top.is_finite()
                || !text_box.width.is_finite()
                || !text_box.height.is_finite()
                || text_box.width < 0.0
                || text_box.height < 0.0
            {
                return Err("OCR box contains invalid numeric values");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transform() -> CoordinateTransform {
        CoordinateTransform {
            source_width: 1000,
            source_height: 2000,
            preview_left: 20.0,
            preview_top: 30.0,
            scale: 0.5,
            crop_x: 10.0,
            crop_y: 20.0,
        }
    }

    #[test]
    fn maps_source_coordinates_into_preview() {
        assert_eq!(transform().source_to_preview(110.0, 220.0).unwrap(), (70.0, 130.0));
    }

    #[test]
    fn coordinate_mapping_round_trips() {
        let mapping = transform();
        let preview = mapping.source_to_preview(321.0, 654.0).unwrap();
        let source = mapping.preview_to_source(preview.0, preview.1).unwrap();
        assert!((source.0 - 321.0).abs() < 0.001);
        assert!((source.1 - 654.0).abs() < 0.001);
    }

    #[test]
    fn rejects_invalid_scale_and_dimensions() {
        let mut mapping = transform();
        mapping.scale = 0.0;
        assert!(mapping.validate().is_err());
        mapping.scale = 1.0;
        mapping.source_width = 0;
        assert!(mapping.validate().is_err());
    }

    #[test]
    fn computes_total_processing_time_without_overflow() {
        let frame = FrameDiagnostics {
            frame_id: 1,
            captured_at_unix_ms: 0,
            image_width: 100,
            image_height: 200,
            capture_duration_ms: 12,
            ocr_duration_ms: 34,
            recognized_text: "测试".into(),
            text_boxes: vec![],
            transform: None,
        };
        assert_eq!(frame.total_processing_ms(), 46);
        assert!(frame.validate().is_ok());
    }
}

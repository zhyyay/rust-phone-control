//! Local PP-OCRv6 Tiny image-to-text recognition.
//!
//! Models are downloaded once into the PP-OCR model cache on first use.
//! Windows prefers DirectML and automatically falls back to CPU if provider
//! initialization or inference fails.

use anyhow::{Context, Result};
use image::{DynamicImage, ImageReader};
use ppocr_rs::{ModelHub, OcrLite, OcrOptions, OcrResult, PpOcrVersion};
use std::path::Path;

pub use ppocr_rs::{TextBlock};

/// Local OCR engine backed by PP-OCRv6 Tiny.
pub struct OcrEngine {
    engine: OcrLite,
    detection_model: std::path::PathBuf,
    recognition_model: std::path::PathBuf,
    dictionary: std::path::PathBuf,
    using_directml: bool,
}

impl OcrEngine {
    fn model_paths() -> Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
        let hub = ModelHub::with_default_cache()?;
        let models = hub
            .ensure(PpOcrVersion::V6Tiny)
            .context("failed to prepare PP-OCRv6 Tiny models")?;
        Ok((models.det_onnx, models.rec_onnx, models.dict_txt))
    }

    fn build_cpu_engine(
        detection_model: &Path,
        recognition_model: &Path,
        dictionary: &Path,
    ) -> Result<OcrLite> {
        let mut engine = OcrLite::new();
        engine.init_models_no_angle(
            &detection_model.to_string_lossy(),
            &recognition_model.to_string_lossy(),
            &dictionary.to_string_lossy(),
            4,
        )?;
        Ok(engine)
    }

    #[cfg(windows)]
    fn build_directml_engine(
        detection_model: &Path,
        recognition_model: &Path,
        dictionary: &Path,
    ) -> Result<OcrLite> {
        let mut engine = OcrLite::new();
        engine.init_models_no_angle_with_builder(
            &detection_model.to_string_lossy(),
            &recognition_model.to_string_lossy(),
            &dictionary.to_string_lossy(),
            4,
            directml_session_builder,
        )?;
        Ok(engine)
    }

    fn from_paths(
        paths: (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf),
        prefer_directml: bool,
    ) -> Result<Self> {
        #[cfg(windows)]
        if prefer_directml {
            match Self::build_directml_engine(&paths.0, &paths.1, &paths.2) {
                Ok(engine) => {
                    tracing::info!("PP-OCRv6 Tiny initialized with DirectML");
                    return Ok(Self {
                        engine,
                        detection_model: paths.0,
                        recognition_model: paths.1,
                        dictionary: paths.2,
                        using_directml: true,
                    });
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "PP-OCRv6 DirectML initialization failed; falling back to CPU"
                    );
                }
            }
        }

        #[cfg(not(windows))]
        let _ = prefer_directml;

        let engine = Self::build_cpu_engine(&paths.0, &paths.1, &paths.2)
            .context("failed to initialize PP-OCRv6 Tiny CPU engine")?;
        tracing::info!("PP-OCRv6 Tiny initialized with CPU");
        Ok(Self {
            engine,
            detection_model: paths.0,
            recognition_model: paths.1,
            dictionary: paths.2,
            using_directml: false,
        })
    }

    /// Load PP-OCRv6 Tiny, preferring DirectML on Windows and otherwise using CPU.
    pub fn new_auto() -> Result<Self> {
        Self::from_paths(Self::model_paths()?, true)
    }

    /// Load PP-OCRv6 Tiny with the CPU execution provider.
    pub fn new_cpu() -> Result<Self> {
        Self::from_paths(Self::model_paths()?, false)
    }

    /// Load PP-OCRv6 Tiny with DirectML. Returns an error if DirectML cannot initialize.
    #[cfg(windows)]
    pub fn new_directml() -> Result<Self> {
        let paths = Self::model_paths()?;
        let engine = Self::build_directml_engine(&paths.0, &paths.1, &paths.2)?;
        Ok(Self {
            engine,
            detection_model: paths.0,
            recognition_model: paths.1,
            dictionary: paths.2,
            using_directml: true,
        })
    }

    /// Name of the currently active inference provider.
    pub fn backend_name(&self) -> &'static str {
        if self.using_directml { "DirectML" } else { "CPU" }
    }

    /// Recognize an image file and return the detailed PP-OCR result.
    pub fn recognize_path_detailed(&mut self, path: impl AsRef<Path>) -> Result<OcrResult> {
        let path = path.as_ref();
        let image = ImageReader::open(path)
            .with_context(|| format!("failed to open image {}", path.display()))?
            .decode()
            .with_context(|| format!("failed to decode image {}", path.display()))?
            .to_rgb8();
        self.recognize_image_detailed(&image)
    }

    /// Recognize an encoded PNG, JPEG, BMP, or WebP image buffer.
    pub fn recognize_bytes(&mut self, bytes: &[u8]) -> Result<String> {
        let image = image::load_from_memory(bytes).context("failed to decode image buffer")?;
        self.recognize_image(&image)
    }

    /// Recognize a decoded image and return the detailed PP-OCR result.
    pub fn recognize_image_detailed(&mut self, image: &image::RgbImage) -> Result<OcrResult> {
        match self.recognize_image_detailed_strict(image) {
            Ok(result) => Ok(result),
            Err(gpu_error) if self.using_directml => {
                tracing::warn!(
                    error = %format!("{gpu_error:#}"),
                    "PP-OCRv6 DirectML inference failed; retrying with CPU"
                );
                self.engine = Self::build_cpu_engine(
                    &self.detection_model,
                    &self.recognition_model,
                    &self.dictionary,
                )
                .context("DirectML inference failed and CPU initialization also failed")?;
                self.using_directml = false;
                self.recognize_image_detailed_strict(image)
            }
            Err(error) => Err(error),
        }
    }

    /// Run inference without provider fallback or retry.
    pub fn recognize_image_detailed_strict(
        &mut self,
        image: &image::RgbImage,
    ) -> Result<OcrResult> {
        self.engine
            .detect_with_options(
                image,
                10,
                1280,
                0.6,
                0.3,
                1.6,
                false,
                false,
                OcrOptions::default(),
            )
            .map_err(Into::into)
    }

    /// Recognize a file and join detected text lines with newline separators.
    pub fn recognize_path(&mut self, path: impl AsRef<Path>) -> Result<String> {
        let result = self.recognize_path_detailed(path)?;
        Ok(join_text_blocks(&result))
    }

    /// Recognize a decoded image and join detected text lines with newline separators.
    pub fn recognize_image(&mut self, image: &DynamicImage) -> Result<String> {
        let result = self.recognize_image_detailed(&image.to_rgb8())?;
        Ok(join_text_blocks(&result))
    }
}

/// Convert PP-OCR's detected text blocks into copyable plain text.
pub fn join_text_blocks(result: &OcrResult) -> String {
    result
        .text_blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(windows)]
fn directml_session_builder(
    builder: ort::session::builder::SessionBuilder,
) -> std::result::Result<ort::session::builder::SessionBuilder, ort::Error> {
    let builder = builder
        .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Disable)?
        .with_parallel_execution(false)?
        .with_memory_pattern(false)?;
    Ok(builder.with_execution_providers([ort::ep::DirectML::default().build()])?)
}

#[cfg(test)]
mod tests {
    use super::join_text_blocks;
    use ppocr_rs::{OcrResult, TextBlock};

    #[test]
    fn joins_detected_text_lines_in_reading_order() {
        let result = OcrResult {
            text_blocks: vec![
                TextBlock {
                    text: "第一行".to_owned(),
                    text_score: 0.99,
                    box_points: Vec::new(),
                },
                TextBlock {
                    text: "Second line".to_owned(),
                    text_score: 0.98,
                    box_points: Vec::new(),
                },
            ],
        };
        assert_eq!(join_text_blocks(&result), "第一行\nSecond line");
    }
}

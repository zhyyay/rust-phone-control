//! Local PP-OCRv6 Tiny image-to-text recognition.
//!
//! Models are downloaded once into the PP-OCR model cache on first use.
//! The current ppocr-rs no-angle initializer uses the CPU execution provider.

use anyhow::{Context, Result};
use image::{DynamicImage, ImageReader};
use ppocr_rs::{ModelHub, OcrLite, OcrOptions, OcrResult, PpOcrVersion};
use std::{path::Path, sync::{Mutex, OnceLock}, time::Instant};

pub use ppocr_rs::{TextBlock};

/// Show a native Windows file picker for an image to recognize.
pub fn select_image_file() -> Result<Option<std::path::PathBuf>> {
    #[cfg(windows)]
    {
        use std::process::Command;

        let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$dialog = New-Object System.Windows.Forms.OpenFileDialog
$dialog.Title = '选择要识别的图片'
$dialog.Filter = '图片文件|*.png;*.jpg;*.jpeg;*.bmp;*.webp|所有文件|*.*'
$dialog.Multiselect = $false
if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
    Write-Output $dialog.FileName
    exit 0
}
exit 2
"#;
        let output = Command::new("powershell")
            .args(["-NoProfile", "-STA", "-Command", script])
            .output()
            .context("failed to launch Windows image picker")?;
        if output.status.code() == Some(2) {
            return Ok(None);
        }
        anyhow::ensure!(
            output.status.success(),
            "Windows image picker failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        anyhow::ensure!(!path.is_empty(), "image picker returned an empty path");
        Ok(Some(std::path::PathBuf::from(path)))
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("image file selection is currently supported on Windows only")
    }
}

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

    fn from_paths(
        paths: (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf),
        _prefer_directml: bool,
    ) -> Result<Self> {
        // ppocr-rs 0.8.5 exposes a custom execution-provider builder only for
        // the three-model (det + angle + rec) path. PP-OCRv6 Tiny uses the
        // no-angle path, for which this version only exposes CPU initialization.
        // Use the supported API rather than reporting a false DirectML backend.
        let engine = Self::build_cpu_engine(&paths.0, &paths.1, &paths.2)
            .context("failed to initialize PP-OCRv6 Tiny CPU engine")?;
        tracing::info!("PP-OCRv6 Tiny initialized with CPU (no-angle API)");
        Ok(Self {
            engine,
            detection_model: paths.0,
            recognition_model: paths.1,
            dictionary: paths.2,
            using_directml: false,
        })
    }

    /// Load PP-OCRv6 Tiny using the supported CPU no-angle API.
    pub fn new_auto() -> Result<Self> {
        Self::from_paths(Self::model_paths()?, true)
    }

    /// Load PP-OCRv6 Tiny with the CPU execution provider.
    pub fn new_cpu() -> Result<Self> {
        Self::from_paths(Self::model_paths()?, false)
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


/// Timings for one OCR request. Model initialization is zero after the first
/// successful request because the engine remains resident for the app lifetime.
#[derive(Debug, Clone, Copy, Default)]
pub struct OcrPerformance {
    pub model_init_ms: u128,
    pub image_decode_ms: u128,
    pub inference_ms: u128,
    pub total_ms: u128,
}

/// Reuse one initialized OCR engine across requests. The mutex also guarantees
/// that mutable ONNX sessions are never accessed concurrently.
static SHARED_OCR_ENGINE: OnceLock<Mutex<Option<OcrEngine>>> = OnceLock::new();

/// Recognize an image using the process-wide resident OCR engine.
pub fn recognize_path_cached(path: impl AsRef<Path>) -> Result<(String, String, OcrPerformance)> {
    let total_started = Instant::now();
    let engine_cell = SHARED_OCR_ENGINE.get_or_init(|| Mutex::new(None));
    let mut engine_guard = engine_cell
        .lock()
        .map_err(|_| anyhow::anyhow!("OCR engine lock was poisoned"))?;

    let init_started = Instant::now();
    let model_init_ms = if engine_guard.is_none() {
        *engine_guard = Some(OcrEngine::new_auto()?);
        init_started.elapsed().as_millis()
    } else {
        0
    };

    let engine = engine_guard
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("OCR engine initialization did not produce an engine"))?;
    let backend = engine.backend_name().to_owned();

    let decode_started = Instant::now();
    let image = ImageReader::open(path.as_ref())
        .with_context(|| format!("failed to open image {}", path.as_ref().display()))?
        .decode()
        .with_context(|| format!("failed to decode image {}", path.as_ref().display()))?
        .to_rgb8();
    let image_decode_ms = decode_started.elapsed().as_millis();

    let inference_started = Instant::now();
    let result = engine.recognize_image_detailed(&image)?;
    let text = join_text_blocks(&result);
    let inference_ms = inference_started.elapsed().as_millis();

    Ok((
        backend,
        text,
        OcrPerformance {
            model_init_ms,
            image_decode_ms,
            inference_ms,
            total_ms: total_started.elapsed().as_millis(),
        },
    ))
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

//! Local PP-OCRv6 Tiny recognition powered by RapidOCR-rs.
//!
//! The ONNX sessions are initialized once and reused for every image. DirectML
//! is preferred on Windows; CPU is used as a fallback when DirectML is unavailable.

use anyhow::{Context, Result};
use phone_automation::OcrTextBox;
use rapidocr_core::{
    config::{ExecutionProvider, InferenceOptions, LimitType, PipelineConfig},
    model::{model_set_by_name, ModelCache, ModelDownloadMode},
    RapidOcr,
};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, OnceLock},
    time::Instant,
};

/// Show a native Windows file picker for an image to recognize.
pub fn select_image_file() -> Result<Option<PathBuf>> {
    #[cfg(windows)]
    {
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
        Ok(Some(PathBuf::from(path)))
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("image file selection is currently supported on Windows only")
    }
}

fn model_cache_root() -> Result<PathBuf> {
    if let Some(path) = env::var_os("RUST_PHONE_CONTROL_OCR_MODEL_DIR") {
        if !path.is_empty() {
            return Ok(PathBuf::from(path));
        }
    }
    if let Some(local_app_data) = env::var_os("LOCALAPPDATA") {
        return Ok(PathBuf::from(local_app_data)
            .join("RustPhoneControl")
            .join("models"));
    }
    Ok(env::current_dir()?.join("models"))
}

fn build_engine(cache_root: &Path, provider: ExecutionProvider) -> Result<RapidOcr> {
    let model_set = model_set_by_name("ppocrv6-tiny")
        .context("RapidOCR model set ppocrv6-tiny is not registered")?;
    let cache = ModelCache::new(cache_root);
    let pipeline = PipelineConfig::without_cls();

    cache
        .ensure_model_set_for_pipeline(model_set, pipeline, ModelDownloadMode::Missing)
        .context("failed to prepare PP-OCRv6 Tiny model files")?;

    let mut config = cache.config_for(model_set);
    config.pipeline = pipeline;
    config.inference = InferenceOptions::new()
        .with_intra_threads(1)
        .with_inter_threads(1)
        .with_parallel_execution(false)
        .with_execution_provider(provider);

    if let Some(det) = config.det.as_mut() {
        det.limit_side_len = 1600;
        det.limit_type = LimitType::Max;
    }
    if let Some(rec) = config.rec.as_mut() {
        rec.batch_size = 24;
    }

    RapidOcr::new(config).context("failed to initialize RapidOCR PP-OCRv6 Tiny")
}

/// Process-local OCR engine. Model sessions remain resident after initialization.
pub struct OcrEngine {
    engine: RapidOcr,
    cache_root: PathBuf,
    using_directml: bool,
}

impl OcrEngine {
    pub fn new_auto() -> Result<Self> {
        let cache_root = model_cache_root()?;

        #[cfg(windows)]
        {
            match build_engine(&cache_root, ExecutionProvider::DirectMl) {
                Ok(engine) => {
                    tracing::info!(
                        model = "PP-OCRv6 Tiny",
                        backend = "DirectML",
                        det_limit_side_len = 1600,
                        det_limit_type = "Max",
                        rec_batch_size = 24,
                        "RapidOCR initialized"
                    );
                    return Ok(Self {
                        engine,
                        cache_root,
                        using_directml: true,
                    });
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "RapidOCR DirectML initialization failed; falling back to CPU"
                    );
                }
            }
        }

        let engine = build_engine(&cache_root, ExecutionProvider::Cpu)
            .context("RapidOCR CPU fallback initialization failed")?;
        tracing::info!(
            model = "PP-OCRv6 Tiny",
            backend = "CPU",
            det_limit_side_len = 1600,
            det_limit_type = "Max",
            rec_batch_size = 24,
            "RapidOCR initialized"
        );
        Ok(Self {
            engine,
            cache_root,
            using_directml: false,
        })
    }

    pub fn backend_name(&self) -> &'static str {
        if self.using_directml { "DirectML" } else { "CPU" }
    }

    fn run_timed(&mut self, path: &Path) -> Result<rapidocr_core::types::TimedOcrOutput> {
        match self.engine.run_path_timed(path) {
            Ok(result) => Ok(result),
            Err(error) if self.using_directml => {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "RapidOCR DirectML inference failed; retrying this image with CPU"
                );
                self.engine = build_engine(&self.cache_root, ExecutionProvider::Cpu)
                    .context("DirectML failed and RapidOCR CPU fallback initialization failed")?;
                self.using_directml = false;
                self.engine
                    .run_path_timed(path)
                    .context("RapidOCR CPU fallback inference failed")
            }
            Err(error) => Err(error.into()),
        }
    }

    fn run_image_timed(&mut self, image: &image::RgbImage) -> Result<rapidocr_core::types::TimedOcrOutput> {
        match self.engine.run_image_timed(image) {
            Ok(result) => Ok(result),
            Err(error) if self.using_directml => {
                tracing::warn!(error = %format!("{error:#}"), "RapidOCR DirectML memory inference failed; retrying with CPU");
                self.engine = build_engine(&self.cache_root, ExecutionProvider::Cpu)
                    .context("DirectML failed and RapidOCR CPU fallback initialization failed")?;
                self.using_directml = false;
                self.engine.run_image_timed(image).context("RapidOCR CPU fallback memory inference failed")
            }
            Err(error) => Err(error.into()),
        }
    }
}

/// Timing information for one OCR request.
#[derive(Debug, Clone, Copy, Default)]
pub struct OcrPerformance {
    pub model_init_ms: u128,
    pub image_decode_ms: u128,
    pub inference_ms: u128,
    pub total_ms: u128,
    pub det_inference_ms: u128,
    pub rec_inference_ms: u128,
    pub line_count: usize,
}

static SHARED_OCR_ENGINE: OnceLock<Mutex<Option<OcrEngine>>> = OnceLock::new();

fn finish_timed_output(
    backend: String, timed: rapidocr_core::types::TimedOcrOutput,
    model_init_ms: u128, total_started: Instant,
) -> (String, String, OcrPerformance, Vec<OcrTextBox>) {
    let timings = timed.timings;
    let line_count = timed.output.lines.len();
    let boxes = timed.output.lines.iter().filter_map(|line| {
        let points = line.bbox.points;
        let left = points.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
        let top = points.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
        let right = points.iter().map(|p| p[0]).fold(f32::NEG_INFINITY, f32::max);
        let bottom = points.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max);
        let width = right - left;
        let height = bottom - top;
        (left.is_finite() && top.is_finite() && width.is_finite() && height.is_finite()
            && width > 0.0 && height > 0.0 && !line.text.trim().is_empty())
            .then(|| OcrTextBox { text: line.text.clone(), confidence: line.score, left, top, width, height })
    }).collect::<Vec<_>>();
    let text = timed.output.lines.iter().map(|line| line.text.as_str()).collect::<Vec<_>>().join("\n");
    let performance = OcrPerformance {
        model_init_ms,
        image_decode_ms: timings.image_load_ms.round() as u128,
        inference_ms: (timings.total_ms - timings.image_load_ms).max(0.0).round() as u128,
        total_ms: total_started.elapsed().as_millis(),
        det_inference_ms: timings.det_inference_ms.round() as u128,
        rec_inference_ms: timings.rec_inference_ms.round() as u128,
        line_count,
    };
    tracing::info!(backend, model_init_ms = performance.model_init_ms, image_decode_ms = performance.image_decode_ms,
        inference_ms = performance.inference_ms, det_inference_ms = performance.det_inference_ms,
        rec_inference_ms = performance.rec_inference_ms, line_count, "RapidOCR image recognition completed");
    (backend, text, performance, boxes)
}

pub fn recognize_rgb_cached_with_boxes(image: &image::RgbImage) -> Result<(String, String, OcrPerformance, Vec<OcrTextBox>)> {
    anyhow::ensure!(image.width() > 0 && image.height() > 0, "OCR 图像尺寸无效");
    let started = Instant::now();
    let cell = SHARED_OCR_ENGINE.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().map_err(|_| anyhow::anyhow!("OCR engine lock was poisoned"))?;
    let model_init_ms = if guard.is_none() {
        let init = Instant::now(); *guard = Some(OcrEngine::new_auto()?); init.elapsed().as_millis()
    } else { 0 };
    let engine = guard.as_mut().ok_or_else(|| anyhow::anyhow!("RapidOCR engine initialization did not produce an engine"))?;
    let backend = engine.backend_name().to_owned();
    let timed = engine.run_image_timed(image)?;
    Ok(finish_timed_output(backend, timed, model_init_ms, started))
}

pub fn recognize_path_cached_with_boxes(path: impl AsRef<Path>) -> Result<(String, String, OcrPerformance, Vec<OcrTextBox>)> {
    let started = Instant::now();
    let cell = SHARED_OCR_ENGINE.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().map_err(|_| anyhow::anyhow!("OCR engine lock was poisoned"))?;
    let model_init_ms = if guard.is_none() {
        let init = Instant::now(); *guard = Some(OcrEngine::new_auto()?); init.elapsed().as_millis()
    } else { 0 };
    let engine = guard.as_mut().ok_or_else(|| anyhow::anyhow!("RapidOCR engine initialization did not produce an engine"))?;
    let backend = engine.backend_name().to_owned();
    let timed = engine.run_timed(path.as_ref())?;
    Ok(finish_timed_output(backend, timed, model_init_ms, started))
}

/// Backwards-compatible text-only in-memory entry point.
pub fn recognize_rgb_cached(image: &image::RgbImage) -> Result<(String, String, OcrPerformance)> {
    recognize_rgb_cached_with_boxes(image).map(|(backend, text, performance, _)| (backend, text, performance))
}

/// Backwards-compatible text-only entry point.
pub fn recognize_path_cached(
    path: impl AsRef<Path>,
) -> Result<(String, String, OcrPerformance)> {
    recognize_path_cached_with_boxes(path)
        .map(|(backend, text, performance, _)| (backend, text, performance))
}

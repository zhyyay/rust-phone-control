use anyhow::{Context, Result};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};
use tracing::Level;
use tracing_subscriber::{
    filter::Targets,
    layer::SubscriberExt,
    prelude::*,
    util::SubscriberInitExt,
    EnvFilter,
};

/// Writes a minimal startup breadcrumb without depending on tracing.
/// This remains useful when GPUI crashes before the normal logger flushes.
pub fn startup_checkpoint(stage: &str) {
    let _ = fs::create_dir_all("logs");
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new("logs").join("startup.log"))
    {
        let _ = writeln!(file, "{stage}");
        let _ = file.flush();
    }
}

pub fn init_logging() -> Result<()> {
    startup_checkpoint("logging: initializing");

    let log_dir = Path::new("logs");
    fs::create_dir_all(log_dir).context("create logs directory")?;

    let app_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("app.log"))
        .context("open logs/app.log")?;

    // Reuse the exact path already used by TaskPanelState::push_log.
    let task_log_path =
        crate::automation::TaskPanelState::persistent_log_path();

    if let Some(parent) = task_log_path.parent() {
        fs::create_dir_all(parent).context("create task log directory")?;
    }

    // Open in append mode for each tracing event. This avoids holding a second
    // long-lived handle while TaskPanelState writes its own task messages.
    let task_writer = move || -> Box<dyn Write + Send> {
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&task_log_path)
        {
            Ok(file) => Box::new(file),
            Err(_) => Box::new(std::io::sink()),
        }
    };

    let app_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,mdns_sd=debug"))
        .add_directive("rust_phone_control::ocr=off".parse()?)
        .add_directive("rust_phone_control::input::ble=off".parse()?)
        .add_directive("phone_desktop::video_renderer=off".parse()?);

    let task_filter = Targets::new()
        .with_target("rust_phone_control::ocr", Level::INFO)
        .with_target("rust_phone_control::input::ble", Level::INFO)
        .with_target("phone_desktop::video_renderer", Level::INFO);

    let app_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(app_file)
        .with_filter(app_filter);

    let task_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(task_writer)
        .with_filter(task_filter);

    tracing_subscriber::registry()
        .with(app_layer)
        .with(task_layer)
        .try_init()
        .context("initialize tracing subscriber")?;

    tracing::info!("Rust Phone Control started");
    startup_checkpoint("logging: initialized");
    Ok(())
}

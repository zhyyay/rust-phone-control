#[cfg(windows)]
mod airplay;
mod app;
mod app_settings;
mod apple_driver;
mod apple_touch;
use rust_phone_control::input;
mod logging;
pub mod ocr;

#[cfg(windows)]
mod platform;

#[cfg(windows)]
#[allow(dead_code)]
mod video_renderer;

use anyhow::Result;
use gpui_kit::*;

fn main() -> Result<()> {
    logging::startup_checkpoint("main: entered");
    logging::init_logging()?;
    logging::startup_checkpoint("main: logger ready");
    tracing::info!("Starting GPUI application");
    logging::startup_checkpoint("main: creating GPUI application");
    application().with_assets(assets::Assets).run(|cx| {
        logging::startup_checkpoint("gpui: run callback entered");
        init(cx);
        logging::startup_checkpoint("gpui: init completed");

        // Keep an application-wide observer alive so a normal window close can
        // be distinguished from an unexpected event-loop exit in startup logs.
        cx.on_window_closed(|cx, closed_window_id| {
            let remaining_windows = cx.windows().len();
            tracing::warn!(?closed_window_id, remaining_windows, "GPUI window closed");
            if remaining_windows == 0 {
                tracing::warn!(
                    "The last GPUI window closed; the application event loop is expected to exit"
                );
            }
        })
        .detach();
        logging::startup_checkpoint("gpui: window-close observer registered");

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(1540.), px(900.)), cx)),
            ..Default::default()
        };
        logging::startup_checkpoint("gpui: opening window");
        open_window(options, cx, |window, cx| {
            // Record whether the OS/user explicitly requested this window to close.
            window.on_window_should_close(cx, |_, _| {
                tracing::warn!("GPUI main-window close requested");
                true
            });
            logging::startup_checkpoint("window: entity factory entered");
            cx.new(|cx| {
                logging::startup_checkpoint("window: PhoneControlApp constructed");
                app::PhoneControlApp::new(window, cx)
            })
        })
        .expect("failed to open Rust Phone Control window");
    });
    tracing::info!("GPUI application event loop returned; beginning process shutdown");
    #[cfg(windows)]
    {
        tracing::info!("Process shutdown: stopping AirPlay receiver");
        if let Err(error) = airplay::stop() {
            tracing::warn!(error = %format!("{error:#}"), "Could not stop AirPlay receiver during shutdown");
        }
        tracing::info!("Process shutdown: AirPlay receiver stop completed");
    }
    Ok(())
}

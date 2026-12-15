//! Adapter exposing the existing desktop BLE HID worker through the shared `hid` API.

use anyhow::Result;
use hid::{HidBackend, HidCapabilities, InputEvent};

/// The currently supported HID backend: the bound and subscribed iPhone over BLE.
#[derive(Debug, Default, Clone, Copy)]
pub struct DesktopBleBackend;

impl HidBackend for DesktopBleBackend {
    fn name(&self) -> &'static str { "BLE HID" }

    fn is_ready(&self) -> bool {
        super::desktop::ensure_input_ready().is_ok()
    }

    fn capabilities(&self) -> HidCapabilities {
        HidCapabilities {
            relative_pointer: true,
            absolute_pointer: true,
            mouse_buttons: true,
            wheel: true,
            keyboard: true,
            text: true,
        }
    }

    fn dispatch(&self, event: InputEvent) -> Result<()> {
        if !matches!(event, InputEvent::ReleaseAll) {
            super::desktop::ensure_input_ready()?;
        }
        super::desktop::dispatch_event(event)
    }

    fn move_pointer(&self, dx: i32, dy: i32) -> Result<()> {
        super::desktop::move_pointer_by(dx, dy)
    }

    fn click(&self, button: hid::MouseButtons) -> Result<()> {
        // Keep the worker's atomic click path for left click; other buttons use
        // explicit press/release reports through the generic event dispatcher.
        if button == hid::MouseButtons::LEFT {
            super::desktop::left_click()
        } else {
            self.dispatch(InputEvent::PointerButtons(button))?;
            self.dispatch(InputEvent::PointerButtons(hid::MouseButtons::NONE))
        }
    }

    fn scroll(&self, horizontal: i32, vertical: i32) -> Result<()> {
        super::desktop::ensure_input_ready()?;
        super::desktop::scroll_horizontal(horizontal)?;
        super::desktop::scroll(vertical)
    }

    fn release_all(&self) -> Result<()> {
        super::desktop::release_all_inputs()
    }
}

impl DesktopBleBackend {
    /// Move the pointer to a normalized phone-screen coordinate.
    pub fn move_to_normalized(&self, x: f64, y: f64) -> Result<()> {
        super::desktop::move_pointer_to_normalized(x, y)
    }

    /// Move to a normalized phone-screen coordinate and click atomically on the BLE worker.
    pub fn move_to_normalized_and_click(&self, x: f64, y: f64) -> Result<()> {
        super::desktop::move_pointer_to_normalized_and_click(x, y)
    }

    pub fn type_text(&self, text: impl Into<String>) -> Result<()> {
        super::desktop::type_text(text)
    }
}

//! Adapter exposing the existing desktop BLE HID worker through the shared `hid` API.

use anyhow::Result;
use hid::{HidBackend, HidCapabilities, HidController, InputEvent, MouseButtons};
use std::sync::OnceLock;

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

    fn click(&self, button: MouseButtons) -> Result<()> {
        // Keep the worker's atomic click path for left click; other buttons use
        // explicit press/release reports through the generic event dispatcher.
        if button == MouseButtons::LEFT {
            super::desktop::left_click()
        } else {
            self.dispatch(InputEvent::PointerButtons(button))?;
            self.dispatch(InputEvent::PointerButtons(MouseButtons::NONE))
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

/// One shared controller for all application and automation callers.
/// This prevents different features from maintaining independent button state.
static HID_CONTROLLER: OnceLock<HidController<DesktopBleBackend>> = OnceLock::new();

/// Returns the application's single HID entry point.
pub fn controller() -> &'static HidController<DesktopBleBackend> {
    HID_CONTROLLER.get_or_init(|| HidController::new(DesktopBleBackend))
}

/// Change the bound phone without allowing an input operation to overlap the transition.
/// The BLE adapter releases held reports before the old authorization is revoked.
pub fn set_bound_device_id(device_id: Option<String>) {
    let _ = controller().with_exclusive(|_| {
        super::desktop::set_bound_device_id(device_id);
        Ok(())
    });
}

/// Move the pointer to normalized phone-screen coordinates through the HID boundary.
pub fn move_to_normalized(x: f64, y: f64) -> Result<()> {
    if !controller().is_ready() {
        anyhow::bail!("HID 输入设备未就绪或尚未绑定");
    }
    controller().with_exclusive(|backend| backend.move_to_normalized(x, y))
}

/// Move and click as one serialized BLE-worker operation.
pub fn click_at_normalized(x: f64, y: f64) -> Result<()> {
    if !controller().is_ready() {
        anyhow::bail!("HID 输入设备未就绪或尚未绑定");
    }
    controller().with_exclusive(|backend| backend.move_to_normalized_and_click(x, y))
}

/// Unicode text remains a backend capability because it is not a USB HID key usage.
pub fn type_text(text: impl Into<String>) -> Result<()> {
    if !controller().is_ready() {
        anyhow::bail!("HID 输入设备未就绪或尚未绑定");
    }
    controller().with_exclusive(|_| super::desktop::type_text(text))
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
}

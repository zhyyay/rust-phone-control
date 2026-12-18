//! Platform-independent HID input contract shared by automation and transports.
//!
//! This crate owns input vocabulary and the backend abstraction. It deliberately has
//! no dependency on BLE, Windows, GPUI, or a particular phone transport.

use std::ops::{BitOr, BitOrAssign, BitAnd, BitAndAssign, Not};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct MouseButtons(u8);

impl MouseButtons {
    pub const NONE: Self = Self(0);
    pub const LEFT: Self = Self(1 << 0);
    pub const RIGHT: Self = Self(1 << 1);
    pub const MIDDLE: Self = Self(1 << 2);
    pub const BACK: Self = Self(1 << 3);
    pub const FORWARD: Self = Self(1 << 4);
    pub const fn bits(self) -> u8 { self.0 }
    pub const fn from_bits_truncate(bits: u8) -> Self { Self(bits & 0x1f) }
    pub const fn contains(self, other: Self) -> bool { (self.0 & other.0) == other.0 }
}
impl BitOr for MouseButtons { type Output=Self; fn bitor(self, rhs:Self)->Self { Self(self.0|rhs.0) } }
impl BitOrAssign for MouseButtons { fn bitor_assign(&mut self, rhs:Self) { self.0|=rhs.0; } }
impl BitAnd for MouseButtons { type Output=Self; fn bitand(self, rhs:Self)->Self { Self(self.0&rhs.0) } }
impl BitAndAssign for MouseButtons { fn bitand_assign(&mut self, rhs:Self) { self.0&=rhs.0; } }
impl Not for MouseButtons { type Output=Self; fn not(self)->Self { Self(!self.0 & 0x1f) } }

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct KeyModifiers(u8);

impl KeyModifiers {
    pub const NONE: Self = Self(0);
    pub const LEFT_CTRL: Self = Self(1 << 0);
    pub const LEFT_SHIFT: Self = Self(1 << 1);
    pub const LEFT_ALT: Self = Self(1 << 2);
    pub const LEFT_GUI: Self = Self(1 << 3);
    pub const RIGHT_CTRL: Self = Self(1 << 4);
    pub const RIGHT_SHIFT: Self = Self(1 << 5);
    pub const RIGHT_ALT: Self = Self(1 << 6);
    pub const RIGHT_GUI: Self = Self(1 << 7);
    pub const fn bits(self) -> u8 { self.0 }
    pub const fn from_bits(bits: u8) -> Self { Self(bits) }
}
impl BitOr for KeyModifiers { type Output=Self; fn bitor(self, rhs:Self)->Self { Self(self.0|rhs.0) } }
impl BitOrAssign for KeyModifiers { fn bitor_assign(&mut self, rhs:Self) { self.0|=rhs.0; } }
impl BitAnd for KeyModifiers { type Output=Self; fn bitand(self, rhs:Self)->Self { Self(self.0&rhs.0) } }
impl BitAndAssign for KeyModifiers { fn bitand_assign(&mut self, rhs:Self) { self.0&=rhs.0; } }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    PointerMove { dx: i16, dy: i16 },
    PointerButtons(MouseButtons),
    Scroll { horizontal: i16, vertical: i16 },
    KeyModifiers(KeyModifiers),
    KeyUsage(u8),
    KeyState { usage: u8, pressed: bool },
    ReleaseAll,
}

/// Common USB HID keyboard usage IDs (Keyboard/Keypad page 0x07).
/// Letters use the standard usage values, not ASCII character codes.
pub mod keycode {
    pub const A: u8 = 0x04; pub const B: u8 = 0x05; pub const C: u8 = 0x06;
    pub const D: u8 = 0x07; pub const E: u8 = 0x08; pub const F: u8 = 0x09;
    pub const G: u8 = 0x0a; pub const H: u8 = 0x0b; pub const I: u8 = 0x0c;
    pub const J: u8 = 0x0d; pub const K: u8 = 0x0e; pub const L: u8 = 0x0f;
    pub const M: u8 = 0x10; pub const N: u8 = 0x11; pub const O: u8 = 0x12;
    pub const P: u8 = 0x13; pub const Q: u8 = 0x14; pub const R: u8 = 0x15;
    pub const S: u8 = 0x16; pub const T: u8 = 0x17; pub const U: u8 = 0x18;
    pub const V: u8 = 0x19; pub const W: u8 = 0x1a; pub const X: u8 = 0x1b;
    pub const Y: u8 = 0x1c; pub const Z: u8 = 0x1d;
    pub const ENTER: u8 = 0x28;
    pub const ESCAPE: u8 = 0x29;
    pub const BACKSPACE: u8 = 0x2a;
    pub const TAB: u8 = 0x2b;
    pub const SPACE: u8 = 0x2c;
    pub const ARROW_RIGHT: u8 = 0x4f;
    pub const ARROW_LEFT: u8 = 0x50;
    pub const ARROW_DOWN: u8 = 0x51;
    pub const ARROW_UP: u8 = 0x52;
}

/// Capabilities advertised by a connected input backend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HidCapabilities {
    pub relative_pointer: bool,
    pub absolute_pointer: bool,
    pub mouse_buttons: bool,
    pub wheel: bool,
    pub keyboard: bool,
    pub text: bool,
}

/// Transport-independent interface. A backend must reject ordinary input unless its
/// target is authorized/bound and the transport is ready.
pub trait HidBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn is_ready(&self) -> bool;
    fn capabilities(&self) -> HidCapabilities;
    fn dispatch(&self, event: InputEvent) -> anyhow::Result<()>;

    fn move_pointer(&self, dx: i32, dy: i32) -> anyhow::Result<()> {
        let mut x=dx; let mut y=dy;
        while x != 0 || y != 0 {
            let sx=x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let sy=y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            self.dispatch(InputEvent::PointerMove { dx:sx, dy:sy })?;
            x-=sx as i32; y-=sy as i32;
        }
        Ok(())
    }
    fn click(&self, button: MouseButtons) -> anyhow::Result<()> {
        if button.bits().count_ones()!=1 { anyhow::bail!("click requires exactly one mouse button"); }
        self.dispatch(InputEvent::PointerButtons(button))?;
        self.dispatch(InputEvent::PointerButtons(MouseButtons::NONE))
    }
    fn scroll(&self, horizontal: i32, vertical: i32) -> anyhow::Result<()> {
        let mut x=horizontal; let mut y=vertical;
        while x!=0 || y!=0 {
            let sx=x.clamp(i16::MIN as i32,i16::MAX as i32) as i16;
            let sy=y.clamp(i16::MIN as i32,i16::MAX as i32) as i16;
            self.dispatch(InputEvent::Scroll { horizontal:sx, vertical:sy })?;
            x-=sx as i32; y-=sy as i32;
        }
        Ok(())
    }
    fn release_all(&self) -> anyhow::Result<()> { self.dispatch(InputEvent::ReleaseAll) }
}


/// High-level façade used by application and automation code. Business logic talks to
/// this type and never reaches into a concrete transport module.
pub struct HidController<B: HidBackend> {
    backend: B,
    mouse_buttons: std::sync::Mutex<MouseButtons>,
    /// Serializes complete HID operations (not merely individual BLE reports).
    operation_lock: std::sync::Mutex<()>,
}

impl<B: HidBackend> HidController<B> {
    pub fn new(backend: B) -> Self { Self { backend, mouse_buttons: std::sync::Mutex::new(MouseButtons::NONE), operation_lock: std::sync::Mutex::new(()) } }
    pub fn backend(&self) -> &B { &self.backend }
    pub fn is_ready(&self) -> bool { self.backend.is_ready() }
    pub fn capabilities(&self) -> HidCapabilities { self.backend.capabilities() }

    /// Run a lifecycle operation while no input transaction can be in flight.
    /// Use this for binding changes and other target-identity transitions.
    pub fn with_exclusive<F>(&self, operation: F) -> anyhow::Result<()>
    where
        F: FnOnce(&B) -> anyhow::Result<()>,
    {
        let _guard = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        operation(&self.backend)
    }

    pub fn send(&self, event: InputEvent) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        match event {
            InputEvent::PointerButtons(buttons) => {
                self.send_unlocked(InputEvent::PointerButtons(buttons))?;
                *self.mouse_buttons.lock().unwrap_or_else(|p| p.into_inner()) = buttons;
                Ok(())
            }
            InputEvent::ReleaseAll => {
                self.backend.release_all()?;
                *self.mouse_buttons.lock().unwrap_or_else(|p| p.into_inner()) = MouseButtons::NONE;
                Ok(())
            }
            other => self.send_unlocked(other),
        }
    }

    fn send_unlocked(&self, event: InputEvent) -> anyhow::Result<()> {
        if !matches!(event, InputEvent::ReleaseAll) && !self.backend.is_ready() {
            anyhow::bail!("HID 输入设备未就绪或尚未绑定");
        }
        self.backend.dispatch(event)
    }

    pub fn mouse_move(&self, dx: i32, dy: i32) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.mouse_move_unlocked(dx, dy)
    }

    fn mouse_move_unlocked(&self, dx: i32, dy: i32) -> anyhow::Result<()> {
        if !self.backend.is_ready() { anyhow::bail!("HID 输入设备未就绪或尚未绑定"); }
        self.backend.move_pointer(dx, dy)
    }

    pub fn mouse_down(&self, button: MouseButtons) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.mouse_down_unlocked(button)
    }

    fn mouse_down_unlocked(&self, button: MouseButtons) -> anyhow::Result<()> {
        let mut state = self.mouse_buttons.lock().unwrap_or_else(|p| p.into_inner());
        let next = MouseButtons::from_bits_truncate(state.bits() | button.bits());
        self.send_unlocked(InputEvent::PointerButtons(next))?;
        *state = next;
        Ok(())
    }

    pub fn mouse_up(&self, button: MouseButtons) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.mouse_up_unlocked(button)
    }

    fn mouse_up_unlocked(&self, button: MouseButtons) -> anyhow::Result<()> {
        let mut state = self.mouse_buttons.lock().unwrap_or_else(|p| p.into_inner());
        let next = MouseButtons::from_bits_truncate(state.bits() & !button.bits());
        self.send_unlocked(InputEvent::PointerButtons(next))?;
        *state = next;
        Ok(())
    }

    pub fn click(&self, button: MouseButtons) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        if !self.backend.is_ready() { anyhow::bail!("HID 输入设备未就绪或尚未绑定"); }
        self.backend.click(button)
    }

    pub fn drag(&self, dx: i32, dy: i32) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.mouse_down_unlocked(MouseButtons::LEFT)?;
        let movement = self.mouse_move_unlocked(dx, dy);
        let release = self.mouse_up_unlocked(MouseButtons::LEFT);
        match (movement, release) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) => Err(e.context("鼠标拖动失败，已释放按键")),
            (Ok(()), Err(e)) => Err(e.context("鼠标拖动完成，但释放按键失败")),
            (Err(a), Err(b)) => anyhow::bail!("鼠标拖动失败：{a:#}；释放按键失败：{b:#}"),
        }
    }

    pub fn scroll(&self, horizontal: i32, vertical: i32) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        if !self.backend.is_ready() { anyhow::bail!("HID 输入设备未就绪或尚未绑定"); }
        self.backend.scroll(horizontal, vertical)
    }

    /// Press and hold one USB HID keyboard usage. Pair with `key_up` or `release_all`.
    pub fn key_down(&self, usage: u8) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        if usage == 0 { anyhow::bail!("HID 键值 0 表示无按键，不能按下"); }
        self.send_unlocked(InputEvent::KeyState { usage, pressed: true })
    }

    /// Release one previously pressed USB HID keyboard usage.
    pub fn key_up(&self, usage: u8) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        if usage == 0 { anyhow::bail!("HID 键值 0 表示无按键，不能释放"); }
        self.send_unlocked(InputEvent::KeyState { usage, pressed: false })
    }

    /// Send a short key press.
    pub fn key_tap(&self, usage: u8) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        if usage == 0 { anyhow::bail!("HID 键值 0 表示无按键，不能点击"); }
        self.send_unlocked(InputEvent::KeyUsage(usage))
    }

    /// Set modifier keys (Ctrl/Shift/Alt/GUI) without changing the ordinary key.
    pub fn set_modifiers(&self, modifiers: KeyModifiers) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.send_unlocked(InputEvent::KeyModifiers(modifiers))
    }

    /// Send a modifier + key combination, then always attempt to clear modifiers.
    pub fn key_combo(&self, modifiers: KeyModifiers, usage: u8) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        if usage == 0 { anyhow::bail!("HID 键值 0 表示无按键，不能组成快捷键"); }
        self.send_unlocked(InputEvent::KeyModifiers(modifiers))?;
        let key_result = self.send_unlocked(InputEvent::KeyUsage(usage));
        let clear_result = self.send_unlocked(InputEvent::KeyModifiers(KeyModifiers::NONE));
        match (key_result, clear_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) => Err(error.context("快捷键发送失败，修饰键已清除")),
            (Ok(()), Err(error)) => Err(error.context("快捷键已发送，但清除修饰键失败")),
            (Err(key_error), Err(clear_error)) => anyhow::bail!(
                "快捷键发送失败：{key_error:#}；清除修饰键失败：{clear_error:#}"
            ),
        }
    }

    /// Release every held mouse button and keyboard key.
    pub fn release_all(&self) -> anyhow::Result<()> {
        let _operation = self.operation_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.backend.release_all()?;
        *self.mouse_buttons.lock().unwrap_or_else(|p| p.into_inner()) = MouseButtons::NONE;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mouse_buttons_combine_and_keep_known_bits() {
        assert_eq!((MouseButtons::LEFT | MouseButtons::RIGHT).bits(), 3);
        assert_eq!(MouseButtons::from_bits_truncate(0xff).bits(), 0x1f);
    }
    #[test]
    fn modifier_bits_match_usb_hid_modifier_order() {
        assert_eq!((KeyModifiers::LEFT_CTRL | KeyModifiers::LEFT_SHIFT).bits(), 3);
        assert_eq!(KeyModifiers::RIGHT_GUI.bits(), 0x80);
    }

    #[derive(Default)]
    struct RecordingBackend {
        events: std::sync::Mutex<Vec<InputEvent>>,
        ready: bool,
    }

    impl HidBackend for RecordingBackend {
        fn name(&self) -> &'static str { "test" }
        fn is_ready(&self) -> bool { self.ready }
        fn capabilities(&self) -> HidCapabilities { HidCapabilities { keyboard: true, ..Default::default() } }
        fn dispatch(&self, event: InputEvent) -> anyhow::Result<()> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }

    #[test]
    fn streamed_pointer_button_state_is_shared_with_controller_operations() {
        let backend = RecordingBackend { ready: true, ..Default::default() };
        let controller = HidController::new(backend);
        controller.send(InputEvent::PointerButtons(MouseButtons::LEFT)).unwrap();
        controller.mouse_up(MouseButtons::RIGHT).unwrap();
        let events = controller.backend().events.lock().unwrap();
        assert_eq!(events.as_slice(), &[
            InputEvent::PointerButtons(MouseButtons::LEFT),
            InputEvent::PointerButtons(MouseButtons::LEFT),
        ]);
    }

    #[test]
    fn release_all_resets_shared_mouse_button_state() {
        let backend = RecordingBackend { ready: true, ..Default::default() };
        let controller = HidController::new(backend);
        controller.send(InputEvent::PointerButtons(MouseButtons::LEFT)).unwrap();
        controller.release_all().unwrap();
        controller.mouse_up(MouseButtons::LEFT).unwrap();
        let events = controller.backend().events.lock().unwrap();
        assert_eq!(events.as_slice(), &[
            InputEvent::PointerButtons(MouseButtons::LEFT),
            InputEvent::ReleaseAll,
            InputEvent::PointerButtons(MouseButtons::NONE),
        ]);
    }

    #[test]
    fn key_combo_clears_modifiers_after_tapping_key() {
        let backend = RecordingBackend { ready: true, ..Default::default() };
        let controller = HidController::new(backend);
        controller.key_combo(KeyModifiers::LEFT_CTRL | KeyModifiers::LEFT_SHIFT, 0x04).unwrap();
        let events = controller.backend().events.lock().unwrap();
        assert_eq!(events.as_slice(), &[
            InputEvent::KeyModifiers(KeyModifiers::LEFT_CTRL | KeyModifiers::LEFT_SHIFT),
            InputEvent::KeyUsage(0x04),
            InputEvent::KeyModifiers(KeyModifiers::NONE),
        ]);
    }

    #[test]
    fn zero_is_not_a_valid_keyboard_usage() {
        let backend = RecordingBackend { ready: true, ..Default::default() };
        let controller = HidController::new(backend);
        assert!(controller.key_down(0).is_err());
        assert!(controller.key_up(0).is_err());
        assert!(controller.key_tap(0).is_err());
        assert!(controller.backend().events.lock().unwrap().is_empty());
    }

    #[test]
    fn ordinary_input_is_rejected_when_backend_is_not_ready() {
        let backend = RecordingBackend::default();
        let controller = HidController::new(backend);
        assert!(controller.key_tap(0x04).is_err());
        assert!(controller.click(MouseButtons::LEFT).is_err());
        assert!(controller.backend().events.lock().unwrap().is_empty());
    }
}

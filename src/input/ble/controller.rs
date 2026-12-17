//! High-level mouse and keyboard actions built on the Windows BLE HID service.

use anyhow::{Context, Result, bail};
use std::sync::Mutex;
use tokio::sync::Mutex as AsyncMutex;

use super::{
    reports::{AbsoluteMouseReport, KeyboardReport, MouseReport},
    service::BleHidService,
};
use crate::input::event::{InputEvent, KeyModifiers, MouseButtons};

/// Single-phone input controller. The BLE service remains responsible for GATT transport;
/// this type turns ordinary mouse and keyboard actions into correctly ordered HID reports.
pub struct BleInputController {
    service: BleHidService,
    input_state: Mutex<ControllerInputState>,
    observed_subscription_generation: Mutex<u64>,
    operation_lock: AsyncMutex<()>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ControllerInputState {
    buttons: MouseButtons,
    modifiers: KeyModifiers,
    keys: [u8; 6],
    absolute_position: Option<(u16, u16)>,
}

impl ControllerInputState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn apply(&mut self, event: InputEvent) {
        match event {
            InputEvent::PointerButtons(buttons) => self.buttons = buttons,
            InputEvent::KeyModifiers(modifiers) => self.modifiers = modifiers,
            InputEvent::KeyState { usage, pressed } => {
                if pressed {
                    if !self.keys.contains(&usage)
                        && let Some(slot) = self.keys.iter_mut().find(|key| **key == 0)
                    {
                        *slot = usage;
                    }
                } else if let Some(slot) = self.keys.iter_mut().find(|key| **key == usage) {
                    *slot = 0;
                }
            }
            InputEvent::ReleaseAll => {
                self.buttons = MouseButtons::NONE;
                self.modifiers = KeyModifiers::NONE;
                self.keys = [0; 6];
            }
            // Relative desktop movement changes the pointer position outside the
            // absolute-coordinate cache. Clear that cache so a later physical
            // mouse-button event is sent through the same relative HID report
            // channel instead of clicking at an old absolute coordinate.
            InputEvent::PointerMove { .. } => self.absolute_position = None,
            InputEvent::Scroll { .. } | InputEvent::KeyUsage(_) => {}
        }
    }
}

impl BleInputController {
    /// Starts advertising the HID service and returns a ready-to-use controller.
    pub async fn start() -> Result<Self> {
        let service = BleHidService::start().await?;
        let subscription_generation = service.subscription_generation();
        Ok(Self {
            service,
            input_state: Mutex::new(ControllerInputState::default()),
            observed_subscription_generation: Mutex::new(subscription_generation),
            operation_lock: AsyncMutex::new(()),
        })
    }

    /// Dispatches one platform-independent input event to the BLE HID transport.
    ///
    /// Button and modifier events update persistent state; subsequent pointer reports retain
    /// held buttons, and key taps retain currently-held modifiers. ReleaseAll clears both.
    pub async fn dispatch(&self, event: InputEvent) -> Result<()> {
        let _operation = self.operation_lock.lock().await;
        self.dispatch_locked(event).await
    }

    /// Dispatches an event only if it still belongs to the HID subscription that queued it.
    ///
    /// This closes the gap between the desktop worker's queue check and acquiring the
    /// controller operation lock: an event from a disconnected phone must not be adopted
    /// as fresh input by the next subscription.
    pub async fn dispatch_for_generation(
        &self,
        event: InputEvent,
        expected_generation: u64,
    ) -> Result<()> {
        let _operation = self.operation_lock.lock().await;
        self.dispatch_locked_for_generation(event, Some(expected_generation))
            .await
    }

    async fn dispatch_locked(&self, event: InputEvent) -> Result<()> {
        self.dispatch_locked_for_generation(event, None).await
    }

    async fn dispatch_locked_for_generation(
        &self,
        event: InputEvent,
        expected_generation: Option<u64>,
    ) -> Result<()> {
        if self.service.is_stopped() {
            bail!("BLE HID controller has stopped");
        }
        self.refresh_subscription_state();

        let operation_generation = self.service.subscription_generation();
        if expected_generation.is_some_and(|expected| {
            !queued_event_generation_matches(expected, operation_generation)
        }) {
            return Ok(());
        }

        // Observe Control Point suspend/resume and CCCD transitions before suppressing
        // input. Otherwise a generation change during suspend could leave stale held
        // buttons/modifiers in the controller when the host resumes.
        if self.service.is_suspended() {
            return Ok(());
        }

        match self
            .dispatch_reports_locked(event, operation_generation)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => {
                // A failed GATT notification may have reached the phone even when the
                // local call reports an error. Only send neutral reports to the same
                // subscription that received the failed operation; otherwise cleanup from
                // an old connection could inject reports into a newly connected phone.
                if !self.subscription_generation_matches(operation_generation) {
                    return Err(error.context(
                        "BLE input notification failed after subscription changed; skipped stale neutral reports",
                    ));
                }

                self.input_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .reset();
                let mouse_release = self
                    .service
                    .send_mouse_report_for_generation(MouseReport::release(), operation_generation)
                    .await;

                // The subscription can change while the mouse release is in flight. Recheck
                // before sending the keyboard release so the second half cannot target a
                // replacement connection.
                if !self.subscription_generation_matches(operation_generation) {
                    return match mouse_release {
                        Ok(()) => Err(error.context(
                            "BLE input notification failed; mouse neutral report sent, subscription changed before keyboard release",
                        )),
                        Err(mouse) => Err(anyhow::anyhow!(
                            "{error:#}; mouse neutral report also failed: {mouse:#}; subscription changed before keyboard release"
                        )),
                    };
                }

                let keyboard_release = self
                    .service
                    .send_keyboard_report_for_generation(
                        KeyboardReport::release(),
                        operation_generation,
                    )
                    .await;
                match (mouse_release, keyboard_release) {
                    (Ok(()), Ok(())) => {
                        Err(error.context("BLE input notification failed; neutral reports sent"))
                    }
                    (Err(mouse), Ok(())) => Err(anyhow::anyhow!(
                        "{error:#}; mouse neutral report also failed: {mouse:#}"
                    )),
                    (Ok(()), Err(keyboard)) => Err(anyhow::anyhow!(
                        "{error:#}; keyboard neutral report also failed: {keyboard:#}"
                    )),
                    (Err(mouse), Err(keyboard)) => Err(anyhow::anyhow!(
                        "{error:#}; mouse neutral report failed: {mouse:#}; keyboard neutral report failed: {keyboard:#}"
                    )),
                }
            }
        }
    }

    fn refresh_subscription_state(&self) {
        let current_generation = self.service.subscription_generation();
        let mut observed_generation = self
            .observed_subscription_generation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let previous_generation = *observed_generation;
        let state_reset = refresh_input_state(
            &mut self.input_state.lock().unwrap_or_else(|p| p.into_inner()),
            &mut observed_generation,
            current_generation,
        );
        if state_reset {
            tracing::info!(
                previous_generation,
                current_generation,
                "BLE HID subscription changed; cleared held input state"
            );
        }
    }

    fn subscription_generation_matches(&self, expected_generation: u64) -> bool {
        if self.service.subscription_generation() == expected_generation {
            return true;
        }
        self.refresh_subscription_state();
        false
    }

    async fn dispatch_reports_locked(
        &self,
        event: InputEvent,
        operation_generation: u64,
    ) -> Result<()> {
        if !self.subscription_generation_matches(operation_generation) {
            return Ok(());
        }
        let (buttons, modifiers, keys) = {
            let mut state = self.input_state.lock().unwrap_or_else(|p| p.into_inner());
            state.apply(event);
            (state.buttons, state.modifiers, state.keys)
        };

        match event {
            InputEvent::PointerMove { dx, dy } => {
                let (mut remaining_x, mut remaining_y) = (dx as i32, dy as i32);
                while remaining_x != 0 || remaining_y != 0 {
                    if !self.subscription_generation_matches(operation_generation) {
                        return Ok(());
                    }
                    let step_x = remaining_x.clamp(-127, 127) as i16;
                    let step_y = remaining_y.clamp(-127, 127) as i16;
                    self.service
                        .send_mouse_report_for_generation(
                            MouseReport::new(buttons, step_x, step_y, 0, 0),
                            operation_generation,
                        )
                        .await?;
                    remaining_x -= step_x as i32;
                    remaining_y -= step_y as i32;

                    // Do not add an artificial 8 ms delay between relative-motion
                    // reports. The WinRT GATT notification completion already provides
                    // transport backpressure; sleeping here makes the desktop worker
                    // accumulate stale pointer deltas, then replay them after the user
                    // has already moved elsewhere. Recheck the subscription immediately
                    // after each notification before sending another chunk.
                    if !self.subscription_generation_matches(operation_generation) {
                        return Ok(());
                    }
                }
                Ok(())
            }
            InputEvent::PointerButtons(_) => {
                if !self.subscription_generation_matches(operation_generation) {
                    return Ok(());
                }
                // Once an absolute position has been established, the button transition
                // must travel in that absolute report. Sending a relative mouse report
                // first can make the host process the click at the previous pointer
                // position before it receives the updated absolute coordinates.
                let absolute_position = self.input_state.lock()
                    .unwrap_or_else(|p| p.into_inner()).absolute_position;
                if let Some((x, y)) = absolute_position {
                    self.service.send_absolute_mouse_report_for_generation(
                        AbsoluteMouseReport::new(buttons, x, y), operation_generation
                    ).await
                } else {
                    self.service.send_mouse_report_for_generation(
                        MouseReport::new(buttons, 0, 0, 0, 0), operation_generation
                    ).await
                }
            }
            InputEvent::Scroll {
                horizontal,
                vertical,
            } => {
                if !self.subscription_generation_matches(operation_generation) {
                    return Ok(());
                }
                self.service
                    .send_mouse_report_for_generation(
                        MouseReport::new(buttons, 0, 0, vertical, horizontal),
                        operation_generation,
                    )
                    .await
            }
            InputEvent::KeyModifiers(_) => {
                let keys = self
                    .input_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .keys;
                if !self.subscription_generation_matches(operation_generation) {
                    return Ok(());
                }
                self.service
                    .send_keyboard_report_for_generation(
                        KeyboardReport::new(modifiers, keys),
                        operation_generation,
                    )
                    .await
            }
            InputEvent::KeyState { usage, pressed } => {
                if usage == 0 {
                    bail!("keyboard usage 0 is reserved for no key");
                }
                let keys = self
                    .input_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .keys;
                if pressed && !keys.contains(&usage) && !keys.contains(&0) {
                    bail!("USB HID keyboard supports at most six simultaneous non-modifier keys");
                }
                if !self.subscription_generation_matches(operation_generation) {
                    return Ok(());
                }
                self.service
                    .send_keyboard_report_for_generation(
                        KeyboardReport::new(modifiers, keys),
                        operation_generation,
                    )
                    .await
            }
            InputEvent::KeyUsage(usage) => {
                if usage == 0 {
                    bail!("keyboard usage 0 is reserved for no key");
                }
                if !self.subscription_generation_matches(operation_generation) {
                    return Ok(());
                }
                let mut pressed_keys = keys;
                if !pressed_keys.contains(&usage) {
                    let Some(slot) = pressed_keys.iter_mut().find(|key| **key == 0) else {
                        bail!(
                            "USB HID keyboard supports at most six simultaneous non-modifier keys"
                        );
                    };
                    *slot = usage;
                }
                self.service
                    .send_keyboard_report_for_generation(
                        KeyboardReport::new(modifiers, pressed_keys),
                        operation_generation,
                    )
                    .await?;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                if !self.subscription_generation_matches(operation_generation) {
                    return Ok(());
                }
                self.service
                    .send_keyboard_report_for_generation(
                        KeyboardReport::new(modifiers, keys),
                        operation_generation,
                    )
                    .await
            }
            InputEvent::ReleaseAll => {
                let absolute_position = self.input_state.lock()
                    .unwrap_or_else(|p| p.into_inner()).absolute_position;
                let absolute_release = if let Some((x, y)) = absolute_position {
                    self.service.send_absolute_mouse_report_for_generation(
                        AbsoluteMouseReport::release(x, y), operation_generation
                    ).await
                } else { Ok(()) };
                combine_release_results(
                    combine_release_results(
                        self.service.send_mouse_report_for_generation(
                            MouseReport::release(), operation_generation
                        ).await,
                        absolute_release,
                    ),
                    self.service.send_keyboard_report_for_generation(
                        KeyboardReport::release(), operation_generation
                    ).await,
                )
            },
        }
    }

    /// Sends relative pointer movement. Large movements are split into signed 8-bit reports.
    pub async fn move_mouse(&self, dx: i32, dy: i32) -> Result<()> {
        let _operation = self.operation_lock.lock().await;
        let (mut remaining_x, mut remaining_y) = (dx, dy);
        while remaining_x != 0 || remaining_y != 0 {
            let step_x = remaining_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let step_y = remaining_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            self.dispatch_locked(InputEvent::PointerMove {
                dx: step_x,
                dy: step_y,
            })
            .await?;
            remaining_x -= step_x as i32;
            remaining_y -= step_y as i32;
        }
        Ok(())
    }

    /// Moves the absolute HID pointer to a normalized screen position (0.0..=1.0).
    pub async fn move_mouse_absolute(&self, x: f64, y: f64) -> Result<()> {
        let _operation = self.operation_lock.lock().await;
        if self.service.is_stopped() {
            bail!("BLE HID controller has stopped");
        }
        self.refresh_subscription_state();
        if self.service.is_suspended() {
            return Ok(());
        }
        let generation = self.service.subscription_generation();
        let report = {
            let mut state = self.input_state.lock().unwrap_or_else(|p| p.into_inner());
            let report = AbsoluteMouseReport::from_normalized(state.buttons, x, y);
            state.absolute_position = Some((report.x, report.y));
            report
        };
        self.service.send_absolute_mouse_report_for_generation(report, generation).await?;
        tracing::info!(
            target_x = x,
            target_y = y,
            report_x = report.x,
            report_y = report.y,
            buttons = report.buttons.bits(),
            generation,
            "BLE absolute pointer GATT notification completed"
        );
        Ok(())
    }

    /// Clicks one mouse button while preserving any buttons already held.
    pub async fn click(&self, button: MouseButtons) -> Result<()> {
        let expected_generation = self.service.subscription_generation();
        self.click_for_generation(button, expected_generation).await
    }

    /// Clicks only within the HID subscription that queued the click.
    pub async fn click_for_generation(
        &self,
        button: MouseButtons,
        expected_generation: u64,
    ) -> Result<()> {
        if button.bits().count_ones() != 1 {
            bail!("click requires a supported mouse button");
        }
        let _operation = self.operation_lock.lock().await;
        self.refresh_subscription_state();
        let operation_generation = self.service.subscription_generation();
        if !queued_event_generation_matches(expected_generation, operation_generation) {
            bail!(
                "mouse click rejected: HID subscription changed before click (expected generation {}, actual {})",
                expected_generation,
                operation_generation
            );
        }
        if self.service.is_stopped() {
            bail!("mouse click rejected: BLE HID controller has stopped");
        }
        if self.service.is_suspended() {
            bail!("mouse click rejected: iPhone HID input is suspended");
        }

        // Automation clicks must always create a fresh button-down edge. If a prior
        // drag or interrupted click left the controller's cached state as LEFT,
        // computing previous_buttons | button would resend LEFT without a transition.
        // Send a neutral report at the current absolute position before pressing.
        self.dispatch_locked_for_generation(
            InputEvent::PointerButtons(MouseButtons::NONE),
            Some(operation_generation),
        )
        .await
        .context("sending neutral mouse report before click")?;
        if !self.subscription_generation_matches(operation_generation) {
            bail!("mouse click cancelled after neutral report because HID subscription changed");
        }
        if self.service.is_suspended() {
            bail!("mouse click cancelled after neutral report because iPhone HID input became suspended");
        }

        self.dispatch_locked_for_generation(
            InputEvent::PointerButtons(button),
            Some(operation_generation),
        )
        .await
        .context("sending mouse click press")?;
        if !self.subscription_generation_matches(operation_generation) {
            bail!("mouse click press was interrupted by an HID subscription change");
        }
        if self.service.is_suspended() {
            bail!("mouse click press was interrupted because iPhone HID input became suspended");
        }
        tracing::info!(
            generation = operation_generation,
            buttons = button.bits(),
            "BLE mouse click press GATT notification completed"
        );

        // iOS may acknowledge the GATT notification before its HID event loop
        // has delivered the press to the foreground app. Keep the automated
        // press long enough to be observed reliably.
        const CLICK_HOLD_MS: u64 = 180;
        tokio::time::sleep(std::time::Duration::from_millis(CLICK_HOLD_MS)).await;

        if !self.subscription_generation_matches(operation_generation) {
            bail!("mouse click release skipped because HID subscription changed after press");
        }
        if self.service.is_suspended() {
            bail!("mouse click release skipped because iPhone HID input became suspended after press");
        }
        self.dispatch_locked_for_generation(
            InputEvent::PointerButtons(MouseButtons::NONE),
            Some(operation_generation),
        )
        .await
        .context("sending mouse click release")?;
        if !self.subscription_generation_matches(operation_generation) {
            bail!("mouse click release was interrupted by an HID subscription change");
        }
        tracing::info!(
            generation = operation_generation,
            buttons = MouseButtons::NONE.bits(),
            "BLE mouse click release GATT notification completed"
        );
        Ok(())
    }

    /// Sends vertical wheel movement, splitting values larger than one HID report.
    pub async fn scroll(&self, amount: i32) -> Result<()> {
        let _operation = self.operation_lock.lock().await;
        let mut remaining = amount;
        while remaining != 0 {
            let step = remaining.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            self.dispatch_locked(InputEvent::Scroll {
                horizontal: 0,
                vertical: step,
            })
            .await?;
            remaining -= step as i32;
        }
        Ok(())
    }

    /// Taps a USB HID keyboard usage while preserving modifiers already held.
    pub async fn tap_key(&self, modifiers: KeyModifiers, usage: u8) -> Result<()> {
        if usage == 0 {
            bail!("keyboard usage 0 is reserved for no key");
        }
        let _operation = self.operation_lock.lock().await;
        self.tap_key_locked(modifiers, usage, None).await
    }

    async fn tap_key_locked(
        &self,
        modifiers: KeyModifiers,
        usage: u8,
        expected_generation: Option<u64>,
    ) -> Result<()> {
        self.refresh_subscription_state();
        if let Some(expected) = expected_generation
            && !self.subscription_generation_matches(expected)
        {
            return Ok(());
        }
        let operation_generation = self.service.subscription_generation();
        if expected_generation.is_some_and(|expected| expected != operation_generation) {
            return Ok(());
        }
        let previous_modifiers = self
            .input_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .modifiers;
        let modifier_result = self
            .dispatch_locked_for_generation(
                InputEvent::KeyModifiers(previous_modifiers | modifiers),
                Some(operation_generation),
            )
            .await;
        let key_result = if modifier_result.is_ok() {
            self.dispatch_locked_for_generation(
                InputEvent::KeyUsage(usage),
                Some(operation_generation),
            )
            .await
        } else {
            Ok(())
        };
        let restore_result = if self.subscription_generation_matches(operation_generation) {
            self.dispatch_locked_for_generation(
                InputEvent::KeyModifiers(previous_modifiers),
                Some(operation_generation),
            )
            .await
        } else {
            // Subscription changes invalidate the old held-modifier snapshot.
            Ok(())
        };
        match (modifier_result, key_result, restore_result) {
            (Ok(()), Ok(()), Ok(())) => Ok(()),
            (Err(error), _, Ok(())) => Err(error.context("setting modifiers for key tap")),
            (Ok(()), Err(error), Ok(())) => Err(error.context("sending key tap")),
            (Ok(()), Ok(()), Err(error)) => Err(error.context("restoring modifiers after key tap")),
            (modifier, key, restore) => Err(anyhow::anyhow!(
                "key tap failed (modifier: {}; key: {}; restore: {})",
                modifier
                    .err()
                    .map(|e| format!("{e:#}"))
                    .unwrap_or_else(|| "ok".into()),
                key.err()
                    .map(|e| format!("{e:#}"))
                    .unwrap_or_else(|| "ok".into()),
                restore
                    .err()
                    .map(|e| format!("{e:#}"))
                    .unwrap_or_else(|| "ok".into()),
            )),
        }
    }

    /// Types basic ASCII text. Unsupported non-ASCII characters return an error instead of
    /// silently producing incorrect input. Unicode text injection can be added separately.
    pub async fn type_text(&self, text: &str) -> Result<()> {
        let expected_generation = self.service.subscription_generation();
        self.type_text_for_generation(text, expected_generation)
            .await
    }

    /// Types text only while the HID subscription remains the one that queued the command.
    pub async fn type_text_for_generation(
        &self,
        text: &str,
        expected_generation: u64,
    ) -> Result<()> {
        // Validate the complete payload before sending the first HID report.
        let keys = validate_text(text)?;
        let _operation = self.operation_lock.lock().await;

        for (usage, shifted) in keys {
            if !self.subscription_generation_matches(expected_generation) {
                tracing::debug!(
                    expected_generation,
                    "Stopped BLE text input after HID subscription changed"
                );
                break;
            }
            let modifiers = if shifted {
                KeyModifiers::LEFT_SHIFT
            } else {
                KeyModifiers::NONE
            };
            self.tap_key_locked(modifiers, usage, Some(expected_generation))
                .await?;
            tokio::time::sleep(std::time::Duration::from_millis(8)).await;
            if !self.subscription_generation_matches(expected_generation) {
                tracing::debug!(
                    expected_generation,
                    "Stopped BLE text input after HID subscription changed"
                );
                break;
            }
        }
        Ok(())
    }

    /// Releases all mouse buttons and keyboard keys.
    pub async fn release_all(&self) -> Result<()> {
        self.dispatch(InputEvent::ReleaseAll).await
    }

    /// Stops BLE advertising.
    pub fn stop(&self) -> Result<()> {
        self.service.stop()
    }

    /// Returns the current HID report subscription generation.
    pub fn subscription_generation(&self) -> u64 {
        self.service.subscription_generation()
    }

    /// Changes the selected phone that receives HID input notifications.
    pub fn set_target_device_id(&self, device_id: Option<String>) {
        self.service.set_target_device_id(device_id);
        self.input_state.lock().unwrap_or_else(|p| p.into_inner()).reset();
        *self.observed_subscription_generation.lock().unwrap_or_else(|p| p.into_inner()) = self.service.subscription_generation();
    }

    /// Returns all distinct Windows device IDs currently subscribing to HID reports.
    pub fn subscribed_device_ids(&self) -> Vec<String> {
        self.service.subscribed_device_ids()
    }

    /// Returns the Windows device ID of the active HID host when both reports are ready.
    pub fn connected_device_id(&self) -> Option<String> {
        self.service.connected_device_id()
    }

    /// Returns the current HID report subscription state.
    pub fn connection_state(&self) -> super::service::BleConnectionState {
        self.service.connection_state()
    }

    /// Returns the friendly name of the connected BLE host.
    pub async fn connected_device_name(&self) -> Result<Option<String>> {
        self.service.connected_device_name().await
    }

    /// Returns the current Windows GATT advertising status.
    pub fn advertising_status(&self) -> Result<String> {
        self.service.advertising_status()
    }
}

fn combine_release_results(mouse: Result<()>, keyboard: Result<()>) -> Result<()> {
    match (mouse, keyboard) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error.context("sending mouse release report")),
        (Ok(()), Err(error)) => Err(error.context("sending keyboard release report")),
        (Err(mouse), Err(keyboard)) => Err(anyhow::anyhow!(
            "mouse release failed: {mouse:#}; keyboard release failed: {keyboard:#}"
        )),
    }
}

fn queued_event_generation_matches(expected: u64, actual: u64) -> bool {
    expected == actual
}

fn refresh_input_state(
    state: &mut ControllerInputState,
    observed_generation: &mut u64,
    current_generation: u64,
) -> bool {
    if *observed_generation == current_generation {
        return false;
    }
    state.reset();
    *observed_generation = current_generation;
    true
}

/// Validates and maps an entire message before any HID reports are sent.
pub(super) const MAX_TEXT_CHARACTERS: usize = 512;

fn validate_text(text: &str) -> Result<Vec<(u8, bool)>> {
    let character_count = text.chars().count();
    if character_count > MAX_TEXT_CHARACTERS {
        anyhow::bail!(
            "BLE text input is limited to {MAX_TEXT_CHARACTERS} characters per command (received {character_count})"
        );
    }

    let mut characters = text.chars().peekable();
    let mut keys = Vec::with_capacity(text.len());

    while let Some(character) = characters.next() {
        // Windows clipboard text commonly uses CRLF. Treat the pair as one Enter
        // press rather than submitting two consecutive lines.
        if character == '\r' && characters.peek() == Some(&'\n') {
            characters.next();
            keys.push((0x28, false));
            continue;
        }

        let key = ascii_key(character).ok_or_else(|| {
            anyhow::anyhow!(
                "unsupported character for BLE HID typing: {character:?}; only basic ASCII is supported"
            )
        })?;
        keys.push(key);
    }

    Ok(keys)
}

/// Maps a printable/basic control ASCII character to (USB HID usage, Shift required).
fn ascii_key(character: char) -> Option<(u8, bool)> {
    let key = match character {
        'a'..='z' => (0x04 + (character as u8 - b'a'), false),
        'A'..='Z' => (0x04 + (character as u8 - b'A'), true),
        '1'..='9' => (0x1e + (character as u8 - b'1'), false),
        '0' => (0x27, false),
        ' ' => (0x2c, false),
        '\n' | '\r' => (0x28, false),
        '\t' => (0x2b, false),
        '!' => (0x1e, true),
        '@' => (0x1f, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '-' => (0x2d, false),
        '_' => (0x2d, true),
        '=' => (0x2e, false),
        '+' => (0x2e, true),
        '[' => (0x2f, false),
        '{' => (0x2f, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        _ => return None,
    };
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::{
        ControllerInputState, MAX_TEXT_CHARACTERS, ascii_key, refresh_input_state, validate_text,
    };
    use crate::input::event::{InputEvent, KeyModifiers, MouseButtons};

    #[test]
    fn dispatcher_state_preserves_held_buttons_and_modifiers_until_release_all() {
        let mut state = ControllerInputState::default();
        state.apply(InputEvent::PointerButtons(
            MouseButtons::LEFT | MouseButtons::RIGHT,
        ));
        state.apply(InputEvent::KeyModifiers(KeyModifiers::LEFT_SHIFT));
        state.apply(InputEvent::PointerMove { dx: 12, dy: -4 });
        assert_eq!(state.buttons, MouseButtons::LEFT | MouseButtons::RIGHT);
        assert_eq!(state.modifiers, KeyModifiers::LEFT_SHIFT);

        state.reset();
        assert_eq!(state, ControllerInputState::default());
    }

    #[test]
    fn relative_pointer_motion_invalidates_stale_absolute_click_position() {
        let mut state = ControllerInputState {
            buttons: MouseButtons::NONE,
            modifiers: KeyModifiers::NONE,
            keys: [0; 6],
            absolute_position: Some((12_000, 24_000)),
        };

        state.apply(InputEvent::PointerMove { dx: 20, dy: -8 });

        assert_eq!(state.absolute_position, None);
    }

    #[test]
    fn absolute_pointer_position_is_retained_until_relative_motion_occurs() {
        let mut state = ControllerInputState::default();
        state.absolute_position = Some((12_000, 24_000));

        state.apply(InputEvent::PointerButtons(MouseButtons::LEFT));
        assert_eq!(state.absolute_position, Some((12_000, 24_000)));

        state.apply(InputEvent::PointerMove { dx: 1, dy: 0 });
        assert_eq!(state.absolute_position, None);
    }

    #[test]
    fn reset_clears_both_mouse_and_keyboard_state() {
        let mut state = ControllerInputState {
            buttons: MouseButtons::LEFT | MouseButtons::MIDDLE,
            modifiers: KeyModifiers::LEFT_ALT | KeyModifiers::LEFT_SHIFT,
            keys: [0x04, 0, 0, 0, 0, 0],
            absolute_position: None,
        };
        state.reset();
        assert_eq!(state, ControllerInputState::default());
    }

    #[test]
    fn pointer_and_key_events_do_not_clear_held_state() {
        let mut state = ControllerInputState {
            buttons: MouseButtons::MIDDLE,
            modifiers: KeyModifiers::LEFT_CTRL,
            keys: [0x04, 0, 0, 0, 0, 0],
            absolute_position: None,
        };
        state.apply(InputEvent::Scroll {
            horizontal: 0,
            vertical: 1,
        });
        state.apply(InputEvent::KeyUsage(0x04));
        state.apply(InputEvent::KeyState {
            usage: 0x04,
            pressed: true,
        });
        assert!(state.keys.contains(&0x04));
        state.apply(InputEvent::KeyState {
            usage: 0x04,
            pressed: false,
        });
        assert!(!state.keys.contains(&0x04));
        assert_eq!(state.buttons, MouseButtons::MIDDLE);
        assert_eq!(state.modifiers, KeyModifiers::LEFT_CTRL);
    }

    #[test]
    fn repeated_key_down_is_idempotent_and_release_preserves_other_keys() {
        let mut state = ControllerInputState::default();
        state.apply(InputEvent::KeyState {
            usage: 0x04,
            pressed: true,
        });
        state.apply(InputEvent::KeyState {
            usage: 0x05,
            pressed: true,
        });
        state.apply(InputEvent::KeyState {
            usage: 0x04,
            pressed: true,
        });
        assert_eq!(state.keys, [0x04, 0x05, 0, 0, 0, 0]);

        state.apply(InputEvent::KeyState {
            usage: 0x04,
            pressed: false,
        });
        assert_eq!(state.keys, [0, 0x05, 0, 0, 0, 0]);
    }

    #[test]
    fn release_all_clears_held_keyboard_keys_and_modifiers() {
        let mut state = ControllerInputState {
            buttons: MouseButtons::LEFT,
            modifiers: KeyModifiers::LEFT_SHIFT | KeyModifiers::RIGHT_CTRL,
            keys: [0x04, 0x05, 0, 0, 0, 0],
            absolute_position: None,
        };
        state.apply(InputEvent::ReleaseAll);
        assert_eq!(state, ControllerInputState::default());
    }

    #[test]
    fn release_all_reports_both_transport_failures() {
        use super::combine_release_results;
        use anyhow::anyhow;

        assert!(combine_release_results(Ok(()), Ok(())).is_ok());
        assert!(combine_release_results(Err(anyhow!("mouse")), Ok(())).is_err());
        assert!(combine_release_results(Ok(()), Err(anyhow!("keyboard"))).is_err());

        let error = combine_release_results(Err(anyhow!("mouse")), Err(anyhow!("keyboard")))
            .unwrap_err()
            .to_string();
        assert!(error.contains("mouse release failed"));
        assert!(error.contains("keyboard release failed"));
    }

    #[test]
    fn queued_events_are_rejected_after_subscription_generation_changes() {
        assert!(super::queued_event_generation_matches(7, 7));
        assert!(!super::queued_event_generation_matches(7, 8));
        assert!(!super::queued_event_generation_matches(8, 7));
    }

    #[test]
    fn subscription_generation_change_releases_held_input_state() {
        let mut state = ControllerInputState {
            buttons: MouseButtons::LEFT | MouseButtons::RIGHT,
            modifiers: KeyModifiers::LEFT_SHIFT | KeyModifiers::LEFT_CTRL,
            keys: [0x04, 0, 0, 0, 0, 0],
            absolute_position: None,
        };
        let mut observed_generation = 4;

        assert!(refresh_input_state(&mut state, &mut observed_generation, 5));
        assert_eq!(observed_generation, 5);
        assert_eq!(state, ControllerInputState::default());
        assert!(!refresh_input_state(
            &mut state,
            &mut observed_generation,
            5
        ));
    }

    #[test]
    fn maps_letters_and_uppercase_shift() {
        assert_eq!(ascii_key('a'), Some((0x04, false)));
        assert_eq!(ascii_key('Z'), Some((0x1d, true)));
    }

    #[test]
    fn maps_digits_and_common_punctuation() {
        assert_eq!(ascii_key('0'), Some((0x27, false)));
        assert_eq!(ascii_key('!'), Some((0x1e, true)));
        assert_eq!(ascii_key('?'), Some((0x38, true)));
    }

    #[test]
    fn maps_us_ascii_punctuation_to_expected_hid_usages() {
        let cases = [
            ('-', 0x2d, false),
            ('_', 0x2d, true),
            ('=', 0x2e, false),
            ('+', 0x2e, true),
            ('[', 0x2f, false),
            ('{', 0x2f, true),
            (']', 0x30, false),
            ('}', 0x30, true),
            ('\\', 0x31, false),
            ('|', 0x31, true),
            (';', 0x33, false),
            (':', 0x33, true),
            ('\'', 0x34, false),
            ('"', 0x34, true),
            ('`', 0x35, false),
            ('~', 0x35, true),
            (',', 0x36, false),
            ('<', 0x36, true),
            ('.', 0x37, false),
            ('>', 0x37, true),
            ('/', 0x38, false),
            ('?', 0x38, true),
        ];
        for (character, usage, shifted) in cases {
            assert_eq!(
                ascii_key(character),
                Some((usage, shifted)),
                "{character:?}"
            );
        }
    }

    #[test]
    fn rejects_non_printable_ascii_controls_except_supported_whitespace() {
        for character in ['\0', '\u{1b}', '\u{7f}'] {
            assert_eq!(ascii_key(character), None);
        }
        assert_eq!(ascii_key('\n'), Some((0x28, false)));
        assert_eq!(ascii_key('\t'), Some((0x2b, false)));
    }

    #[test]
    fn rejects_text_over_the_command_limit_before_mapping() {
        let too_long = "a".repeat(MAX_TEXT_CHARACTERS + 1);
        let error = validate_text(&too_long).unwrap_err();
        assert!(error.to_string().contains("512 characters"));
        assert_eq!(
            validate_text(&"a".repeat(MAX_TEXT_CHARACTERS))
                .unwrap()
                .len(),
            512
        );
    }

    #[test]
    fn rejects_non_ascii_text_before_typing_anything() {
        assert_eq!(ascii_key('中'), None);
        assert!(validate_text("hello 中 world").is_err());
    }

    #[test]
    fn normalizes_windows_crlf_to_one_enter_and_keeps_standalone_newlines() {
        let keys = validate_text("first\r\nsecond\nthird\rfourth").unwrap();
        assert_eq!(keys.len(), 25);
        assert_eq!(keys[5], (0x28, false));
        assert_eq!(keys[12], (0x28, false));
        assert_eq!(keys[18], (0x28, false));
        assert_eq!(keys.iter().filter(|(usage, _)| *usage == 0x28).count(), 3);
    }

    #[test]
    fn validates_complete_ascii_messages() {
        assert_eq!(validate_text("Hello, World! 123").unwrap().len(), 17);
        assert!(validate_text("").unwrap().is_empty());
        assert!(validate_text("line 1\nline 2").is_ok());
    }
}

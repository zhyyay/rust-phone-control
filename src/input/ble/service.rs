//! Windows HID-over-GATT peripheral services.
//!
//! This implementation targets a Report Host (the iPhone AssistiveTouch path). It exposes
//! HID Report characteristics. Windows reserves Device Information Service
//! (0x180A), so this app must not attempt to publish it. It deliberately does not publish Protocol
//! Mode because Boot Protocol characteristics are not implemented.

use anyhow::{Context, Result, anyhow, bail};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use windows_062::{
    Devices::Bluetooth::{
        BluetoothError, BluetoothLEDevice,
        GenericAttributeProfile::{
            GattCharacteristicProperties, GattCommunicationStatus, GattLocalCharacteristic, GattSubscribedClient,
            GattLocalCharacteristicParameters, GattLocalDescriptorParameters, GattLocalService,
            GattProtectionLevel, GattReadRequestedEventArgs, GattServiceProvider,
            GattServiceProviderAdvertisementStatusChangedEventArgs,
            GattServiceProviderAdvertisingParameters, GattWriteOption, GattWriteRequestedEventArgs,
        },
    },
    Foundation::TypedEventHandler,
    Storage::Streams::{DataReader, DataWriter},
    core::{GUID, HSTRING, IInspectable},
};

use super::descriptor::{
    HID_CONTROL_POINT, HID_INFORMATION, HID_INFORMATION_VALUE, HID_REPORT, HID_REPORT_MAP,
    HID_REPORT_MAP_CHARACTERISTIC, HID_REPORT_REFERENCE,
};
use super::reports::{ABSOLUTE_MOUSE_REPORT_LEN, AbsoluteMouseReport, KEYBOARD_REPORT_LEN, KeyboardReport, MOUSE_REPORT_LEN, MouseReport};

static MOUSE_REPORTS_SENT: AtomicU64 = AtomicU64::new(0);

/// Observable HID subscription state for the active BLE peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BleConnectionState {
    Disconnected,
    PartiallySubscribed,
    Suspended,
    Ready,
}

/// A running, single-active-phone HID peripheral.
pub struct BleHidService {
    providers: Vec<GattServiceProvider>,
    mouse_report: GattLocalCharacteristic,
    absolute_mouse_report: GattLocalCharacteristic,
    keyboard_report: GattLocalCharacteristic,
    suspended: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    advertising_stopped: AtomicBool,
    mouse_state: Arc<Mutex<Vec<u8>>>,
    absolute_mouse_state: Arc<Mutex<Vec<u8>>>,
    keyboard_state: Arc<Mutex<Vec<u8>>>,
    subscription_generation: Arc<AtomicU64>,
    subscription_transition_lock: Arc<Mutex<()>>,
    mouse_subscribers: Arc<AtomicUsize>,
    absolute_mouse_subscribers: Arc<AtomicUsize>,
    keyboard_subscribers: Arc<AtomicUsize>,
    mouse_connected_device_id: Arc<Mutex<Option<String>>>,
    absolute_mouse_connected_device_id: Arc<Mutex<Option<String>>>,
    keyboard_connected_device_id: Arc<Mutex<Option<String>>>,
    target_device_id: Arc<Mutex<Option<String>>>,
}

impl BleHidService {
    /// Creates the HID GATT service and starts advertising.
    pub async fn start() -> Result<Self> {
        let (hid_provider, hid_service) = create_primary_service(0x1812)
            .await
            .context("creating HID GATT service provider")?;

        create_static_characteristic(
            &hid_service,
            HID_INFORMATION,
            &HID_INFORMATION_VALUE,
            GattCharacteristicProperties::Read,
        )
        .await
        .context("creating HID Information characteristic")?;

        create_static_characteristic(
            &hid_service,
            HID_REPORT_MAP_CHARACTERISTIC,
            HID_REPORT_MAP,
            GattCharacteristicProperties::Read,
        )
        .await
        .context("creating HID Report Map characteristic")?;

        let suspended = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let mouse_state = Arc::new(Mutex::new(vec![0; MOUSE_REPORT_LEN]));
        let absolute_mouse_state = Arc::new(Mutex::new(vec![0; ABSOLUTE_MOUSE_REPORT_LEN]));
        let keyboard_state = Arc::new(Mutex::new(vec![0; KEYBOARD_REPORT_LEN]));
        let subscription_generation = Arc::new(AtomicU64::new(0));
        let subscription_transition_lock = Arc::new(Mutex::new(()));
        let mouse_subscribers = Arc::new(AtomicUsize::new(0));
        let absolute_mouse_subscribers = Arc::new(AtomicUsize::new(0));
        let keyboard_subscribers = Arc::new(AtomicUsize::new(0));
        let mouse_connected_device_id = Arc::new(Mutex::new(None));
        let absolute_mouse_connected_device_id = Arc::new(Mutex::new(None));
        let keyboard_connected_device_id = Arc::new(Mutex::new(None));
        let target_device_id = Arc::new(Mutex::new(None));
        let control_point = create_characteristic(
            &hid_service,
            HID_CONTROL_POINT,
            GattCharacteristicProperties::Write
                | GattCharacteristicProperties::WriteWithoutResponse,
        )
        .await
        .context("creating HID Control Point characteristic")?;

        let callback_runtime = tokio::runtime::Handle::current();
        let control_point_suspended = Arc::clone(&suspended);
        let control_point_mouse_state = Arc::clone(&mouse_state);
        let control_point_keyboard_state = Arc::clone(&keyboard_state);
        let control_point_subscription_generation = Arc::clone(&subscription_generation);
        let control_point_transition_lock = Arc::clone(&subscription_transition_lock);
        let control_point_stopped = Arc::clone(&stopped);
        control_point.WriteRequested(&TypedEventHandler::<
            GattLocalCharacteristic,
            GattWriteRequestedEventArgs,
        >::new(move |_sender, args| {
            if let Some(args) = args.cloned() {
                let deferral = args.GetDeferral()?;
                let suspended = Arc::clone(&control_point_suspended);
                let mouse_state = Arc::clone(&control_point_mouse_state);
                let keyboard_state = Arc::clone(&control_point_keyboard_state);
                let subscription_generation = Arc::clone(&control_point_subscription_generation);
                let transition_lock = Arc::clone(&control_point_transition_lock);
                let stopped = Arc::clone(&control_point_stopped);
                let runtime = callback_runtime.clone();
                runtime.spawn(async move {
                    let result = async {
                        let request = args.GetRequestAsync()?.await?;
                        if request.Offset()? != 0 {
                            if request.Option()? == GattWriteOption::WriteWithResponse {
                                request.RespondWithProtocolError(0x07)?;
                            }
                            return Ok::<(), windows_062::core::Error>(());
                        }

                        let reader = DataReader::FromBuffer(&request.Value()?)?;
                        if reader.UnconsumedBufferLength()? != 1 {
                            if request.Option()? == GattWriteOption::WriteWithResponse {
                                request.RespondWithProtocolError(0x0D)?;
                            }
                            return Ok::<(), windows_062::core::Error>(());
                        }

                        let control_point_value = reader.ReadByte()?;
                        match control_point_value {
                            0x00 | 0x01 => {
                                let _transition =
                                    transition_lock.lock().unwrap_or_else(|p| p.into_inner());
                                apply_control_point_transition_if_active(
                                    control_point_value,
                                    &stopped,
                                    &suspended,
                                    &mouse_state,
                                    &keyboard_state,
                                    &subscription_generation,
                                );
                            }
                            _ => {
                                if request.Option()? == GattWriteOption::WriteWithResponse {
                                    request.RespondWithProtocolError(0x80)?;
                                }
                                return Ok(());
                            }
                        }

                        if request.Option()? == GattWriteOption::WriteWithResponse {
                            request.Respond()?;
                        }
                        Ok(())
                    }
                    .await;

                    if let Err(error) = result {
                        tracing::warn!("HID Control Point write failed: {error}");
                    }
                    if let Err(error) = deferral.Complete() {
                        tracing::warn!("HID Control Point deferral completion failed: {error}");
                    }
                });
            }
            Ok(())
        }))?;

        let mouse_report = create_input_report_characteristic(
            &hid_service,
            Arc::clone(&mouse_state),
            Arc::clone(&stopped),
            Arc::clone(&subscription_transition_lock),
        )
        .await
        .context("creating mouse input Report characteristic")?;
        add_report_reference(&mouse_report, 6).await?;

        let absolute_mouse_report = create_input_report_characteristic(
            &hid_service,
            Arc::clone(&absolute_mouse_state),
            Arc::clone(&stopped),
            Arc::clone(&subscription_transition_lock),
        )
        .await
        .context("creating absolute mouse input Report characteristic")?;
        add_report_reference(&absolute_mouse_report, 1).await?;

        let keyboard_report = create_input_report_characteristic(
            &hid_service,
            Arc::clone(&keyboard_state),
            Arc::clone(&stopped),
            Arc::clone(&subscription_transition_lock),
        )
        .await
        .context("creating keyboard input Report characteristic")?;
        add_report_reference(&keyboard_report, 2).await?;

        // A BLE link can be connected without the HID host subscribing to input reports.
        // Reset cached reports on every CCCD transition so a newly subscribed host never
        // inherits stale held buttons or modifiers from an earlier connection.
        let mouse_subscription_state = Arc::clone(&mouse_state);
        let mouse_subscription_peer_state = Arc::clone(&keyboard_state);
        let mouse_transition_lock = Arc::clone(&subscription_transition_lock);
        let mouse_subscription_generation = Arc::clone(&subscription_generation);
        let mouse_subscription_count = Arc::clone(&mouse_subscribers);
        let mouse_subscription_stopped = Arc::clone(&stopped);
        let mouse_peer_id = Arc::clone(&mouse_connected_device_id);
        mouse_report.SubscribedClientsChanged(&TypedEventHandler::<
            GattLocalCharacteristic,
            IInspectable,
        >::new(move |sender, _args| {
            let sender = sender.ok()?;
            match sender.SubscribedClients() {
                Ok(clients) => {
                    let _transition = mouse_transition_lock
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let count = clients.Size().unwrap_or(0);
                    let device_id = if count == 1 {
                        clients
                            .GetAt(0)
                            .ok()
                            .and_then(|client| client.Session().ok())
                            .and_then(|session| session.DeviceId().ok())
                            .and_then(|device_id| device_id.Id().ok())
                            .map(|id| id.to_string())
                    } else { None };
                    *mouse_peer_id.lock().unwrap_or_else(|p| p.into_inner()) = device_id;
                    if !apply_subscription_change_if_active(
                        count as usize,
                        &mouse_subscription_stopped,
                        &mouse_subscription_count,
                        &mouse_subscription_state,
                        &mouse_subscription_peer_state,
                        &mouse_subscription_generation,
                    ) {
                        return Ok(());
                    }
                    tracing::info!(count, "iPhone mouse HID report subscription count changed");
                }
                Err(error) => {
                    tracing::warn!("Could not read mouse HID subscribed clients: {error}")
                }
            }
            Ok(())
        }))?;
        let absolute_subscription_state = Arc::clone(&absolute_mouse_state);
        let absolute_subscription_mouse_state = Arc::clone(&mouse_state);
        let absolute_subscription_keyboard_state = Arc::clone(&keyboard_state);
        let absolute_transition_lock = Arc::clone(&subscription_transition_lock);
        let absolute_subscription_generation = Arc::clone(&subscription_generation);
        let absolute_subscription_count = Arc::clone(&absolute_mouse_subscribers);
        let absolute_subscription_stopped = Arc::clone(&stopped);
        let absolute_peer_id = Arc::clone(&absolute_mouse_connected_device_id);
        absolute_mouse_report.SubscribedClientsChanged(&TypedEventHandler::<
            GattLocalCharacteristic,
            IInspectable,
        >::new(move |sender, _args| {
            let sender = sender.ok()?;
            match sender.SubscribedClients() {
                Ok(clients) => {
                    let _transition = absolute_transition_lock
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let count = clients.Size().unwrap_or(0);
                    let device_id = if count == 1 {
                        clients.GetAt(0).ok()
                            .and_then(|client| client.Session().ok())
                            .and_then(|session| session.DeviceId().ok())
                            .and_then(|device_id| device_id.Id().ok())
                            .map(|id| id.to_string())
                    } else { None };
                    *absolute_peer_id.lock().unwrap_or_else(|p| p.into_inner()) = device_id;
                    if !apply_absolute_subscription_change_if_active(
                        count as usize,
                        &absolute_subscription_stopped,
                        &absolute_subscription_count,
                        &absolute_subscription_state,
                        &absolute_subscription_mouse_state,
                        &absolute_subscription_keyboard_state,
                        &absolute_subscription_generation,
                    ) {
                        return Ok(());
                    }
                    tracing::info!(count, "iPhone absolute mouse HID report subscription count changed");
                }
                Err(error) => tracing::warn!("Could not read absolute mouse HID subscribed clients: {error}"),
            }
            Ok(())
        }))?;

        let keyboard_subscription_state = Arc::clone(&keyboard_state);
        let keyboard_subscription_peer_state = Arc::clone(&mouse_state);
        let keyboard_transition_lock = Arc::clone(&subscription_transition_lock);
        let keyboard_subscription_generation = Arc::clone(&subscription_generation);
        let keyboard_subscription_count = Arc::clone(&keyboard_subscribers);
        let keyboard_subscription_stopped = Arc::clone(&stopped);
        let keyboard_peer_id = Arc::clone(&keyboard_connected_device_id);
        keyboard_report.SubscribedClientsChanged(&TypedEventHandler::<
            GattLocalCharacteristic,
            IInspectable,
        >::new(move |sender, _args| {
            let sender = sender.ok()?;
            match sender.SubscribedClients() {
                Ok(clients) => {
                    let _transition = keyboard_transition_lock
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let count = clients.Size().unwrap_or(0);
                    let device_id = if count == 1 {
                        clients.GetAt(0).ok()
                            .and_then(|client| client.Session().ok())
                            .and_then(|session| session.DeviceId().ok())
                            .and_then(|device_id| device_id.Id().ok())
                            .map(|id| id.to_string())
                    } else { None };
                    *keyboard_peer_id.lock().unwrap_or_else(|p| p.into_inner()) = device_id;
                    if !apply_subscription_change_if_active(
                        count as usize,
                        &keyboard_subscription_stopped,
                        &keyboard_subscription_count,
                        &keyboard_subscription_peer_state,
                        &keyboard_subscription_state,
                        &keyboard_subscription_generation,
                    ) {
                        return Ok(());
                    }
                    tracing::info!(
                        count,
                        "iPhone keyboard HID report subscription count changed"
                    );
                }
                Err(error) => {
                    tracing::warn!("Could not read keyboard HID subscribed clients: {error}")
                }
            }
            Ok(())
        }))?;

        tracing::info!("HID mouse and keyboard report subscription diagnostics are enabled");

        // Windows reserves Device Information Service (0x180A) for the system.
        // Applications receive BluetoothError::DisabledByPolicy when trying to publish it.
        // Publish HID alone during the first radio test: a second GATT provider advertising
        // simultaneously may cause Windows to abort advertising on some adapters. Battery
        // Service can be restored after single-provider advertising is verified.
        let providers = vec![hid_provider];
        start_advertising_providers(&providers).context("starting Windows BLE GATT advertising")?;

        tracing::info!(
            "Windows HID-over-GATT advertising request submitted (Report Host, single active controller)"
        );
        Ok(Self {
            providers,
            mouse_report,
            absolute_mouse_report,
            keyboard_report,
            suspended,
            stopped,
            advertising_stopped: AtomicBool::new(false),
            mouse_state,
            absolute_mouse_state,
            keyboard_state,
            subscription_generation,
            subscription_transition_lock,
            mouse_subscribers,
            absolute_mouse_subscribers,
            keyboard_subscribers,
            mouse_connected_device_id,
            absolute_mouse_connected_device_id,
            keyboard_connected_device_id,
            target_device_id,
        })
    }

    /// Sends a mouse report only while the originating HID subscription is current.
    ///
    /// The generation is checked before updating cached state and again after the
    /// asynchronous Windows notification completes. A transition during the native
    /// call makes its completion stale and prevents it from being treated as success
    /// or triggering recovery against a replacement peer.
    pub async fn send_mouse_report_for_generation(
        &self,
        report: MouseReport,
        expected_generation: u64,
    ) -> Result<()> {
        let report_bytes = report.as_bytes();
        let buffer = buffer_from_bytes(&report_bytes)?;
        let notification = {
            let _transition = self
                .subscription_transition_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !self.delivery_generation_is_current(expected_generation) {
                return Ok(());
            }
            *self.mouse_state.lock().unwrap_or_else(|p| p.into_inner()) = report_bytes.to_vec();
            // Start the native operation while transitions are excluded. The lock is
            // released before awaiting so WinRT callbacks can make progress.
            let client = self.target_subscribed_client(&self.mouse_report)?;
            self.mouse_report.NotifyValueForSubscribedClientAsync(&buffer, &client)?
        };
        let results = match notification.await {
            Ok(results) => results,
            Err(_error) if !self.delivery_generation_is_current(expected_generation) => {
                tracing::debug!(
                    expected_generation,
                    "Discarded stale mouse HID notification failure"
                );
                return Ok(());
            }
            Err(error) => return Err(error).context("sending mouse HID notification"),
        };
        if !self.delivery_generation_is_current(expected_generation) {
            return Ok(());
        }

        if !self.delivery_generation_is_current(expected_generation) { return Ok(()); }
        let status = results.Status()?;
        if status != GattCommunicationStatus::Success {
            bail!("mouse HID notification failed for selected client: {status:?} (protocol error: {:?})", results.ProtocolError());
        }
        let sent = MOUSE_REPORTS_SENT.fetch_add(1, Ordering::Relaxed) + 1;
        if sent == 1 || sent % 100 == 0 {
            tracing::info!(
                sent,
                generation = expected_generation,
                "Windows BLE mouse HID notification completed successfully"
            );
        }
        Ok(())
    }

    /// Sends a six-byte absolute mouse report on Report ID 1.
    /// The same subscription generation guard is used as relative mouse and keyboard delivery.
    pub async fn send_absolute_mouse_report_for_generation(
        &self,
        report: AbsoluteMouseReport,
        expected_generation: u64,
    ) -> Result<()> {
        let report_bytes = report.as_bytes();
        let buffer = buffer_from_bytes(&report_bytes)?;
        let notification = {
            let _transition = self
                .subscription_transition_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !self.delivery_generation_is_current(expected_generation) {
                return Ok(());
            }
            *self.absolute_mouse_state.lock().unwrap_or_else(|p| p.into_inner()) =
                report_bytes.to_vec();
            let client = self.target_subscribed_client(&self.absolute_mouse_report)?;
            self.absolute_mouse_report.NotifyValueForSubscribedClientAsync(&buffer, &client)?
        };
        let results = match notification.await {
            Ok(results) => results,
            Err(_error) if !self.delivery_generation_is_current(expected_generation) => {
                tracing::debug!(
                    expected_generation,
                    "Discarded stale absolute mouse HID notification failure"
                );
                return Ok(());
            }
            Err(error) => return Err(error).context("sending absolute mouse HID notification"),
        };
        if !self.delivery_generation_is_current(expected_generation) {
            return Ok(());
        }
        if !self.delivery_generation_is_current(expected_generation) { return Ok(()); }
        let status = results.Status()?;
        if status != GattCommunicationStatus::Success {
            bail!("absolute mouse HID notification failed for selected client: {status:?} (protocol error: {:?})", results.ProtocolError());
        }
        Ok(())
    }

    /// Sends an eight-byte keyboard report only while the originating HID subscription is current.
    pub async fn send_keyboard_report_for_generation(
        &self,
        report: KeyboardReport,
        expected_generation: u64,
    ) -> Result<()> {
        let report_bytes = report.as_bytes();
        let buffer = buffer_from_bytes(&report_bytes)?;
        let notification = {
            let _transition = self
                .subscription_transition_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !self.delivery_generation_is_current(expected_generation) {
                return Ok(());
            }
            *self
                .keyboard_state
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = report_bytes.to_vec();
            let client = self.target_subscribed_client(&self.keyboard_report)?;
            self.keyboard_report.NotifyValueForSubscribedClientAsync(&buffer, &client)?
        };
        let results = match notification.await {
            Ok(results) => results,
            Err(_error) if !self.delivery_generation_is_current(expected_generation) => {
                tracing::debug!(
                    expected_generation,
                    "Discarded stale keyboard HID notification failure"
                );
                return Ok(());
            }
            Err(error) => return Err(error).context("sending keyboard HID notification"),
        };
        if !self.delivery_generation_is_current(expected_generation) {
            return Ok(());
        }

        if !self.delivery_generation_is_current(expected_generation) { return Ok(()); }
        let status = results.Status()?;
        if status != GattCommunicationStatus::Success {
            bail!("keyboard HID notification failed for selected client: {status:?} (protocol error: {:?})", results.ProtocolError());
        }
        Ok(())
    }

    /// Sends a five-byte mouse input report using the currently observed subscription.
    pub async fn send_mouse_report(&self, report: MouseReport) -> Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            bail!("BLE HID service has stopped");
        }
        let generation = self.subscription_generation();
        self.send_mouse_report_for_generation(report, generation)
            .await
    }

    /// Sends an eight-byte keyboard input report using the currently observed subscription.
    pub async fn send_keyboard_report(&self, report: KeyboardReport) -> Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            bail!("BLE HID service has stopped");
        }
        let generation = self.subscription_generation();
        self.send_keyboard_report_for_generation(report, generation)
            .await
    }

    fn delivery_generation_is_current(&self, expected_generation: u64) -> bool {
        delivery_generation_matches(
            self.subscription_generation.load(Ordering::Acquire),
            expected_generation,
            self.suspended.load(Ordering::Acquire),
            self.stopped.load(Ordering::Acquire),
        ) && self.connection_state() == BleConnectionState::Ready
    }

    /// Returns whether the HID host has suspended input reports.
    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Acquire)
    }

    /// Returns whether advertising has been stopped for this service instance.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Selects the only phone that is authorized to receive HID input.
    pub fn set_target_device_id(&self, device_id: Option<String>) {
        let mut target = self.target_device_id.lock().unwrap_or_else(|p| p.into_inner());
        if *target != device_id {
            *target = device_id;
            self.subscription_generation.fetch_add(1, Ordering::AcqRel);
            *self.mouse_state.lock().unwrap_or_else(|p| p.into_inner()) = vec![0; MOUSE_REPORT_LEN];
            *self.absolute_mouse_state.lock().unwrap_or_else(|p| p.into_inner()) = vec![0; ABSOLUTE_MOUSE_REPORT_LEN];
            *self.keyboard_state.lock().unwrap_or_else(|p| p.into_inner()) = vec![0; KEYBOARD_REPORT_LEN];
        }
    }

    fn target_subscribed_client(&self, characteristic: &GattLocalCharacteristic) -> Result<GattSubscribedClient> {
        let target = self.target_device_id.lock().unwrap_or_else(|p| p.into_inner()).clone()
            .context("蓝牙尚未绑定目标手机")?;
        find_subscribed_client(characteristic, &target)?
            .context("已绑定手机未订阅此 HID 输入通道")
    }

    /// Readiness is evaluated for the explicitly selected phone, not by requiring
    /// it to be the only phone subscribed to the Windows HID service.
    pub fn connection_state(&self) -> BleConnectionState {
        if self.stopped.load(Ordering::Acquire) { return BleConnectionState::Disconnected; }
        if self.suspended.load(Ordering::Acquire) { return BleConnectionState::Suspended; }
        let Some(target) = self.target_device_id.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
            return BleConnectionState::Disconnected;
        };
        let mouse = find_subscribed_client(&self.mouse_report, &target).ok().flatten().is_some();
        let absolute = find_subscribed_client(&self.absolute_mouse_report, &target).ok().flatten().is_some();
        let keyboard = find_subscribed_client(&self.keyboard_report, &target).ok().flatten().is_some();
        if mouse && absolute && keyboard { BleConnectionState::Ready } else {
            let any = self.subscribed_device_ids().contains(&target);
            if any { BleConnectionState::PartiallySubscribed } else { BleConnectionState::Disconnected }
        }
    }

    /// Returns the explicitly selected Windows device ID when all its HID reports are ready.
    pub fn connected_device_id(&self) -> Option<String> {
        if self.connection_state() != BleConnectionState::Ready { return None; }
        self.target_device_id.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Returns every distinct Windows device ID currently subscribed to any HID input report.
    ///
    /// A device may subscribe to several report characteristics, so IDs are de-duplicated.
    /// This is an inventory only: multi-peer input routing remains disabled until notifications
    /// can be delivered to an explicitly selected GATT subscribed client.
    pub fn subscribed_device_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        append_subscribed_device_ids(&self.mouse_report, &mut ids);
        append_subscribed_device_ids(&self.absolute_mouse_report, &mut ids);
        append_subscribed_device_ids(&self.keyboard_report, &mut ids);
        ids.sort();
        ids.dedup();
        ids
    }

    /// Resolves the active BLE host's friendly Windows device name.
    pub async fn connected_device_name(&self) -> Result<Option<String>> {
        let Some(device_id) = self.connected_device_id() else {
            return Ok(None);
        };
        let device = BluetoothLEDevice::FromIdAsync(&HSTRING::from(device_id))?
            .await
            .context("resolving connected BLE host device information")?;
        let name = device.Name()?.to_string();
        Ok((!name.trim().is_empty()).then_some(name))
    }

    /// Returns a generation that changes whenever input delivery is interrupted.
    pub fn subscription_generation(&self) -> u64 {
        self.subscription_generation.load(Ordering::Acquire)
    }

    /// Stops advertising all published GATT services.
    pub fn stop(&self) -> Result<()> {
        self.stopped.store(true, Ordering::Release);
        let _transition = self
            .subscription_transition_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.suspended.store(true, Ordering::Release);

        // A successful stop is terminal for this service instance. Keep the flag
        // false on failure so a later stop call or Drop can retry native cleanup.
        if self.advertising_stopped.load(Ordering::Acquire) {
            return Ok(());
        }

        *self.absolute_mouse_state.lock().unwrap_or_else(|p| p.into_inner()) =
            vec![0; ABSOLUTE_MOUSE_REPORT_LEN];
        reset_cached_reports(
            &self.mouse_state,
            &self.keyboard_state,
            &self.subscription_generation,
        );
        self.mouse_subscribers.store(0, Ordering::Release);
        self.keyboard_subscribers.store(0, Ordering::Release);
        *self
            .mouse_connected_device_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .absolute_mouse_connected_device_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.absolute_mouse_subscribers.store(0, Ordering::Release);
        *self
            .keyboard_connected_device_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;

        let mut first_error = None;
        for provider in &self.providers {
            if let Err(error) = provider.StopAdvertising() {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error).context("stopping one or more Windows BLE GATT services");
        }
        self.advertising_stopped.store(true, Ordering::Release);
        Ok(())
    }

    /// Returns the current Windows advertising status for every published service.
    pub fn advertising_status(&self) -> Result<String> {
        self.providers
            .iter()
            .map(|provider| Ok(format!("{:?}", provider.AdvertisementStatus()?)))
            .collect::<Result<Vec<_>>>()
            .map(|statuses| statuses.join(", "))
    }
}

impl Drop for BleHidService {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if self.advertising_stopped.swap(true, Ordering::AcqRel) {
            return;
        }

        for provider in &self.providers {
            if let Err(error) = provider.StopAdvertising() {
                tracing::warn!(
                    error = %error,
                    "BLE HID advertising cleanup retry failed while dropping service"
                );
            }
        }
    }
}

fn find_subscribed_client(characteristic: &GattLocalCharacteristic, target_id: &str) -> Result<Option<GattSubscribedClient>> {
    let clients = characteristic.SubscribedClients()?;
    for index in 0..clients.Size()? {
        let client = clients.GetAt(index)?;
        let id = client.Session()?.DeviceId()?.Id()?.to_string();
        if id == target_id { return Ok(Some(client)); }
    }
    Ok(None)
}

fn append_subscribed_device_ids(characteristic: &GattLocalCharacteristic, ids: &mut Vec<String>) {
    let Ok(clients) = characteristic.SubscribedClients() else {
        return;
    };
    let count = clients.Size().unwrap_or(0);
    for index in 0..count {
        let Some(id) = clients
            .GetAt(index)
            .ok()
            .and_then(|client| client.Session().ok())
            .and_then(|session| session.DeviceId().ok())
            .and_then(|device_id| device_id.Id().ok())
            .map(|id| id.to_string())
        else {
            continue;
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
}

fn report_bytes_for_read(stopped: &AtomicBool, current_report: &Mutex<Vec<u8>>) -> Vec<u8> {
    let current_report = current_report.lock().unwrap_or_else(|p| p.into_inner());
    if stopped.load(Ordering::Acquire) {
        vec![0; current_report.len()]
    } else {
        current_report.clone()
    }
}

fn apply_absolute_subscription_change_if_active(
    count: usize,
    stopped: &AtomicBool,
    subscriber_count: &AtomicUsize,
    absolute_mouse_state: &Mutex<Vec<u8>>,
    relative_mouse_state: &Mutex<Vec<u8>>,
    keyboard_state: &Mutex<Vec<u8>>,
    subscription_generation: &AtomicU64,
) -> bool {
    if stopped.load(Ordering::Acquire) {
        return false;
    }
    subscriber_count.store(count, Ordering::Release);
    *absolute_mouse_state.lock().unwrap_or_else(|p| p.into_inner()) =
        vec![0; ABSOLUTE_MOUSE_REPORT_LEN];
    reset_cached_reports(relative_mouse_state, keyboard_state, subscription_generation);
    true
}

fn apply_subscription_change_if_active(
    count: usize,
    stopped: &AtomicBool,
    subscriber_count: &AtomicUsize,
    mouse_state: &Mutex<Vec<u8>>,
    keyboard_state: &Mutex<Vec<u8>>,
    subscription_generation: &AtomicU64,
) -> bool {
    if stopped.load(Ordering::Acquire) {
        return false;
    }

    subscriber_count.store(count, Ordering::Release);
    reset_cached_reports(mouse_state, keyboard_state, subscription_generation);
    true
}

fn apply_control_point_transition_if_active(
    value: u8,
    stopped: &AtomicBool,
    suspended: &AtomicBool,
    mouse_state: &Mutex<Vec<u8>>,
    keyboard_state: &Mutex<Vec<u8>>,
    subscription_generation: &AtomicU64,
) -> bool {
    if stopped.load(Ordering::Acquire) {
        return false;
    }
    apply_control_point_transition(
        value,
        suspended,
        mouse_state,
        keyboard_state,
        subscription_generation,
    )
}

fn apply_control_point_transition(
    value: u8,
    suspended: &AtomicBool,
    mouse_state: &Mutex<Vec<u8>>,
    keyboard_state: &Mutex<Vec<u8>>,
    subscription_generation: &AtomicU64,
) -> bool {
    let should_suspend = match value {
        0x00 => true,
        0x01 => false,
        _ => return false,
    };

    if suspended.load(Ordering::Acquire) == should_suspend {
        return false;
    }

    suspended.store(should_suspend, Ordering::Release);
    if should_suspend {
        reset_cached_reports(mouse_state, keyboard_state, subscription_generation);
    } else {
        // Invalidate any notification started before the resume transition.
        subscription_generation.fetch_add(1, Ordering::AcqRel);
    }
    true
}

fn reset_cached_reports(
    mouse_state: &Mutex<Vec<u8>>,
    keyboard_state: &Mutex<Vec<u8>>,
    subscription_generation: &AtomicU64,
) {
    *mouse_state.lock().unwrap_or_else(|p| p.into_inner()) = vec![0; MOUSE_REPORT_LEN];
    *keyboard_state.lock().unwrap_or_else(|p| p.into_inner()) = vec![0; KEYBOARD_REPORT_LEN];
    subscription_generation.fetch_add(1, Ordering::AcqRel);
}

fn delivery_generation_matches(
    current_generation: u64,
    expected_generation: u64,
    suspended: bool,
    stopped: bool,
) -> bool {
    !stopped && !suspended && current_generation == expected_generation
}

#[cfg(test)]
mod connection_state_tests {
    use super::delivery_generation_matches;
    use crate::input::ble::reports::{KEYBOARD_REPORT_LEN, MOUSE_REPORT_LEN};

    #[test]
    fn interruption_clears_both_cached_reports_and_advances_generation() {
        use std::sync::{
            Mutex,
            atomic::{AtomicU64, Ordering},
        };

        let mouse = Mutex::new(vec![1, 2, 3, 4]);
        let keyboard = Mutex::new(vec![5, 6, 7, 8, 9, 10, 11, 12]);
        let generation = AtomicU64::new(7);

        super::reset_cached_reports(&mouse, &keyboard, &generation);

        assert_eq!(*mouse.lock().unwrap(), vec![0; MOUSE_REPORT_LEN]);
        assert_eq!(*keyboard.lock().unwrap(), vec![0; KEYBOARD_REPORT_LEN]);
        assert_eq!(generation.load(Ordering::Acquire), 8);
    }

    #[test]
    fn control_point_transitions_are_idempotent_and_clear_reports_on_suspend() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };

        let suspended = AtomicBool::new(false);
        let mouse = Mutex::new(vec![1; MOUSE_REPORT_LEN]);
        let keyboard = Mutex::new(vec![2; KEYBOARD_REPORT_LEN]);
        let generation = AtomicU64::new(4);

        assert!(super::apply_control_point_transition(
            0x00,
            &suspended,
            &mouse,
            &keyboard,
            &generation
        ));
        assert!(suspended.load(Ordering::Acquire));
        assert_eq!(*mouse.lock().unwrap(), vec![0; MOUSE_REPORT_LEN]);
        assert_eq!(*keyboard.lock().unwrap(), vec![0; KEYBOARD_REPORT_LEN]);
        assert_eq!(generation.load(Ordering::Acquire), 5);

        // Repeated suspend writes must not churn generations or report state.
        assert!(!super::apply_control_point_transition(
            0x00,
            &suspended,
            &mouse,
            &keyboard,
            &generation
        ));
        assert_eq!(generation.load(Ordering::Acquire), 5);

        assert!(super::apply_control_point_transition(
            0x01,
            &suspended,
            &mouse,
            &keyboard,
            &generation
        ));
        assert!(!suspended.load(Ordering::Acquire));
        assert_eq!(generation.load(Ordering::Acquire), 6);

        // Repeated resume writes are also no-ops.
        assert!(!super::apply_control_point_transition(
            0x01,
            &suspended,
            &mouse,
            &keyboard,
            &generation
        ));
        assert_eq!(generation.load(Ordering::Acquire), 6);
        assert!(!super::apply_control_point_transition(
            0x7F,
            &suspended,
            &mouse,
            &keyboard,
            &generation
        ));
    }

    #[test]
    fn control_point_writes_are_ignored_after_stop() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };

        let stopped = AtomicBool::new(true);
        let suspended = AtomicBool::new(true);
        let mouse = Mutex::new(vec![0; MOUSE_REPORT_LEN]);
        let keyboard = Mutex::new(vec![0; KEYBOARD_REPORT_LEN]);
        let generation = AtomicU64::new(12);

        assert!(!super::apply_control_point_transition_if_active(
            0x01,
            &stopped,
            &suspended,
            &mouse,
            &keyboard,
            &generation
        ));
        assert!(suspended.load(Ordering::Acquire));
        assert_eq!(generation.load(Ordering::Acquire), 12);
    }

    #[test]
    fn subscription_changes_are_ignored_after_stop() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        };

        let stopped = AtomicBool::new(true);
        let subscribers = AtomicUsize::new(0);
        let mouse = Mutex::new(vec![1; MOUSE_REPORT_LEN]);
        let keyboard = Mutex::new(vec![2; KEYBOARD_REPORT_LEN]);
        let generation = AtomicU64::new(21);

        assert!(!super::apply_subscription_change_if_active(
            1,
            &stopped,
            &subscribers,
            &mouse,
            &keyboard,
            &generation
        ));
        assert_eq!(subscribers.load(Ordering::Acquire), 0);
        assert_eq!(*mouse.lock().unwrap(), vec![1; MOUSE_REPORT_LEN]);
        assert_eq!(*keyboard.lock().unwrap(), vec![2; KEYBOARD_REPORT_LEN]);
        assert_eq!(generation.load(Ordering::Acquire), 21);
    }

    #[test]
    fn active_subscription_changes_reset_both_reports() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        };

        let stopped = AtomicBool::new(false);
        let subscribers = AtomicUsize::new(0);
        let mouse = Mutex::new(vec![1; MOUSE_REPORT_LEN]);
        let keyboard = Mutex::new(vec![2; KEYBOARD_REPORT_LEN]);
        let generation = AtomicU64::new(21);

        assert!(super::apply_subscription_change_if_active(
            1,
            &stopped,
            &subscribers,
            &mouse,
            &keyboard,
            &generation
        ));
        assert_eq!(subscribers.load(Ordering::Acquire), 1);
        assert_eq!(*mouse.lock().unwrap(), vec![0; MOUSE_REPORT_LEN]);
        assert_eq!(*keyboard.lock().unwrap(), vec![0; KEYBOARD_REPORT_LEN]);
        assert_eq!(generation.load(Ordering::Acquire), 22);
    }

    #[test]
    fn stopped_report_reads_return_neutral_bytes() {
        use std::sync::{Mutex, atomic::AtomicBool};

        let stopped = AtomicBool::new(true);
        let report = Mutex::new(vec![0xFF, 0x7F, 0x01, 0x80]);
        assert_eq!(super::report_bytes_for_read(&stopped, &report), vec![0; 4]);
    }

    #[test]
    fn delivery_requires_matching_generation_and_active_service() {
        assert!(delivery_generation_matches(9, 9, false, false));
        assert!(!delivery_generation_matches(10, 9, false, false));
        assert!(!delivery_generation_matches(9, 9, true, false));
        assert!(!delivery_generation_matches(9, 9, false, true));
    }

}

fn start_advertising_providers(providers: &[GattServiceProvider]) -> Result<()> {
    let startup_result = (|| {
        for provider in providers {
            provider.AdvertisementStatusChanged(&TypedEventHandler::<
                GattServiceProvider,
                GattServiceProviderAdvertisementStatusChangedEventArgs,
            >::new(move |_sender, args| {
                if let Some(args) = args.cloned() {
                    tracing::info!(
                        status = ?args.Status(),
                        error = ?args.Error(),
                        "Windows BLE GATT advertising status changed"
                    );
                }
                Ok(())
            }))?;
            let advertising = GattServiceProviderAdvertisingParameters::new()?;
            advertising.SetIsDiscoverable(true)?;
            advertising.SetIsConnectable(true)?;
            provider.StartAdvertisingWithParameters(&advertising)?;
        }
        Ok::<(), windows_062::core::Error>(())
    })();

    if let Err(startup_error) = startup_result {
        let mut cleanup_errors = Vec::new();
        for provider in providers {
            if let Err(error) = provider.StopAdvertising() {
                cleanup_errors.push(error.to_string());
            }
        }
        if !cleanup_errors.is_empty() {
            tracing::error!(
                errors = ?cleanup_errors,
                "BLE advertising startup failed and rollback was incomplete"
            );
        }
        return Err(startup_error).context("starting or configuring BLE GATT advertising");
    }

    Ok(())
}

async fn create_primary_service(
    short_uuid: u16,
) -> Result<(GattServiceProvider, GattLocalService)> {
    let uuid = bluetooth_uuid(short_uuid);
    let create_result = GattServiceProvider::CreateAsync(uuid)?
        .await
        .context("creating Windows GATT service provider")?;

    let error = create_result.Error()?;
    if error != BluetoothError::Success {
        bail!("Windows refused GATT service 0x{short_uuid:04X}: {error:?}");
    }

    let provider = create_result.ServiceProvider()?;
    let service = provider.Service()?;
    Ok((provider, service))
}

async fn create_static_characteristic(
    service: &GattLocalService,
    short_uuid: u16,
    value: &[u8],
    properties: GattCharacteristicProperties,
) -> Result<GattLocalCharacteristic> {
    let parameters = GattLocalCharacteristicParameters::new()?;
    parameters.SetCharacteristicProperties(properties)?;
    parameters.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    let buffer = buffer_from_bytes(value)?;
    parameters.SetStaticValue(&buffer)?;

    let uuid = bluetooth_uuid(short_uuid);
    let result = service
        .CreateCharacteristicAsync(uuid, &parameters)?
        .await?;
    let error = result.Error()?;
    if error != BluetoothError::Success {
        return Err(anyhow!(
            "creating characteristic 0x{short_uuid:04X} failed: {error:?}"
        ));
    }
    Ok(result.Characteristic()?)
}

async fn create_characteristic(
    service: &GattLocalService,
    short_uuid: u16,
    properties: GattCharacteristicProperties,
) -> Result<GattLocalCharacteristic> {
    let parameters = GattLocalCharacteristicParameters::new()?;
    parameters.SetCharacteristicProperties(properties)?;
    parameters.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    parameters.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired)?;

    let uuid = bluetooth_uuid(short_uuid);
    let result = service
        .CreateCharacteristicAsync(uuid, &parameters)?
        .await?;
    let error = result.Error()?;
    if error != BluetoothError::Success {
        return Err(anyhow!(
            "creating characteristic 0x{short_uuid:04X} failed: {error:?}"
        ));
    }
    Ok(result.Characteristic()?)
}

async fn create_input_report_characteristic(
    service: &GattLocalService,
    current_report: Arc<Mutex<Vec<u8>>>,
    stopped: Arc<AtomicBool>,
    transition_lock: Arc<Mutex<()>>,
) -> Result<GattLocalCharacteristic> {
    let characteristic = create_characteristic(
        service,
        HID_REPORT,
        GattCharacteristicProperties::Read | GattCharacteristicProperties::Notify,
    )
    .await?;

    let callback_runtime = tokio::runtime::Handle::current();
    characteristic.ReadRequested(&TypedEventHandler::<
        GattLocalCharacteristic,
        GattReadRequestedEventArgs,
    >::new(move |_sender, args| {
        if let Some(args) = args.cloned() {
            let deferral = args.GetDeferral()?;
            let current_report = Arc::clone(&current_report);
            let stopped = Arc::clone(&stopped);
            let transition_lock = Arc::clone(&transition_lock);
            let runtime = callback_runtime.clone();
            runtime.spawn(async move {
                let result = async {
                    let request = args.GetRequestAsync()?.await?;
                    let _transition = transition_lock.lock().unwrap_or_else(|p| p.into_inner());
                    let report = report_bytes_for_read(&stopped, &current_report);
                    let writer = DataWriter::new()?;
                    writer.WriteBytes(&report)?;
                    request.RespondWithValue(&writer.DetachBuffer()?)?;
                    Ok::<(), windows_062::core::Error>(())
                }
                .await;

                if let Err(error) = result {
                    tracing::warn!("HID input report read failed: {error}");
                }
                if let Err(error) = deferral.Complete() {
                    tracing::warn!("HID input report deferral completion failed: {error}");
                }
            });
        }
        Ok(())
    }))?;

    Ok(characteristic)
}

async fn add_report_reference(
    characteristic: &GattLocalCharacteristic,
    report_id: u8,
) -> Result<()> {
    let parameters = GattLocalDescriptorParameters::new()?;
    parameters.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    let buffer = buffer_from_bytes(&[report_id, 0x01])?;
    parameters.SetStaticValue(&buffer)?;
    let uuid = bluetooth_uuid(HID_REPORT_REFERENCE);
    let result = characteristic
        .CreateDescriptorAsync(uuid, &parameters)?
        .await?;
    let error = result.Error()?;
    if error != BluetoothError::Success {
        bail!("creating Report Reference descriptor for report {report_id} failed: {error:?}");
    }
    Ok(())
}

fn bluetooth_uuid(short_uuid: u16) -> GUID {
    GUID::from_u128(((short_uuid as u128) << 96) | 0x0000_1000_8000_0080_5F9B_34FB)
}

fn buffer_from_bytes(bytes: &[u8]) -> Result<windows_062::Storage::Streams::IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(bytes)?;
    Ok(writer.DetachBuffer()?)
}

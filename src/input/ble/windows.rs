//! Windows BLE HID host capability checks.
//!
//! This module only probes adapter capability and creates a temporary HID service provider.
//! Actual HID, Battery, and Device Information publication and advertising live in service.rs.

use anyhow::{Context, Result};
use windows_062::Devices::Bluetooth::{BluetoothError, BluetoothLEDevice};
use windows_062::Devices::Enumeration::DeviceInformation;
use windows_062::Devices::Bluetooth::GenericAttributeProfile::{
    GattServiceProvider, GattServiceUuids,
};

use crate::input::ble::{BleCapability, BleCapabilityStatus};
use crate::platform::windows::bluetooth::default_adapter_info;


/// A BLE device paired in the Windows Bluetooth settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedBleDevice {
    /// WinRT device identifier. Keep opaque; do not display it as a friendly name.
    pub id: String,
    pub name: String,
}

/// Enumerate Windows-paired Bluetooth LE devices.
///
/// This reports Windows pairing records only. It does not imply that a device is
/// currently connected to the HID GATT service or subscribed to its input reports.
pub async fn paired_ble_devices() -> Result<Vec<PairedBleDevice>> {
    let selector = BluetoothLEDevice::GetDeviceSelectorFromPairingState(true)
        .context("building paired BLE device selector")?;
    let devices = DeviceInformation::FindAllAsyncAqsFilter(&selector)?
        .await
        .context("enumerating Windows-paired BLE devices")?;

    let mut paired = Vec::new();
    for index in 0..devices.Size()? {
        let device = devices.GetAt(index)?;
        if !device.Pairing()?.IsPaired()? {
            continue;
        }

        let id = device.Id()?.to_string();
        let name = device.Name()?.to_string();
        if !id.is_empty() && !name.is_empty() {
            paired.push(PairedBleDevice { id, name });
        }
    }

    paired.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(paired)
}

/// Probe adapter role support and Windows HID GATT service-provider creation.
///
/// A successful result means the OS accepted creation of the service provider. It does
/// not mean that the service is advertised, discoverable, paired, or validated by iOS.
pub async fn probe_hid_peripheral() -> Result<BleCapability> {
    let adapter = default_adapter_info().await?;
    let adapter_id = Some(adapter.device_id.clone());

    if !adapter.low_energy_supported {
        return Ok(BleCapability {
            adapter_id,
            status: BleCapabilityStatus::Unsupported {
                reason: "The default Bluetooth adapter does not report Bluetooth LE support."
                    .into(),
            },
        });
    }

    if !adapter.peripheral_role_supported {
        return Ok(BleCapability {
            adapter_id,
            status: BleCapabilityStatus::Unsupported {
                reason: "The adapter supports BLE Central but not BLE Peripheral/GATT Server mode."
                    .into(),
            },
        });
    }

    let hid_uuid = GattServiceUuids::HumanInterfaceDevice()?;
    let result = GattServiceProvider::CreateAsync(hid_uuid)?
        .await
        .context("Windows failed while creating the HID GATT service provider")?;
    let error = result.Error()?;

    if error != BluetoothError::Success {
        return Ok(BleCapability {
            adapter_id,
            status: BleCapabilityStatus::ProbeFailed {
                reason: format!("Windows rejected HID GATT service creation: {error:?}"),
            },
        });
    }

    Ok(BleCapability {
        adapter_id,
        status: BleCapabilityStatus::Supported,
    })
}

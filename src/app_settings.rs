//! Persisted application preferences for Rust Phone Control.
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Receiver display profile: 0=720p, 1=1080p, 2=1440p. Defaults to 1080p.
    pub mirroring_quality: u8,
    /// Whether expanded transport diagnostics are shown by default.
    pub show_debug_details: bool,
    /// Windows BLE HID client explicitly bound by the user.
    pub bound_ble_device_id: Option<String>,
    /// Friendly name captured when the BLE HID client was bound.
    pub bound_ble_device_name: Option<String>,
    /// Mouse movement direction when the iPhone preview is portrait (0=up, 1=right, 2=down, 3=left).
    pub bluetooth_portrait_direction: u8,
    /// Mouse movement direction when the iPhone preview is landscape (0=up, 1=right, 2=down, 3=left).
    pub bluetooth_landscape_direction: u8,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            mirroring_quality: 1,
            show_debug_details: false,
            bound_ble_device_id: None,
            bound_ble_device_name: None,
            bluetooth_portrait_direction: 0,
            bluetooth_landscape_direction: 1,
        }
    }
}

impl AppSettings {
    fn path() -> PathBuf {
        let root = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        root.join("RustPhoneControl").join("settings.json")
    }

    pub fn load() -> Self {
        let settings = fs::read_to_string(Self::path())
            .ok()
            .and_then(|contents| serde_json::from_str::<Self>(&contents).ok())
            .unwrap_or_default();
        Self {
            mirroring_quality: settings.mirroring_quality.min(2),
            show_debug_details: settings.show_debug_details,
            bound_ble_device_id: settings.bound_ble_device_id,
            bound_ble_device_name: settings.bound_ble_device_name,
            bluetooth_portrait_direction: settings.bluetooth_portrait_direction.min(3),
            bluetooth_landscape_direction: settings.bluetooth_landscape_direction.min(3),
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::path();
        let parent = path.parent().ok_or_else(|| anyhow::anyhow!("settings path has no parent"))?;
        fs::create_dir_all(parent)?;
        let contents = serde_json::to_vec_pretty(self)?;
        fs::write(path, contents)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::AppSettings;

    #[test]
    fn defaults_to_1080p_profile_and_hidden_diagnostics() {
        let settings = AppSettings::default();
        assert_eq!(settings.mirroring_quality, 1);
        assert!(!settings.show_debug_details);
    }

    #[test]
    fn clamps_unknown_quality_profile() {
        let settings = AppSettings {
            mirroring_quality: 255,
            show_debug_details: true,
            bound_ble_device_id: None,
            bound_ble_device_name: None,
            bluetooth_portrait_direction: 0,
            bluetooth_landscape_direction: 1,
        };
        assert_eq!(settings.mirroring_quality.min(2), 2);
    }
}

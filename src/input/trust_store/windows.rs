//! Windows Credential Manager implementation of the protected secret store.
//!
//! Values are stored as per-user generic credentials with local-machine
//! persistence. Windows protects credential blobs using the user's logon
//! credentials. No file-based fallback is provided.

use std::ffi::c_void;

use windows_062::{
    Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
        CredReadW, CredWriteW,
    },
    core::PCWSTR,
};

use super::ProtectedSecretStore;

const TARGET_PREFIX: &str = "rust-phone-control/companion-trust/v1/";
const MAX_CREDENTIAL_BLOB_BYTES: usize = 2_560;

#[derive(Debug)]
pub struct WindowsCredentialStoreError(String);

impl std::fmt::Display for WindowsCredentialStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for WindowsCredentialStoreError {}

/// Stores opaque values in the current Windows user's Credential Manager.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsCredentialStore;

impl WindowsCredentialStore {
    fn target_name(key: &str) -> Result<Vec<u16>, WindowsCredentialStoreError> {
        if key.is_empty() || key.contains('\0') {
            return Err(WindowsCredentialStoreError(
                "credential key must be non-empty and contain no NUL".into(),
            ));
        }
        let target = format!("{TARGET_PREFIX}{key}");
        let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        if wide.len() > 32767 {
            return Err(WindowsCredentialStoreError(
                "credential target name exceeds the Windows limit".into(),
            ));
        }
        Ok(wide)
    }

    fn is_not_found(error: &windows_062::core::Error) -> bool {
        // HRESULT_FROM_WIN32(ERROR_NOT_FOUND)
        error.code().0 == 0x8007_0490u32 as i32
    }
}

impl ProtectedSecretStore for WindowsCredentialStore {
    type Error = WindowsCredentialStoreError;

    fn read(&self, key: &str) -> Result<Option<Vec<u8>>, Self::Error> {
        let target = Self::target_name(key)?;
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();

        let result = unsafe {
            CredReadW(
                PCWSTR::from_raw(target.as_ptr()),
                CRED_TYPE_GENERIC,
                None,
                &mut credential,
            )
        };

        if let Err(error) = result {
            if Self::is_not_found(&error) {
                return Ok(None);
            }
            return Err(WindowsCredentialStoreError(error.to_string()));
        }

        if credential.is_null() {
            return Err(WindowsCredentialStoreError(
                "Credential Manager returned a null credential".into(),
            ));
        }

        let value = unsafe {
            let entry = &*credential;
            let length = entry.CredentialBlobSize as usize;
            if length > MAX_CREDENTIAL_BLOB_BYTES {
                CredFree(credential.cast::<c_void>());
                return Err(WindowsCredentialStoreError(
                    "stored credential exceeds the supported size limit".into(),
                ));
            }
            if length > 0 && entry.CredentialBlob.is_null() {
                CredFree(credential.cast::<c_void>());
                return Err(WindowsCredentialStoreError(
                    "stored credential has a null data pointer".into(),
                ));
            }
            let bytes = if length == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(entry.CredentialBlob, length).to_vec()
            };
            CredFree(credential.cast::<c_void>());
            bytes
        };

        Ok(Some(value))
    }

    fn write(&mut self, key: &str, value: &[u8]) -> Result<(), Self::Error> {
        if value.len() > MAX_CREDENTIAL_BLOB_BYTES {
            return Err(WindowsCredentialStoreError(
                "credential value exceeds the Windows 2,560-byte limit".into(),
            ));
        }

        let target = Self::target_name(key)?;
        let mut credential = CREDENTIALW::default();
        credential.Type = CRED_TYPE_GENERIC;
        credential.TargetName = windows_062::core::PWSTR::from_raw(target.as_ptr() as *mut u16);
        credential.CredentialBlobSize = u32::try_from(value.len()).map_err(|_| {
            WindowsCredentialStoreError("credential value length is not representable".into())
        })?;
        credential.CredentialBlob = if value.is_empty() {
            std::ptr::null_mut()
        } else {
            value.as_ptr() as *mut u8
        };
        credential.Persist = CRED_PERSIST_LOCAL_MACHINE;

        unsafe { CredWriteW(&credential, 0) }
            .map_err(|error| WindowsCredentialStoreError(error.to_string()))
    }

    fn delete(&mut self, key: &str) -> Result<bool, Self::Error> {
        let target = Self::target_name(key)?;
        match unsafe { CredDeleteW(PCWSTR::from_raw(target.as_ptr()), CRED_TYPE_GENERIC, None) } {
            Ok(()) => Ok(true),
            Err(error) if Self::is_not_found(&error) => Ok(false),
            Err(error) => Err(WindowsCredentialStoreError(error.to_string())),
        }
    }
}

/// Construct a pairing coordinator backed by the current user's Windows Credential Manager.
pub fn windows_pairing_coordinator() -> super::super::pairing::PairingCoordinator<
    super::ProtectedCompanionTrustStore<WindowsCredentialStore>,
> {
    super::super::pairing::PairingCoordinator::new(super::ProtectedCompanionTrustStore::new(
        WindowsCredentialStore,
    ))
}

#[cfg(test)]
mod tests {
    use super::{MAX_CREDENTIAL_BLOB_BYTES, ProtectedSecretStore, WindowsCredentialStore};

    #[test]
    fn credential_manager_round_trip_and_idempotent_delete() {
        let mut store = WindowsCredentialStore;
        let key = format!("integration-test-{}", std::process::id());
        let payload = b"rust-phone-control credential integration test";

        assert_eq!(store.read(&key).expect("initial read"), None);
        store.write(&key, payload).expect("write credential");
        assert_eq!(
            store.read(&key).expect("read credential"),
            Some(payload.to_vec())
        );
        assert!(store.delete(&key).expect("delete credential"));
        assert_eq!(store.read(&key).expect("read after delete"), None);
        assert!(!store.delete(&key).expect("repeat delete"));
    }

    #[test]
    fn rejects_invalid_keys_and_oversized_values() {
        let mut store = WindowsCredentialStore;
        assert!(store.write("", b"x").is_err());
        assert!(store.write("bad\0key", b"x").is_err());
        assert!(
            store
                .write("oversized", &vec![0; MAX_CREDENTIAL_BLOB_BYTES + 1])
                .is_err()
        );
    }
}

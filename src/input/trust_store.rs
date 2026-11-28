//! Trust-store adapter for an OS-protected secret backend.
//!
//! The backend is responsible for confidentiality, integrity, and access control
//! (for Windows, use Credential Manager or DPAPI). This module stores only
//! public companion identity metadata and fingerprints, never private keys.
//! It does not provide a plaintext-file fallback.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::pairing::{CompanionIdentity, CompanionTrustStore};

/// Name/value interface implemented by a platform credential vault.
pub trait ProtectedSecretStore {
    type Error: std::fmt::Display;

    /// Read a value from protected storage.
    fn read(&self, key: &str) -> Result<Option<Vec<u8>>, Self::Error>;

    /// Atomically replace a value in protected storage.
    fn write(&mut self, key: &str, value: &[u8]) -> Result<(), Self::Error>;

    /// Delete a value from protected storage.
    fn delete(&mut self, key: &str) -> Result<bool, Self::Error>;
}

const TRUST_STORE_KEY: &str = "rust-phone-control/companion-trust/v1";
// Windows Credential Manager generic credential blobs are limited to 5 KiB.
const MAX_TRUST_STORE_BYTES: usize = 2_560;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StoredIdentity {
    display_name: String,
    fingerprint: String,
}

#[derive(Debug)]
pub enum ProtectedTrustStoreError {
    Backend(String),
    InvalidData(String),
    TooLarge,
    InvalidIdentity(&'static str),
}

impl std::fmt::Display for ProtectedTrustStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Backend(error) => write!(formatter, "protected credential store failed: {error}"),
            Self::InvalidData(error) => {
                write!(formatter, "stored companion trust data is invalid: {error}")
            }
            Self::TooLarge => formatter.write_str("companion trust store exceeds its size limit"),
            Self::InvalidIdentity(reason) => {
                write!(formatter, "invalid companion identity: {reason}")
            }
        }
    }
}

impl std::error::Error for ProtectedTrustStoreError {}

/// Companion trust store backed exclusively by a protected OS secret provider.
pub struct ProtectedCompanionTrustStore<P> {
    provider: P,
}

impl<P: ProtectedSecretStore> ProtectedCompanionTrustStore<P> {
    pub fn new(provider: P) -> Self {
        Self { provider }
    }

    fn load(&self) -> Result<BTreeMap<String, StoredIdentity>, ProtectedTrustStoreError> {
        let Some(bytes) = self
            .provider
            .read(TRUST_STORE_KEY)
            .map_err(|error| ProtectedTrustStoreError::Backend(error.to_string()))?
        else {
            return Ok(BTreeMap::new());
        };

        if bytes.len() > MAX_TRUST_STORE_BYTES {
            return Err(ProtectedTrustStoreError::TooLarge);
        }

        serde_json::from_slice(&bytes)
            .map_err(|error| ProtectedTrustStoreError::InvalidData(error.to_string()))
    }

    fn save(
        &mut self,
        identities: &BTreeMap<String, StoredIdentity>,
    ) -> Result<(), ProtectedTrustStoreError> {
        let bytes = serde_json::to_vec(identities)
            .map_err(|error| ProtectedTrustStoreError::InvalidData(error.to_string()))?;
        if bytes.len() > MAX_TRUST_STORE_BYTES {
            return Err(ProtectedTrustStoreError::TooLarge);
        }
        self.provider
            .write(TRUST_STORE_KEY, &bytes)
            .map_err(|error| ProtectedTrustStoreError::Backend(error.to_string()))
    }

    pub fn into_provider(self) -> P {
        self.provider
    }
}

impl<P: ProtectedSecretStore> CompanionTrustStore for ProtectedCompanionTrustStore<P> {
    type Error = ProtectedTrustStoreError;

    fn trusted_fingerprint(&self, device_id: &str) -> Result<Option<String>, Self::Error> {
        Ok(self
            .load()?
            .get(device_id)
            .map(|identity| identity.fingerprint.clone()))
    }

    fn trust(&mut self, identity: &CompanionIdentity) -> Result<(), Self::Error> {
        identity.validate().map_err(|_| {
            ProtectedTrustStoreError::InvalidIdentity("identity fields must be non-empty")
        })?;

        let mut identities = self.load()?;
        identities.insert(
            identity.device_id.clone(),
            StoredIdentity {
                display_name: identity.display_name.clone(),
                fingerprint: identity.fingerprint.clone(),
            },
        );
        self.save(&identities)
    }

    fn revoke(&mut self, device_id: &str) -> Result<bool, Self::Error> {
        let mut identities = self.load()?;
        if identities.remove(device_id).is_none() {
            return Ok(false);
        }
        self.save(&identities)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{ProtectedCompanionTrustStore, ProtectedSecretStore, TRUST_STORE_KEY};
    use crate::input::pairing::{CompanionIdentity, CompanionTrustStore};

    #[derive(Default)]
    struct MemoryVault(HashMap<String, Vec<u8>>);

    impl ProtectedSecretStore for MemoryVault {
        type Error = &'static str;

        fn read(&self, key: &str) -> Result<Option<Vec<u8>>, Self::Error> {
            Ok(self.0.get(key).cloned())
        }

        fn write(&mut self, key: &str, value: &[u8]) -> Result<(), Self::Error> {
            self.0.insert(key.to_owned(), value.to_vec());
            Ok(())
        }

        fn delete(&mut self, key: &str) -> Result<bool, Self::Error> {
            Ok(self.0.remove(key).is_some())
        }
    }

    fn identity() -> CompanionIdentity {
        CompanionIdentity {
            device_id: "ios-01".into(),
            display_name: "iPhone".into(),
            fingerprint: "sha256:abc".into(),
        }
    }

    #[test]
    fn stores_and_reads_trusted_fingerprint() {
        let mut store = ProtectedCompanionTrustStore::new(MemoryVault::default());
        store.trust(&identity()).expect("persist trust");
        assert_eq!(
            store.trusted_fingerprint("ios-01").expect("read trust"),
            Some("sha256:abc".into())
        );
    }

    #[test]
    fn revoke_removes_identity() {
        let mut store = ProtectedCompanionTrustStore::new(MemoryVault::default());
        store.trust(&identity()).expect("persist trust");
        assert!(store.revoke("ios-01").expect("revoke trust"));
        assert_eq!(
            store.trusted_fingerprint("ios-01").expect("read trust"),
            None
        );
    }

    #[test]
    fn rejects_corrupt_persisted_data() {
        let mut vault = MemoryVault::default();
        vault
            .0
            .insert(TRUST_STORE_KEY.to_owned(), b"{not-json".to_vec());
        let store = ProtectedCompanionTrustStore::new(vault);
        assert!(store.trusted_fingerprint("ios-01").is_err());
    }

    #[test]
    fn rejects_oversized_persisted_data_before_deserialization() {
        let mut vault = MemoryVault::default();
        vault
            .0
            .insert(TRUST_STORE_KEY.to_owned(), vec![b'x'; 2_561]);
        let store = ProtectedCompanionTrustStore::new(vault);
        assert!(matches!(
            store.trusted_fingerprint("ios-01"),
            Err(super::super::ProtectedTrustStoreError::TooLarge)
        ));
    }

    #[test]
    fn invalid_identity_is_not_persisted() {
        let mut store = ProtectedCompanionTrustStore::new(MemoryVault::default());
        let mut invalid = identity();
        invalid.device_id = "  ".into();
        assert!(store.trust(&invalid).is_err());
        assert_eq!(store.trusted_fingerprint("ios-01").unwrap(), None);
    }

    #[test]
    fn uses_a_versioned_credential_key() {
        let mut store = ProtectedCompanionTrustStore::new(MemoryVault::default());
        store.trust(&identity()).expect("persist trust");
        let vault = store.into_provider();
        assert!(vault.0.contains_key(TRUST_STORE_KEY));
    }
}

#[cfg(windows)]
pub mod windows;

//! Explicit first-pair approval and trusted companion identity policy.
//!
//! This module does not perform cryptographic verification or persist keys.
//! Callers must pass a fingerprint obtained from a completed, authenticated
//! transport handshake. Production stores must protect trusted identities using
//! the platform credential store and must not persist private keys here.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

/// Stable identity presented by a cryptographically authenticated peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionIdentity {
    pub device_id: String,
    pub display_name: String,
    pub fingerprint: String,
}

impl CompanionIdentity {
    pub fn validate(&self) -> Result<(), PairingError> {
        if self.device_id.trim().is_empty() {
            return Err(PairingError::InvalidIdentity("device ID is empty"));
        }
        if self.device_id.len() > 256 || self.device_id.chars().any(char::is_control) {
            return Err(PairingError::InvalidIdentity(
                "device ID is too long or contains control characters",
            ));
        }
        if self.display_name.trim().is_empty() {
            return Err(PairingError::InvalidIdentity("device name is empty"));
        }
        if self.display_name.len() > 128 || self.display_name.chars().any(char::is_control) {
            return Err(PairingError::InvalidIdentity(
                "device name is too long or contains control characters",
            ));
        }
        if self.fingerprint.trim().is_empty() {
            return Err(PairingError::InvalidIdentity("fingerprint is empty"));
        }
        if self.fingerprint.len() > 256 || self.fingerprint.chars().any(char::is_control) {
            return Err(PairingError::InvalidIdentity(
                "fingerprint is too long or contains control characters",
            ));
        }
        Ok(())
    }
}

/// Persistent trust-store contract. Implementations must use protected storage.
pub trait CompanionTrustStore {
    type Error: std::fmt::Display;

    fn trusted_fingerprint(&self, device_id: &str) -> Result<Option<String>, Self::Error>;
    fn trust(&mut self, identity: &CompanionIdentity) -> Result<(), Self::Error>;
    fn revoke(&mut self, device_id: &str) -> Result<bool, Self::Error>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingApprovalRequest {
    pub request_id: u64,
    pub identity: CompanionIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingDecision {
    ApprovalRequired(PairingApprovalRequest),
    AlreadyTrusted,
}

/// Unforgeable in-crate proof that a peer's identity has passed local approval.
/// The token can only be issued by a coordinator after checking protected trust.
pub struct PairingAuthorization {
    device_id: String,
    fingerprint: String,
    active: Arc<AtomicBool>,
}

impl PairingAuthorization {
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingError {
    InvalidIdentity(&'static str),
    TooManyPendingRequests,
    IdentityChanged,
    NotTrusted,
    UnknownRequest,
    RequestIdExhausted,
    Store(String),
}

impl std::fmt::Display for PairingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidIdentity(reason) => write!(formatter, "invalid companion identity: {reason}"),
            Self::TooManyPendingRequests => formatter.write_str("too many companion pairing requests are pending"),
            Self::IdentityChanged => formatter.write_str(
                "trusted companion identity changed; explicit revocation and re-pairing are required",
            ),
            Self::NotTrusted => formatter.write_str(
                "companion has not been approved on this device",
            ),
            Self::UnknownRequest => formatter.write_str("pairing approval request does not exist"),
            Self::RequestIdExhausted => formatter.write_str("pairing request ID space exhausted"),
            Self::Store(error) => write!(formatter, "companion trust store failed: {error}"),
        }
    }
}

impl std::error::Error for PairingError {}

/// Coordinates explicit approval without silently trusting a first connection.
/// Maximum number of simultaneous first-pair approvals retained in memory.
pub const MAX_PENDING_PAIRING_REQUESTS: usize = 16;

pub struct PairingCoordinator<S> {
    store: S,
    next_request_id: u64,
    pending: HashMap<u64, CompanionIdentity>,
    active_authorizations: HashMap<String, Vec<Weak<AtomicBool>>>,
}

impl<S: CompanionTrustStore> PairingCoordinator<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            next_request_id: 1,
            pending: HashMap::new(),
            active_authorizations: HashMap::new(),
        }
    }

    /// Check an already-verified peer identity. Unknown peers become pending;
    /// known peers must present exactly the previously trusted fingerprint.
    pub fn request_pairing(
        &mut self,
        identity: CompanionIdentity,
    ) -> Result<PairingDecision, PairingError> {
        identity.validate()?;

        if let Some(trusted) = self
            .store
            .trusted_fingerprint(&identity.device_id)
            .map_err(|error| PairingError::Store(error.to_string()))?
        {
            if trusted != identity.fingerprint {
                return Err(PairingError::IdentityChanged);
            }
            return Ok(PairingDecision::AlreadyTrusted);
        }

        if let Some((request_id, pending)) = self
            .pending
            .iter()
            .find(|(_, pending)| pending.device_id == identity.device_id)
        {
            if pending.fingerprint != identity.fingerprint {
                return Err(PairingError::IdentityChanged);
            }
            return Ok(PairingDecision::ApprovalRequired(PairingApprovalRequest {
                request_id: *request_id,
                identity: pending.clone(),
            }));
        }

        if self.pending.len() >= MAX_PENDING_PAIRING_REQUESTS {
            return Err(PairingError::TooManyPendingRequests);
        }

        let request_id = self.next_request_id;
        self.next_request_id = self
            .next_request_id
            .checked_add(1)
            .ok_or(PairingError::RequestIdExhausted)?;
        self.pending.insert(request_id, identity.clone());

        Ok(PairingDecision::ApprovalRequired(PairingApprovalRequest {
            request_id,
            identity,
        }))
    }

    /// Issue a one-use authorization token only for a peer already present in
    /// the protected trust store with the exact authenticated fingerprint.
    pub fn authorize_peer(
        &mut self,
        identity: &CompanionIdentity,
    ) -> Result<PairingAuthorization, PairingError> {
        identity.validate()?;
        let Some(trusted) = self
            .store
            .trusted_fingerprint(&identity.device_id)
            .map_err(|error| PairingError::Store(error.to_string()))?
        else {
            return Err(PairingError::NotTrusted);
        };
        if trusted != identity.fingerprint {
            return Err(PairingError::IdentityChanged);
        }
        let active = Arc::new(AtomicBool::new(true));
        let authorizations = self
            .active_authorizations
            .entry(identity.device_id.clone())
            .or_default();
        authorizations.retain(|authorization| authorization.strong_count() > 0);
        authorizations.push(Arc::downgrade(&active));
        Ok(PairingAuthorization {
            device_id: identity.device_id.clone(),
            fingerprint: identity.fingerprint.clone(),
            active,
        })
    }

    /// Persist trust only after an explicit local user approval.
    pub fn approve(&mut self, request_id: u64) -> Result<CompanionIdentity, PairingError> {
        // Keep the request pending until the protected store confirms the
        // trust write. A transient credential-store failure must not silently
        // discard the user's approval request.
        let identity = self
            .pending
            .get(&request_id)
            .cloned()
            .ok_or(PairingError::UnknownRequest)?;

        if let Some(trusted) = self
            .store
            .trusted_fingerprint(&identity.device_id)
            .map_err(|error| PairingError::Store(error.to_string()))?
        {
            if trusted != identity.fingerprint {
                return Err(PairingError::IdentityChanged);
            }
            self.pending.remove(&request_id);
            return Ok(identity);
        }

        self.store
            .trust(&identity)
            .map_err(|error| PairingError::Store(error.to_string()))?;
        self.pending.remove(&request_id);
        Ok(identity)
    }

    /// Reject a pending first-pair request without persisting any trust.
    pub fn deny(&mut self, request_id: u64) -> Result<(), PairingError> {
        self.pending
            .remove(&request_id)
            .map(|_| ())
            .ok_or(PairingError::UnknownRequest)
    }

    /// Explicitly revoke a trusted device and invalidate its live authorizations.
    pub fn revoke(&mut self, device_id: &str) -> Result<bool, PairingError> {
        if device_id.trim().is_empty() {
            return Err(PairingError::InvalidIdentity("device ID is empty"));
        }
        if device_id.len() > 256 || device_id.chars().any(char::is_control) {
            return Err(PairingError::InvalidIdentity(
                "device ID is too long or contains control characters",
            ));
        }

        // Do not discard pending state until the protected store confirms the
        // revocation operation. A transient vault error must remain retryable.
        let revoked = self
            .store
            .revoke(device_id)
            .map_err(|error| PairingError::Store(error.to_string()))?;
        if let Some(authorizations) = self.active_authorizations.remove(device_id) {
            for authorization in authorizations {
                if let Some(active) = authorization.upgrade() {
                    active.store(false, Ordering::Release);
                }
            }
        }
        self.pending
            .retain(|_, identity| identity.device_id != device_id);
        Ok(revoked)
    }

    /// Return a stable snapshot of requests awaiting explicit local approval.
    ///
    /// The snapshot is sorted by request ID so a UI can render it consistently
    /// without exposing the coordinator's internal map or holding a lock.
    pub fn pending_requests(&self) -> Vec<PairingApprovalRequest> {
        let mut requests: Vec<_> = self
            .pending
            .iter()
            .map(|(request_id, identity)| PairingApprovalRequest {
                request_id: *request_id,
                identity: identity.clone(),
            })
            .collect();
        requests.sort_by_key(|request| request.request_id);
        requests
    }

    pub fn into_store(self) -> S {
        self.store
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        CompanionIdentity, CompanionTrustStore, PairingCoordinator, PairingDecision, PairingError,
    };

    #[derive(Default)]
    struct MemoryTrustStore(HashMap<String, String>);

    impl CompanionTrustStore for MemoryTrustStore {
        type Error = &'static str;

        fn trusted_fingerprint(&self, device_id: &str) -> Result<Option<String>, Self::Error> {
            Ok(self.0.get(device_id).cloned())
        }

        fn trust(&mut self, identity: &CompanionIdentity) -> Result<(), Self::Error> {
            self.0
                .insert(identity.device_id.clone(), identity.fingerprint.clone());
            Ok(())
        }

        fn revoke(&mut self, device_id: &str) -> Result<bool, Self::Error> {
            Ok(self.0.remove(device_id).is_some())
        }
    }

    fn identity(fingerprint: &str) -> CompanionIdentity {
        CompanionIdentity {
            device_id: "ios-device-01".into(),
            display_name: "iPhone Companion".into(),
            fingerprint: fingerprint.into(),
        }
    }

    #[test]
    fn first_pair_requires_approval_and_persists_only_after_approval() {
        let mut coordinator = PairingCoordinator::new(MemoryTrustStore::default());
        let request = coordinator
            .request_pairing(identity("sha256:abc"))
            .expect("pairing request");
        let PairingDecision::ApprovalRequired(request) = request else {
            panic!("first connection must require approval");
        };

        coordinator
            .approve(request.request_id)
            .expect("approve device");
        assert_eq!(
            coordinator
                .request_pairing(identity("sha256:abc"))
                .expect("known device"),
            PairingDecision::AlreadyTrusted
        );
    }

    #[test]
    fn pending_requests_returns_stable_snapshot_and_excludes_resolved_requests() {
        let mut coordinator = PairingCoordinator::new(MemoryTrustStore::default());
        let first = match coordinator
            .request_pairing(identity("sha256:first"))
            .unwrap()
        {
            PairingDecision::ApprovalRequired(request) => request,
            PairingDecision::AlreadyTrusted => panic!("first request must require approval"),
        };
        let mut second_identity = identity("sha256:second");
        second_identity.device_id = "ios-device-02".into();
        let second = match coordinator.request_pairing(second_identity).unwrap() {
            PairingDecision::ApprovalRequired(request) => request,
            PairingDecision::AlreadyTrusted => panic!("second request must require approval"),
        };

        let snapshot = coordinator.pending_requests();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].request_id, first.request_id);
        assert_eq!(snapshot[1].request_id, second.request_id);

        coordinator.deny(first.request_id).unwrap();
        let remaining = coordinator.pending_requests();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].request_id, second.request_id);
    }

    #[test]
    fn duplicate_pending_peer_reuses_request_and_fingerprint_change_is_rejected() {
        let mut coordinator = PairingCoordinator::new(MemoryTrustStore::default());
        let first = match coordinator
            .request_pairing(identity("sha256:original"))
            .expect("first request")
        {
            PairingDecision::ApprovalRequired(request) => request,
            PairingDecision::AlreadyTrusted => panic!("unknown peer must require approval"),
        };

        let duplicate = match coordinator
            .request_pairing(identity("sha256:original"))
            .expect("duplicate request")
        {
            PairingDecision::ApprovalRequired(request) => request,
            PairingDecision::AlreadyTrusted => panic!("pending peer is not trusted yet"),
        };
        assert_eq!(duplicate.request_id, first.request_id);
        assert_eq!(coordinator.pending_requests().len(), 1);

        assert_eq!(
            coordinator.request_pairing(identity("sha256:changed")),
            Err(PairingError::IdentityChanged)
        );
        assert_eq!(coordinator.pending_requests(), vec![first]);
    }

    #[test]
    fn bounds_pending_requests_and_allows_new_request_after_resolution() {
        let mut coordinator = PairingCoordinator::new(MemoryTrustStore::default());
        let mut requests = Vec::new();

        for index in 0..super::MAX_PENDING_PAIRING_REQUESTS {
            let mut peer = identity(&format!("sha256:{index}"));
            peer.device_id = format!("ios-device-{index}");
            let PairingDecision::ApprovalRequired(request) = coordinator
                .request_pairing(peer)
                .expect("request within pending limit")
            else {
                panic!("new peer must require approval");
            };
            requests.push(request);
        }

        let mut overflow = identity("sha256:overflow");
        overflow.device_id = "ios-device-overflow".into();
        assert_eq!(
            coordinator.request_pairing(overflow),
            Err(PairingError::TooManyPendingRequests)
        );

        coordinator.deny(requests.remove(0).request_id).unwrap();
        let mut replacement = identity("sha256:replacement");
        replacement.device_id = "ios-device-replacement".into();
        assert!(matches!(
            coordinator.request_pairing(replacement),
            Ok(PairingDecision::ApprovalRequired(_))
        ));
        assert_eq!(
            coordinator.pending_requests().len(),
            super::MAX_PENDING_PAIRING_REQUESTS
        );
    }

    #[derive(Default)]
    struct TemporarilyFailingTrustStore {
        trusted: HashMap<String, String>,
        fail_next_write: bool,
        fail_next_revoke: bool,
    }

    impl CompanionTrustStore for TemporarilyFailingTrustStore {
        type Error = &'static str;

        fn trusted_fingerprint(&self, device_id: &str) -> Result<Option<String>, Self::Error> {
            Ok(self.trusted.get(device_id).cloned())
        }

        fn trust(&mut self, identity: &CompanionIdentity) -> Result<(), Self::Error> {
            if self.fail_next_write {
                self.fail_next_write = false;
                return Err("credential vault temporarily unavailable");
            }
            self.trusted
                .insert(identity.device_id.clone(), identity.fingerprint.clone());
            Ok(())
        }

        fn revoke(&mut self, device_id: &str) -> Result<bool, Self::Error> {
            if self.fail_next_revoke {
                self.fail_next_revoke = false;
                return Err("credential vault temporarily unavailable");
            }
            Ok(self.trusted.remove(device_id).is_some())
        }
    }

    #[test]
    fn failed_trust_write_keeps_request_pending_for_retry() {
        let store = TemporarilyFailingTrustStore {
            fail_next_write: true,
            ..Default::default()
        };
        let mut coordinator = PairingCoordinator::new(store);
        let PairingDecision::ApprovalRequired(request) = coordinator
            .request_pairing(identity("sha256:retry"))
            .expect("pairing request")
        else {
            panic!("first connection must require approval");
        };

        assert!(matches!(
            coordinator.approve(request.request_id),
            Err(PairingError::Store(_))
        ));
        assert_eq!(coordinator.pending_requests().len(), 1);

        // The same approval can be retried after the transient vault error.
        coordinator
            .approve(request.request_id)
            .expect("retry approval");
        assert!(coordinator.pending_requests().is_empty());
        assert_eq!(
            coordinator
                .request_pairing(identity("sha256:retry"))
                .expect("trusted device after retry"),
            PairingDecision::AlreadyTrusted
        );
    }

    #[test]
    fn failed_revoke_keeps_pending_request_for_retry() {
        let store = TemporarilyFailingTrustStore {
            fail_next_revoke: true,
            ..Default::default()
        };
        let mut coordinator = PairingCoordinator::new(store);
        let PairingDecision::ApprovalRequired(request) = coordinator
            .request_pairing(identity("sha256:pending"))
            .expect("pairing request")
        else {
            panic!("first connection must require approval");
        };

        assert!(matches!(
            coordinator.revoke("ios-device-01"),
            Err(PairingError::Store(_))
        ));
        assert_eq!(coordinator.pending_requests(), vec![request.clone()]);

        assert!(
            !coordinator
                .revoke("ios-device-01")
                .expect("retry revocation")
        );
        assert!(coordinator.pending_requests().is_empty());
    }

    #[test]
    fn rejects_oversized_or_control_character_identity_fields() {
        let mut peer = identity("sha256:valid");
        peer.device_id = "d".repeat(257);
        assert!(matches!(
            peer.validate(),
            Err(PairingError::InvalidIdentity(_))
        ));

        let mut peer = identity("sha256:valid");
        peer.display_name = "iPhone\nspoofed approval".into();
        assert!(matches!(
            peer.validate(),
            Err(PairingError::InvalidIdentity(_))
        ));

        let mut peer = identity("sha256:valid");
        peer.fingerprint = "f".repeat(257);
        assert!(matches!(
            peer.validate(),
            Err(PairingError::InvalidIdentity(_))
        ));
    }

    #[test]
    fn denial_does_not_trust_device() {
        let mut coordinator = PairingCoordinator::new(MemoryTrustStore::default());
        let PairingDecision::ApprovalRequired(request) = coordinator
            .request_pairing(identity("sha256:abc"))
            .expect("pairing request")
        else {
            panic!("first connection must require approval");
        };

        coordinator.deny(request.request_id).expect("deny device");
        assert!(matches!(
            coordinator.approve(request.request_id),
            Err(PairingError::UnknownRequest)
        ));
    }

    #[test]
    fn changed_fingerprint_is_rejected_until_explicit_revocation() {
        let mut coordinator = PairingCoordinator::new(MemoryTrustStore::default());
        let PairingDecision::ApprovalRequired(request) = coordinator
            .request_pairing(identity("sha256:old"))
            .expect("pairing request")
        else {
            panic!("first connection must require approval");
        };
        coordinator
            .approve(request.request_id)
            .expect("approve device");

        assert_eq!(
            coordinator.request_pairing(identity("sha256:new")),
            Err(PairingError::IdentityChanged)
        );
        assert!(coordinator.revoke("ios-device-01").expect("revoke device"));

        assert!(matches!(
            coordinator.request_pairing(identity("sha256:new")),
            Ok(PairingDecision::ApprovalRequired(_))
        ));
    }

    #[test]
    fn invalid_identity_is_rejected() {
        let mut coordinator = PairingCoordinator::new(MemoryTrustStore::default());
        let mut invalid = identity("sha256:abc");
        invalid.fingerprint.clear();
        assert_eq!(
            coordinator.request_pairing(invalid),
            Err(PairingError::InvalidIdentity("fingerprint is empty"))
        );
    }

    #[test]
    fn successful_revoke_invalidates_every_live_authorization() {
        let mut coordinator = PairingCoordinator::new(MemoryTrustStore::default());
        let PairingDecision::ApprovalRequired(request) = coordinator
            .request_pairing(identity("sha256:live"))
            .expect("pairing request")
        else {
            panic!("new peer must require approval");
        };
        coordinator
            .approve(request.request_id)
            .expect("approve peer");

        let first = coordinator
            .authorize_peer(&identity("sha256:live"))
            .unwrap();
        let second = coordinator
            .authorize_peer(&identity("sha256:live"))
            .unwrap();
        assert!(first.is_valid());
        assert!(second.is_valid());

        assert!(coordinator.revoke("ios-device-01").expect("revoke peer"));
        assert!(!first.is_valid());
        assert!(!second.is_valid());
    }



    #[test]
    fn failed_revoke_keeps_live_authorization_valid_until_retry_succeeds() {
        let store = TemporarilyFailingTrustStore {
            fail_next_revoke: true,
            ..Default::default()
        };
        let mut coordinator = PairingCoordinator::new(store);
        let PairingDecision::ApprovalRequired(request) = coordinator
            .request_pairing(identity("sha256:retry-revoke"))
            .expect("pairing request")
        else {
            panic!("new peer must require approval");
        };
        coordinator.approve(request.request_id).expect("approve peer");
        let authorization = coordinator
            .authorize_peer(&identity("sha256:retry-revoke"))
            .expect("authorized peer");

        assert!(matches!(
            coordinator.revoke("ios-device-01"),
            Err(PairingError::Store(_))
        ));
        assert!(authorization.is_valid());

        assert!(coordinator
            .revoke("ios-device-01")
            .expect("retry revoke"));
        assert!(!authorization.is_valid());
    }

}

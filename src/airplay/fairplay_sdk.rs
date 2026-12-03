//! Windows-only loader for an explicitly supplied, authorized FairPlay SDK DLL.
//!
//! This module verifies the presence of vendor-documented exports without
//! guessing their ABI or invoking them. Loading a DLL executes its loader
//! initialization code; callers must only supply a trusted, authorized SDK.

use libloading::Library;
use std::{
    collections::HashSet,
    ffi::c_void,
    fmt,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairPlaySdkLoadError {
    PathMustBeAbsolute,
    FileNotFound,
    EmptyExportName,
    DuplicateExport(String),
    InvalidExportName(String),
    LibraryLoad(String),
    MissingExport(String),
}

impl fmt::Display for FairPlaySdkLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PathMustBeAbsolute => write!(f, "FairPlay SDK path must be absolute"),
            Self::FileNotFound => write!(f, "FairPlay SDK DLL does not exist or is not a file"),
            Self::EmptyExportName => write!(f, "FairPlay SDK export name cannot be empty"),
            Self::DuplicateExport(name) => write!(f, "duplicate FairPlay SDK export: {name}"),
            Self::InvalidExportName(name) => write!(f, "invalid FairPlay SDK export name: {name}"),
            Self::LibraryLoad(message) => write!(f, "could not load FairPlay SDK DLL: {message}"),
            Self::MissingExport(name) => write!(f, "FairPlay SDK is missing required export: {name}"),
        }
    }
}

impl std::error::Error for FairPlaySdkLoadError {}

/// Owns a loaded vendor DLL after checking the exact exports requested by
/// the vendor-specific adapter. No function pointer escapes this type.
pub struct FairPlaySdkLibrary {
    library: Library,
    path: PathBuf,
    verified_exports: Vec<String>,
}

impl FairPlaySdkLibrary {
    /// Load a trusted SDK DLL and verify all vendor-documented required exports.
    ///
    /// The caller must ensure that the path points to the authorized vendor
    /// binary. Library loading executes native code, so an untrusted path is
    /// equivalent to executing untrusted native code.
    pub fn load(
        path: impl AsRef<Path>,
        required_exports: &[&str],
    ) -> Result<Self, FairPlaySdkLoadError> {
        let path = path.as_ref();
        if !path.is_absolute() {
            return Err(FairPlaySdkLoadError::PathMustBeAbsolute);
        }
        if !path.is_file() {
            return Err(FairPlaySdkLoadError::FileNotFound);
        }

        let mut seen = HashSet::with_capacity(required_exports.len());
        for export in required_exports {
            if export.is_empty() {
                return Err(FairPlaySdkLoadError::EmptyExportName);
            }
            if export.as_bytes().contains(&0) {
                return Err(FairPlaySdkLoadError::InvalidExportName((*export).to_owned()));
            }
            if !seen.insert(*export) {
                return Err(FairPlaySdkLoadError::DuplicateExport((*export).to_owned()));
            }
        }

        // SAFETY: the API requires an explicit absolute path and documents
        // that loading executes native code. Trustworthiness is a caller
        // responsibility; this module never loads a search-path name.
        let library = unsafe { Library::new(path) }
            .map_err(|error| FairPlaySdkLoadError::LibraryLoad(error.to_string()))?;

        for export in required_exports {
            // SAFETY: the symbol is only checked for existence. Its address
            // is never called or exposed, so no ABI assumption is made.
            unsafe {
                library
                    .get::<*mut c_void>(export.as_bytes())
                    .map_err(|_| FairPlaySdkLoadError::MissingExport((*export).to_owned()))?;
            }
        }

        Ok(Self {
            library,
            path: path.to_path_buf(),
            verified_exports: required_exports.iter().map(|name| (*name).to_owned()).collect(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn verified_exports(&self) -> &[String] {
        &self.verified_exports
    }

    pub fn has_export(&self, name: &str) -> bool {
        self.verified_exports.iter().any(|export| export == name)
    }

    /// Dropping this value unloads the DLL after all adapter-owned calls stop.
    pub fn is_loaded(&self) -> bool {
        let _ = &self.library;
        true
    }
}


/// Authorization state reported by the vendor-documented SDK API.
///
/// `Authorized` is an assertion from the vendor adapter, not a local
/// cryptographic proof. The adapter must obtain it from the SDK's documented
/// license/authorization query and must fail closed when the state is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FairPlaySdkAuthorization {
    Unknown,
    Authorized,
    Rejected,
}

/// Capabilities the vendor adapter has positively established are available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FairPlaySdkCapabilities {
    pub m1_m2_challenge: bool,
    pub m3_authentication: bool,
    pub ekey_unwrap: bool,
    pub provider_owned_stream_key_resolution: bool,
    pub pair_verify_mixed_mode: bool,
}

impl FairPlaySdkCapabilities {
    pub fn supports_complete_stream_key_path(self) -> bool {
        self.ekey_unwrap || self.provider_owned_stream_key_resolution
    }
}

/// Non-secret SDK identity and capability snapshot. Do not place license
/// tokens, serial numbers, device identifiers, or cryptographic material here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FairPlaySdkDescriptor {
    pub vendor: String,
    pub product: String,
    pub version: String,
    pub architecture: String,
    pub authorization: FairPlaySdkAuthorization,
    pub capabilities: FairPlaySdkCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairPlaySdkDescriptorError {
    MissingIdentity(&'static str),
    AuthorizationUnknown,
    AuthorizationRejected,
    MissingM1M2Capability,
    MissingM3Authentication,
    MissingStreamKeyCapability,
    MissingMixedPairVerifyCapability,
}

impl fmt::Display for FairPlaySdkDescriptorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingIdentity(field) => write!(f, "FairPlay SDK identity field is missing: {field}"),
            Self::AuthorizationUnknown => write!(f, "FairPlay SDK authorization has not been verified"),
            Self::AuthorizationRejected => write!(f, "FairPlay SDK authorization was rejected"),
            Self::MissingM1M2Capability => write!(f, "FairPlay SDK does not provide M1/M2 challenge support"),
            Self::MissingM3Authentication => write!(f, "FairPlay SDK does not provide M3 authentication"),
            Self::MissingStreamKeyCapability => write!(f, "FairPlay SDK does not provide a complete stream-key path"),
            Self::MissingMixedPairVerifyCapability => write!(f, "FairPlay SDK does not support mixed Pair-Verify mode"),
        }
    }
}

impl std::error::Error for FairPlaySdkDescriptorError {}

impl FairPlaySdkDescriptor {
    /// Validate capabilities required for baseline secure mirroring.
    pub fn validate_for_secure_mirroring(&self) -> Result<(), FairPlaySdkDescriptorError> {
        self.validate_for_mode(false)
    }

    /// Validate the complete capability set for the negotiated Pair-Verify
    /// mode. Mixed mode is opt-in and must never be inferred from baseline
    /// SAP or stream-key support.
    pub fn validate_for_mode(
        &self,
        mixed_pair_verify: bool,
    ) -> Result<(), FairPlaySdkDescriptorError> {
        for (field, value) in [
            ("vendor", self.vendor.as_str()),
            ("product", self.product.as_str()),
            ("version", self.version.as_str()),
            ("architecture", self.architecture.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(FairPlaySdkDescriptorError::MissingIdentity(field));
            }
        }

        match self.authorization {
            FairPlaySdkAuthorization::Unknown => return Err(FairPlaySdkDescriptorError::AuthorizationUnknown),
            FairPlaySdkAuthorization::Rejected => return Err(FairPlaySdkDescriptorError::AuthorizationRejected),
            FairPlaySdkAuthorization::Authorized => {}
        }

        if !self.capabilities.m1_m2_challenge {
            return Err(FairPlaySdkDescriptorError::MissingM1M2Capability);
        }
        if !self.capabilities.m3_authentication {
            return Err(FairPlaySdkDescriptorError::MissingM3Authentication);
        }
        if !self.capabilities.supports_complete_stream_key_path() {
            return Err(FairPlaySdkDescriptorError::MissingStreamKeyCapability);
        }
        if mixed_pair_verify && !self.capabilities.pair_verify_mixed_mode {
            return Err(FairPlaySdkDescriptorError::MissingMixedPairVerifyCapability);
        }
        Ok(())
    }
}


/// One-way lifecycle of a single SDK-backed FairPlay exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FairPlaySdkSessionPhase {
    ChallengeIssued,
    Authenticating,
    Authenticated,
    Failed,
}

/// RAII owner for one vendor SDK exchange/session handle.
///
/// Store the vendor's opaque per-client state inside this lease and return
/// `Arc::clone(&lease)` as `FairPlayChallenge::session_context`. The RTSP
/// connection retains that context through M3 authentication and stream-key
/// resolution; when the final context reference is dropped, the contained
/// value is dropped and can release its native SDK handle. Never put
/// process-global handles or another client's state in this lease.
pub struct FairPlaySdkSessionLease {
    state: Box<dyn std::any::Any + Send + Sync>,
    phase: std::sync::atomic::AtomicU8,
}

impl FairPlaySdkSessionLease {
    const CHALLENGE_ISSUED: u8 = 0;
    const AUTHENTICATING: u8 = 1;
    const AUTHENTICATED: u8 = 2;
    const FAILED: u8 = 3;

    /// Create a lease after the adapter has successfully created the M2 challenge.
    pub fn new<T: std::any::Any + Send + Sync>(state: T) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: Box::new(state),
            phase: std::sync::atomic::AtomicU8::new(Self::CHALLENGE_ISSUED),
        })
    }

    /// Borrow the concrete vendor state without transferring ownership.
    pub fn state<T: std::any::Any>(&self) -> Option<&T> {
        self.state.downcast_ref::<T>()
    }

    pub fn phase(&self) -> FairPlaySdkSessionPhase {
        match self.phase.load(std::sync::atomic::Ordering::Acquire) {
            Self::CHALLENGE_ISSUED => FairPlaySdkSessionPhase::ChallengeIssued,
            Self::AUTHENTICATING => FairPlaySdkSessionPhase::Authenticating,
            Self::AUTHENTICATED => FairPlaySdkSessionPhase::Authenticated,
            _ => FairPlaySdkSessionPhase::Failed,
        }
    }

    fn begin_authentication(&self) -> Result<(), super::fairplay::FairPlayProviderError> {
        self.phase.compare_exchange(
            Self::CHALLENGE_ISSUED,
            Self::AUTHENTICATING,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .map(|_| ())
        .map_err(|_| super::fairplay::FairPlayProviderError::AuthenticationFailed)
    }

    fn mark_authenticated(&self) -> Result<(), super::fairplay::FairPlayProviderError> {
        self.phase.compare_exchange(
            Self::AUTHENTICATING,
            Self::AUTHENTICATED,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .map(|_| ())
        .map_err(|_| super::fairplay::FairPlayProviderError::AuthenticationFailed)
    }

    fn mark_failed(&self) {
        self.phase.store(Self::FAILED, std::sync::atomic::Ordering::Release);
    }

    fn require_authenticated(&self) -> Result<(), super::fairplay::FairPlayProviderError> {
        if self.phase() == FairPlaySdkSessionPhase::Authenticated {
            Ok(())
        } else {
            Err(super::fairplay::FairPlayProviderError::AuthenticationFailed)
        }
    }
}

impl fmt::Debug for FairPlaySdkSessionLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FairPlaySdkSessionLease")
            .field("state", &"[OPAQUE]")
            .finish()
    }
}

/// Vendor-specific, ABI-independent operations required by the receiver.
///
/// A concrete vendor adapter must implement these methods using only the
/// SDK's documented ABI. It owns SDK-specific handles and opaque session
/// objects; this trait deliberately contains no guessed FFI signatures.
pub trait FairPlaySdkProviderAdapter: Send + Sync {
    /// Return a non-secret identity, authorization, and capability snapshot
    /// obtained from documented SDK APIs.
    fn descriptor(&self) -> Result<FairPlaySdkDescriptor, super::fairplay::FairPlayProviderError>;

    /// Create a fresh context for this exact RTSP exchange. The bridge
    /// requires a `FairPlaySdkSessionLease` so SDK resources are released
    /// when the RTSP connection drops its final context reference.
    fn begin(
        &self,
        initial: &super::fairplay::FairPlayMessage,
    ) -> Result<super::fairplay::FairPlayChallenge, super::fairplay::FairPlayProviderError>;

    /// Authenticate M3 against the supplied exchange exactly once. The
    /// returned keys context must retain the same lease (clone the challenge
    /// context), not create or borrow another client's SDK state.
    fn finish(
        &self,
        initial: &super::fairplay::FairPlayMessage,
        challenge: &super::fairplay::FairPlayChallenge,
        key_message: &super::fairplay::FairPlayMessage,
    ) -> Result<super::fairplay::FairPlayKeys, super::fairplay::FairPlayProviderError>;

    /// Resolve the actual stream AES material. Implementations must bind the
    /// result to the authenticated session context and connection ID, verify
    /// SETUP ekey authentication, and zeroize temporary secret buffers.
    fn resolve_stream_keys(
        &self,
        key_message: &[u8; 164],
        session_context: &(dyn std::any::Any + Send + Sync),
        ekey: Option<&[u8; 72]>,
        eiv: Option<&[u8; 16]>,
        pair_verify_shared_secret: Option<&[u8; 32]>,
        mix_pair_verify_shared_secret: bool,
        stream_connection_id: u64,
    ) -> Result<super::fairplay::FairPlayStreamKeys, super::fairplay::FairPlayProviderError>;
}

/// Typed names for the vendor-documented SDK entry points.
///
/// This is intentionally a name-level ABI contract: it records which
/// operations an adapter expects without inventing Rust function signatures.
/// The vendor integration must bind the actual ABI separately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FairPlaySdkAbiContract {
    pub authorization: String,
    pub m1_m2_challenge: String,
    pub m3_authentication: String,
    pub stream_key_resolution: String,
}

impl FairPlaySdkAbiContract {
    pub fn new(
        authorization: impl Into<String>,
        m1_m2_challenge: impl Into<String>,
        m3_authentication: impl Into<String>,
        stream_key_resolution: impl Into<String>,
    ) -> Self {
        Self {
            authorization: authorization.into(),
            m1_m2_challenge: m1_m2_challenge.into(),
            m3_authentication: m3_authentication.into(),
            stream_key_resolution: stream_key_resolution.into(),
        }
    }

    pub fn export_names(&self) -> [&str; 4] {
        [
            self.authorization.as_str(),
            self.m1_m2_challenge.as_str(),
            self.m3_authentication.as_str(),
            self.stream_key_resolution.as_str(),
        ]
    }

    pub fn validate(&self) -> Result<(), FairPlaySdkLoadError> {
        let mut seen = HashSet::with_capacity(4);
        for name in self.export_names() {
            if name.is_empty() {
                return Err(FairPlaySdkLoadError::EmptyExportName);
            }
            if name.as_bytes().contains(&0) {
                return Err(FairPlaySdkLoadError::InvalidExportName(name.to_owned()));
            }
            if !seen.insert(name) {
                return Err(FairPlaySdkLoadError::DuplicateExport(name.to_owned()));
            }
        }
        Ok(())
    }

    pub fn verify(&self, library: &FairPlaySdkLibrary) -> Result<(), FairPlaySdkLoadError> {
        self.validate()?;
        for name in self.export_names() {
            if !library.has_export(name) {
                return Err(FairPlaySdkLoadError::MissingExport(name.to_owned()));
            }
        }
        Ok(())
    }
}

/// Typed, dependency-injected SDK operations.
///
/// A vendor integration can implement these callbacks using its documented
/// ABI bindings. The callbacks receive the receiver's typed protocol objects,
/// so no raw function pointer or guessed ABI is exposed to the RTSP layer.
#[cfg(windows)]
pub struct FairPlaySdkFunctionTable {
    pub descriptor: std::sync::Arc<
        dyn Fn() -> Result<FairPlaySdkDescriptor, super::fairplay::FairPlayProviderError>
            + Send
            + Sync,
    >,
    pub begin: std::sync::Arc<
        dyn Fn(
                &super::fairplay::FairPlayMessage,
            ) -> Result<super::fairplay::FairPlayChallenge, super::fairplay::FairPlayProviderError>
            + Send
            + Sync,
    >,
    pub finish: std::sync::Arc<
        dyn Fn(
                &super::fairplay::FairPlayMessage,
                &super::fairplay::FairPlayChallenge,
                &super::fairplay::FairPlayMessage,
            ) -> Result<super::fairplay::FairPlayKeys, super::fairplay::FairPlayProviderError>
            + Send
            + Sync,
    >,
    pub resolve_stream_keys: std::sync::Arc<
        dyn Fn(
                &[u8; 164],
                &(dyn std::any::Any + Send + Sync),
                Option<&[u8; 72]>,
                Option<&[u8; 16]>,
                Option<&[u8; 32]>,
                bool,
                u64,
            ) -> Result<
                super::fairplay::FairPlayStreamKeys,
                super::fairplay::FairPlayProviderError,
            > + Send
            + Sync,
    >,
}

#[cfg(windows)]
impl std::fmt::Debug for FairPlaySdkFunctionTable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FairPlaySdkFunctionTable")
            .field("descriptor", &"[CALLBACK]")
            .field("begin", &"[CALLBACK]")
            .field("finish", &"[CALLBACK]")
            .field("resolve_stream_keys", &"[CALLBACK]")
            .finish()
    }
}

#[cfg(windows)]
impl FairPlaySdkFunctionTable {
    pub fn validate(&self) -> Result<(), super::fairplay::FairPlayProviderError> {
        let descriptor = (self.descriptor)()?;
        descriptor
            .validate_for_secure_mirroring()
            .map_err(map_descriptor_error)?;
        Ok(())
    }
}

/// Windows-side adapter shell for a vendor-documented FairPlay SDK DLL.
///
/// This type deliberately contains no guessed function pointers or proprietary
/// FairPlay implementation. It proves the safe ownership/wiring boundary:
/// the DLL stays loaded for the adapter lifetime and the descriptor must be
/// supplied by a vendor-specific integration that has independently verified
/// authorization and capabilities.
#[cfg(windows)]
pub struct FairPlayWindowsSdkAdapter {
    library: FairPlaySdkLibrary,
    descriptor: FairPlaySdkDescriptor,
    abi: FairPlaySdkAbiContract,
    functions: FairPlaySdkFunctionTable,
}

#[cfg(windows)]
impl FairPlayWindowsSdkAdapter {
    pub fn new(
        library: FairPlaySdkLibrary,
        descriptor: FairPlaySdkDescriptor,
        abi: FairPlaySdkAbiContract,
        functions: FairPlaySdkFunctionTable,
    ) -> Result<Self, super::fairplay::FairPlayProviderError> {
        descriptor
            .validate_for_secure_mirroring()
            .map_err(map_descriptor_error)?;
        abi.verify(&library)
            .map_err(|_| super::fairplay::FairPlayProviderError::Unavailable)?;
        functions.validate()?;
        Ok(Self { library, descriptor, abi, functions })
    }

    pub fn library(&self) -> &FairPlaySdkLibrary {
        &self.library
    }

    pub fn abi(&self) -> &FairPlaySdkAbiContract {
        &self.abi
    }
}

#[cfg(windows)]
impl FairPlaySdkProviderAdapter for FairPlayWindowsSdkAdapter {
    fn descriptor(&self) -> Result<FairPlaySdkDescriptor, super::fairplay::FairPlayProviderError> {
        (self.functions.descriptor)()
    }

    fn begin(
        &self,
        initial: &super::fairplay::FairPlayMessage,
    ) -> Result<super::fairplay::FairPlayChallenge, super::fairplay::FairPlayProviderError> {
        (self.functions.begin)(initial)
    }

    fn finish(
        &self,
        initial: &super::fairplay::FairPlayMessage,
        challenge: &super::fairplay::FairPlayChallenge,
        key_message: &super::fairplay::FairPlayMessage,
    ) -> Result<super::fairplay::FairPlayKeys, super::fairplay::FairPlayProviderError> {
        (self.functions.finish)(initial, challenge, key_message)
    }

    fn resolve_stream_keys(
        &self,
        key_message: &[u8; 164],
        session_context: &(dyn std::any::Any + Send + Sync),
        ekey: Option<&[u8; 72]>,
        eiv: Option<&[u8; 16]>,
        pair_verify_shared_secret: Option<&[u8; 32]>,
        mix_pair_verify_shared_secret: bool,
        stream_connection_id: u64,
    ) -> Result<super::fairplay::FairPlayStreamKeys, super::fairplay::FairPlayProviderError> {
        (self.functions.resolve_stream_keys)(
            key_message,
            session_context,
            ekey,
            eiv,
            pair_verify_shared_secret,
            mix_pair_verify_shared_secret,
            stream_connection_id,
        )
    }
}

/// Bridges a vendor-documented SDK adapter into the receiver's provider trait.
///
/// This is an integration seam, not a production FairPlay implementation.
/// No adapter is provided until the vendor ABI and receiver-side authorization
/// are documented and verified.
pub struct FairPlaySdkProviderBridge {
    adapter: std::sync::Arc<dyn FairPlaySdkProviderAdapter>,
    // Until a vendor documents its threading guarantees, serialize all SDK
    // entry points. Session isolation remains the adapter's responsibility.
    call_gate: std::sync::Mutex<()>,
}

impl FairPlaySdkProviderBridge {
    pub fn new(adapter: std::sync::Arc<dyn FairPlaySdkProviderAdapter>) -> Self {
        Self {
            adapter,
            call_gate: std::sync::Mutex::new(()),
        }
    }

    fn lock_adapter(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, ()>, super::fairplay::FairPlayProviderError> {
        self.call_gate.lock().map_err(|_| {
            super::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK adapter call gate was poisoned".to_owned(),
            )
        })
    }
}

fn catch_adapter_panic<T>(
    operation: impl FnOnce() -> Result<T, super::fairplay::FairPlayProviderError>,
) -> Result<T, super::fairplay::FairPlayProviderError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).unwrap_or_else(|_| {
        Err(super::fairplay::FairPlayProviderError::Internal(
            "FairPlay SDK adapter panicked; operation was aborted".to_owned(),
        ))
    })
}

fn map_descriptor_error(
    error: FairPlaySdkDescriptorError,
) -> super::fairplay::FairPlayProviderError {
    match error {
        FairPlaySdkDescriptorError::AuthorizationRejected => {
            super::fairplay::FairPlayProviderError::AuthenticationFailed
        }
        FairPlaySdkDescriptorError::MissingMixedPairVerifyCapability => {
            super::fairplay::FairPlayProviderError::UnsupportedMode(1)
        }
        _ => super::fairplay::FairPlayProviderError::Unavailable,
    }
}

impl super::fairplay::FairPlaySapProvider for FairPlaySdkProviderBridge {
    fn validate_configuration(
        &self,
    ) -> Result<(), super::fairplay::FairPlayProviderError> {
        let _guard = self.lock_adapter()?;
        let descriptor = catch_adapter_panic(|| self.adapter.descriptor())?;
        descriptor
            .validate_for_secure_mirroring()
            .map_err(map_descriptor_error)
    }

    fn begin(
        &self,
        initial: &super::fairplay::FairPlayMessage,
    ) -> Result<super::fairplay::FairPlayChallenge, super::fairplay::FairPlayProviderError> {
        let _guard = self.lock_adapter()?;
        let challenge = catch_adapter_panic(|| self.adapter.begin(initial))?;
        let lease = challenge.session_context
            .downcast_ref::<FairPlaySdkSessionLease>()
            .ok_or(super::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK adapter must return a session lease".to_owned(),
            ))?;
        if lease.phase() != FairPlaySdkSessionPhase::ChallengeIssued {
            lease.mark_failed();
            return Err(super::fairplay::FairPlayProviderError::AuthenticationFailed);
        }
        Ok(challenge)
    }

    fn finish(
        &self,
        initial: &super::fairplay::FairPlayMessage,
        challenge: &super::fairplay::FairPlayChallenge,
        key_message: &super::fairplay::FairPlayMessage,
    ) -> Result<super::fairplay::FairPlayKeys, super::fairplay::FairPlayProviderError> {
        let _guard = self.lock_adapter()?;
        let lease = challenge.session_context
            .downcast_ref::<FairPlaySdkSessionLease>()
            .ok_or(super::fairplay::FairPlayProviderError::AuthenticationFailed)?;
        if let Err(error) = lease.begin_authentication() {
            lease.mark_failed();
            return Err(error);
        }

        let keys = match catch_adapter_panic(|| self.adapter.finish(initial, challenge, key_message)) {
            Ok(keys) => keys,
            Err(error) => {
                lease.mark_failed();
                return Err(error);
            }
        };
        if !std::sync::Arc::ptr_eq(&challenge.session_context, &keys.session_context) {
            lease.mark_failed();
            return Err(super::fairplay::FairPlayProviderError::AuthenticationFailed);
        }
        if let Err(error) = lease.mark_authenticated() {
            lease.mark_failed();
            return Err(error);
        }
        Ok(keys)
    }

    fn resolve_stream_keys(
        &self,
        key_message: &[u8; 164],
        session_context: &(dyn std::any::Any + Send + Sync),
        ekey: Option<&[u8; 72]>,
        eiv: Option<&[u8; 16]>,
        pair_verify_shared_secret: Option<&[u8; 32]>,
        mix_pair_verify_shared_secret: bool,
        stream_connection_id: u64,
    ) -> Result<super::fairplay::FairPlayStreamKeys, super::fairplay::FairPlayProviderError> {
        let _guard = self.lock_adapter()?;
        let lease = session_context
            .downcast_ref::<FairPlaySdkSessionLease>()
            .ok_or(super::fairplay::FairPlayProviderError::AuthenticationFailed)?;
        if let Err(error) = lease.require_authenticated() {
            lease.mark_failed();
            return Err(error);
        }

        let result = catch_adapter_panic(|| {
            let descriptor = self.adapter.descriptor()?;
            descriptor
                .validate_for_mode(mix_pair_verify_shared_secret)
                .map_err(map_descriptor_error)?;
            if ekey.is_none() || eiv.is_none() {
                return Err(super::fairplay::FairPlayProviderError::InvalidMessage);
            }
            if mix_pair_verify_shared_secret && pair_verify_shared_secret.is_none() {
                return Err(super::fairplay::FairPlayProviderError::InvalidMessage);
            }
            self.adapter.resolve_stream_keys(
                key_message,
                session_context,
                ekey,
                eiv,
                pair_verify_shared_secret,
                mix_pair_verify_shared_secret,
                stream_connection_id,
            )
        });
        if result.is_err() {
            lease.mark_failed();
        }
        result
    }
}

impl fmt::Debug for FairPlaySdkLibrary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FairPlaySdkLibrary")
            .field("path", &self.path)
            .field("verified_exports", &self.verified_exports)
            .field("loaded", &true)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{FairPlaySdkLibrary, FairPlaySdkLoadError};
    use std::path::PathBuf;

    #[test]
    fn sdk_session_lease_releases_vendor_state_after_last_reference() {
        use std::sync::{atomic::{AtomicBool, Ordering}, Arc};

        struct VendorSession(Arc<AtomicBool>);
        impl Drop for VendorSession {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let released = Arc::new(AtomicBool::new(false));
        let lease = super::FairPlaySdkSessionLease::new(VendorSession(Arc::clone(&released)));
        let context: Arc<dyn std::any::Any + Send + Sync> = lease.clone();
        let retained = Arc::clone(&context);
        drop(lease);
        drop(context);
        assert!(!released.load(Ordering::SeqCst));
        assert!(retained.downcast_ref::<super::FairPlaySdkSessionLease>().is_some());
        drop(retained);
        assert!(released.load(Ordering::SeqCst));
    }

    #[test]
    fn sdk_session_leases_keep_concurrent_clients_isolated() {
        use std::sync::{Arc, Barrier};

        #[derive(Debug, PartialEq, Eq)]
        struct VendorSession { client_id: u8 }

        let phone_12 = super::FairPlaySdkSessionLease::new(VendorSession { client_id: 12 });
        let phone_17 = super::FairPlaySdkSessionLease::new(VendorSession { client_id: 17 });
        assert!(!Arc::ptr_eq(&phone_12, &phone_17));

        let barrier = Arc::new(Barrier::new(2));
        let run_session = |lease: Arc<super::FairPlaySdkSessionLease>, barrier: Arc<Barrier>| {
            std::thread::spawn(move || {
                let context: Arc<dyn std::any::Any + Send + Sync> = lease;
                barrier.wait();
                let lease = context
                    .downcast_ref::<super::FairPlaySdkSessionLease>()
                    .expect("context must retain its SDK lease");
                lease.state::<VendorSession>()
                    .expect("context must retain its vendor session")
                    .client_id
            })
        };

        let phone_12_task = run_session(Arc::clone(&phone_12), Arc::clone(&barrier));
        let phone_17_task = run_session(Arc::clone(&phone_17), Arc::clone(&barrier));
        assert_eq!(phone_12_task.join().expect("phone 12 task"), 12);
        assert_eq!(phone_17_task.join().expect("phone 17 task"), 17);
    }

    #[test]
    fn sdk_exchange_requires_single_m3_authentication_before_stream_keys() {
        use super::{FairPlaySdkSessionLease, FairPlaySdkSessionPhase};

        let lease = FairPlaySdkSessionLease::new(());
        assert_eq!(lease.phase(), FairPlaySdkSessionPhase::ChallengeIssued);
        lease
            .begin_authentication()
            .expect("first M3 may authenticate");
        assert_eq!(lease.phase(), FairPlaySdkSessionPhase::Authenticating);
        assert!(
            lease.begin_authentication().is_err(),
            "a second M3 must not reuse the same challenge"
        );
        lease
            .mark_authenticated()
            .expect("successful M3 completes exchange");
        assert_eq!(lease.phase(), FairPlaySdkSessionPhase::Authenticated);
        lease.require_authenticated().expect("SETUP follows authenticated M3");
        lease.mark_failed();
        assert_eq!(lease.phase(), FairPlaySdkSessionPhase::Failed);
        assert!(
            lease.require_authenticated().is_err(),
            "a failed exchange must never resolve stream keys"
        );
    }

    #[test]
    fn sdk_exchange_cannot_resolve_stream_keys_before_m3() {
        let lease = super::FairPlaySdkSessionLease::new(());
        assert!(lease.require_authenticated().is_err());
        assert_eq!(
            lease.phase(),
            super::FairPlaySdkSessionPhase::ChallengeIssued
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_adapter_shell_keeps_library_owned_and_validates_descriptor() {
        let path = std::path::PathBuf::from(r"C:\Windows\System32\kernel32.dll");
        let library = FairPlaySdkLibrary::load(path, &["GetCurrentProcessId"])
            .expect("system DLL export should be discoverable");
        let abi = FairPlaySdkAbiContract::new(
            "GetCurrentProcessId",
            "GetCurrentThreadId",
            "GetTickCount",
            "GetModuleHandleW",
        );
                let descriptor = FairPlaySdkDescriptor {
            vendor: "test-vendor".into(),
            product: "test-fairplay-sdk".into(),
            version: "1.0".into(),
            architecture: "x64".into(),
            authorization: FairPlaySdkAuthorization::Authorized,
            capabilities: FairPlaySdkCapabilities {
                m1_m2_challenge: true,
                m3_authentication: true,
                provider_owned_stream_key_resolution: true,
                ..Default::default()
            },
        };
        let functions = FairPlaySdkFunctionTable {
            descriptor: std::sync::Arc::new({
                let descriptor = descriptor.clone();
                move || Ok(descriptor.clone())
            }),
            begin: std::sync::Arc::new(|_| {
                Err(super::fairplay::FairPlayProviderError::Unavailable)
            }),
            finish: std::sync::Arc::new(|_, _, _| {
                Err(super::fairplay::FairPlayProviderError::Unavailable)
            }),
            resolve_stream_keys: std::sync::Arc::new(|_, _, _, _, _, _, _| {
                Err(super::fairplay::FairPlayProviderError::Unavailable)
            }),
        };
        let adapter = FairPlayWindowsSdkAdapter::new(library, descriptor, abi, functions)
            .expect("descriptor, ABI contract, and function table are complete");
        assert!(adapter.library().is_loaded());
        assert_eq!(adapter.abi().export_names().len(), 4);
        assert!(adapter.library().has_export("GetCurrentProcessId"));
        assert_eq!(adapter.descriptor().expect("descriptor").vendor, "test-vendor");
    }

    #[test]
    fn rejects_relative_sdk_path_before_loading() {
        let error = FairPlaySdkLibrary::load("vendor-sdk.dll", &[])
            .expect_err("relative paths must not be searched");
        assert_eq!(error, FairPlaySdkLoadError::PathMustBeAbsolute);
    }

    #[test]
    fn rejects_empty_export_name_before_loading() {
        let path = if cfg!(windows) {
            PathBuf::from("C:/Windows/System32/kernel32.dll")
        } else {
            PathBuf::from("/system/not-used.dll")
        };
        let error = FairPlaySdkLibrary::load(path, &[""])
            .expect_err("empty export names must be rejected");
        assert_eq!(error, FairPlaySdkLoadError::EmptyExportName);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_missing_export_after_loading_real_system_dll() {
        let path = PathBuf::from(r"C:\Windows\System32\kernel32.dll");
        let error = FairPlaySdkLibrary::load(path, &["__rust_phone_control_missing_export__"])
            .expect_err("missing required vendor export must fail closed");
        assert_eq!(
            error,
            FairPlaySdkLoadError::MissingExport(
                "__rust_phone_control_missing_export__".to_owned()
            )
        );
    }

    #[cfg(windows)]
    #[test]
    fn verifies_existing_export_without_calling_unknown_abi() {
        let path = PathBuf::from(r"C:\Windows\System32\kernel32.dll");
        let library = FairPlaySdkLibrary::load(path, &["GetCurrentProcessId"])
            .expect("known system export should be discoverable");
        assert!(library.is_loaded());
        assert!(library.has_export("GetCurrentProcessId"));
        assert_eq!(library.verified_exports(), &["GetCurrentProcessId".to_owned()]);
    }

    #[test]
    fn rejects_duplicate_export_names_before_loading() {
        let path = if cfg!(windows) {
            PathBuf::from("C:/Windows/System32/kernel32.dll")
        } else {
            PathBuf::from("/system/not-used.dll")
        };
        let error = FairPlaySdkLibrary::load(path, &["VendorInit", "VendorInit"])
            .expect_err("duplicate exports must be rejected");
        assert_eq!(
            error,
            FairPlaySdkLoadError::DuplicateExport("VendorInit".to_owned())
        );
    }

    #[derive(Default)]
    struct MockSdkAdapter {
        fail_m3: bool,
        fail_resolve: bool,
        panic_descriptor: bool,
        panic_begin: bool,
        panic_finish: bool,
        panic_resolve: bool,
        drop_counter: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
        return_foreign_context: bool,
        mixed_pair_verify: bool,
        resolve_calls: std::sync::atomic::AtomicUsize,
        next_session_id: std::sync::atomic::AtomicUsize,
        resolve_records: std::sync::Mutex<Vec<(usize, [u8; 72], [u8; 16], Option<[u8; 32]>, bool, u64)>>,
        finish_calls: std::sync::atomic::AtomicUsize,
    }


    struct MockVendorSession {
        id: usize,
        drop_counter: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    }
    impl Drop for MockVendorSession {
        fn drop(&mut self) {
            if let Some(counter) = &self.drop_counter {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    impl super::FairPlaySdkProviderAdapter for MockSdkAdapter {
        fn descriptor(
            &self,
        ) -> Result<super::FairPlaySdkDescriptor, super::super::fairplay::FairPlayProviderError> {
            if self.panic_descriptor { panic!("mock descriptor panic"); }
            let mut descriptor = descriptor();
            descriptor.capabilities.pair_verify_mixed_mode = self.mixed_pair_verify;
            Ok(descriptor)
        }

        fn begin(
            &self,
            _initial: &super::super::fairplay::FairPlayMessage,
        ) -> Result<
            super::super::fairplay::FairPlayChallenge,
            super::super::fairplay::FairPlayProviderError,
        > {
            if self.panic_begin { panic!("mock begin panic"); }
            let session_id = self.next_session_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let lease = super::FairPlaySdkSessionLease::new(MockVendorSession { id: session_id, drop_counter: self.drop_counter.clone() });
            let session_context: std::sync::Arc<dyn std::any::Any + Send + Sync> = lease;
            Ok(super::super::fairplay::FairPlayChallenge {
                mode: 0,
                challenge: zeroize::Zeroizing::new([0x5a; 128]),
                session_context,
            })
        }

        fn finish(
            &self,
            _initial: &super::super::fairplay::FairPlayMessage,
            challenge: &super::super::fairplay::FairPlayChallenge,
            _key_message: &super::super::fairplay::FairPlayMessage,
        ) -> Result<
            super::super::fairplay::FairPlayKeys,
            super::super::fairplay::FairPlayProviderError,
        > {
            self.finish_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.panic_finish { panic!("mock finish panic"); }
            if self.fail_m3 {
                return Err(super::super::fairplay::FairPlayProviderError::AuthenticationFailed);
            }
            let session_context = if self.return_foreign_context {
                let foreign = super::FairPlaySdkSessionLease::new(MockVendorSession { id: 0, drop_counter: None });
                let context: std::sync::Arc<dyn std::any::Any + Send + Sync> = foreign;
                context
            } else {
                std::sync::Arc::clone(&challenge.session_context)
            };
            Ok(super::super::fairplay::FairPlayKeys { session_context })
        }

        fn resolve_stream_keys(
            &self,
            _key_message: &[u8; 164],
            session_context: &(dyn std::any::Any + Send + Sync),
            ekey: Option<&[u8; 72]>,
            eiv: Option<&[u8; 16]>,
            pair_verify_shared_secret: Option<&[u8; 32]>,
            mix_pair_verify_shared_secret: bool,
            stream_connection_id: u64,
        ) -> Result<
            super::super::fairplay::FairPlayStreamKeys,
            super::super::fairplay::FairPlayProviderError,
        > {
            self.resolve_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.panic_resolve { panic!("mock resolver panic"); }
            if self.fail_resolve {
                return Err(super::super::fairplay::FairPlayProviderError::Internal(
                    "mock resolver failure".to_owned()
                ));
            }
            let lease = session_context.downcast_ref::<super::FairPlaySdkSessionLease>()
                .expect("bridge supplies a lease");
            let session_id = lease.state::<MockVendorSession>().expect("mock session").id;
            self.resolve_records.lock().expect("record lock")
                .push((session_id, *ekey.expect("validated ekey"), *eiv.expect("validated eiv"),
                    pair_verify_shared_secret.copied(), mix_pair_verify_shared_secret, stream_connection_id));
            Ok(super::super::fairplay::FairPlayStreamKeys {
                key: zeroize::Zeroizing::new([0x11; 16]),
                iv: zeroize::Zeroizing::new([0x22; 16]),
            })
        }
    }

    fn test_m1() -> super::super::fairplay::FairPlayMessage {
        let mut bytes = [0u8; 16];
        bytes[..4].copy_from_slice(b"FPLY");
        bytes[4..8].copy_from_slice(&[3, 1, 1, 0]);
        bytes[8..12].copy_from_slice(&4u32.to_be_bytes());
        bytes[12..16].copy_from_slice(&[0x02, 0x00, 0x00, 0xbb]);
        super::super::fairplay::parse_message(&bytes).expect("valid M1 fixture")
    }

    fn test_m3() -> super::super::fairplay::FairPlayMessage {
        let mut bytes = [0u8; 164];
        bytes[..4].copy_from_slice(b"FPLY");
        bytes[4..8].copy_from_slice(&[3, 1, 3, 0]);
        bytes[8..12].copy_from_slice(&152u32.to_be_bytes());
        bytes[12] = 0;
        super::super::fairplay::parse_message(&bytes).expect("valid M3 fixture")
    }

    fn test_bridge(
        adapter: MockSdkAdapter,
    ) -> super::FairPlaySdkProviderBridge {
        super::FairPlaySdkProviderBridge::new(std::sync::Arc::new(adapter))
    }


    #[test]
    fn adapter_panics_are_contained_and_do_not_poison_call_gate() {
        use super::super::fairplay::FairPlaySapProvider;
        let bridge = test_bridge(MockSdkAdapter {
            panic_descriptor: true, panic_begin: true, ..Default::default()
        });
        assert!(bridge.validate_configuration().is_err());
        assert!(bridge.begin(&test_m1()).is_err());
        assert!(bridge.lock_adapter().is_ok(), "caught panics must not poison the same call gate");
    }

    #[test]
    fn finish_panic_fails_exchange_closed_without_poisoning_bridge() {
        use super::super::fairplay::FairPlaySapProvider;
        let bridge = test_bridge(MockSdkAdapter { panic_finish: true, ..Default::default() });
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 creates session");
        assert!(bridge.finish(&m1, &challenge, &test_m3()).is_err());
        assert_eq!(
            challenge.session_context.downcast_ref::<super::FairPlaySdkSessionLease>()
                .expect("lease").phase(),
            super::FairPlaySdkSessionPhase::Failed
        );
        assert!(bridge.resolve_stream_keys(
            &[0; 164], challenge.session_context.as_ref(), Some(&[0; 72]),
            Some(&[0; 16]), None, false, 8
        ).is_err());
        assert!(bridge.validate_configuration().is_ok(), "panic must not poison call gate");
    }

    #[test]
    fn resolver_panic_fails_exchange_closed_without_poisoning_bridge() {
        use super::super::fairplay::FairPlaySapProvider;
        let bridge = test_bridge(MockSdkAdapter { panic_resolve: true, ..Default::default() });
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 creates session");
        let keys = bridge.finish(&m1, &challenge, &test_m3()).expect("M3 authenticates");
        assert!(bridge.resolve_stream_keys(
            &[0; 164], keys.session_context.as_ref(), Some(&[0; 72]),
            Some(&[0; 16]), None, false, 9
        ).is_err());
        assert_eq!(
            keys.session_context.downcast_ref::<super::FairPlaySdkSessionLease>()
                .expect("lease").phase(),
            super::FairPlaySdkSessionPhase::Failed
        );
        assert!(bridge.validate_configuration().is_ok(), "panic must not poison call gate");
    }

    #[test]
    fn bridge_completes_m1_m2_m3_and_multiple_setup_key_resolutions() {
        use super::super::fairplay::FairPlaySapProvider;

        let adapter = std::sync::Arc::new(MockSdkAdapter::default());
        let bridge = super::FairPlaySdkProviderBridge::new(adapter.clone());
        bridge.validate_configuration().expect("SDK descriptor is valid");
        let m1 = test_m1();
        let m3 = test_m3();
        let challenge = bridge.begin(&m1).expect("M1 produces M2 challenge");
        assert_eq!(challenge.mode, 0);
        let keys = bridge.finish(&m1, &challenge, &m3).expect("M3 authenticates");
        assert!(std::sync::Arc::ptr_eq(
            &challenge.session_context,
            &keys.session_context
        ));

        let m3_bytes = [0u8; 164];
        let ekey = [0u8; 72];
        let eiv = [0u8; 16];
        for stream_id in [1, 2] {
            bridge
                .resolve_stream_keys(
                    &m3_bytes,
                    keys.session_context.as_ref(),
                    Some(&ekey),
                    Some(&eiv),
                    None,
                    false,
                    stream_id,
                )
                .expect("authenticated exchange resolves stream keys");
        }
        assert_eq!(
            adapter.resolve_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both stream IDs must be independently resolved"
        );
    }

    #[test]
    fn bridge_rejects_repeated_m3_and_invalidates_exchange() {
        use super::super::fairplay::FairPlaySapProvider;

        let bridge = test_bridge(MockSdkAdapter::default());
        let m1 = test_m1();
        let m3 = test_m3();
        let challenge = bridge.begin(&m1).expect("M1 accepted");
        let keys = bridge.finish(&m1, &challenge, &m3).expect("first M3 accepted");
        assert!(bridge.finish(&m1, &challenge, &m3).is_err());

        let result = bridge.resolve_stream_keys(
            &[0u8; 164],
            keys.session_context.as_ref(),
            Some(&[0u8; 72]),
            Some(&[0u8; 16]),
            None,
            false,
            1,
        );
        assert!(result.is_err(), "replayed M3 must invalidate SETUP");
    }

    #[test]
    fn bridge_rejects_m3_success_bound_to_another_session() {
        use super::super::fairplay::FairPlaySapProvider;

        let bridge = test_bridge(MockSdkAdapter {
            return_foreign_context: true,
            ..Default::default()
        });
        let m1 = test_m1();
        let m3 = test_m3();
        let challenge = bridge.begin(&m1).expect("M1 accepted");
        assert!(bridge.finish(&m1, &challenge, &m3).is_err());
        assert_eq!(
            challenge.session_context
                .downcast_ref::<super::FairPlaySdkSessionLease>()
                .expect("lease remains attached to original exchange")
                .phase(),
            super::FairPlaySdkSessionPhase::Failed
        );
    }

    #[test]
    fn bridge_rejects_setup_before_m3_and_poisoned_exchange_cannot_authenticate() {
        use super::super::fairplay::FairPlaySapProvider;

        let adapter = std::sync::Arc::new(MockSdkAdapter::default());
        let bridge = super::FairPlaySdkProviderBridge::new(adapter.clone());
        let m1 = test_m1();
        let m3 = test_m3();
        let challenge = bridge.begin(&m1).expect("M1 accepted");

        let setup = bridge.resolve_stream_keys(
            &[0u8; 164],
            challenge.session_context.as_ref(),
            Some(&[0u8; 72]),
            Some(&[0u8; 16]),
            None,
            false,
            1,
        );
        assert!(setup.is_err(), "SETUP must wait for M3 authentication");
        assert!(bridge.finish(&m1, &challenge, &m3).is_err());
        assert_eq!(
            adapter.finish_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a poisoned exchange must not reach the SDK M3 verifier"
        );
        assert_eq!(
            adapter.resolve_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "pre-authentication SETUP must not reach the SDK key resolver"
        );
    }

    #[test]
    fn bridge_rejects_setup_after_m3_authentication_failure() {
        use super::super::fairplay::FairPlaySapProvider;

        let bridge = test_bridge(MockSdkAdapter {
            fail_m3: true,
            ..Default::default()
        });
        let m1 = test_m1();
        let m3 = test_m3();
        let challenge = bridge.begin(&m1).expect("M1 accepted");
        assert!(bridge.finish(&m1, &challenge, &m3).is_err());
        let result = bridge.resolve_stream_keys(
            &[0u8; 164],
            challenge.session_context.as_ref(),
            Some(&[0u8; 72]),
            Some(&[0u8; 16]),
            None,
            false,
            1,
        );
        assert!(result.is_err(), "failed M3 cannot reach SETUP key resolution");
    }


    #[test]
    fn bridge_rejects_setup_without_ekey_before_calling_sdk() {
        use super::super::fairplay::FairPlaySapProvider;
        let adapter = std::sync::Arc::new(MockSdkAdapter::default());
        let bridge = super::FairPlaySdkProviderBridge::new(adapter.clone());
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 accepted");
        bridge.finish(&m1, &challenge, &test_m3()).expect("M3 accepted");
        assert!(bridge.resolve_stream_keys(
            &[0; 164], challenge.session_context.as_ref(), None,
            Some(&[0; 16]), None, false, 7
        ).is_err());
        assert_eq!(adapter.resolve_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(challenge.session_context.downcast_ref::<super::FairPlaySdkSessionLease>().unwrap().phase(),
            super::FairPlaySdkSessionPhase::Failed);
    }

    #[test]
    fn bridge_rejects_setup_without_eiv_before_calling_sdk() {
        use super::super::fairplay::FairPlaySapProvider;
        let adapter = std::sync::Arc::new(MockSdkAdapter::default());
        let bridge = super::FairPlaySdkProviderBridge::new(adapter.clone());
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 accepted");
        bridge.finish(&m1, &challenge, &test_m3()).expect("M3 accepted");
        assert!(bridge.resolve_stream_keys(
            &[0; 164], challenge.session_context.as_ref(), Some(&[0; 72]),
            None, None, false, 8
        ).is_err());
        assert_eq!(adapter.resolve_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(challenge.session_context.downcast_ref::<super::FairPlaySdkSessionLease>().unwrap().phase(),
            super::FairPlaySdkSessionPhase::Failed);
    }

    #[test]
    fn bridge_rejects_mixed_pair_verify_without_secret_before_calling_sdk() {
        use super::super::fairplay::FairPlaySapProvider;
        let adapter = std::sync::Arc::new(MockSdkAdapter {
            mixed_pair_verify: true, ..Default::default()
        });
        let bridge = super::FairPlaySdkProviderBridge::new(adapter.clone());
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 accepted");
        bridge.finish(&m1, &challenge, &test_m3()).expect("M3 accepted");
        assert!(bridge.resolve_stream_keys(
            &[0; 164], challenge.session_context.as_ref(), Some(&[0; 72]),
            Some(&[0; 16]), None, true, 9
        ).is_err());
        assert_eq!(adapter.resolve_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(challenge.session_context.downcast_ref::<super::FairPlaySdkSessionLease>().unwrap().phase(),
            super::FairPlaySdkSessionPhase::Failed);
    }

    #[test]
    fn bridge_accepts_mixed_pair_verify_with_capability_and_secret() {
        use super::super::fairplay::FairPlaySapProvider;
        let adapter = std::sync::Arc::new(MockSdkAdapter {
            mixed_pair_verify: true, ..Default::default()
        });
        let bridge = super::FairPlaySdkProviderBridge::new(adapter.clone());
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 accepted");
        bridge.finish(&m1, &challenge, &test_m3()).expect("M3 accepted");
        bridge.resolve_stream_keys(
            &[0; 164], challenge.session_context.as_ref(), Some(&[0; 72]),
            Some(&[0; 16]), Some(&[0; 32]), true, 10
        ).expect("mixed mode passes required secret to SDK adapter");
        assert_eq!(adapter.resolve_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn bridge_keeps_legacy_pair_verify_valid_without_shared_secret() {
        use super::super::fairplay::FairPlaySapProvider;
        let adapter = std::sync::Arc::new(MockSdkAdapter::default());
        let bridge = super::FairPlaySdkProviderBridge::new(adapter.clone());
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 accepted");
        bridge.finish(&m1, &challenge, &test_m3()).expect("M3 accepted");
        bridge.resolve_stream_keys(
            &[0; 164], challenge.session_context.as_ref(), Some(&[0; 72]),
            Some(&[0; 16]), None, false, 11
        ).expect("legacy mode does not require Pair-Verify secret");
        assert_eq!(adapter.resolve_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }


    #[test]
    fn bridge_keeps_two_phone_setup_material_and_stream_ids_isolated_concurrently() {
        use super::super::fairplay::FairPlaySapProvider;
        use std::sync::Arc;

        let adapter = Arc::new(MockSdkAdapter::default());
        let bridge = Arc::new(super::FairPlaySdkProviderBridge::new(adapter.clone()));
        let m1 = test_m1();
        let m3 = test_m3();

        let phone_12 = bridge.begin(&m1).expect("phone 12 M1");
        let phone_17 = bridge.begin(&m1).expect("phone 17 M1");
        assert!(!Arc::ptr_eq(&phone_12.session_context, &phone_17.session_context));
        let phone_12_keys = bridge.finish(&m1, &phone_12, &m3).expect("phone 12 M3");
        let phone_17_keys = bridge.finish(&m1, &phone_17, &m3).expect("phone 17 M3");

        let ekey_12 = [0x12; 72];
        let eiv_12 = [0x21; 16];
        let secret_12 = [0x31; 32];
        let ekey_17 = [0x17; 72];
        let eiv_17 = [0x71; 16];
        let secret_17 = [0x37; 32];

        let run_setup = |context: Arc<dyn std::any::Any + Send + Sync>,
                         ekey: [u8; 72], eiv: [u8; 16], secret: [u8; 32], stream_id: u64| {
            let bridge = Arc::clone(&bridge);
            std::thread::spawn(move || bridge.resolve_stream_keys(
                &[0x44; 164], context.as_ref(), Some(&ekey), Some(&eiv),
                Some(&secret), true, stream_id
            ).expect("isolated authenticated SETUP"))
        };
        let task_12 = run_setup(Arc::clone(&phone_12_keys.session_context),
            ekey_12, eiv_12, secret_12, 1201);
        let task_17 = run_setup(Arc::clone(&phone_17_keys.session_context),
            ekey_17, eiv_17, secret_17, 1701);
        task_12.join().expect("phone 12 setup thread");
        task_17.join().expect("phone 17 setup thread");

        let records = adapter.resolve_records.lock().expect("record lock");
        assert_eq!(records.len(), 2);
        let phone_12_record = records.iter().find(|record| record.5 == 1201).expect("phone 12 record");
        let phone_17_record = records.iter().find(|record| record.5 == 1701).expect("phone 17 record");
        assert_ne!(phone_12_record.0, phone_17_record.0);
        assert_eq!(phone_12_record.1, [0x12; 72]);
        assert_eq!(phone_12_record.2, [0x21; 16]);
        assert_eq!(phone_12_record.3, Some([0x31; 32]));
        assert!(phone_12_record.4);
        assert_eq!(phone_17_record.1, [0x17; 72]);
        assert_eq!(phone_17_record.2, [0x71; 16]);
        assert_eq!(phone_17_record.3, Some([0x37; 32]));
        assert!(phone_17_record.4);
    }


    #[test]
    fn failed_m3_exchange_releases_vendor_session_after_last_context_drop() {
        use super::super::fairplay::FairPlaySapProvider;
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let dropped = Arc::new(AtomicUsize::new(0));
        let adapter = Arc::new(MockSdkAdapter {
            fail_m3: true, drop_counter: Some(Arc::clone(&dropped)), ..Default::default()
        });
        let bridge = super::FairPlaySdkProviderBridge::new(adapter);
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 creates vendor session");
        assert!(bridge.finish(&m1, &challenge, &test_m3()).is_err());
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        assert_eq!(challenge.session_context.downcast_ref::<super::FairPlaySdkSessionLease>()
            .expect("session lease").phase(), super::FairPlaySdkSessionPhase::Failed);
        drop(challenge);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn setup_resolver_failure_poisoning_releases_vendor_session_on_drop() {
        use super::super::fairplay::FairPlaySapProvider;
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let dropped = Arc::new(AtomicUsize::new(0));
        let adapter = Arc::new(MockSdkAdapter {
            fail_resolve: true, drop_counter: Some(Arc::clone(&dropped)), ..Default::default()
        });
        let bridge = super::FairPlaySdkProviderBridge::new(adapter);
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 creates vendor session");
        let keys = bridge.finish(&m1, &challenge, &test_m3()).expect("M3 authenticates");
        assert!(bridge.resolve_stream_keys(
            &[0; 164], keys.session_context.as_ref(), Some(&[0; 72]),
            Some(&[0; 16]), None, false, 99
        ).is_err());
        assert_eq!(keys.session_context.downcast_ref::<super::FairPlaySdkSessionLease>()
            .expect("session lease").phase(), super::FairPlaySdkSessionPhase::Failed);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        drop(challenge);
        drop(keys);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    fn descriptor() -> super::FairPlaySdkDescriptor {
        use super::{FairPlaySdkAuthorization, FairPlaySdkCapabilities, FairPlaySdkDescriptor};
        FairPlaySdkDescriptor {
            vendor: "Vendor".to_owned(),
            product: "Receiver SDK".to_owned(),
            version: "1.2.3".to_owned(),
            architecture: "x86_64".to_owned(),
            authorization: FairPlaySdkAuthorization::Authorized,
            capabilities: FairPlaySdkCapabilities {
                m1_m2_challenge: true,
                m3_authentication: true,
                ekey_unwrap: true,
                provider_owned_stream_key_resolution: false,
                pair_verify_mixed_mode: false,
            },
        }
    }

    #[test]
    fn rejects_unknown_authorization_even_when_dll_capabilities_exist() {
        let mut descriptor = descriptor();
        descriptor.authorization = super::FairPlaySdkAuthorization::Unknown;
        assert_eq!(
            descriptor.validate_for_secure_mirroring(),
            Err(super::FairPlaySdkDescriptorError::AuthorizationUnknown)
        );
    }

    #[test]
    fn requires_m3_authentication_and_a_complete_stream_key_path() {
        let mut descriptor = descriptor();
        descriptor.capabilities.m3_authentication = false;
        assert_eq!(
            descriptor.validate_for_secure_mirroring(),
            Err(super::FairPlaySdkDescriptorError::MissingM3Authentication)
        );

        descriptor.capabilities.m3_authentication = true;
        descriptor.capabilities.ekey_unwrap = false;
        assert_eq!(
            descriptor.validate_for_secure_mirroring(),
            Err(super::FairPlaySdkDescriptorError::MissingStreamKeyCapability)
        );
    }

    #[test]
    fn accepts_legacy_mode_without_mixed_pair_verify_capability() {
        let descriptor = descriptor();
        assert_eq!(descriptor.validate_for_mode(false), Ok(()));
    }

    #[test]
    fn rejects_mixed_pair_verify_when_sdk_does_not_advertise_it() {
        let descriptor = descriptor();
        assert_eq!(
            descriptor.validate_for_mode(true),
            Err(super::FairPlaySdkDescriptorError::MissingMixedPairVerifyCapability)
        );
    }

    #[test]
    fn accepts_mixed_pair_verify_only_with_explicit_capability() {
        let mut descriptor = descriptor();
        descriptor.capabilities.pair_verify_mixed_mode = true;
        assert_eq!(descriptor.validate_for_mode(true), Ok(()));
    }

    #[test]
    fn descriptor_authorization_rejection_maps_to_authentication_failure() {
        assert!(matches!(
            super::map_descriptor_error(super::FairPlaySdkDescriptorError::AuthorizationRejected),
            super::super::fairplay::FairPlayProviderError::AuthenticationFailed
        ));
    }

    #[test]
    fn missing_mixed_mode_maps_to_unsupported_mode() {
        assert!(matches!(
            super::map_descriptor_error(
                super::FairPlaySdkDescriptorError::MissingMixedPairVerifyCapability
            ),
            super::super::fairplay::FairPlayProviderError::UnsupportedMode(1)
        ));
    }

    #[test]
    fn accepts_provider_owned_stream_key_resolution() {
        let mut descriptor = descriptor();
        descriptor.capabilities.ekey_unwrap = false;
        descriptor.capabilities.provider_owned_stream_key_resolution = true;
        assert_eq!(descriptor.validate_for_secure_mirroring(), Ok(()));
    }
}

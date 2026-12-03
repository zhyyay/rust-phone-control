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
            Self::MissingExport(name) => {
                write!(f, "FairPlay SDK is missing required export: {name}")
            }
        }
    }
}

impl std::error::Error for FairPlaySdkLoadError {}

/// Owns a loaded vendor DLL after checking the exact exports requested by
/// the vendor-specific adapter. No function pointer escapes this type.
pub struct FairPlaySdkLibrary {
    library: std::sync::Arc<Library>,
    path: PathBuf,
    verified_exports: Vec<String>,
}

/// Cloneable lifetime guard for a loaded SDK module.
///
/// Session cleanup closures should capture this guard whenever they may call
/// native code during teardown. The DLL is unloaded only after the final guard
/// and the main library owner have both been dropped.
#[derive(Clone)]
pub struct FairPlaySdkModuleGuard {
    _library: std::sync::Arc<Library>,
}

impl FairPlaySdkModuleGuard {
    fn refers_to_same_module(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self._library, &other._library)
    }
}

impl fmt::Debug for FairPlaySdkModuleGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FairPlaySdkModuleGuard")
            .finish_non_exhaustive()
    }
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
                return Err(FairPlaySdkLoadError::InvalidExportName(
                    (*export).to_owned(),
                ));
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
            library: std::sync::Arc::new(library),
            path: path.to_path_buf(),
            verified_exports: required_exports
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        })
    }

    /// Retain the loaded DLL beyond this loader object's lifetime.
    ///
    /// Capture the returned guard in every session cleanup closure that may
    /// invoke a function from the SDK module.
    pub fn module_guard(&self) -> FairPlaySdkModuleGuard {
        FairPlaySdkModuleGuard {
            _library: self.library.clone(),
        }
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

    /// Resolve a vendor-documented symbol with its exact Rust FFI type.
    ///
    /// # Safety
    ///
    /// The caller must supply the exact ABI, parameter types, return type,
    /// calling convention, and ownership contract documented by the SDK
    /// vendor. A mismatched type is undefined behavior when called. The
    /// returned `Symbol` borrows this library, so safe Rust cannot keep it
    /// alive beyond the DLL owner. Never transmute an untyped address or guess
    /// a FairPlay-private signature.
    ///
    /// This is a low-level binding primitive only; callers should wrap every
    /// vendor call in a narrow adapter that validates inputs/outputs and
    /// prevents unwinding across the FFI boundary.
    pub unsafe fn symbol<T>(
        &self,
        name: &str,
    ) -> Result<libloading::Symbol<'_, T>, FairPlaySdkLoadError>
    where
        T: Copy,
    {
        if name.is_empty() {
            return Err(FairPlaySdkLoadError::EmptyExportName);
        }
        if name.as_bytes().contains(&0) {
            return Err(FairPlaySdkLoadError::InvalidExportName(name.to_owned()));
        }
        if !self.has_export(name) {
            return Err(FairPlaySdkLoadError::MissingExport(name.to_owned()));
        }

        let mut nul_terminated = name.as_bytes().to_vec();
        nul_terminated.push(0);

        // SAFETY: the method is unsafe because T's ABI must be supplied by
        // the caller from vendor documentation. The returned Symbol keeps
        // the borrow of self, and therefore the DLL, alive.
        unsafe {
            self.library
                .get::<T>(&nul_terminated)
                .map_err(|_| FairPlaySdkLoadError::MissingExport(name.to_owned()))
        }
    }

    /// Dropping this value unloads the DLL after all adapter-owned calls stop.
    pub fn is_loaded(&self) -> bool {
        let _ = &self.library;
        true
    }
}

/// Errors detected while validating data returned by a native SDK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairPlaySdkBoundaryError {
    OutputTooShort { reported: usize, minimum: usize },
    OutputTooLong { reported: usize, maximum: usize },
    OutputExceedsCapacity { reported: usize, capacity: usize },
}

impl fmt::Display for FairPlaySdkBoundaryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutputTooShort { reported, minimum } => write!(
                formatter,
                "FairPlay SDK output is too short: {reported} bytes, minimum {minimum}"
            ),
            Self::OutputTooLong { reported, maximum } => write!(
                formatter,
                "FairPlay SDK output is too long: {reported} bytes, maximum {maximum}"
            ),
            Self::OutputExceedsCapacity { reported, capacity } => write!(
                formatter,
                "FairPlay SDK reported {reported} output bytes for a {capacity}-byte buffer"
            ),
        }
    }
}

impl std::error::Error for FairPlaySdkBoundaryError {}

/// Validate a vendor-reported output length before reading or copying bytes.
///
/// The caller must obtain `reported_len` from the vendor's documented output
/// parameter and pass the actual initialized slice, not merely its allocation
/// capacity. No SDK-specific length or protocol constant is assumed here.
pub fn validate_sdk_output<'a>(
    initialized_output: &'a [u8],
    reported_len: usize,
    minimum: usize,
    maximum: usize,
) -> Result<&'a [u8], FairPlaySdkBoundaryError> {
    if reported_len > initialized_output.len() {
        return Err(FairPlaySdkBoundaryError::OutputExceedsCapacity {
            reported: reported_len,
            capacity: initialized_output.len(),
        });
    }
    if reported_len < minimum {
        return Err(FairPlaySdkBoundaryError::OutputTooShort {
            reported: reported_len,
            minimum,
        });
    }
    if reported_len > maximum {
        return Err(FairPlaySdkBoundaryError::OutputTooLong {
            reported: reported_len,
            maximum,
        });
    }
    Ok(&initialized_output[..reported_len])
}

/// Owns an initialized native-output buffer until its reported length is
/// validated. The buffer is zeroized when dropped, including on validation
/// failure, so temporary SDK output is not left in an ordinary Vec allocation.
pub struct FairPlaySdkOutputBuffer {
    bytes: zeroize::Zeroizing<Vec<u8>>,
}

impl FairPlaySdkOutputBuffer {
    /// Wrap a fully initialized buffer supplied to the vendor SDK.
    pub fn new(initialized_bytes: Vec<u8>) -> Self {
        Self {
            bytes: zeroize::Zeroizing::new(initialized_bytes),
        }
    }

    /// Mutable initialized storage to pass to a documented SDK output API.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.bytes.as_mut_slice()
    }

    /// Validate the vendor-reported length and return only the valid bytes.
    ///
    /// The returned value remains zeroizing and owns its bytes. The original
    /// buffer is consumed, preventing accidental reuse with a stale length.
    pub fn finish(
        mut self,
        reported_len: usize,
        minimum: usize,
        maximum: usize,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, FairPlaySdkBoundaryError> {
        validate_sdk_output(&self.bytes, reported_len, minimum, maximum)?;
        self.bytes.truncate(reported_len);
        Ok(self.bytes)
    }
}

impl fmt::Debug for FairPlaySdkOutputBuffer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FairPlaySdkOutputBuffer")
            .field("capacity", &self.bytes.len())
            .field("contents", &"[REDACTED]")
            .finish()
    }
}

/// Map a vendor status using constants and semantics from its official ABI.
///
/// The success value and error mapper are supplied by the vendor-specific
/// adapter. This helper intentionally assigns no numeric meaning to any
/// status code.
pub fn map_sdk_status<S: Copy + PartialEq>(
    status: S,
    success_status: S,
    map_vendor_error: impl FnOnce(S) -> crate::airplay::fairplay::FairPlayProviderError,
) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
    if status == success_status {
        Ok(())
    } else {
        Err(map_vendor_error(status))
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
            Self::MissingIdentity(field) => {
                write!(f, "FairPlay SDK identity field is missing: {field}")
            }
            Self::AuthorizationUnknown => {
                write!(f, "FairPlay SDK authorization has not been verified")
            }
            Self::AuthorizationRejected => write!(f, "FairPlay SDK authorization was rejected"),
            Self::MissingM1M2Capability => {
                write!(f, "FairPlay SDK does not provide M1/M2 challenge support")
            }
            Self::MissingM3Authentication => {
                write!(f, "FairPlay SDK does not provide M3 authentication")
            }
            Self::MissingStreamKeyCapability => write!(
                f,
                "FairPlay SDK does not provide a complete stream-key path"
            ),
            Self::MissingMixedPairVerifyCapability => {
                write!(f, "FairPlay SDK does not support mixed Pair-Verify mode")
            }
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
            FairPlaySdkAuthorization::Unknown => {
                return Err(FairPlaySdkDescriptorError::AuthorizationUnknown);
            }
            FairPlaySdkAuthorization::Rejected => {
                return Err(FairPlaySdkDescriptorError::AuthorizationRejected);
            }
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

/// A single native-resource release task. Rejected tasks are returned intact.
pub type FairPlaySdkReleaseTask = Box<dyn FnOnce() + Send + 'static>;

/// Dispatches native SDK destruction to a vendor-required execution context.
///
/// The executor takes the task from the slot only after it has irrevocably
/// accepted responsibility for executing it exactly once. On rejection it
/// must leave the task in the slot. It must never take a task and then reject
/// it. Implementations should not panic; a panic before acceptance is caught
/// and the still-owned task is run inline by the caller.
pub trait FairPlaySdkReleaseExecutor: Send + Sync + 'static {
    fn dispatch(&self, task: &mut Option<FairPlaySdkReleaseTask>) -> Result<(), ()>;
}

/// Default executor: perform destruction on the dropping thread.
#[derive(Debug, Default)]
pub struct FairPlaySdkInlineReleaseExecutor;
impl FairPlaySdkReleaseExecutor for FairPlaySdkInlineReleaseExecutor {
    fn dispatch(&self, task: &mut Option<FairPlaySdkReleaseTask>) -> Result<(), ()> {
        if let Some(task) = task.take() {
            task();
        }
        Ok(())
    }
}

/// RAII wrapper for one opaque resource allocated by a vendor SDK.
/// The release callback must use the vendor-documented destructor and allocator.
/// Configure a non-inline executor only when authorized SDK documentation
/// explicitly specifies a required execution context.
struct FairPlaySdkReleaseObservation {
    panicked: std::sync::atomic::AtomicBool,
    completed: std::sync::atomic::AtomicBool,
}

pub struct FairPlaySdkOwnedResource<T: Send + Sync + 'static> {
    resource: Option<T>,
    release: Option<Box<dyn FnOnce(T) + Send + Sync + 'static>>,
    executor: std::sync::Arc<dyn FairPlaySdkReleaseExecutor>,
    release_observation: Option<std::sync::Arc<FairPlaySdkReleaseObservation>>,
    release_audit: Option<std::sync::Arc<dyn Fn(bool) + Send + Sync>>,
    diagnostic_label: String,
}
impl<T: Send + Sync + 'static> FairPlaySdkOwnedResource<T> {
    /// Construct a resource released inline on the dropping thread.
    pub fn new(resource: T, release: impl FnOnce(T) + Send + Sync + 'static) -> Self {
        Self::with_label(resource, "unspecified", release)
    }
    /// Construct a resource with a short, non-sensitive diagnostic label.
    pub fn with_label(
        resource: T,
        diagnostic_label: impl AsRef<str>,
        release: impl FnOnce(T) + Send + Sync + 'static,
    ) -> Self {
        Self::with_label_and_executor(
            resource,
            diagnostic_label,
            release,
            std::sync::Arc::new(FairPlaySdkInlineReleaseExecutor),
        )
    }
    /// Construct a resource with a vendor-documented executor and diagnostic label.
    pub fn with_label_and_executor(
        resource: T,
        diagnostic_label: impl AsRef<str>,
        release: impl FnOnce(T) + Send + Sync + 'static,
        executor: std::sync::Arc<dyn FairPlaySdkReleaseExecutor>,
    ) -> Self {
        let mut label = diagnostic_label
            .as_ref()
            .chars()
            .take(64)
            .collect::<String>();
        if label.trim().is_empty() {
            label = "unspecified".to_owned();
        }
        Self {
            resource: Some(resource),
            release: Some(Box::new(release)),
            executor,
            release_observation: None,
            release_audit: None,
            diagnostic_label: label,
        }
    }
    /// Construct a resource with an executor selected from vendor documentation.
    pub fn with_executor(
        resource: T,
        release: impl FnOnce(T) + Send + Sync + 'static,
        executor: std::sync::Arc<dyn FairPlaySdkReleaseExecutor>,
    ) -> Self {
        Self::with_label_and_executor(resource, "unspecified", release, executor)
    }
    fn diagnostic_label(&self) -> &str {
        &self.diagnostic_label
    }

    fn observe_release_audit(&mut self, audit: std::sync::Arc<dyn Fn(bool) + Send + Sync>) {
        self.release_audit = Some(audit);
    }
    fn observe_release(&mut self, observation: std::sync::Arc<FairPlaySdkReleaseObservation>) {
        self.release_observation = Some(observation);
    }

    /// Borrow the opaque resource without transferring ownership.
    pub fn get(&self) -> &T {
        self.resource
            .as_ref()
            .expect("owned SDK resource is present until drop")
    }
}
impl<T: Send + Sync + 'static> Drop for FairPlaySdkOwnedResource<T> {
    fn drop(&mut self) {
        if let (Some(resource), Some(release)) = (self.resource.take(), self.release.take()) {
            let release_observation = self.release_observation.take();
            let release_audit = self.release_audit.take();
            let mut task = Some(Box::new(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| release(resource)));
                let panicked = result.is_err();
                if let Some(observation) = release_observation {
                    if panicked {
                        observation
                            .panicked
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    observation
                        .completed
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                if let Some(audit) = release_audit {
                    let _ =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| audit(panicked)));
                }
            }) as FairPlaySdkReleaseTask);
            // If dispatch rejects or panics before taking ownership, retain the
            // task here and execute it inline rather than dropping its destructor.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = self.executor.dispatch(&mut task);
            }));
            if let Some(task) = task.take() {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
            }
        }
    }
}
impl<T: Send + Sync + 'static> fmt::Debug for FairPlaySdkOwnedResource<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FairPlaySdkOwnedResource")
            .field("resource", &"[OPAQUE]")
            .field("release", &self.release.is_some())
            .field("diagnostic_label", &self.diagnostic_label)
            .finish()
    }
}
/// Shared SDK initialization owner. Vendor callbacks must not re-enter this runtime.
#[derive(Clone)]
pub struct FairPlaySdkRuntime {
    inner: std::sync::Arc<FairPlaySdkRuntimeInner>,
}
struct FairPlaySdkRuntimeInner {
    state: std::sync::Mutex<FairPlaySdkRuntimeState>,
    initialize: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
    shutdown: Box<dyn Fn() + Send + Sync>,
    // Lifecycle callbacks may be function pointers into the vendor DLL.
    // Keep that module loaded until the final runtime owner/lease is dropped.
    module_guard: std::sync::Mutex<Option<FairPlaySdkModuleGuard>>,
}
#[derive(Default)]
struct FairPlaySdkRuntimeState {
    active_leases: usize,
    initialized: bool,
}

impl FairPlaySdkRuntime {
    pub fn new(
        initialize: impl Fn() -> Result<(), String> + Send + Sync + 'static,
        shutdown: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: std::sync::Arc::new(FairPlaySdkRuntimeInner {
                state: std::sync::Mutex::new(FairPlaySdkRuntimeState::default()),
                initialize: Box::new(initialize),
                shutdown: Box::new(shutdown),
                module_guard: std::sync::Mutex::new(None),
            }),
        }
    }

    /// Keep the module containing lifecycle callbacks loaded for this runtime.
    /// Reattaching the same module is harmless; mixing SDK modules is rejected.
    pub fn retain_module(&self, guard: FairPlaySdkModuleGuard) -> Result<(), String> {
        let mut slot = self
            .inner
            .module_guard
            .lock()
            .map_err(|_| "FairPlay SDK runtime module lock was poisoned".to_owned())?;
        match slot.as_ref() {
            Some(existing) if existing.refers_to_same_module(&guard) => Ok(()),
            Some(_) => {
                Err("FairPlay SDK runtime is already bound to a different module".to_owned())
            }
            None => {
                *slot = Some(guard);
                Ok(())
            }
        }
    }

    /// Initialize once on demand. Lifecycle callbacks are serialized and must not re-enter acquire().
    pub fn acquire(&self) -> Result<FairPlaySdkRuntimeLease, String> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| "FairPlay SDK runtime state lock was poisoned".to_owned())?;
        if !state.initialized {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.inner.initialize)()
            }))
            .map_err(|_| "FairPlay SDK initialization callback panicked".to_owned())?;
            result?;
            state.initialized = true;
        }
        state.active_leases = state
            .active_leases
            .checked_add(1)
            .ok_or_else(|| "FairPlay SDK runtime lease count overflowed".to_owned())?;
        Ok(FairPlaySdkRuntimeLease {
            inner: Some(self.inner.clone()),
        })
    }
    pub fn active_leases(&self) -> Result<usize, String> {
        self.inner
            .state
            .lock()
            .map(|s| s.active_leases)
            .map_err(|_| "FairPlay SDK runtime state lock was poisoned".to_owned())
    }
}
pub struct FairPlaySdkRuntimeLease {
    inner: Option<std::sync::Arc<FairPlaySdkRuntimeInner>>,
}
impl Drop for FairPlaySdkRuntimeLease {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        let Ok(mut state) = inner.state.lock() else {
            return;
        };
        if state.active_leases == 0 {
            return;
        }
        state.active_leases -= 1;
        if state.active_leases == 0 && state.initialized {
            state.initialized = false;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (inner.shutdown)()));
        }
    }
}
impl fmt::Debug for FairPlaySdkRuntimeLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FairPlaySdkRuntimeLease")
            .finish_non_exhaustive()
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
struct FairPlaySdkSessionResourceEntry {
    diagnostic_label: String,
    release_order: i32,
    registration_order: u64,
    resource: Box<dyn std::any::Any + Send + Sync>,
    release_observation: std::sync::Arc<FairPlaySdkReleaseObservation>,
}

/// Immutable summary recorded after a session has completed teardown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FairPlaySdkSessionCloseStats {
    pub cleanup_panicked: bool,
    pub resources_registered: usize,
    pub resources_released: usize,
    pub resources_panicked: usize,
    /// Resources handed to an asynchronous executor whose callback has not completed yet.
    pub resources_pending: usize,
    /// Resource counts grouped by caller-supplied, non-sensitive labels.
    pub resources_by_label: Vec<FairPlaySdkResourceLabelCount>,
    pub elapsed_micros: u128,
}

/// Lifecycle event emitted by an optional per-session diagnostic sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairPlaySdkSessionAuditEvent {
    SessionCreated,
    SessionPhaseChanged {
        phase: FairPlaySdkSessionPhase,
    },
    StreamKeyResolutionStarted,
    StreamKeyResolutionFinished {
        failure: Option<crate::airplay::fairplay::FairPlayProviderFailureClass>,
    },
    ResourceRegistered {
        label: String,
        retained_count: usize,
    },
    ResourceReleased {
        label: String,
        panicked: bool,
    },
    SessionClosed {
        resources_registered: usize,
        resources_released: usize,
        resources_panicked: usize,
        resources_pending: usize,
    },
}

/// Receives non-sensitive session lifecycle events. Implementations must not
/// re-enter the session while a callback is being processed.
pub trait FairPlaySdkSessionAuditSink: Send + Sync + 'static {
    fn record(&self, event: FairPlaySdkSessionAuditEvent);
}

/// Routes session lifecycle audit events to the application's structured
/// `tracing` subscriber. No opaque handles or cryptographic material are logged.
#[derive(Debug, Default, Clone, Copy)]
pub struct TracingFairPlaySdkSessionAuditSink;

impl FairPlaySdkSessionAuditSink for TracingFairPlaySdkSessionAuditSink {
    fn record(&self, event: FairPlaySdkSessionAuditEvent) {
        match event {
            FairPlaySdkSessionAuditEvent::SessionCreated => {
                tracing::info!(target: "airplay::fairplay_sdk", "FairPlay SDK session created");
            }
            FairPlaySdkSessionAuditEvent::SessionPhaseChanged { phase } => match phase {
                FairPlaySdkSessionPhase::ChallengeIssued => {
                    tracing::debug!(target: "airplay::fairplay_sdk", phase = "challenge_issued", "FairPlay SDK session phase changed");
                }
                FairPlaySdkSessionPhase::Authenticating => {
                    tracing::info!(target: "airplay::fairplay_sdk", phase = "authenticating", "FairPlay SDK session phase changed");
                }
                FairPlaySdkSessionPhase::Authenticated => {
                    tracing::info!(target: "airplay::fairplay_sdk", phase = "authenticated", "FairPlay SDK session phase changed");
                }
                FairPlaySdkSessionPhase::Failed => {
                    tracing::warn!(target: "airplay::fairplay_sdk", phase = "failed", "FairPlay SDK session phase changed");
                }
            },
            FairPlaySdkSessionAuditEvent::StreamKeyResolutionStarted => {
                tracing::info!(target: "airplay::fairplay_sdk", "FairPlay stream-key resolution started");
            }
            FairPlaySdkSessionAuditEvent::StreamKeyResolutionFinished { failure: None } => {
                tracing::info!(target: "airplay::fairplay_sdk", "FairPlay stream-key resolution succeeded");
            }
            FairPlaySdkSessionAuditEvent::StreamKeyResolutionFinished {
                failure: Some(class),
            } => {
                tracing::warn!(
                    target: "airplay::fairplay_sdk",
                    failure_class = ?class,
                    "FairPlay stream-key resolution failed"
                );
            }
            FairPlaySdkSessionAuditEvent::ResourceRegistered {
                label,
                retained_count,
            } => {
                tracing::debug!(
                    target: "airplay::fairplay_sdk",
                    resource_label = %label,
                    retained_count,
                    "FairPlay SDK session resource registered"
                );
            }
            FairPlaySdkSessionAuditEvent::ResourceReleased {
                label,
                panicked: true,
            } => {
                tracing::warn!(
                    target: "airplay::fairplay_sdk",
                    resource_label = %label,
                    "FairPlay SDK session resource release panicked"
                );
            }
            FairPlaySdkSessionAuditEvent::ResourceReleased {
                label,
                panicked: false,
            } => {
                tracing::debug!(
                    target: "airplay::fairplay_sdk",
                    resource_label = %label,
                    "FairPlay SDK session resource released"
                );
            }
            FairPlaySdkSessionAuditEvent::SessionClosed {
                resources_registered,
                resources_released,
                resources_panicked,
                resources_pending,
            } => {
                if resources_panicked > 0 || resources_pending > 0 {
                    tracing::warn!(
                        target: "airplay::fairplay_sdk",
                        resources_registered,
                        resources_released,
                        resources_panicked,
                        resources_pending,
                        "FairPlay SDK session closed with incomplete resource teardown"
                    );
                } else {
                    tracing::info!(
                        target: "airplay::fairplay_sdk",
                        resources_registered,
                        resources_released,
                        "FairPlay SDK session closed"
                    );
                }
            }
        }
    }
}

/// Count of session resources associated with one diagnostic label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FairPlaySdkResourceLabelCount {
    pub label: String,
    pub count: usize,
}

struct FairPlaySdkSessionResources {
    closed: bool,
    next_registration_order: u64,
    resources: Vec<FairPlaySdkSessionResourceEntry>,
}

pub struct FairPlaySdkSessionLease {
    // Keep vendor state and the SDK module alive until after cleanup has run.
    state: Box<dyn std::any::Any + Send + Sync>,
    phase: std::sync::atomic::AtomicU8,
    cleanup: std::sync::Mutex<Option<Box<dyn FnOnce() + Send + 'static>>>,
    // Serializes concurrent close callers across cleanup and resource draining.
    close_lock: std::sync::Mutex<()>,
    // Resource registry is closed atomically with respect to new registrations.
    resources: std::sync::Mutex<FairPlaySdkSessionResources>,
    close_stats: std::sync::Mutex<Option<FairPlaySdkSessionCloseStats>>,
    audit_sink: Option<std::sync::Arc<dyn FairPlaySdkSessionAuditSink>>,
    // Runtime shutdown may call into the SDK, so release this lease before the module guard.
    runtime_lease: std::sync::Mutex<Option<FairPlaySdkRuntimeLease>>,
    module_guard: std::sync::Mutex<Option<FairPlaySdkModuleGuard>>,
}

impl FairPlaySdkSessionLease {
    const CHALLENGE_ISSUED: u8 = 0;
    const AUTHENTICATING: u8 = 1;
    const AUTHENTICATED: u8 = 2;
    const FAILED: u8 = 3;

    /// Create a lease after the adapter has successfully created the M2 challenge.
    pub fn new<T: std::any::Any + Send + Sync>(state: T) -> std::sync::Arc<Self> {
        Self::with_cleanup(state, || {})
    }

    /// Create a session lease with an exactly-once native cleanup callback.
    ///
    /// The callback must use the vendor's documented destruction API. If it
    /// needs code from the loaded DLL, it must retain an owning DLL/module
    /// handle itself so that the module outlives this callback.
    pub fn with_cleanup<T: std::any::Any + Send + Sync>(
        state: T,
        cleanup: impl FnOnce() + Send + 'static,
    ) -> std::sync::Arc<Self> {
        Self::with_cleanup_and_audit(
            state,
            cleanup,
            Some(std::sync::Arc::new(TracingFairPlaySdkSessionAuditSink)),
        )
    }

    /// Create a session with an optional structured audit sink.
    pub fn with_cleanup_and_audit<T: std::any::Any + Send + Sync>(
        state: T,
        cleanup: impl FnOnce() + Send + 'static,
        audit_sink: Option<std::sync::Arc<dyn FairPlaySdkSessionAuditSink>>,
    ) -> std::sync::Arc<Self> {
        let session = std::sync::Arc::new(Self {
            state: Box::new(state),
            phase: std::sync::atomic::AtomicU8::new(Self::CHALLENGE_ISSUED),
            cleanup: std::sync::Mutex::new(Some(Box::new(cleanup))),
            close_lock: std::sync::Mutex::new(()),
            resources: std::sync::Mutex::new(FairPlaySdkSessionResources {
                closed: false,
                next_registration_order: 0,
                resources: Vec::new(),
            }),
            close_stats: std::sync::Mutex::new(None),
            audit_sink: audit_sink.clone(),
            runtime_lease: std::sync::Mutex::new(None),
            module_guard: std::sync::Mutex::new(None),
        });
        if let Some(sink) = audit_sink {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sink.record(FairPlaySdkSessionAuditEvent::SessionCreated);
            }));
        }
        session
    }

    /// Run native cleanup now. Repeated calls and the eventual Drop are no-ops.
    pub fn close(&self) {
        let started = std::time::Instant::now();
        // Keep concurrent close callers serialized until cleanup has completed
        // and all registered resources have been drained.
        let _close_guard = self
            .close_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        {
            let mut registry = self
                .resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if registry.closed {
                return;
            }
            registry.closed = true;
        }
        let cleanup_panicked = self
            .cleanup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .map(|cleanup| std::panic::catch_unwind(std::panic::AssertUnwindSafe(cleanup)).is_err())
            .unwrap_or(false);
        let mut resources = {
            let mut registry = self
                .resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut registry.resources)
        };
        resources.sort_by(|left, right| {
            left.release_order
                .cmp(&right.release_order)
                .then_with(|| right.registration_order.cmp(&left.registration_order))
        });
        let resources_registered = resources.len();
        let mut resources_released = 0;
        let mut resources_panicked = 0;
        let mut resources_pending = 0;
        let mut resources_by_label = std::collections::BTreeMap::<String, usize>::new();
        for entry in resources {
            *resources_by_label
                .entry(entry.diagnostic_label.clone())
                .or_default() += 1;
            let outer_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(entry.resource);
            }))
            .is_err();
            let completed = entry
                .release_observation
                .completed
                .load(std::sync::atomic::Ordering::Acquire);
            if outer_panic
                || (completed
                    && entry
                        .release_observation
                        .panicked
                        .load(std::sync::atomic::Ordering::Acquire))
            {
                resources_panicked += 1;
            } else if completed {
                resources_released += 1;
            } else {
                resources_pending += 1;
            }
        }
        let stats = FairPlaySdkSessionCloseStats {
            cleanup_panicked,
            resources_registered,
            resources_released,
            resources_panicked,
            resources_pending,
            resources_by_label: resources_by_label
                .into_iter()
                .map(|(label, count)| FairPlaySdkResourceLabelCount { label, count })
                .collect(),
            elapsed_micros: started.elapsed().as_micros(),
        };
        *self
            .close_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stats.clone());
        if let Some(sink) = &self.audit_sink {
            let event = FairPlaySdkSessionAuditEvent::SessionClosed {
                resources_registered: stats.resources_registered,
                resources_released: stats.resources_released,
                resources_panicked: stats.resources_panicked,
                resources_pending: stats.resources_pending,
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink.record(event)));
        }
    }

    /// Return teardown statistics once close has completed.
    pub fn close_stats(&self) -> Option<FairPlaySdkSessionCloseStats> {
        self.close_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Register an owned native resource with this session. It is released
    /// during close, after the session cleanup callback and before runtime
    /// shutdown. Registration after close is rejected and drops the resource
    /// immediately on the caller's thread.
    pub fn retain_resource<T: Send + Sync + 'static>(
        &self,
        resource: FairPlaySdkOwnedResource<T>,
    ) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        self.retain_resource_with_order(resource, 0)
    }

    /// Register a resource with an explicit vendor-documented release order.
    /// Lower values are released first; resources with equal order are released
    /// in reverse registration order. The numeric order must come from the
    /// vendor's documented dependency requirements, not guesswork.
    pub fn retain_resource_with_order<T: Send + Sync + 'static>(
        &self,
        resource: FairPlaySdkOwnedResource<T>,
        release_order: i32,
    ) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        let mut registry = self.resources.lock().map_err(|_| {
            crate::airplay::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK session resource registry lock was poisoned".to_owned(),
            )
        })?;
        if registry.closed {
            return Err(crate::airplay::fairplay::FairPlayProviderError::Internal(
                "cannot register a resource with a closed FairPlay SDK session".to_owned(),
            ));
        }
        let registration_order = registry.next_registration_order;
        registry.next_registration_order = registry
            .next_registration_order
            .checked_add(1)
            .ok_or_else(|| {
                crate::airplay::fairplay::FairPlayProviderError::Internal(
                    "FairPlay SDK session resource registration counter exhausted".to_owned(),
                )
            })?;
        let release_observation = std::sync::Arc::new(FairPlaySdkReleaseObservation {
            panicked: std::sync::atomic::AtomicBool::new(false),
            completed: std::sync::atomic::AtomicBool::new(false),
        });
        let mut resource = resource;
        resource.observe_release(release_observation.clone());
        if let Some(sink) = self.audit_sink.clone() {
            let label = resource.diagnostic_label().to_owned();
            resource.observe_release_audit(std::sync::Arc::new(move |panicked| {
                sink.record(FairPlaySdkSessionAuditEvent::ResourceReleased {
                    label: label.clone(),
                    panicked,
                });
            }));
        }
        let diagnostic_label = resource.diagnostic_label().to_owned();
        registry.resources.push(FairPlaySdkSessionResourceEntry {
            diagnostic_label: diagnostic_label.clone(),
            release_order,
            registration_order,
            resource: Box::new(resource),
            release_observation,
        });
        let retained_count = registry.resources.len();
        drop(registry);
        if let Some(sink) = &self.audit_sink {
            let event = FairPlaySdkSessionAuditEvent::ResourceRegistered {
                label: diagnostic_label,
                retained_count,
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink.record(event)));
        }
        Ok(())
    }

    /// Number of currently registered resources, intended for diagnostics/tests.
    pub fn retained_resource_count(&self) -> usize {
        self.resources
            .lock()
            .map(|registry| registry.resources.len())
            .unwrap_or(0)
    }

    /// Snapshot currently retained resource counts by non-sensitive label.
    pub fn retained_resource_counts_by_label(&self) -> Vec<FairPlaySdkResourceLabelCount> {
        let Ok(registry) = self.resources.lock() else {
            return Vec::new();
        };
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        for entry in &registry.resources {
            *counts.entry(entry.diagnostic_label.clone()).or_default() += 1;
        }
        counts
            .into_iter()
            .map(|(label, count)| FairPlaySdkResourceLabelCount { label, count })
            .collect()
    }

    /// Attach the DLL lifetime guard before exposing this lease to RTSP.
    ///
    /// The guard remains alive while `Drop` invokes the vendor cleanup
    /// callback, and is released only after that callback has returned.
    pub fn retain_module(
        &self,
        guard: FairPlaySdkModuleGuard,
    ) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        let mut slot = self.module_guard.lock().map_err(|_| {
            crate::airplay::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK module guard lock was poisoned".to_owned(),
            )
        })?;
        if slot.is_some() {
            return Err(crate::airplay::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK session already owns a module guard".to_owned(),
            ));
        }
        *slot = Some(guard);
        Ok(())
    }

    /// Retain the initialized SDK until this session's native cleanup completes.
    pub fn retain_runtime(
        &self,
        lease: FairPlaySdkRuntimeLease,
    ) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        let mut slot = self.runtime_lease.lock().map_err(|_| {
            crate::airplay::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK runtime lease lock was poisoned".to_owned(),
            )
        })?;
        if slot.is_some() {
            return Err(crate::airplay::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK session already owns a runtime lease".to_owned(),
            ));
        }
        *slot = Some(lease);
        Ok(())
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

    fn begin_authentication(&self) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        self.phase
            .compare_exchange(
                Self::CHALLENGE_ISSUED,
                Self::AUTHENTICATING,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .map(|_| {
                self.record_phase(FairPlaySdkSessionPhase::Authenticating);
            })
            .map_err(|_| crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed)
    }

    fn mark_authenticated(&self) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        self.phase
            .compare_exchange(
                Self::AUTHENTICATING,
                Self::AUTHENTICATED,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .map(|_| {
                self.record_phase(FairPlaySdkSessionPhase::Authenticated);
            })
            .map_err(|_| crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed)
    }

    fn mark_failed(&self) {
        let previous = self
            .phase
            .swap(Self::FAILED, std::sync::atomic::Ordering::AcqRel);
        if previous != Self::FAILED {
            self.record_phase(FairPlaySdkSessionPhase::Failed);
        }
    }

    fn record_phase(&self, phase: FairPlaySdkSessionPhase) {
        if let Some(sink) = &self.audit_sink {
            let event = FairPlaySdkSessionAuditEvent::SessionPhaseChanged { phase };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sink.record(event);
            }));
        }
    }

    fn record_stream_key_resolution_started(&self) {
        if let Some(sink) = &self.audit_sink {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sink.record(FairPlaySdkSessionAuditEvent::StreamKeyResolutionStarted);
            }));
        }
    }

    fn record_stream_key_resolution_finished(
        &self,
        failure: Option<crate::airplay::fairplay::FairPlayProviderFailureClass>,
    ) {
        if let Some(sink) = &self.audit_sink {
            let event = FairPlaySdkSessionAuditEvent::StreamKeyResolutionFinished { failure };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sink.record(event);
            }));
        }
    }

    fn require_authenticated(&self) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        if self.phase() == FairPlaySdkSessionPhase::Authenticated {
            Ok(())
        } else {
            Err(crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed)
        }
    }
}

impl Drop for FairPlaySdkSessionLease {
    fn drop(&mut self) {
        self.close();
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
    fn descriptor(
        &self,
    ) -> Result<FairPlaySdkDescriptor, crate::airplay::fairplay::FairPlayProviderError>;

    /// Create a fresh context for this exact RTSP exchange. The bridge
    /// requires a `FairPlaySdkSessionLease` so SDK resources are released
    /// when the RTSP connection drops its final context reference.
    fn begin(
        &self,
        initial: &crate::airplay::fairplay::FairPlayMessage,
    ) -> Result<
        crate::airplay::fairplay::FairPlayChallenge,
        crate::airplay::fairplay::FairPlayProviderError,
    >;

    /// Authenticate M3 against the supplied exchange exactly once. The
    /// returned keys context must retain the same lease (clone the challenge
    /// context), not create or borrow another client's SDK state.
    fn finish(
        &self,
        initial: &crate::airplay::fairplay::FairPlayMessage,
        challenge: &crate::airplay::fairplay::FairPlayChallenge,
        key_message: &crate::airplay::fairplay::FairPlayMessage,
    ) -> Result<
        crate::airplay::fairplay::FairPlayKeys,
        crate::airplay::fairplay::FairPlayProviderError,
    >;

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
    ) -> Result<
        crate::airplay::fairplay::FairPlayStreamKeys,
        crate::airplay::fairplay::FairPlayProviderError,
    >;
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
        dyn Fn() -> Result<FairPlaySdkDescriptor, crate::airplay::fairplay::FairPlayProviderError>
            + Send
            + Sync,
    >,
    pub begin: std::sync::Arc<
        dyn Fn(
                &crate::airplay::fairplay::FairPlayMessage,
            ) -> Result<
                crate::airplay::fairplay::FairPlayChallenge,
                crate::airplay::fairplay::FairPlayProviderError,
            > + Send
            + Sync,
    >,
    pub finish: std::sync::Arc<
        dyn Fn(
                &crate::airplay::fairplay::FairPlayMessage,
                &crate::airplay::fairplay::FairPlayChallenge,
                &crate::airplay::fairplay::FairPlayMessage,
            ) -> Result<
                crate::airplay::fairplay::FairPlayKeys,
                crate::airplay::fairplay::FairPlayProviderError,
            > + Send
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
                crate::airplay::fairplay::FairPlayStreamKeys,
                crate::airplay::fairplay::FairPlayProviderError,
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
    /// Invoke the vendor callback behind a panic boundary. A vendor ABI
    /// integration must never unwind across the receiver boundary.
    pub fn call_descriptor(
        &self,
    ) -> Result<FairPlaySdkDescriptor, crate::airplay::fairplay::FairPlayProviderError> {
        catch_adapter_panic(|| (self.descriptor)())
    }

    pub fn call_begin(
        &self,
        initial: &crate::airplay::fairplay::FairPlayMessage,
    ) -> Result<
        crate::airplay::fairplay::FairPlayChallenge,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        catch_adapter_panic(|| (self.begin)(initial))
    }

    pub fn call_finish(
        &self,
        initial: &crate::airplay::fairplay::FairPlayMessage,
        challenge: &crate::airplay::fairplay::FairPlayChallenge,
        key_message: &crate::airplay::fairplay::FairPlayMessage,
    ) -> Result<
        crate::airplay::fairplay::FairPlayKeys,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        catch_adapter_panic(|| (self.finish)(initial, challenge, key_message))
    }

    pub fn call_resolve_stream_keys(
        &self,
        key_message: &[u8; 164],
        session_context: &(dyn std::any::Any + Send + Sync),
        ekey: Option<&[u8; 72]>,
        eiv: Option<&[u8; 16]>,
        pair_verify_shared_secret: Option<&[u8; 32]>,
        mix_pair_verify_shared_secret: bool,
        stream_connection_id: u64,
    ) -> Result<
        crate::airplay::fairplay::FairPlayStreamKeys,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        catch_adapter_panic(|| {
            (self.resolve_stream_keys)(
                key_message,
                session_context,
                ekey,
                eiv,
                pair_verify_shared_secret,
                mix_pair_verify_shared_secret,
                stream_connection_id,
            )
        })
    }

    pub fn validate(&self) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        let descriptor = self.call_descriptor()?;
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
    runtime: Option<FairPlaySdkRuntime>,
}

#[cfg(windows)]
impl FairPlayWindowsSdkAdapter {
    pub fn new(
        library: FairPlaySdkLibrary,
        descriptor: FairPlaySdkDescriptor,
        abi: FairPlaySdkAbiContract,
        functions: FairPlaySdkFunctionTable,
    ) -> Result<Self, crate::airplay::fairplay::FairPlayProviderError> {
        descriptor
            .validate_for_secure_mirroring()
            .map_err(map_descriptor_error)?;
        abi.verify(&library)
            .map_err(|_| crate::airplay::fairplay::FairPlayProviderError::Unavailable)?;
        functions.validate()?;
        Ok(Self {
            library,
            descriptor,
            abi,
            functions,
            runtime: None,
        })
    }

    /// Construct an adapter that automatically acquires one shared SDK
    /// runtime lease for every newly-created native session.
    pub fn new_with_runtime(
        library: FairPlaySdkLibrary,
        descriptor: FairPlaySdkDescriptor,
        abi: FairPlaySdkAbiContract,
        functions: FairPlaySdkFunctionTable,
        runtime: FairPlaySdkRuntime,
    ) -> Result<Self, crate::airplay::fairplay::FairPlayProviderError> {
        // Runtime init/shutdown callbacks may be code pointers into this DLL.
        // Bind the module to the shared runtime before invoking either callback.
        runtime
            .retain_module(library.module_guard())
            .map_err(crate::airplay::fairplay::FairPlayProviderError::Internal)?;

        let adapter = Self::new(library, descriptor, abi, functions)?;
        // Keep construction-time validation under an initialized SDK lease.
        let validation_lease = runtime
            .acquire()
            .map_err(crate::airplay::fairplay::FairPlayProviderError::Internal)?;
        drop(validation_lease);

        let mut adapter = adapter;
        adapter.runtime = Some(runtime);
        Ok(adapter)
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
    fn descriptor(
        &self,
    ) -> Result<FairPlaySdkDescriptor, crate::airplay::fairplay::FairPlayProviderError> {
        self.functions.call_descriptor()
    }

    fn begin(
        &self,
        initial: &crate::airplay::fairplay::FairPlayMessage,
    ) -> Result<
        crate::airplay::fairplay::FairPlayChallenge,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        // Acquire before entering the vendor begin callback so SDK initialization
        // is complete before any per-session native object is created.
        let runtime_lease = self
            .runtime
            .as_ref()
            .map(FairPlaySdkRuntime::acquire)
            .transpose()
            .map_err(|error| crate::airplay::fairplay::FairPlayProviderError::Internal(error))?;
        let challenge = self.functions.call_begin(initial)?;
        let lease = challenge
            .session_context
            .downcast_ref::<FairPlaySdkSessionLease>()
            .ok_or(crate::airplay::fairplay::FairPlayProviderError::Internal(
                "Windows FairPlay SDK callback must return a session lease".to_owned(),
            ))?;
        lease.retain_module(self.library.module_guard())?;
        if let Some(runtime_lease) = runtime_lease {
            lease.retain_runtime(runtime_lease)?;
        }
        Ok(challenge)
    }

    fn finish(
        &self,
        initial: &crate::airplay::fairplay::FairPlayMessage,
        challenge: &crate::airplay::fairplay::FairPlayChallenge,
        key_message: &crate::airplay::fairplay::FairPlayMessage,
    ) -> Result<
        crate::airplay::fairplay::FairPlayKeys,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        self.functions.call_finish(initial, challenge, key_message)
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
    ) -> Result<
        crate::airplay::fairplay::FairPlayStreamKeys,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        self.functions.call_resolve_stream_keys(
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
    ) -> Result<std::sync::MutexGuard<'_, ()>, crate::airplay::fairplay::FairPlayProviderError>
    {
        self.call_gate.lock().map_err(|_| {
            crate::airplay::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK adapter call gate was poisoned".to_owned(),
            )
        })
    }
}

fn catch_adapter_panic<T>(
    operation: impl FnOnce() -> Result<T, crate::airplay::fairplay::FairPlayProviderError>,
) -> Result<T, crate::airplay::fairplay::FairPlayProviderError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).unwrap_or_else(|_| {
        Err(crate::airplay::fairplay::FairPlayProviderError::Internal(
            "FairPlay SDK adapter panicked; operation was aborted".to_owned(),
        ))
    })
}

fn map_descriptor_error(
    error: FairPlaySdkDescriptorError,
) -> crate::airplay::fairplay::FairPlayProviderError {
    match error {
        FairPlaySdkDescriptorError::AuthorizationRejected => {
            crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed
        }
        FairPlaySdkDescriptorError::MissingMixedPairVerifyCapability => {
            crate::airplay::fairplay::FairPlayProviderError::UnsupportedMode(1)
        }
        _ => crate::airplay::fairplay::FairPlayProviderError::Unavailable,
    }
}

impl crate::airplay::fairplay::FairPlaySapProvider for FairPlaySdkProviderBridge {
    fn validate_configuration(
        &self,
    ) -> Result<(), crate::airplay::fairplay::FairPlayProviderError> {
        let _guard = self.lock_adapter()?;
        let descriptor = catch_adapter_panic(|| self.adapter.descriptor())?;
        descriptor
            .validate_for_secure_mirroring()
            .map_err(map_descriptor_error)
    }

    fn begin(
        &self,
        initial: &crate::airplay::fairplay::FairPlayMessage,
    ) -> Result<
        crate::airplay::fairplay::FairPlayChallenge,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        let _guard = self.lock_adapter()?;
        let challenge = catch_adapter_panic(|| self.adapter.begin(initial))?;
        let lease = challenge
            .session_context
            .downcast_ref::<FairPlaySdkSessionLease>()
            .ok_or(crate::airplay::fairplay::FairPlayProviderError::Internal(
                "FairPlay SDK adapter must return a session lease".to_owned(),
            ))?;
        if lease.phase() != FairPlaySdkSessionPhase::ChallengeIssued {
            lease.mark_failed();
            return Err(crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed);
        }
        Ok(challenge)
    }

    fn finish(
        &self,
        initial: &crate::airplay::fairplay::FairPlayMessage,
        challenge: &crate::airplay::fairplay::FairPlayChallenge,
        key_message: &crate::airplay::fairplay::FairPlayMessage,
    ) -> Result<
        crate::airplay::fairplay::FairPlayKeys,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        let _guard = self.lock_adapter()?;
        let lease = challenge
            .session_context
            .downcast_ref::<FairPlaySdkSessionLease>()
            .ok_or(crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed)?;
        if let Err(error) = lease.begin_authentication() {
            lease.mark_failed();
            return Err(error);
        }

        let keys =
            match catch_adapter_panic(|| self.adapter.finish(initial, challenge, key_message)) {
                Ok(keys) => keys,
                Err(error) => {
                    lease.mark_failed();
                    return Err(error);
                }
            };
        if !std::sync::Arc::ptr_eq(&challenge.session_context, &keys.session_context) {
            lease.mark_failed();
            return Err(crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed);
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
    ) -> Result<
        crate::airplay::fairplay::FairPlayStreamKeys,
        crate::airplay::fairplay::FairPlayProviderError,
    > {
        let _guard = self.lock_adapter()?;
        let lease = session_context
            .downcast_ref::<FairPlaySdkSessionLease>()
            .ok_or(crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed)?;
        if let Err(error) = lease.require_authenticated() {
            lease.record_stream_key_resolution_finished(Some(error.failure_class()));
            lease.mark_failed();
            return Err(error);
        }

        lease.record_stream_key_resolution_started();
        let result = catch_adapter_panic(|| {
            let descriptor = self.adapter.descriptor()?;
            descriptor
                .validate_for_mode(mix_pair_verify_shared_secret)
                .map_err(map_descriptor_error)?;
            if ekey.is_none() || eiv.is_none() {
                return Err(crate::airplay::fairplay::FairPlayProviderError::InvalidMessage);
            }
            if mix_pair_verify_shared_secret && pair_verify_shared_secret.is_none() {
                return Err(crate::airplay::fairplay::FairPlayProviderError::InvalidMessage);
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
        match &result {
            Ok(_) => lease.record_stream_key_resolution_finished(None),
            Err(error) => {
                lease.record_stream_key_resolution_finished(Some(error.failure_class()));
                lease.mark_failed();
            }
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
    use super::{
        FairPlaySdkAbiContract, FairPlaySdkAuthorization, FairPlaySdkCapabilities,
        FairPlaySdkDescriptor, FairPlaySdkFunctionTable, FairPlaySdkLibrary, FairPlaySdkLoadError,
        FairPlaySdkProviderAdapter, FairPlayWindowsSdkAdapter,
    };

    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[cfg(windows)]
    fn descriptor() -> FairPlaySdkDescriptor {
        FairPlaySdkDescriptor {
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
        }
    }

    #[test]
    fn owned_resource_executor_runs_release_once() {
        struct RecordingExecutor(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);
        impl super::FairPlaySdkReleaseExecutor for RecordingExecutor {
            fn dispatch(&self, task: &mut Option<super::FairPlaySdkReleaseTask>) -> Result<(), ()> {
                self.0.lock().unwrap().push("dispatch");
                if let Some(task) = task.take() {
                    task();
                }
                Ok(())
            }
        }
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let release_events = events.clone();
        let resource = super::FairPlaySdkOwnedResource::with_executor(
            17_u32,
            move |value| {
                assert_eq!(value, 17);
                release_events.lock().unwrap().push("release");
            },
            std::sync::Arc::new(RecordingExecutor(events.clone())),
        );
        drop(resource);
        assert_eq!(*events.lock().unwrap(), vec!["dispatch", "release"]);
    }
    #[test]
    fn owned_resource_rejection_falls_back_inline_once() {
        struct RejectingExecutor;
        impl super::FairPlaySdkReleaseExecutor for RejectingExecutor {
            fn dispatch(
                &self,
                _task: &mut Option<super::FairPlaySdkReleaseTask>,
            ) -> Result<(), ()> {
                Err(())
            }
        }
        let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = released.clone();
        let resource = super::FairPlaySdkOwnedResource::with_executor(
            23_u32,
            move |_| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
            std::sync::Arc::new(RejectingExecutor),
        );
        drop(resource);
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[test]
    fn owned_resource_executor_panic_before_acceptance_falls_back_inline() {
        struct PanickingExecutor;
        impl super::FairPlaySdkReleaseExecutor for PanickingExecutor {
            fn dispatch(
                &self,
                _task: &mut Option<super::FairPlaySdkReleaseTask>,
            ) -> Result<(), ()> {
                panic!("simulated executor failure before accepting task");
            }
        }
        let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = released.clone();
        let resource = super::FairPlaySdkOwnedResource::with_executor(
            31_u32,
            move |_| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
            std::sync::Arc::new(PanickingExecutor),
        );
        drop(resource);
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn session_close_releases_registered_resources_after_cleanup() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let cleanup_events = events.clone();
        let session = super::FairPlaySdkSessionLease::with_cleanup((), move || {
            cleanup_events.lock().unwrap().push("cleanup");
        });
        let release_events = events.clone();
        session
            .retain_resource(super::FairPlaySdkOwnedResource::new(41_u32, move |_| {
                release_events.lock().unwrap().push("resource");
            }))
            .unwrap();
        assert_eq!(session.retained_resource_count(), 1);
        session.close();
        session.close();
        assert_eq!(*events.lock().unwrap(), vec!["cleanup", "resource"]);
        assert_eq!(session.retained_resource_count(), 0);
    }

    #[test]
    fn session_releases_resources_in_explicit_dependency_order() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let session = super::FairPlaySdkSessionLease::new(());
        for (value, order) in [(1_u8, 20_i32), (2, 10), (3, 20)] {
            let events = events.clone();
            session
                .retain_resource_with_order(
                    super::FairPlaySdkOwnedResource::new(value, move |value| {
                        events.lock().unwrap().push(value);
                    }),
                    order,
                )
                .unwrap();
        }
        session.close();
        // Lower documented order first; ties use reverse registration order.
        assert_eq!(*events.lock().unwrap(), vec![2, 3, 1]);
    }

    #[test]
    fn session_resource_panic_does_not_skip_later_releases() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let session = super::FairPlaySdkSessionLease::new(());

        let panic_events = events.clone();
        session
            .retain_resource_with_order(
                super::FairPlaySdkOwnedResource::new(1_u8, move |_| {
                    panic_events.lock().unwrap().push(1);
                    panic!("simulated vendor destructor panic");
                }),
                0,
            )
            .unwrap();

        let later_events = events.clone();
        session
            .retain_resource_with_order(
                super::FairPlaySdkOwnedResource::new(2_u8, move |_| {
                    later_events.lock().unwrap().push(2);
                }),
                1,
            )
            .unwrap();

        session.close();
        assert_eq!(*events.lock().unwrap(), vec![1, 2]);
        assert_eq!(session.retained_resource_count(), 0);
    }

    #[test]
    fn session_audit_sink_receives_ordered_lifecycle_events() {
        struct RecordingSink(std::sync::Mutex<Vec<super::FairPlaySdkSessionAuditEvent>>);
        impl super::FairPlaySdkSessionAuditSink for RecordingSink {
            fn record(&self, event: super::FairPlaySdkSessionAuditEvent) {
                self.0.lock().unwrap().push(event);
            }
        }
        let sink = std::sync::Arc::new(RecordingSink(std::sync::Mutex::new(Vec::new())));
        let audit: std::sync::Arc<dyn super::FairPlaySdkSessionAuditSink> = sink.clone();
        let session =
            super::FairPlaySdkSessionLease::with_cleanup_and_audit((), || {}, Some(audit));
        session
            .retain_resource(super::FairPlaySdkOwnedResource::with_label(
                17_u8,
                "sap-state",
                |_| {},
            ))
            .unwrap();
        session.close();

        let events = sink.0.lock().unwrap();
        assert!(matches!(
            events.first(),
            Some(super::FairPlaySdkSessionAuditEvent::SessionCreated)
        ));
        assert!(matches!(events.get(1),
            Some(super::FairPlaySdkSessionAuditEvent::ResourceRegistered { label, retained_count: 1 })
                if label == "sap-state"));
        assert!(matches!(events.get(2),
            Some(super::FairPlaySdkSessionAuditEvent::ResourceReleased { label, panicked: false })
                if label == "sap-state"));
        assert!(matches!(
            events.get(3),
            Some(super::FairPlaySdkSessionAuditEvent::SessionClosed {
                resources_registered: 1,
                resources_released: 1,
                resources_panicked: 0,
                resources_pending: 0,
            })
        ));
    }

    #[test]
    fn session_audit_sink_receives_authentication_phase_transitions() {
        struct RecordingSink(std::sync::Mutex<Vec<super::FairPlaySdkSessionAuditEvent>>);
        impl super::FairPlaySdkSessionAuditSink for RecordingSink {
            fn record(&self, event: super::FairPlaySdkSessionAuditEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let sink = std::sync::Arc::new(RecordingSink(std::sync::Mutex::new(Vec::new())));
        let audit: std::sync::Arc<dyn super::FairPlaySdkSessionAuditSink> = sink.clone();
        let session =
            super::FairPlaySdkSessionLease::with_cleanup_and_audit((), || {}, Some(audit));

        session
            .begin_authentication()
            .expect("M3 authentication starts");
        session
            .mark_authenticated()
            .expect("M3 authentication succeeds");
        session.mark_failed();
        session.mark_failed();

        let phases: Vec<_> = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                super::FairPlaySdkSessionAuditEvent::SessionPhaseChanged { phase } => Some(*phase),
                _ => None,
            })
            .collect();
        assert_eq!(
            phases,
            vec![
                super::FairPlaySdkSessionPhase::Authenticating,
                super::FairPlaySdkSessionPhase::Authenticated,
                super::FairPlaySdkSessionPhase::Failed,
            ]
        );
        session.close();
    }

    #[test]
    fn stream_key_resolution_audit_records_safe_outcome_classification() {
        struct RecordingSink(std::sync::Mutex<Vec<super::FairPlaySdkSessionAuditEvent>>);
        impl super::FairPlaySdkSessionAuditSink for RecordingSink {
            fn record(&self, event: super::FairPlaySdkSessionAuditEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let sink = std::sync::Arc::new(RecordingSink(std::sync::Mutex::new(Vec::new())));
        let audit: std::sync::Arc<dyn super::FairPlaySdkSessionAuditSink> = sink.clone();
        let session =
            super::FairPlaySdkSessionLease::with_cleanup_and_audit((), || {}, Some(audit));

        session.record_stream_key_resolution_started();
        session.record_stream_key_resolution_finished(None);
        session.record_stream_key_resolution_started();
        session.record_stream_key_resolution_finished(Some(
            crate::airplay::fairplay::FairPlayProviderFailureClass::InvalidPeerMessage,
        ));

        let events = sink.0.lock().unwrap();
        assert!(matches!(
            events.get(1),
            Some(super::FairPlaySdkSessionAuditEvent::StreamKeyResolutionStarted)
        ));
        assert!(matches!(
            events.get(2),
            Some(
                super::FairPlaySdkSessionAuditEvent::StreamKeyResolutionFinished { failure: None }
            )
        ));
        assert!(matches!(
            events.get(3),
            Some(super::FairPlaySdkSessionAuditEvent::StreamKeyResolutionStarted)
        ));
        assert!(matches!(
            events.get(4),
            Some(
                super::FairPlaySdkSessionAuditEvent::StreamKeyResolutionFinished {
                    failure: Some(
                        crate::airplay::fairplay::FairPlayProviderFailureClass::InvalidPeerMessage
                    )
                }
            )
        ));
        drop(events);
        session.close();
    }

    #[test]
    fn panicking_session_audit_sink_does_not_interrupt_cleanup() {
        struct PanickingSink;
        impl super::FairPlaySdkSessionAuditSink for PanickingSink {
            fn record(&self, _: super::FairPlaySdkSessionAuditEvent) {
                panic!("simulated audit sink panic");
            }
        }
        let audit: std::sync::Arc<dyn super::FairPlaySdkSessionAuditSink> =
            std::sync::Arc::new(PanickingSink);
        let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let session =
            super::FairPlaySdkSessionLease::with_cleanup_and_audit((), || {}, Some(audit));
        let counter = released.clone();
        session
            .retain_resource(super::FairPlaySdkOwnedResource::with_label(
                18_u8,
                "session-buffer",
                move |_| {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                },
            ))
            .unwrap();
        session.close();
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(session.close_stats().unwrap().resources_released, 1);
    }

    #[test]
    fn session_resource_diagnostics_track_labels_before_and_after_close() {
        let session = super::FairPlaySdkSessionLease::new(());
        session
            .retain_resource(super::FairPlaySdkOwnedResource::with_label(
                11_u8,
                "client-context",
                |_| {},
            ))
            .unwrap();
        session
            .retain_resource(super::FairPlaySdkOwnedResource::with_label(
                12_u8,
                "client-context",
                |_| {},
            ))
            .unwrap();
        session
            .retain_resource(super::FairPlaySdkOwnedResource::with_label(
                13_u8,
                "sap-state",
                |_| {},
            ))
            .unwrap();

        assert_eq!(session.retained_resource_count(), 3);
        assert_eq!(
            session.retained_resource_counts_by_label(),
            vec![
                super::FairPlaySdkResourceLabelCount {
                    label: "client-context".into(),
                    count: 2
                },
                super::FairPlaySdkResourceLabelCount {
                    label: "sap-state".into(),
                    count: 1
                },
            ],
        );
        session.close();
        let stats = session.close_stats().unwrap();
        assert_eq!(stats.resources_registered, 3);
        assert_eq!(stats.resources_released, 3);
        assert_eq!(
            stats.resources_by_label,
            vec![
                super::FairPlaySdkResourceLabelCount {
                    label: "client-context".into(),
                    count: 2
                },
                super::FairPlaySdkResourceLabelCount {
                    label: "sap-state".into(),
                    count: 1
                },
            ],
        );
        assert_eq!(session.retained_resource_count(), 0);
        assert!(session.retained_resource_counts_by_label().is_empty());
    }

    #[test]
    fn session_close_stats_count_successful_and_panicking_resources() {
        let session = super::FairPlaySdkSessionLease::new(());
        session
            .retain_resource(super::FairPlaySdkOwnedResource::new(1_u8, |_| {}))
            .unwrap();
        session
            .retain_resource(super::FairPlaySdkOwnedResource::new(2_u8, |_| {
                panic!("simulated native release panic");
            }))
            .unwrap();

        assert!(session.close_stats().is_none());
        session.close();
        let stats = session
            .close_stats()
            .expect("close stats should be available");
        assert!(!stats.cleanup_panicked);
        assert_eq!(stats.resources_released, 1);
        assert_eq!(stats.resources_panicked, 1);
        assert_eq!(stats, session.close_stats().unwrap());
        session.close();
        assert_eq!(session.close_stats(), Some(stats));
    }

    #[test]
    fn session_close_stats_report_deferred_executor_work_as_pending() {
        struct DeferredExecutor(std::sync::Mutex<Option<super::FairPlaySdkReleaseTask>>);
        impl super::FairPlaySdkReleaseExecutor for DeferredExecutor {
            fn dispatch(&self, task: &mut Option<super::FairPlaySdkReleaseTask>) -> Result<(), ()> {
                *self.0.lock().unwrap() = task.take();
                Ok(())
            }
        }
        let executor = std::sync::Arc::new(DeferredExecutor(std::sync::Mutex::new(None)));
        let session = super::FairPlaySdkSessionLease::new(());
        let release_executor: std::sync::Arc<dyn super::FairPlaySdkReleaseExecutor> =
            executor.clone();
        session
            .retain_resource(super::FairPlaySdkOwnedResource::with_executor(
                3_u8,
                |_| {},
                release_executor,
            ))
            .unwrap();

        session.close();
        let stats = session.close_stats().unwrap();
        assert_eq!(stats.resources_released, 0);
        assert_eq!(stats.resources_panicked, 0);
        assert_eq!(stats.resources_pending, 1);

        let task = executor.0.lock().unwrap().take().unwrap();
        task();
        // The close snapshot records work still pending when close returned.
        assert_eq!(session.close_stats().unwrap().resources_pending, 1);
    }

    #[test]
    fn session_close_stats_record_cleanup_panic_without_skipping_resources() {
        let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let session = super::FairPlaySdkSessionLease::with_cleanup((), move || {
            panic!("simulated session cleanup panic");
        });
        let resource_released = released.clone();
        session
            .retain_resource(super::FairPlaySdkOwnedResource::new(9_u8, move |_| {
                resource_released.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }))
            .unwrap();

        session.close();
        let stats = session
            .close_stats()
            .expect("close stats should be available");
        assert!(stats.cleanup_panicked);
        assert_eq!(stats.resources_released, 1);
        assert_eq!(stats.resources_panicked, 0);
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn session_rejects_resources_after_close_and_drops_them_immediately() {
        let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = released.clone();
        let session = super::FairPlaySdkSessionLease::new(());
        session.close();
        let result =
            session.retain_resource(super::FairPlaySdkOwnedResource::new(7_u8, move |_| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
        assert!(result.is_err());
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(session.retained_resource_count(), 0);
    }

    #[test]
    fn owned_resource_default_executor_releases_once() {
        let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = released.clone();
        drop(super::FairPlaySdkOwnedResource::new(5_u8, move |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn shared_runtime_initializes_once_and_shuts_down_after_last_lease() {
        let init = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicUsize::new(0));
        let (ic, sc) = (init.clone(), stop.clone());
        let runtime = super::FairPlaySdkRuntime::new(
            move || {
                ic.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            move || {
                sc.fetch_add(1, Ordering::SeqCst);
            },
        );
        let a = runtime.acquire().unwrap();
        let b = runtime.acquire().unwrap();
        assert_eq!(init.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.active_leases().unwrap(), 2);
        drop(a);
        assert_eq!(stop.load(Ordering::SeqCst), 0);
        drop(b);
        assert_eq!(stop.load(Ordering::SeqCst), 1);
        let c = runtime.acquire().unwrap();
        assert_eq!(init.load(Ordering::SeqCst), 2);
        drop(c);
        assert_eq!(stop.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failed_runtime_initialization_does_not_increment_or_shutdown() {
        let stop = Arc::new(AtomicUsize::new(0));
        let sc = stop.clone();
        let runtime = super::FairPlaySdkRuntime::new(
            || Err("init rejected".to_owned()),
            move || {
                sc.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert!(runtime.acquire().is_err());
        assert_eq!(runtime.active_leases().unwrap(), 0);
        assert_eq!(stop.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn runtime_lease_keeps_owner_alive_after_manager_drop() {
        let stop = Arc::new(AtomicUsize::new(0));
        let sc = stop.clone();
        let runtime = super::FairPlaySdkRuntime::new(
            || Ok(()),
            move || {
                sc.fetch_add(1, Ordering::SeqCst);
            },
        );
        let lease = runtime.acquire().unwrap();
        drop(runtime);
        assert_eq!(stop.load(Ordering::SeqCst), 0);
        drop(lease);
        assert_eq!(stop.load(Ordering::SeqCst), 1);
    }
    use std::path::PathBuf;

    #[test]
    fn sdk_output_validation_rejects_lengths_outside_initialized_buffer() {
        let bytes = [1_u8, 2, 3, 4];
        assert_eq!(
            super::validate_sdk_output(&bytes, 3, 2, 4).expect("valid output"),
            &[1, 2, 3]
        );
        assert!(matches!(
            super::validate_sdk_output(&bytes, 5, 0, 8),
            Err(super::FairPlaySdkBoundaryError::OutputExceedsCapacity {
                reported: 5,
                capacity: 4
            })
        ));
        assert!(matches!(
            super::validate_sdk_output(&bytes, 1, 2, 4),
            Err(super::FairPlaySdkBoundaryError::OutputTooShort {
                reported: 1,
                minimum: 2
            })
        ));
        assert!(matches!(
            super::validate_sdk_output(&bytes, 4, 0, 3),
            Err(super::FairPlaySdkBoundaryError::OutputTooLong {
                reported: 4,
                maximum: 3
            })
        ));
    }

    #[test]
    fn sdk_status_mapping_uses_vendor_supplied_success_and_error_rules() {
        use crate::airplay::fairplay::FairPlayProviderError;
        assert!(
            super::map_sdk_status(0x100_u32, 0x100_u32, |_| {
                FairPlayProviderError::Unavailable
            })
            .is_ok()
        );
        let error = super::map_sdk_status(0x200_u32, 0x100_u32, |status| {
            FairPlayProviderError::Internal(format!("vendor status {status:#x}"))
        })
        .expect_err("non-success vendor status must map to an error");
        assert!(
            matches!(error, FairPlayProviderError::Internal(message) if message == "vendor status 0x200")
        );
    }

    #[test]
    fn sdk_output_buffer_returns_only_validated_zeroizing_bytes() {
        let mut output = super::FairPlaySdkOutputBuffer::new(vec![0; 8]);
        output.as_mut_slice()[..3].copy_from_slice(&[0x41, 0x42, 0x43]);
        let bytes = output.finish(3, 1, 8).expect("valid SDK output");
        assert_eq!(bytes.as_slice(), &[0x41, 0x42, 0x43]);
    }

    #[test]
    fn sdk_output_buffer_rejects_invalid_length_and_is_consumed() {
        let output = super::FairPlaySdkOutputBuffer::new(vec![0; 4]);
        let error = output
            .finish(5, 0, 8)
            .expect_err("reported length exceeds buffer");
        assert!(matches!(
            error,
            super::FairPlaySdkBoundaryError::OutputExceedsCapacity {
                reported: 5,
                capacity: 4
            }
        ));
    }

    #[test]
    fn session_teardown_orders_cleanup_resources_before_runtime_shutdown() {
        use std::sync::{Arc, Mutex};

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        struct SessionState {
            _resource: super::FairPlaySdkOwnedResource<()>,
        }

        let resource_order = order.clone();
        let cleanup_order = order.clone();
        let shutdown_order = order.clone();
        let runtime = super::FairPlaySdkRuntime::new(
            || Ok(()),
            move || shutdown_order.lock().unwrap().push("shutdown"),
        );
        let runtime_lease = runtime.acquire().expect("runtime lease");
        let state = SessionState {
            _resource: super::FairPlaySdkOwnedResource::new((), move |_| {
                resource_order.lock().unwrap().push("resource");
            }),
        };
        let session = super::FairPlaySdkSessionLease::with_cleanup(state, move || {
            cleanup_order.lock().unwrap().push("cleanup");
        });
        session
            .retain_runtime(runtime_lease)
            .expect("retain runtime");

        drop(session);
        assert_eq!(
            *order.lock().unwrap(),
            vec!["cleanup", "resource", "shutdown"],
            "native session cleanup and every owned state resource must be destroyed before SDK shutdown"
        );
        assert_eq!(runtime.active_leases().unwrap(), 0);
    }

    #[test]
    fn session_lease_cleanup_runs_once_on_explicit_close_and_drop() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let lease = super::FairPlaySdkSessionLease::with_cleanup(17_u32, move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        lease.close();
        lease.close();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(lease);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn session_lease_cleanup_runs_on_drop_and_contains_panics() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let lease = super::FairPlaySdkSessionLease::with_cleanup(23_u32, move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            panic!("mock native cleanup panic");
        });
        drop(lease);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn owned_sdk_resource_releases_exactly_once() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let released = Arc::new(AtomicUsize::new(0));
        let resource = super::FairPlaySdkOwnedResource::new(String::from("opaque-handle"), {
            let released = Arc::clone(&released);
            move |handle| {
                assert_eq!(handle, "opaque-handle");
                released.fetch_add(1, Ordering::SeqCst);
            }
        });
        assert_eq!(resource.get(), "opaque-handle");
        drop(resource);
        assert_eq!(released.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn owned_sdk_resource_contains_release_callback_panics() {
        let resource = super::FairPlaySdkOwnedResource::new(7_u32, |_| {
            panic!("vendor release callback panic");
        });
        drop(resource);
    }

    #[test]
    fn sdk_session_lease_releases_vendor_state_after_last_reference() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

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
        assert!(
            retained
                .downcast_ref::<super::FairPlaySdkSessionLease>()
                .is_some()
        );
        drop(retained);
        assert!(released.load(Ordering::SeqCst));
    }

    #[test]
    fn sdk_session_leases_keep_concurrent_clients_isolated() {
        use std::sync::{Arc, Barrier};

        #[derive(Debug, PartialEq, Eq)]
        struct VendorSession {
            client_id: u8,
        }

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
                lease
                    .state::<VendorSession>()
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
        lease
            .require_authenticated()
            .expect("SETUP follows authenticated M3");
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
    fn function_table_contains_a_panic_boundary_for_vendor_callbacks() {
        use std::sync::Arc;

        let table = super::FairPlaySdkFunctionTable {
            descriptor: Arc::new(|| panic!("vendor callback panic")),
            begin: Arc::new(|_| unreachable!("descriptor panic is tested first")),
            finish: Arc::new(|_, _, _| unreachable!("descriptor panic is tested first")),
            resolve_stream_keys: Arc::new(|_, _, _, _, _, _, _| {
                unreachable!("descriptor panic is tested first")
            }),
        };

        let error = table.call_descriptor().expect_err("panic must fail closed");
        assert!(matches!(
            error,
            crate::airplay::fairplay::FairPlayProviderError::Internal(_)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn runtime_keeps_callback_module_loaded_until_shutdown_finishes() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let library = FairPlaySdkLibrary::load(
            PathBuf::from(r"C:\Windows\System32\kernel32.dll"),
            &["GetCurrentProcessId"],
        )
        .expect("system DLL export");
        let weak_module = Arc::downgrade(&library.library);
        let callback_module = weak_module.clone();
        let shutdown_saw_loaded_module = Arc::new(AtomicBool::new(false));
        let shutdown_flag = shutdown_saw_loaded_module.clone();
        let runtime = super::FairPlaySdkRuntime::new(
            || Ok(()),
            move || {
                shutdown_flag.store(callback_module.upgrade().is_some(), Ordering::SeqCst);
            },
        );
        runtime
            .retain_module(library.module_guard())
            .expect("bind callback module");
        // Rebinding the same module is idempotent.
        runtime
            .retain_module(library.module_guard())
            .expect("same module is accepted");

        let lease = runtime.acquire().expect("runtime initializes");
        drop(library);
        drop(runtime);
        assert!(
            weak_module.upgrade().is_some(),
            "lease retains runtime and module"
        );
        drop(lease);

        assert!(
            shutdown_saw_loaded_module.load(Ordering::SeqCst),
            "shutdown callback must run while its DLL is still loaded"
        );
        assert!(
            weak_module.upgrade().is_none(),
            "module is released after the final runtime lease and callback"
        );
    }

    #[cfg(windows)]
    #[test]
    fn runtime_rejects_binding_a_different_module() {
        let first = FairPlaySdkLibrary::load(
            PathBuf::from(r"C:\Windows\System32\kernel32.dll"),
            &["GetCurrentProcessId"],
        )
        .expect("kernel32");
        let second = FairPlaySdkLibrary::load(
            PathBuf::from(r"C:\Windows\System32\user32.dll"),
            &["MessageBoxW"],
        )
        .expect("user32");
        let runtime = super::FairPlaySdkRuntime::new(|| Ok(()), || {});
        runtime
            .retain_module(first.module_guard())
            .expect("first module binds");
        assert!(
            runtime.retain_module(second.module_guard()).is_err(),
            "a runtime must not mix callback modules"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_adapter_binds_runtime_lease_to_each_session() {
        use super::FairPlaySdkProviderAdapter;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let path = PathBuf::from(r"C:\Windows\System32\kernel32.dll");
        let exports = [
            "GetCurrentProcessId",
            "GetCurrentThreadId",
            "GetTickCount",
            "GetModuleHandleW",
        ];
        let library = FairPlaySdkLibrary::load(path, &exports).expect("system exports");
        let weak_module = Arc::downgrade(&library.library);
        let abi = FairPlaySdkAbiContract::new(exports[0], exports[1], exports[2], exports[3]);
        let init = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicUsize::new(0));
        let (ic, sc) = (init.clone(), stop.clone());
        let runtime = super::FairPlaySdkRuntime::new(
            move || {
                ic.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            move || {
                sc.fetch_add(1, Ordering::SeqCst);
            },
        );
        let sdk_descriptor = descriptor();
        let functions = super::FairPlaySdkFunctionTable {
            descriptor: Arc::new(move || Ok(sdk_descriptor.clone())),
            begin: Arc::new(|_| {
                let lease = super::FairPlaySdkSessionLease::new(());
                let context: Arc<dyn std::any::Any + Send + Sync> = lease;
                Ok(crate::airplay::fairplay::FairPlayChallenge {
                    mode: 0,
                    challenge: zeroize::Zeroizing::new([0x5a; 128]),
                    session_context: context,
                })
            }),
            finish: Arc::new(|_, challenge, _| {
                Ok(crate::airplay::fairplay::FairPlayKeys {
                    session_context: Arc::clone(&challenge.session_context),
                })
            }),
            resolve_stream_keys: Arc::new(|_, _, _, _, _, _, _| {
                Err(crate::airplay::fairplay::FairPlayProviderError::Unavailable)
            }),
        };
        let adapter = super::FairPlayWindowsSdkAdapter::new_with_runtime(
            library,
            descriptor(),
            abi,
            functions,
            runtime.clone(),
        )
        .expect("adapter with managed runtime");
        // Construction-time runtime initialization is balanced by shutdown.
        assert_eq!(init.load(Ordering::SeqCst), 1);
        assert_eq!(stop.load(Ordering::SeqCst), 1);
        let challenge = adapter.begin(&test_m1()).expect("begin acquires runtime");
        assert_eq!(runtime.active_leases().unwrap(), 1);
        assert_eq!(init.load(Ordering::SeqCst), 2);
        assert_eq!(stop.load(Ordering::SeqCst), 1);
        // The adapter may be destroyed while an RTSP session is still active.
        drop(adapter);
        assert!(
            weak_module.upgrade().is_some(),
            "runtime/session ownership keeps DLL loaded"
        );
        drop(challenge);
        assert_eq!(runtime.active_leases().unwrap(), 0);
        assert_eq!(stop.load(Ordering::SeqCst), 2);
        // The runtime's module guard remains until its final owner is dropped.
        drop(runtime);
        assert!(
            weak_module.upgrade().is_none(),
            "final runtime drop releases the DLL"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_adapter_shell_keeps_library_owned_and_validates_descriptor() {
        let path = std::path::PathBuf::from(r"C:\Windows\System32\kernel32.dll");
        let library = FairPlaySdkLibrary::load(
            path,
            &[
                "GetCurrentProcessId",
                "GetCurrentThreadId",
                "GetTickCount",
                "GetModuleHandleW",
            ],
        )
        .expect("system DLL exports should be discoverable");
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
                Err(crate::airplay::fairplay::FairPlayProviderError::Unavailable)
            }),
            finish: std::sync::Arc::new(|_, _, _| {
                Err(crate::airplay::fairplay::FairPlayProviderError::Unavailable)
            }),
            resolve_stream_keys: std::sync::Arc::new(|_, _, _, _, _, _, _| {
                Err(crate::airplay::fairplay::FairPlayProviderError::Unavailable)
            }),
        };
        let adapter = FairPlayWindowsSdkAdapter::new(library, descriptor, abi, functions)
            .expect("descriptor, ABI contract, and function table are complete");
        assert!(adapter.library().is_loaded());
        assert_eq!(adapter.abi().export_names().len(), 4);
        assert!(adapter.library().has_export("GetCurrentProcessId"));
        assert_eq!(
            adapter.descriptor().expect("descriptor").vendor,
            "test-vendor"
        );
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
        let error =
            FairPlaySdkLibrary::load(path, &[""]).expect_err("empty export names must be rejected");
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
            FairPlaySdkLoadError::MissingExport("__rust_phone_control_missing_export__".to_owned())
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
        assert_eq!(
            library.verified_exports(),
            &["GetCurrentProcessId".to_owned()]
        );
    }

    #[cfg(windows)]
    #[test]
    fn session_cleanup_runs_before_its_retained_module_is_unloaded() {
        let path = PathBuf::from(r"C:\Windows\System32\kernel32.dll");
        let library = FairPlaySdkLibrary::load(path, &["GetCurrentProcessId"])
            .expect("known system export should be discoverable");
        let weak_module = std::sync::Arc::downgrade(&library.library);
        let cleanup_weak = weak_module.clone();
        let lease = super::FairPlaySdkSessionLease::with_cleanup((), move || {
            assert!(
                cleanup_weak.upgrade().is_some(),
                "SDK module must remain loaded while native session cleanup runs"
            );
        });
        lease
            .retain_module(library.module_guard())
            .expect("session retains SDK module");
        drop(library);
        assert!(
            weak_module.upgrade().is_some(),
            "session guard keeps module loaded"
        );
        drop(lease);
        assert!(
            weak_module.upgrade().is_none(),
            "module unloads after cleanup and final guard drop"
        );
    }

    #[cfg(windows)]
    #[test]
    fn module_guard_keeps_sdk_loaded_after_loader_owner_drops() {
        let path = PathBuf::from(r"C:\Windows\System32\kernel32.dll");
        let library = FairPlaySdkLibrary::load(path, &["GetCurrentProcessId"])
            .expect("known system export should be discoverable");
        let guard = library.module_guard();
        assert_eq!(std::sync::Arc::strong_count(&library.library), 2);
        drop(library);
        assert_eq!(std::sync::Arc::strong_count(&guard._library), 1);
        drop(guard);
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
        resolve_records:
            std::sync::Mutex<Vec<(usize, [u8; 72], [u8; 16], Option<[u8; 32]>, bool, u64)>>,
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
        ) -> Result<super::FairPlaySdkDescriptor, crate::airplay::fairplay::FairPlayProviderError>
        {
            if self.panic_descriptor {
                panic!("mock descriptor panic");
            }
            let mut descriptor = descriptor();
            descriptor.capabilities.pair_verify_mixed_mode = self.mixed_pair_verify;
            Ok(descriptor)
        }

        fn begin(
            &self,
            _initial: &crate::airplay::fairplay::FairPlayMessage,
        ) -> Result<
            crate::airplay::fairplay::FairPlayChallenge,
            crate::airplay::fairplay::FairPlayProviderError,
        > {
            if self.panic_begin {
                panic!("mock begin panic");
            }
            let session_id = self
                .next_session_id
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let lease = super::FairPlaySdkSessionLease::new(MockVendorSession {
                id: session_id,
                drop_counter: self.drop_counter.clone(),
            });
            let session_context: std::sync::Arc<dyn std::any::Any + Send + Sync> = lease;
            Ok(crate::airplay::fairplay::FairPlayChallenge {
                mode: 0,
                challenge: zeroize::Zeroizing::new([0x5a; 128]),
                session_context,
            })
        }

        fn finish(
            &self,
            _initial: &crate::airplay::fairplay::FairPlayMessage,
            challenge: &crate::airplay::fairplay::FairPlayChallenge,
            _key_message: &crate::airplay::fairplay::FairPlayMessage,
        ) -> Result<
            crate::airplay::fairplay::FairPlayKeys,
            crate::airplay::fairplay::FairPlayProviderError,
        > {
            self.finish_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.panic_finish {
                panic!("mock finish panic");
            }
            if self.fail_m3 {
                return Err(crate::airplay::fairplay::FairPlayProviderError::AuthenticationFailed);
            }
            let session_context = if self.return_foreign_context {
                let foreign = super::FairPlaySdkSessionLease::new(MockVendorSession {
                    id: 0,
                    drop_counter: None,
                });
                let context: std::sync::Arc<dyn std::any::Any + Send + Sync> = foreign;
                context
            } else {
                std::sync::Arc::clone(&challenge.session_context)
            };
            Ok(crate::airplay::fairplay::FairPlayKeys { session_context })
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
            crate::airplay::fairplay::FairPlayStreamKeys,
            crate::airplay::fairplay::FairPlayProviderError,
        > {
            self.resolve_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.panic_resolve {
                panic!("mock resolver panic");
            }
            if self.fail_resolve {
                return Err(crate::airplay::fairplay::FairPlayProviderError::Internal(
                    "mock resolver failure".to_owned(),
                ));
            }
            let lease = session_context
                .downcast_ref::<super::FairPlaySdkSessionLease>()
                .expect("bridge supplies a lease");
            let session_id = lease.state::<MockVendorSession>().expect("mock session").id;
            self.resolve_records.lock().expect("record lock").push((
                session_id,
                *ekey.expect("validated ekey"),
                *eiv.expect("validated eiv"),
                pair_verify_shared_secret.copied(),
                mix_pair_verify_shared_secret,
                stream_connection_id,
            ));
            Ok(crate::airplay::fairplay::FairPlayStreamKeys {
                key: zeroize::Zeroizing::new([0x11; 16]),
                iv: zeroize::Zeroizing::new([0x22; 16]),
            })
        }
    }

    fn test_m1() -> crate::airplay::fairplay::FairPlayMessage {
        let mut bytes = [0u8; 16];
        bytes[..4].copy_from_slice(b"FPLY");
        bytes[4..8].copy_from_slice(&[3, 1, 1, 0]);
        bytes[8..12].copy_from_slice(&4u32.to_be_bytes());
        bytes[12..16].copy_from_slice(&[0x02, 0x00, 0x00, 0xbb]);
        crate::airplay::fairplay::parse_message(&bytes).expect("valid M1 fixture")
    }

    fn test_m3() -> crate::airplay::fairplay::FairPlayMessage {
        let mut bytes = [0u8; 164];
        bytes[..4].copy_from_slice(b"FPLY");
        bytes[4..8].copy_from_slice(&[3, 1, 3, 0]);
        bytes[8..12].copy_from_slice(&152u32.to_be_bytes());
        bytes[12] = 0;
        crate::airplay::fairplay::parse_message(&bytes).expect("valid M3 fixture")
    }

    fn test_bridge(adapter: MockSdkAdapter) -> super::FairPlaySdkProviderBridge {
        super::FairPlaySdkProviderBridge::new(std::sync::Arc::new(adapter))
    }

    #[test]
    fn adapter_panics_are_contained_and_do_not_poison_call_gate() {
        use crate::airplay::fairplay::FairPlaySapProvider;
        let bridge = test_bridge(MockSdkAdapter {
            panic_descriptor: true,
            panic_begin: true,
            ..Default::default()
        });
        assert!(bridge.validate_configuration().is_err());
        assert!(bridge.begin(&test_m1()).is_err());
        assert!(
            bridge.lock_adapter().is_ok(),
            "caught panics must not poison the same call gate"
        );
    }

    #[test]
    fn finish_panic_fails_exchange_closed_without_poisoning_bridge() {
        use crate::airplay::fairplay::FairPlaySapProvider;
        let bridge = test_bridge(MockSdkAdapter {
            panic_finish: true,
            ..Default::default()
        });
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 creates session");
        assert!(bridge.finish(&m1, &challenge, &test_m3()).is_err());
        assert_eq!(
            challenge
                .session_context
                .downcast_ref::<super::FairPlaySdkSessionLease>()
                .expect("lease")
                .phase(),
            super::FairPlaySdkSessionPhase::Failed
        );
        assert!(
            bridge
                .resolve_stream_keys(
                    &[0; 164],
                    challenge.session_context.as_ref(),
                    Some(&[0; 72]),
                    Some(&[0; 16]),
                    None,
                    false,
                    8
                )
                .is_err()
        );
        assert!(
            bridge.validate_configuration().is_ok(),
            "panic must not poison call gate"
        );
    }

    #[test]
    fn resolver_panic_fails_exchange_closed_without_poisoning_bridge() {
        use crate::airplay::fairplay::FairPlaySapProvider;
        let bridge = test_bridge(MockSdkAdapter {
            panic_resolve: true,
            ..Default::default()
        });
        let m1 = test_m1();
        let challenge = bridge.begin(&m1).expect("M1 creates session");
        let keys = bridge
            .finish(&m1, &challenge, &test_m3())
            .expect("M3 authenticates");
        assert!(
            bridge
                .resolve_stream_keys(
                    &[0; 164],
                    keys.session_context.as_ref(),
                    Some(&[0; 72]),
                    Some(&[0; 16]),
                    None,
                    false,
                    9
                )
                .is_err()
        );
        assert_eq!(
            keys.session_context
                .downcast_ref::<super::FairPlaySdkSessionLease>()
                .expect("lease")
                .phase(),
            super::FairPlaySdkSessionPhase::Failed
        );
        assert!(
            bridge.validate_configuration().is_ok(),
            "panic must not poison call gate"
        );
    }

    #[test]
    fn bridge_completes_m1_m2_m3_and_multiple_setup_key_resolutions() {
        use crate::airplay::fairplay::FairPlaySapProvider;

        let adapter = std::sync::Arc::new(MockSdkAdapter::default());
        let bridge = super::FairPlaySdkProviderBridge::new(adapter.clone());
        bridge
            .validate_configuration()
            .expect("SDK descriptor is valid");
        let m1 = test_m1();
        let m3 = test_m3();
        let challenge = bridge.begin(&m1).expect("M1 produces M2 challenge");
        assert_eq!(challenge.mode, 0);
        let keys = bridge
            .finish(&m1, &challenge, &m3)
            .expect("M3 authenticates");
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
            adapter
                .resolve_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both stream IDs must be independently resolved"
        );
    }
}

//! FairPlay SAP wire framing and session-state validation.
//!
//! This module owns FPLY framing, per-RTSP-session ordering checks, and the
//! integration contract for an independently authorized SAP provider.

use std::any::Any;
use std::sync::Arc;

use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessagePhase {
    Initial = 1,
    Challenge = 2,
    KeyMessage = 3,
    Acknowledgement = 4,
}

/// Parsed 72-byte FairPlay SETUP ekey record.
///
/// This type only validates the wire record and exposes its opaque fields.
/// It intentionally does not perform the proprietary SAP/FairPlay unwrap.
#[derive(Clone, PartialEq, Eq)]
pub struct FairPlayEkeyRecord {
    pub mode_header: [u8; 16],
    pub mask: Zeroizing<[u8; 16]>,
    pub raw_key_length: u32,
    pub mac: Zeroizing<[u8; 20]>,
    pub wrapped_key: Zeroizing<[u8; 16]>,
}

impl std::fmt::Debug for FairPlayEkeyRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FairPlayEkeyRecord")
            .field("mode_header", &self.mode_header)
            .field("mask", &"[REDACTED]")
            .field("raw_key_length", &self.raw_key_length)
            .field("mac", &"[REDACTED]")
            .field("wrapped_key", &"[REDACTED]")
            .finish()
    }
}

/// Validated inputs required by an independent FairPlay ekey unwrapper.
///
/// Construct this only after the SAP provider has authenticated the exact M3
/// exchange. The opaque session context must belong to that same RTSP session.
pub struct FairPlayKeyUnwrapRequest<'a> {
    key_message: &'a [u8; 164],
    ekey: &'a FairPlayEkeyRecord,
    session_context: &'a (dyn Any + Send + Sync),
    pair_verify_shared_secret: Option<&'a [u8; 32]>,
    mix_pair_verify_shared_secret: bool,
}

impl<'a> FairPlayKeyUnwrapRequest<'a> {
    /// Read the exact M3 record that the SAP provider authenticated.
    pub fn key_message(&self) -> &'a [u8; 164] {
        self.key_message
    }

    /// Read the parsed, still-opaque SETUP ekey record.
    pub fn ekey(&self) -> &'a FairPlayEkeyRecord {
        self.ekey
    }

    /// Read provider-owned state bound to the authenticated RTSP exchange.
    pub fn session_context(&self) -> &'a (dyn Any + Send + Sync) {
        self.session_context
    }

    /// Read the Pair-Verify ECDH secret when the negotiated mode requires it.
    pub fn pair_verify_shared_secret(&self) -> Option<&'a [u8; 32]> {
        self.pair_verify_shared_secret
    }

    /// Whether the negotiated stream KDF mixes the Pair-Verify secret.
    pub fn mix_pair_verify_shared_secret(&self) -> bool {
        self.mix_pair_verify_shared_secret
    }

    fn new(
        key_message: &'a [u8; 164],
        ekey: &'a FairPlayEkeyRecord,
        session_context: &'a (dyn Any + Send + Sync),
        pair_verify_shared_secret: Option<&'a [u8; 32]>,
        mix_pair_verify_shared_secret: bool,
    ) -> Result<Self, FairPlayProviderError> {
        let parsed =
            parse_message(key_message).map_err(|_| FairPlayProviderError::InvalidMessage)?;
        if parsed.phase != MessagePhase::KeyMessage {
            return Err(FairPlayProviderError::InvalidMessage);
        }
        if mix_pair_verify_shared_secret && pair_verify_shared_secret.is_none() {
            return Err(FairPlayProviderError::InvalidMessage);
        }
        Ok(Self {
            key_message,
            ekey,
            session_context,
            pair_verify_shared_secret,
            mix_pair_verify_shared_secret,
        })
    }
}

/// Pluggable boundary for the proprietary 72-byte ekey unwrap.
///
/// Implementations must verify the ekey MAC before returning a key. Returning
/// the masked payload directly is explicitly not a valid implementation.
pub trait FairPlayKeyUnwrapper: Send + Sync {
    fn unwrap_key(
        &self,
        request: &FairPlayKeyUnwrapRequest<'_>,
    ) -> Result<Zeroizing<[u8; 16]>, FairPlayProviderError>;
}

/// Parse and unwrap a SETUP ekey through an explicitly supplied implementation.
///
/// This function is deliberately the only convenience path from the RTSP
/// ekey bytes to an unwrapped key. It validates the record and authenticated
/// M3 context first, then delegates all proprietary cryptography to the
/// caller-provided unwrapper.
fn unwrap_fairplay_ekey(
    unwrapper: &dyn FairPlayKeyUnwrapper,
    key_message: &[u8; 164],
    session_context: &(dyn Any + Send + Sync),
    ekey_bytes: &[u8; 72],
    pair_verify_shared_secret: Option<&[u8; 32]>,
    mix_pair_verify_shared_secret: bool,
) -> Result<Zeroizing<[u8; 16]>, FairPlayProviderError> {
    let ekey =
        FairPlayEkeyRecord::parse(ekey_bytes).map_err(|_| FairPlayProviderError::InvalidMessage)?;
    let request = FairPlayKeyUnwrapRequest::new(
        key_message,
        &ekey,
        session_context,
        pair_verify_shared_secret,
        mix_pair_verify_shared_secret,
    )?;
    unwrapper.unwrap_key(&request)
}

impl FairPlayEkeyRecord {
    pub const LEN: usize = 72;

    pub fn parse(bytes: &[u8]) -> Result<Self, FairPlayEkeyError> {
        if bytes.len() != Self::LEN {
            return Err(FairPlayEkeyError::InvalidLength(bytes.len()));
        }
        if &bytes[..4] != b"FPLY" {
            return Err(FairPlayEkeyError::InvalidMagic);
        }
        if bytes[4..8] != [1, 2, 1, 0] {
            return Err(FairPlayEkeyError::UnsupportedHeader([
                bytes[4], bytes[5], bytes[6], bytes[7],
            ]));
        }
        if &bytes[8..12] != &[0, 0, 0, 0x3c] {
            return Err(FairPlayEkeyError::InvalidPayloadLength);
        }

        let raw_key_length = u32::from_be_bytes(
            bytes[32..36]
                .try_into()
                .expect("four-byte FairPlay ekey length"),
        );
        if raw_key_length != 16 {
            return Err(FairPlayEkeyError::UnsupportedRawKeyLength(raw_key_length));
        }

        Ok(Self {
            mode_header: bytes[..16].try_into().expect("16-byte ekey header"),
            mask: Zeroizing::new(bytes[16..32].try_into().expect("16-byte ekey mask")),
            raw_key_length,
            mac: Zeroizing::new(bytes[36..56].try_into().expect("20-byte ekey MAC")),
            wrapped_key: Zeroizing::new(bytes[56..72].try_into().expect("16-byte wrapped key")),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairPlayEkeyError {
    InvalidLength(usize),
    InvalidMagic,
    UnsupportedHeader([u8; 4]),
    InvalidPayloadLength,
    UnsupportedRawKeyLength(u32),
}

impl std::fmt::Display for FairPlayEkeyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidLength(length) => {
                write!(formatter, "FairPlay ekey must be 72 bytes, got {length}")
            }
            Self::InvalidMagic => formatter.write_str("FairPlay ekey does not start with FPLY"),
            Self::UnsupportedHeader(header) => {
                write!(formatter, "unsupported FairPlay ekey header {header:02x?}")
            }
            Self::InvalidPayloadLength => {
                formatter.write_str("FairPlay ekey payload length must be 0x3c")
            }
            Self::UnsupportedRawKeyLength(length) => write!(
                formatter,
                "unsupported FairPlay ekey raw-key length {length}"
            ),
        }
    }
}

impl std::error::Error for FairPlayEkeyError {}

#[derive(Clone, PartialEq, Eq)]
pub struct FairPlayMessage {
    pub phase: MessagePhase,
    /// Raw four-byte M1 payload. Byte 14 is the sender capability mask.
    pub initial_parameters: Option<[u8; 4]>,
    pub initial_capabilities: Option<u8>,
    pub challenge_mode: Option<u8>,
    pub challenge: Option<Zeroizing<[u8; 128]>>,
    pub key_mode: Option<u8>,
    pub key_label: Option<[u8; 3]>,
    pub local_sap: Option<Zeroizing<[u8; 128]>>,
    pub key_response: Option<Zeroizing<[u8; 20]>>,
    pub acknowledgement: Option<Zeroizing<[u8; 20]>>,
    pub body: Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for FairPlayMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FairPlayMessage")
            .field("phase", &self.phase)
            .field(
                "initial_parameters_present",
                &self.initial_parameters.is_some(),
            )
            .field("initial_capabilities", &self.initial_capabilities)
            .field("challenge_mode", &self.challenge_mode)
            .field("challenge", &self.challenge.as_ref().map(|_| "[REDACTED]"))
            .field("key_mode", &self.key_mode)
            .field("key_label_present", &self.key_label.is_some())
            .field("local_sap", &self.local_sap.as_ref().map(|_| "[REDACTED]"))
            .field(
                "key_response",
                &self.key_response.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "acknowledgement",
                &self.acknowledgement.as_ref().map(|_| "[REDACTED]"),
            )
            .field("body", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairPlayParseError {
    TooShort,
    InvalidMagic,
    UnsupportedMajorVersion(u8),
    UnsupportedMinorVersion(u8),
    InvalidHeaderReservedByte(u8),
    UnsupportedPhase(u8),
    InvalidPayloadLength { declared: usize, actual: usize },
    InvalidInitialLength(usize),
    InvalidChallengeLength(usize),
    InvalidKeyMessageLength(usize),
    InvalidAcknowledgementLength(usize),
    InvalidInitialPayload,
    InvalidChallengePayload,
    UnsupportedChallengeMode(u8),
    UnsupportedKeyMessageMode(u8),
}

impl std::fmt::Display for FairPlayParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort => write!(formatter, "FairPlay message is too short"),
            Self::InvalidMagic => write!(formatter, "FairPlay message does not start with FPLY"),
            Self::UnsupportedMajorVersion(version) => {
                write!(formatter, "unsupported FairPlay major version {version}")
            }
            Self::UnsupportedMinorVersion(version) => {
                write!(formatter, "unsupported FairPlay minor version {version}")
            }
            Self::InvalidHeaderReservedByte(value) => {
                write!(
                    formatter,
                    "FairPlay header reserved byte must be zero, got {value}"
                )
            }
            Self::UnsupportedPhase(phase) => {
                write!(formatter, "unsupported FairPlay message phase {phase}")
            }
            Self::InvalidPayloadLength { declared, actual } => {
                write!(
                    formatter,
                    "FairPlay header declares {declared} payload bytes, got {actual}"
                )
            }
            Self::InvalidInitialLength(length) => {
                write!(
                    formatter,
                    "FairPlay initial message must be 16 bytes, got {length}"
                )
            }
            Self::InvalidChallengeLength(length) => {
                write!(
                    formatter,
                    "FairPlay challenge message must be 142 bytes, got {length}"
                )
            }
            Self::InvalidKeyMessageLength(length) => {
                write!(
                    formatter,
                    "FairPlay key message must be 164 bytes, got {length}"
                )
            }
            Self::InvalidAcknowledgementLength(length) => {
                write!(
                    formatter,
                    "FairPlay acknowledgement must be 32 bytes, got {length}"
                )
            }
            Self::InvalidInitialPayload => {
                write!(formatter, "invalid FairPlay M1 capability payload")
            }
            Self::InvalidChallengePayload => {
                write!(formatter, "invalid FairPlay M2 challenge payload")
            }
            Self::UnsupportedChallengeMode(mode) => {
                write!(formatter, "unsupported FairPlay M2 mode {mode}")
            }
            Self::UnsupportedKeyMessageMode(mode) => {
                write!(formatter, "unsupported FairPlay M3 mode {mode}")
            }
        }
    }
}

impl std::error::Error for FairPlayParseError {}

/// Receiver challenge returned by the configured, authorized SAP provider
/// after processing M1. Constructing this value alone does not authenticate M3.
pub struct FairPlayChallenge {
    pub mode: u8,
    pub challenge: Zeroizing<[u8; 128]>,
    /// Opaque provider-owned state created during M1 and carried into M3.
    /// This value must remain scoped to the RTSP connection that created it.
    pub session_context: FairPlayProviderSessionContext,
}

impl std::fmt::Debug for FairPlayChallenge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FairPlayChallenge")
            .field("mode", &self.mode)
            .field("challenge", &"[REDACTED]")
            .field("session_context", &"[OPAQUE]")
            .finish()
    }
}

/// Opaque provider-owned state bound to one authenticated M1/M2/M3 exchange.
/// The RTSP layer retains the exact M3 bytes separately for M4 and later SETUP.
pub type FairPlayProviderSessionContext = Arc<dyn Any + Send + Sync>;

pub struct FairPlayKeys {
    pub session_context: FairPlayProviderSessionContext,
}

impl std::fmt::Debug for FairPlayKeys {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FairPlayKeys")
            .field("session_context", &"[OPAQUE]")
            .finish()
    }
}

/// Fully negotiated AES-128-CTR material for one mirror media stream.
/// The provider owns all protocol-specific unwrapping and key derivation.
pub struct FairPlayStreamKeys {
    pub key: Zeroizing<[u8; 16]>,
    pub iv: Zeroizing<[u8; 16]>,
}

impl std::fmt::Debug for FairPlayStreamKeys {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FairPlayStreamKeys")
            .field("key", &"[REDACTED]")
            .field("iv", &"[REDACTED]")
            .finish()
    }
}

/// Derive the type-110 stream key/IV after an authorized implementation has
/// authenticated M3 and unwrapped SETUP's 72-byte ekey.
///
/// Pair-Verify mixing is selected only by the already-negotiated session flag:
/// mixed sessions require the ECDH secret; legacy sessions never consume it.
/// This helper does not interpret the SETUP eiv (that field is not an input to
/// the documented type-110 SHA-512 stream KDF).
pub fn derive_fairplay_stream_keys(
    unwrapper: &dyn FairPlayKeyUnwrapper,
    key_message: &[u8; 164],
    session_context: &(dyn Any + Send + Sync),
    ekey_bytes: &[u8; 72],
    pair_verify_shared_secret: Option<&[u8; 32]>,
    mix_pair_verify_shared_secret: bool,
    stream_connection_id: u64,
) -> Result<FairPlayStreamKeys, FairPlayProviderError> {
    let unwrapped = unwrap_fairplay_ekey(
        unwrapper,
        key_message,
        session_context,
        ekey_bytes,
        pair_verify_shared_secret,
        mix_pair_verify_shared_secret,
    )?;

    let material = if mix_pair_verify_shared_secret {
        let shared_secret =
            pair_verify_shared_secret.ok_or(FairPlayProviderError::InvalidMessage)?;
        super::mirror_crypto::derive_mirror_stream_key_material(
            &unwrapped,
            shared_secret,
            stream_connection_id,
        )
    } else {
        super::mirror_crypto::derive_legacy_mirror_stream_key_material(
            &unwrapped,
            stream_connection_id,
        )
    };

    Ok(FairPlayStreamKeys {
        key: Zeroizing::new(*material.key()),
        iv: Zeroizing::new(*material.iv()),
    })
}

/// Integration boundary for a FairPlay SAP receiver implementation.
/// Implementations must cryptographically authenticate M3 before returning
/// keys. Unauthenticated compatibility behavior is not supported.
pub trait FairPlaySapProvider: Send + Sync {
    /// Validate that this provider can complete the entire negotiated path
    /// before the receiver advertises itself to iOS.
    ///
    /// Providers using the default stream-key resolver must expose an
    /// authorized ekey unwrapper. A provider that implements
    /// resolve_stream_keys() itself may override this check, but must still
    /// authenticate the ekey and return the actual per-stream AES material.
    fn validate_configuration(&self) -> Result<(), FairPlayProviderError> {
        self.key_unwrapper()
            .map(|_| ())
            .ok_or(FairPlayProviderError::KeyUnwrapUnavailable)
    }

    /// Process the sender's initial FPLY record and return the receiver challenge.
    fn begin(&self, initial: &FairPlayMessage) -> Result<FairPlayChallenge, FairPlayProviderError>;

    /// Cryptographically authenticate the sender's complete M3 and return
    /// opaque per-exchange state. The RTSP layer constructs the M4 echo from
    /// the exact authenticated M3 bytes after this method succeeds.
    fn finish(
        &self,
        initial: &FairPlayMessage,
        challenge: &FairPlayChallenge,
        key_message: &FairPlayMessage,
    ) -> Result<FairPlayKeys, FairPlayProviderError>;

    /// Return the independently authorized implementation of the proprietary
    /// SAP ekey unwrap. The default stream resolver composes this with the
    /// repository's independently implemented type-110 SHA-512 KDF.
    ///
    /// The SETUP eiv is still required and validated by the resolver, but is
    /// not part of the type-110 stream KDF.
    fn key_unwrapper(&self) -> Option<&dyn FairPlayKeyUnwrapper> {
        None
    }

    /// Resolve stream-specific AES key/IV. Providers that supply a key
    /// unwrapper get the standard type-110 KDF automatically; they still own
    /// M1/M2/M3 authentication and must not return a masked ekey as a key.
    fn resolve_stream_keys(
        &self,
        key_message: &[u8; 164],
        session_context: &(dyn Any + Send + Sync),
        ekey: Option<&[u8; 72]>,
        eiv: Option<&[u8; 16]>,
        pair_verify_shared_secret: Option<&[u8; 32]>,
        mix_pair_verify_shared_secret: bool,
        stream_connection_id: u64,
    ) -> Result<FairPlayStreamKeys, FairPlayProviderError> {
        let ekey = ekey.ok_or(FairPlayProviderError::InvalidMessage)?;
        // SETUP's eiv is required by the negotiated request contract, but the
        // type-110 stream KDF derives its own CTR IV from the FairPlay key.
        let _setup_eiv = eiv.ok_or(FairPlayProviderError::InvalidMessage)?;
        let unwrapper = self
            .key_unwrapper()
            .ok_or(FairPlayProviderError::KeyUnwrapUnavailable)?;
        derive_fairplay_stream_keys(
            unwrapper,
            key_message,
            session_context,
            ekey,
            pair_verify_shared_secret,
            mix_pair_verify_shared_secret,
            stream_connection_id,
        )
    }
}

/// Backend boundary for a native or dynamically loaded authorized SAP SDK.
///
/// Implementations own SDK/library handles and must make shutdown safe after
/// successful initialization. If initialize() fails partway through, the
/// backend is responsible for rolling back its own partial initialization.
pub trait FairPlayProviderBackend: Send + Sync {
    /// Initialize the native SDK and return its provider. If initialization
    /// fails after acquiring native resources, the runtime calls shutdown
    /// to roll back partial initialization.
    fn initialize(&self) -> Result<Arc<dyn FairPlaySapProvider>, FairPlayProviderError>;

    /// Release SDK-global resources. Must be safe after partial initialization
    /// and should be idempotent. Called after the runtime drops its provider
    /// reference and receiver sessions have stopped.
    fn shutdown(&self) -> Result<(), FairPlayProviderError>;
}

/// A provider that has passed startup validation and owns its SDK lifetime.
pub struct FairPlayProviderRuntime {
    provider: Option<Arc<dyn FairPlaySapProvider>>,
    backend: Option<Arc<dyn FairPlayProviderBackend>>,
}

impl FairPlayProviderRuntime {
    pub fn initialize(
        provider: Arc<dyn FairPlaySapProvider>,
    ) -> Result<Self, FairPlayProviderError> {
        provider.validate_configuration()?;
        Ok(Self {
            provider: Some(provider),
            backend: None,
        })
    }

    /// Initialize the SDK backend, validate its provider, and retain the
    /// backend until the receiver has stopped all client sessions.
    pub fn initialize_with_backend(
        backend: Arc<dyn FairPlayProviderBackend>,
    ) -> Result<Self, FairPlayProviderError> {
        let provider = match backend.initialize() {
            Ok(provider) => provider,
            Err(error) => {
                if let Err(shutdown_error) = backend.shutdown() {
                    tracing::warn!(
                        error = %shutdown_error,
                        "FairPlay SDK shutdown failed after backend initialization error"
                    );
                }
                return Err(error);
            }
        };
        if let Err(error) = provider.validate_configuration() {
            // The provider may hold native SDK objects. Release its final
            // runtime-owned reference before asking the backend to shut down.
            drop(provider);
            if let Err(shutdown_error) = backend.shutdown() {
                tracing::warn!(
                    error = %shutdown_error,
                    "FairPlay SDK shutdown failed after provider validation error"
                );
            }
            return Err(error);
        }
        Ok(Self {
            provider: Some(provider),
            backend: Some(backend),
        })
    }

    pub(crate) fn provider(&self) -> Arc<dyn FairPlaySapProvider> {
        Arc::clone(
            self.provider
                .as_ref()
                .expect("runtime provider is present until drop"),
        )
    }
}

impl Drop for FairPlayProviderRuntime {
    fn drop(&mut self) {
        // Release the runtime's provider reference before shutting down the
        // SDK. The server must already have stopped all provider users.
        self.provider.take();
        if let Some(backend) = self.backend.take() {
            if let Err(error) = backend.shutdown() {
                tracing::warn!(error = %error, "FairPlay SDK shutdown failed");
            }
        }
    }
}

impl std::fmt::Debug for FairPlayProviderRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FairPlayProviderRuntime")
            .field("provider", &"[CONFIGURED]")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum FairPlayProviderError {
    Unavailable,
    KeyUnwrapUnavailable,
    UnsupportedMode(u8),
    InvalidMessage,
    AuthenticationFailed,
    Internal(String),
}

/// Stable, non-secret classification suitable for UI and telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FairPlayProviderFailureClass {
    NotConfigured,
    MissingCapability,
    UnsupportedMode,
    InvalidPeerMessage,
    Authentication,
    Internal,
}

impl FairPlayProviderError {
    pub fn failure_class(&self) -> FairPlayProviderFailureClass {
        match self {
            Self::Unavailable => FairPlayProviderFailureClass::NotConfigured,
            Self::KeyUnwrapUnavailable => FairPlayProviderFailureClass::MissingCapability,
            Self::UnsupportedMode(_) => FairPlayProviderFailureClass::UnsupportedMode,
            Self::InvalidMessage => FairPlayProviderFailureClass::InvalidPeerMessage,
            Self::AuthenticationFailed => FairPlayProviderFailureClass::Authentication,
            Self::Internal(_) => FairPlayProviderFailureClass::Internal,
        }
    }

    /// Whether retrying the same request without changing configuration or
    /// peer input could plausibly succeed. Authentication failures are not
    /// retried automatically to avoid replaying untrusted exchanges.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Unavailable | Self::Internal(_))
    }
}

/// Readiness information safe to expose in logs and application status UI.
/// It intentionally does not claim that an SDK license is valid unless the
/// provider's own validation has positively established that fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairPlayProviderReadiness {
    Ready,
    NotConfigured,
    MissingKeyUnwrapper,
    UnsupportedOrInvalidConfiguration,
    AuthenticationRejected,
    InternalFailure,
}

impl FairPlayProviderRuntime {
    pub fn readiness(&self) -> FairPlayProviderReadiness {
        match self
            .provider
            .as_ref()
            .expect("runtime provider is present until drop")
            .validate_configuration()
        {
            Ok(()) => FairPlayProviderReadiness::Ready,
            Err(FairPlayProviderError::Unavailable) => FairPlayProviderReadiness::NotConfigured,
            Err(FairPlayProviderError::KeyUnwrapUnavailable) => {
                FairPlayProviderReadiness::MissingKeyUnwrapper
            }
            Err(
                FairPlayProviderError::UnsupportedMode(_) | FairPlayProviderError::InvalidMessage,
            ) => FairPlayProviderReadiness::UnsupportedOrInvalidConfiguration,
            Err(FairPlayProviderError::AuthenticationFailed) => {
                FairPlayProviderReadiness::AuthenticationRejected
            }
            Err(FairPlayProviderError::Internal(_)) => FairPlayProviderReadiness::InternalFailure,
        }
    }
}

impl std::fmt::Display for FairPlayProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => write!(formatter, "no FairPlay SAP provider is configured"),
            Self::KeyUnwrapUnavailable => write!(
                formatter,
                "FairPlay SAP provider has no authorized ekey unwrapper configured"
            ),
            Self::UnsupportedMode(mode) => {
                write!(formatter, "FairPlay SAP mode {mode} is unsupported")
            }
            Self::InvalidMessage => write!(formatter, "FairPlay SAP message is invalid"),
            Self::AuthenticationFailed => write!(formatter, "FairPlay SAP authentication failed"),
            Self::Internal(_) => write!(formatter, "FairPlay SAP provider internal error"),
        }
    }
}

impl std::fmt::Debug for FairPlayProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("Unavailable"),
            Self::KeyUnwrapUnavailable => formatter.write_str("KeyUnwrapUnavailable"),
            Self::UnsupportedMode(mode) => formatter
                .debug_tuple("UnsupportedMode")
                .field(mode)
                .finish(),
            Self::InvalidMessage => formatter.write_str("InvalidMessage"),
            Self::AuthenticationFailed => formatter.write_str("AuthenticationFailed"),
            Self::Internal(_) => formatter.write_str("Internal([REDACTED])"),
        }
    }
}

impl std::error::Error for FairPlayProviderError {}

pub fn parse_message(body: &[u8]) -> Result<FairPlayMessage, FairPlayParseError> {
    if body.len() < 16 {
        return Err(FairPlayParseError::TooShort);
    }
    if &body[..4] != b"FPLY" {
        return Err(FairPlayParseError::InvalidMagic);
    }

    // Packed FPLY header: signature[0..4], major[4], minor[5], phase[6].
    if body[4] != 3 {
        return Err(FairPlayParseError::UnsupportedMajorVersion(body[4]));
    }

    if body[5] != 1 {
        return Err(FairPlayParseError::UnsupportedMinorVersion(body[5]));
    }
    if body[7] != 0 {
        return Err(FairPlayParseError::InvalidHeaderReservedByte(body[7]));
    }

    let declared_payload_length =
        u32::from_be_bytes(body[8..12].try_into().expect("four-byte length field")) as usize;
    let actual_payload_length = body.len() - 12;
    if declared_payload_length != actual_payload_length {
        return Err(FairPlayParseError::InvalidPayloadLength {
            declared: declared_payload_length,
            actual: actual_payload_length,
        });
    }

    let phase = body[6];
    match phase {
        1 => {
            if body.len() != 16 {
                return Err(FairPlayParseError::InvalidInitialLength(body.len()));
            }
            if body[12] != 0x02 || body[13] != 0x00 || body[15] != 0xbb {
                return Err(FairPlayParseError::InvalidInitialPayload);
            }
            Ok(FairPlayMessage {
                phase: MessagePhase::Initial,
                initial_parameters: Some(
                    body[12..16].try_into().expect("four-byte initial payload"),
                ),
                initial_capabilities: Some(body[14]),
                challenge_mode: None,
                challenge: None,
                key_mode: None,
                key_label: None,
                local_sap: None,
                key_response: None,
                acknowledgement: None,
                body: Zeroizing::new(body.to_vec()),
            })
        }
        2 => {
            if body.len() != 142 {
                return Err(FairPlayParseError::InvalidChallengeLength(body.len()));
            }
            if body[12] != 0x02 {
                return Err(FairPlayParseError::InvalidChallengePayload);
            }
            let mode = body[13];
            if mode > 3 {
                return Err(FairPlayParseError::UnsupportedChallengeMode(mode));
            }
            Ok(FairPlayMessage {
                phase: MessagePhase::Challenge,
                initial_parameters: None,
                initial_capabilities: None,
                challenge_mode: Some(mode),
                challenge: Some(Zeroizing::new(
                    body[14..142]
                        .try_into()
                        .expect("128-byte FairPlay challenge"),
                )),
                key_mode: None,
                key_label: None,
                local_sap: None,
                key_response: None,
                acknowledgement: None,
                body: Zeroizing::new(body.to_vec()),
            })
        }
        3 => {
            if body.len() != 164 {
                return Err(FairPlayParseError::InvalidKeyMessageLength(body.len()));
            }
            let mode = body[12];
            if mode > 3 {
                return Err(FairPlayParseError::UnsupportedKeyMessageMode(mode));
            }
            Ok(FairPlayMessage {
                phase: MessagePhase::KeyMessage,
                initial_parameters: None,
                initial_capabilities: None,
                challenge_mode: None,
                challenge: None,
                key_mode: Some(mode),
                key_label: Some(
                    body[13..16]
                        .try_into()
                        .expect("three-byte FairPlay M3 label"),
                ),
                local_sap: Some(Zeroizing::new(
                    body[16..144]
                        .try_into()
                        .expect("128-byte FairPlay local SAP"),
                )),
                key_response: Some(Zeroizing::new(
                    body[144..164]
                        .try_into()
                        .expect("20-byte FairPlay key response"),
                )),
                acknowledgement: None,
                body: Zeroizing::new(body.to_vec()),
            })
        }
        4 => {
            if body.len() != 32 {
                return Err(FairPlayParseError::InvalidAcknowledgementLength(body.len()));
            }
            Ok(FairPlayMessage {
                phase: MessagePhase::Acknowledgement,
                initial_parameters: None,
                initial_capabilities: None,
                challenge_mode: None,
                challenge: None,
                key_mode: None,
                key_label: None,
                local_sap: None,
                key_response: None,
                acknowledgement: Some(Zeroizing::new(
                    body[12..32]
                        .try_into()
                        .expect("20-byte FairPlay acknowledgement"),
                )),
                body: Zeroizing::new(body.to_vec()),
            })
        }
        other => Err(FairPlayParseError::UnsupportedPhase(other)),
    }
}

/// Build the receiver's 142-byte phase-2 challenge record.
///
/// This frames challenge bytes selected and generated by the configured
/// authorized provider; framing alone does not establish authenticity.
pub fn build_m2(mode: u8, challenge: &[u8; 128]) -> [u8; 142] {
    let mut record = [0u8; 142];
    record[..4].copy_from_slice(b"FPLY");
    record[4..8].copy_from_slice(&[3, 1, 2, 0]);
    record[8..12].copy_from_slice(&130u32.to_be_bytes());
    record[12] = 2;
    record[13] = mode;
    record[14..].copy_from_slice(challenge);
    record
}

/// Build the receiver's 32-byte phase-4 acknowledgement record.
///
/// The caller must only invoke this after independently validating phase 3.
/// Framing an acknowledgement is not proof that the sender was authenticated.
pub fn build_m4(acknowledgement: &[u8; 20]) -> [u8; 32] {
    let mut record = [0u8; 32];
    record[..4].copy_from_slice(b"FPLY");
    record[4..8].copy_from_slice(&[3, 1, 4, 0]);
    record[8..12].copy_from_slice(&20u32.to_be_bytes());
    record[12..].copy_from_slice(acknowledgement);
    record
}

/// Build the receiver acknowledgement from the exact M3 response tail.
/// Call only after the configured provider has authenticated the complete M3.
pub fn build_m4_from_m3(authenticated_m3: &[u8; 164]) -> [u8; 32] {
    let acknowledgement: &[u8; 20] = authenticated_m3[144..164]
        .try_into()
        .expect("M3 response tail is exactly 20 bytes");
    build_m4(acknowledgement)
}

#[derive(Debug, Default)]
pub struct FairPlaySession {
    initial_parameters: Option<[u8; 4]>,
    challenge_sent: bool,
    key_message: Option<Zeroizing<Vec<u8>>>,
    challenge_mode: Option<u8>,
    challenge: Option<Zeroizing<[u8; 128]>>,
}

impl FairPlaySession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn accept(&mut self, message: FairPlayMessage) -> Result<FairPlayState, String> {
        match message.phase {
            MessagePhase::Initial => {
                if self.initial_parameters.is_some() {
                    return Err("FairPlay initial message was already received".to_owned());
                }
                self.initial_parameters = message.initial_parameters;
                Ok(FairPlayState::AwaitingChallenge)
            }
            MessagePhase::Challenge | MessagePhase::Acknowledgement => {
                return Err(format!(
                    "FairPlay phase {} is receiver-originated",
                    message.phase as u8
                ));
            }
            MessagePhase::KeyMessage => {
                if self.initial_parameters.is_none() {
                    return Err("FairPlay key message received before initial message".to_owned());
                }
                if !self.challenge_sent {
                    return Err(
                        "FairPlay key message received before receiver challenge".to_owned()
                    );
                }
                if self.key_message.is_some() {
                    return Err("FairPlay key message was already received".to_owned());
                }
                let received_mode = message
                    .key_mode
                    .ok_or_else(|| "FairPlay M3 did not contain a parsed mode".to_owned())?;
                if Some(received_mode) != self.challenge_mode {
                    return Err(format!(
                        "FairPlay M3 mode {received_mode} does not match negotiated mode {:?}",
                        self.challenge_mode
                    ));
                }
                self.key_message = Some(message.body);
                Ok(FairPlayState::KeyMessageReceivedUnverified)
            }
        }
    }

    /// Raw four-byte M1 payload.
    pub fn initial_parameters(&self) -> Option<[u8; 4]> {
        self.initial_parameters
    }

    /// Sender capability mask advertised in byte 14 of the M1 payload.
    pub fn initial_capabilities(&self) -> Option<u8> {
        self.initial_parameters.map(|parameters| parameters[2])
    }

    /// Record the phase-2 challenge selected by the configured provider.
    pub fn mark_challenge_sent(&mut self, mode: u8, challenge: [u8; 128]) -> Result<(), String> {
        if self.initial_parameters.is_none() {
            return Err("FairPlay challenge cannot be sent before initial message".to_owned());
        }
        if self.challenge_sent {
            return Err("FairPlay challenge was already sent".to_owned());
        }
        if mode > 3 {
            return Err(format!("unsupported FairPlay challenge mode {mode}"));
        }
        self.challenge_mode = Some(mode);
        self.challenge = Some(Zeroizing::new(challenge));
        self.challenge_sent = true;
        Ok(())
    }

    pub fn has_key_message(&self) -> bool {
        self.key_message.is_some()
    }

    pub fn challenge_mode(&self) -> Option<u8> {
        self.challenge_mode
    }

    pub fn challenge(&self) -> Option<&[u8; 128]> {
        self.challenge.as_deref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FairPlayState {
    AwaitingChallenge,
    /// M3 passed structural and mode checks, but SAP authentication is pending.
    KeyMessageReceivedUnverified,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoStreamKeyProvider;

    impl FairPlaySapProvider for NoStreamKeyProvider {
        fn begin(&self, _: &FairPlayMessage) -> Result<FairPlayChallenge, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn finish(
            &self,
            _: &FairPlayMessage,
            _: &FairPlayChallenge,
            _: &FairPlayMessage,
        ) -> Result<FairPlayKeys, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }
    }

    #[test]
    fn provider_configuration_requires_an_authorized_stream_key_path() {
        assert!(matches!(
            NoStreamKeyProvider.validate_configuration(),
            Err(FairPlayProviderError::KeyUnwrapUnavailable)
        ));
        assert!(ResolverTestProvider.validate_configuration().is_ok());
    }

    struct CustomResolverProvider;

    impl FairPlaySapProvider for CustomResolverProvider {
        fn validate_configuration(&self) -> Result<(), FairPlayProviderError> {
            // A provider-owned resolver may be ready without exposing the
            // default proprietary ekey-unwrapper interface.
            Ok(())
        }

        fn begin(&self, _: &FairPlayMessage) -> Result<FairPlayChallenge, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn finish(
            &self,
            _: &FairPlayMessage,
            _: &FairPlayChallenge,
            _: &FairPlayMessage,
        ) -> Result<FairPlayKeys, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn resolve_stream_keys(
            &self,
            _: &[u8; 164],
            _: &(dyn Any + Send + Sync),
            _: Option<&[u8; 72]>,
            _: Option<&[u8; 16]>,
            _: Option<&[u8; 32]>,
            _: bool,
            _: u64,
        ) -> Result<FairPlayStreamKeys, FairPlayProviderError> {
            Ok(FairPlayStreamKeys {
                key: Zeroizing::new([0xA5; 16]),
                iv: Zeroizing::new([0x5A; 16]),
            })
        }
    }

    struct TestProviderBackend {
        initialize_calls: std::sync::atomic::AtomicUsize,
        shutdown_calls: std::sync::atomic::AtomicUsize,
        provider: Arc<dyn FairPlaySapProvider>,
        fail_initialize: bool,
    }

    impl FairPlayProviderBackend for TestProviderBackend {
        fn initialize(&self) -> Result<Arc<dyn FairPlaySapProvider>, FairPlayProviderError> {
            self.initialize_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_initialize {
                return Err(FairPlayProviderError::Internal(
                    "mock partial initialization failure".into(),
                ));
            }
            Ok(Arc::clone(&self.provider))
        }

        fn shutdown(&self) -> Result<(), FairPlayProviderError> {
            self.shutdown_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn provider_errors_have_stable_failure_classification() {
        assert_eq!(
            FairPlayProviderError::AuthenticationFailed.failure_class(),
            FairPlayProviderFailureClass::Authentication
        );
        assert_eq!(
            FairPlayProviderError::KeyUnwrapUnavailable.failure_class(),
            FairPlayProviderFailureClass::MissingCapability
        );
        assert!(!FairPlayProviderError::AuthenticationFailed.is_retryable());
        assert!(FairPlayProviderError::Internal("opaque".into()).is_retryable());
    }

    #[test]
    fn provider_backend_is_shutdown_when_validation_fails() {
        let backend = Arc::new(TestProviderBackend {
            initialize_calls: std::sync::atomic::AtomicUsize::new(0),
            shutdown_calls: std::sync::atomic::AtomicUsize::new(0),
            provider: Arc::new(NoStreamKeyProvider),
            fail_initialize: false,
        });
        let result = FairPlayProviderRuntime::initialize_with_backend(backend.clone());
        assert!(matches!(
            result,
            Err(FairPlayProviderError::KeyUnwrapUnavailable)
        ));
        assert_eq!(
            backend
                .initialize_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            backend
                .shutdown_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[test]
    fn provider_backend_stays_alive_until_runtime_is_dropped() {
        let backend = Arc::new(TestProviderBackend {
            initialize_calls: std::sync::atomic::AtomicUsize::new(0),
            shutdown_calls: std::sync::atomic::AtomicUsize::new(0),
            provider: Arc::new(CustomResolverProvider),
            fail_initialize: false,
        });
        let runtime = FairPlayProviderRuntime::initialize_with_backend(backend.clone())
            .expect("backend provider validates");
        assert_eq!(
            backend
                .initialize_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            backend
                .shutdown_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        drop(runtime);
        assert_eq!(
            backend
                .shutdown_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[test]
    fn provider_backend_is_shutdown_after_partial_initialization_failure() {
        let backend = Arc::new(TestProviderBackend {
            initialize_calls: std::sync::atomic::AtomicUsize::new(0),
            shutdown_calls: std::sync::atomic::AtomicUsize::new(0),
            provider: Arc::new(CustomResolverProvider),
            fail_initialize: true,
        });
        let result = FairPlayProviderRuntime::initialize_with_backend(backend.clone());
        assert!(matches!(result, Err(FairPlayProviderError::Internal(_))));
        assert_eq!(
            backend
                .initialize_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            backend
                .shutdown_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    struct DropOrderProvider(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for DropOrderProvider {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    impl FairPlaySapProvider for DropOrderProvider {
        fn validate_configuration(&self) -> Result<(), FairPlayProviderError> {
            // This test provider shares its drop counter with the backend.
            Ok(())
        }
        fn begin(&self, _: &FairPlayMessage) -> Result<FairPlayChallenge, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }
        fn finish(
            &self,
            _: &FairPlayMessage,
            _: &FairPlayChallenge,
            _: &FairPlayMessage,
        ) -> Result<FairPlayKeys, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }
    }
    struct RejectingDropOrderProvider(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for RejectingDropOrderProvider {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    impl FairPlaySapProvider for RejectingDropOrderProvider {
        fn validate_configuration(&self) -> Result<(), FairPlayProviderError> {
            Err(FairPlayProviderError::KeyUnwrapUnavailable)
        }
        fn begin(&self, _: &FairPlayMessage) -> Result<FairPlayChallenge, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }
        fn finish(
            &self,
            _: &FairPlayMessage,
            _: &FairPlayChallenge,
            _: &FairPlayMessage,
        ) -> Result<FairPlayKeys, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }
    }
    struct DropOrderBackend {
        provider_dropped: Arc<std::sync::atomic::AtomicUsize>,
        shutdown_observed_drop: std::sync::atomic::AtomicBool,
        validation_error: bool,
    }
    impl FairPlayProviderBackend for DropOrderBackend {
        fn initialize(&self) -> Result<Arc<dyn FairPlaySapProvider>, FairPlayProviderError> {
            if self.validation_error {
                Ok(Arc::new(RejectingDropOrderProvider(Arc::clone(
                    &self.provider_dropped,
                ))))
            } else {
                Ok(Arc::new(DropOrderProvider(Arc::clone(
                    &self.provider_dropped,
                ))))
            }
        }
        fn shutdown(&self) -> Result<(), FairPlayProviderError> {
            self.shutdown_observed_drop.store(
                self.provider_dropped
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == 1,
                std::sync::atomic::Ordering::SeqCst,
            );
            Ok(())
        }
    }

    #[test]
    fn provider_reference_is_dropped_before_backend_shutdown() {
        let backend = Arc::new(DropOrderBackend {
            provider_dropped: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            shutdown_observed_drop: std::sync::atomic::AtomicBool::new(false),
            validation_error: false,
        });
        let runtime = FairPlayProviderRuntime::initialize_with_backend(backend.clone())
            .expect("provider initializes");
        drop(runtime);
        assert_eq!(
            backend
                .provider_dropped
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(
            backend
                .shutdown_observed_drop
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[test]
    fn provider_reference_is_dropped_before_shutdown_when_validation_fails() {
        let backend = Arc::new(DropOrderBackend {
            provider_dropped: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            shutdown_observed_drop: std::sync::atomic::AtomicBool::new(false),
            validation_error: true,
        });
        let result = FairPlayProviderRuntime::initialize_with_backend(backend.clone());
        assert!(matches!(
            result,
            Err(FairPlayProviderError::KeyUnwrapUnavailable)
        ));
        assert_eq!(
            backend
                .provider_dropped
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(
            backend
                .shutdown_observed_drop
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[test]
    fn provider_runtime_rejects_incomplete_provider_before_startup() {
        let result = FairPlayProviderRuntime::initialize(Arc::new(NoStreamKeyProvider));
        assert!(matches!(
            result,
            Err(FairPlayProviderError::KeyUnwrapUnavailable)
        ));
    }

    #[test]
    fn provider_runtime_accepts_provider_owned_stream_resolver() {
        let runtime = FairPlayProviderRuntime::initialize(Arc::new(CustomResolverProvider))
            .expect("custom resolver validates its own complete path");
        let debug = format!("{runtime:?}");
        assert!(debug.contains("[CONFIGURED]"));
        assert!(!debug.contains("CustomResolverProvider"));
        let keys = CustomResolverProvider
            .resolve_stream_keys(&[0; 164], &(), None, None, None, false, 9)
            .expect("provider-owned resolver supplies stream material");
        assert_eq!(keys.key.as_slice(), &[0xA5; 16]);
        assert_eq!(keys.iv.as_slice(), &[0x5A; 16]);
    }

    #[test]
    fn stream_key_resolution_fails_closed_by_default() {
        let mut ekey = [0u8; 72];
        ekey[..4].copy_from_slice(b"FPLY");
        ekey[4..8].copy_from_slice(&[1, 2, 1, 0]);
        ekey[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        ekey[32..36].copy_from_slice(&16u32.to_be_bytes());
        let eiv = [0u8; 16];
        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        let result = NoStreamKeyProvider.resolve_stream_keys(
            &m3,
            &(),
            Some(&ekey),
            Some(&eiv),
            None,
            false,
            1,
        );
        assert!(matches!(
            result,
            Err(FairPlayProviderError::KeyUnwrapUnavailable)
        ));
    }

    fn initial_message(capabilities: u8) -> Vec<u8> {
        let mut body = vec![0u8; 16];
        body[..4].copy_from_slice(b"FPLY");
        body[4] = 3;
        body[5] = 1;
        body[6] = 1;
        body[8..12].copy_from_slice(&4u32.to_be_bytes());
        body[12..16].copy_from_slice(&[0x02, 0x00, capabilities, 0xbb]);
        body
    }

    fn key_message() -> Vec<u8> {
        let mut body = vec![0u8; 164];
        body[..4].copy_from_slice(b"FPLY");
        body[4] = 3;
        body[5] = 1;
        body[6] = 3;
        body[8..12].copy_from_slice(&152u32.to_be_bytes());
        body[12] = 3;
        body[13..16].copy_from_slice(&[0x8f, 0x1a, 0x9c]);
        body
    }

    #[test]
    fn parses_72_byte_fairplay_ekey_record_without_claiming_unwrap() {
        let mut record = [0u8; FairPlayEkeyRecord::LEN];
        record[..4].copy_from_slice(b"FPLY");
        record[4..8].copy_from_slice(&[1, 2, 1, 0]);
        record[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        record[16..32].copy_from_slice(&[0x11; 16]);
        record[32..36].copy_from_slice(&16u32.to_be_bytes());
        record[36..56].copy_from_slice(&[0x22; 20]);
        record[56..72].copy_from_slice(&[0x33; 16]);

        let parsed = FairPlayEkeyRecord::parse(&record).unwrap();
        assert_eq!(parsed.raw_key_length, 16);
        assert_eq!(parsed.mask.as_slice(), &[0x11; 16]);
        assert_eq!(parsed.mac.as_slice(), &[0x22; 20]);
        assert_eq!(parsed.wrapped_key.as_slice(), &[0x33; 16]);
        // Parsing exposes only opaque ekey fields. It must not offer a helper
        // that XORs mask and wrapped bytes and presents the result as a key:
        // the provider must authenticate the MAC and perform the real unwrap.
    }

    #[test]
    fn rejects_malformed_fairplay_ekey_records() {
        assert_eq!(
            FairPlayEkeyRecord::parse(&[0u8; 71]).unwrap_err(),
            FairPlayEkeyError::InvalidLength(71)
        );

        let mut record = [0u8; 72];
        record[..4].copy_from_slice(b"FPLY");
        record[4..8].copy_from_slice(&[1, 2, 1, 0]);
        record[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        record[32..36].copy_from_slice(&15u32.to_be_bytes());
        assert_eq!(
            FairPlayEkeyRecord::parse(&record).unwrap_err(),
            FairPlayEkeyError::UnsupportedRawKeyLength(15)
        );
    }

    struct TestKeyUnwrapper;

    impl FairPlayKeyUnwrapper for TestKeyUnwrapper {
        fn unwrap_key(
            &self,
            request: &FairPlayKeyUnwrapRequest<'_>,
        ) -> Result<Zeroizing<[u8; 16]>, FairPlayProviderError> {
            assert_eq!(request.ekey().raw_key_length, 16);
            assert_eq!(request.key_message()[12], 3);
            Ok(Zeroizing::new([0x5a; 16]))
        }
    }

    #[test]
    fn ekey_helper_validates_record_then_delegates_to_unwrapper() {
        let mut ekey = [0u8; 72];
        ekey[..4].copy_from_slice(b"FPLY");
        ekey[4..8].copy_from_slice(&[1, 2, 1, 0]);
        ekey[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        ekey[32..36].copy_from_slice(&16u32.to_be_bytes());

        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;

        let key = unwrap_fairplay_ekey(&TestKeyUnwrapper, &m3, &(), &ekey, None, false)
            .expect("test unwrapper receives validated request");
        assert_eq!(key.as_slice(), &[0x5a; 16]);

        ekey[0] = b'X';
        assert!(matches!(
            unwrap_fairplay_ekey(&TestKeyUnwrapper, &m3, &(), &ekey, None, false),
            Err(FairPlayProviderError::InvalidMessage)
        ));
    }

    struct RejectingKeyUnwrapper;

    impl FairPlayKeyUnwrapper for RejectingKeyUnwrapper {
        fn unwrap_key(
            &self,
            _request: &FairPlayKeyUnwrapRequest<'_>,
        ) -> Result<Zeroizing<[u8; 16]>, FairPlayProviderError> {
            // A production implementation must return this on an invalid
            // ekey MAC; the resolver must never derive stream keys afterward.
            Err(FairPlayProviderError::AuthenticationFailed)
        }
    }

    #[test]
    fn ekey_authentication_failure_propagates_without_deriving_stream_keys() {
        let mut ekey = [0u8; 72];
        ekey[..4].copy_from_slice(b"FPLY");
        ekey[4..8].copy_from_slice(&[1, 2, 1, 0]);
        ekey[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        ekey[32..36].copy_from_slice(&16u32.to_be_bytes());

        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;

        assert!(matches!(
            unwrap_fairplay_ekey(&RejectingKeyUnwrapper, &m3, &(), &ekey, None, false),
            Err(FairPlayProviderError::AuthenticationFailed)
        ));
        assert!(matches!(
            derive_fairplay_stream_keys(&RejectingKeyUnwrapper, &m3, &(), &ekey, None, false, 7,),
            Err(FairPlayProviderError::AuthenticationFailed)
        ));
    }

    struct RejectingResolverTestProvider;

    static REJECTING_KEY_UNWRAPPER: RejectingKeyUnwrapper = RejectingKeyUnwrapper;

    impl FairPlaySapProvider for RejectingResolverTestProvider {
        fn begin(
            &self,
            _initial: &FairPlayMessage,
        ) -> Result<FairPlayChallenge, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn finish(
            &self,
            _initial: &FairPlayMessage,
            _challenge: &FairPlayChallenge,
            _key_message: &FairPlayMessage,
        ) -> Result<FairPlayKeys, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn key_unwrapper(&self) -> Option<&dyn FairPlayKeyUnwrapper> {
            Some(&REJECTING_KEY_UNWRAPPER)
        }
    }

    #[test]
    fn provider_default_stream_resolver_propagates_ekey_authentication_failure() {
        let provider = RejectingResolverTestProvider;
        let mut ekey = [0u8; 72];
        ekey[..4].copy_from_slice(b"FPLY");
        ekey[4..8].copy_from_slice(&[1, 2, 1, 0]);
        ekey[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        ekey[32..36].copy_from_slice(&16u32.to_be_bytes());

        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        let setup_eiv = [0x44; 16];

        assert!(matches!(
            provider.resolve_stream_keys(&m3, &(), Some(&ekey), Some(&setup_eiv), None, false, 7,),
            Err(FairPlayProviderError::AuthenticationFailed)
        ));
    }

    #[test]
    fn fairplay_stream_resolver_derives_legacy_and_mixed_material() {
        let mut ekey = [0u8; 72];
        ekey[..4].copy_from_slice(b"FPLY");
        ekey[4..8].copy_from_slice(&[1, 2, 1, 0]);
        ekey[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        ekey[32..36].copy_from_slice(&16u32.to_be_bytes());
        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;

        let legacy =
            derive_fairplay_stream_keys(&TestKeyUnwrapper, &m3, &(), &ekey, None, false, 7)
                .expect("legacy key resolution");
        let expected_legacy =
            super::super::mirror_crypto::derive_legacy_mirror_stream_key_material(&[0x5a; 16], 7);
        assert_eq!(legacy.key.as_slice(), expected_legacy.key());
        assert_eq!(legacy.iv.as_slice(), expected_legacy.iv());

        let secret = [0x33; 32];
        let mixed =
            derive_fairplay_stream_keys(&TestKeyUnwrapper, &m3, &(), &ekey, Some(&secret), true, 7)
                .expect("Pair-Verify mixed key resolution");
        let expected_mixed =
            super::super::mirror_crypto::derive_mirror_stream_key_material(&[0x5a; 16], &secret, 7);
        assert_eq!(mixed.key.as_slice(), expected_mixed.key());
        assert_eq!(mixed.iv.as_slice(), expected_mixed.iv());

        assert!(matches!(
            derive_fairplay_stream_keys(&TestKeyUnwrapper, &m3, &(), &ekey, None, true, 7),
            Err(FairPlayProviderError::InvalidMessage)
        ));
    }

    struct ResolverTestProvider;

    static TEST_KEY_UNWRAPPER: TestKeyUnwrapper = TestKeyUnwrapper;

    impl FairPlaySapProvider for ResolverTestProvider {
        fn begin(
            &self,
            _initial: &FairPlayMessage,
        ) -> Result<FairPlayChallenge, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn finish(
            &self,
            _initial: &FairPlayMessage,
            _challenge: &FairPlayChallenge,
            _key_message: &FairPlayMessage,
        ) -> Result<FairPlayKeys, FairPlayProviderError> {
            Err(FairPlayProviderError::Unavailable)
        }

        fn key_unwrapper(&self) -> Option<&dyn FairPlayKeyUnwrapper> {
            Some(&TEST_KEY_UNWRAPPER)
        }
    }

    #[test]
    fn sap_provider_default_resolver_uses_unwrapper_and_requires_setup_eiv() {
        let provider = ResolverTestProvider;
        let mut ekey = [0u8; 72];
        ekey[..4].copy_from_slice(b"FPLY");
        ekey[4..8].copy_from_slice(&[1, 2, 1, 0]);
        ekey[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        ekey[32..36].copy_from_slice(&16u32.to_be_bytes());

        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;

        assert!(matches!(
            provider.resolve_stream_keys(&m3, &(), Some(&ekey), None, None, false, 7),
            Err(FairPlayProviderError::InvalidMessage)
        ));

        let setup_eiv = [0x44; 16];
        let keys = provider
            .resolve_stream_keys(&m3, &(), Some(&ekey), Some(&setup_eiv), None, false, 7)
            .expect("default resolver delegates unwrap and derives legacy stream keys");
        let expected =
            super::super::mirror_crypto::derive_legacy_mirror_stream_key_material(&[0x5a; 16], 7);
        assert_eq!(keys.key.as_slice(), expected.key());
        assert_eq!(keys.iv.as_slice(), expected.iv());
    }

    #[test]
    fn unwrap_request_requires_valid_m3_and_mix_secret() {
        let mut raw_ekey = [0u8; FairPlayEkeyRecord::LEN];
        raw_ekey[..4].copy_from_slice(b"FPLY");
        raw_ekey[4..8].copy_from_slice(&[1, 2, 1, 0]);
        raw_ekey[8..12].copy_from_slice(&0x3cu32.to_be_bytes());
        raw_ekey[32..36].copy_from_slice(&16u32.to_be_bytes());
        let ekey = FairPlayEkeyRecord::parse(&raw_ekey).unwrap();
        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;

        let missing_mix_secret = FairPlayKeyUnwrapRequest::new(&m3, &ekey, &(), None, true);
        assert!(matches!(
            missing_mix_secret,
            Err(FairPlayProviderError::InvalidMessage)
        ));

        let request = FairPlayKeyUnwrapRequest::new(&m3, &ekey, &(), None, false)
            .expect("valid legacy unwrap request");
        assert!(!request.mix_pair_verify_shared_secret);

        let mut wrong_phase = m3;
        wrong_phase[6] = 1;
        assert!(matches!(
            FairPlayKeyUnwrapRequest::new(&wrong_phase, &ekey, &(), None, false),
            Err(FairPlayProviderError::InvalidMessage)
        ));
    }

    #[test]
    fn builds_protocol_framing_for_m2_and_m4() {
        let challenge = [0x5au8; 128];
        let m2 = build_m2(3, &challenge);
        assert_eq!(&m2[..12], b"FPLY\x03\x01\x02\x00\x00\x00\x00\x82");
        assert_eq!(m2[12], 2);
        assert_eq!(m2[13], 3);
        assert_eq!(&m2[14..], &challenge);
        let parsed_m2 = parse_message(&m2).unwrap();
        assert_eq!(parsed_m2.phase, MessagePhase::Challenge);
        assert_eq!(parsed_m2.challenge_mode, Some(3));
        assert_eq!(parsed_m2.challenge.as_deref(), Some(&challenge));

        let acknowledgement = [0xa5u8; 20];
        let m4 = build_m4(&acknowledgement);
        assert_eq!(&m4[..12], b"FPLY\x03\x01\x04\x00\x00\x00\x00\x14");
        assert_eq!(&m4[12..], &acknowledgement);
        let parsed_m4 = parse_message(&m4).unwrap();
        assert_eq!(parsed_m4.phase, MessagePhase::Acknowledgement);
        assert_eq!(parsed_m4.acknowledgement.as_deref(), Some(&acknowledgement));
    }

    #[test]
    fn m4_echoes_the_authenticated_m3_response_tail() {
        let mut m3 = [0u8; 164];
        m3[..4].copy_from_slice(b"FPLY");
        m3[4..8].copy_from_slice(&[3, 1, 3, 0]);
        m3[8..12].copy_from_slice(&152u32.to_be_bytes());
        m3[12] = 3;
        m3[144..164].copy_from_slice(&[0xA7; 20]);

        let m4 = build_m4_from_m3(&m3);
        assert_eq!(&m4[..12], b"FPLY\x03\x01\x04\x00\x00\x00\x00\x14");
        assert_eq!(&m4[12..], &[0xA7; 20]);
    }

    #[test]
    fn rejects_receiver_originated_records_as_inbound_session_messages() {
        let mut session = FairPlaySession::new();
        let m2 = parse_message(&build_m2(3, &[0u8; 128])).unwrap();
        assert_eq!(
            session.accept(m2).unwrap_err(),
            "FairPlay phase 2 is receiver-originated"
        );
    }

    #[test]
    fn parses_initial_message_and_preserves_all_parameters() {
        let message = parse_message(&initial_message(3)).expect("initial FairPlay message");
        assert_eq!(message.phase, MessagePhase::Initial);
        assert_eq!(message.initial_parameters, Some([0x02, 0x00, 3, 0xbb]));
        assert_eq!(message.initial_capabilities, Some(3));
        assert_eq!(message.body.len(), 16);
    }

    #[test]
    fn parses_observed_iphone_phase1_capability_payload() {
        let mut body = initial_message(2);
        body[12..16].copy_from_slice(&[0x02, 0x00, 0x02, 0xbb]);
        let message = parse_message(&body).expect("observed iPhone phase-1 message");
        assert_eq!(message.initial_parameters, Some([0x02, 0x00, 0x02, 0xbb]));
        assert_eq!(message.initial_capabilities, Some(2));
    }

    #[test]
    fn parses_all_m3_fields_without_conflating_authentication_and_structure() {
        let mut body = key_message();
        body[12] = 3;
        body[13..16].copy_from_slice(&[0x8f, 0x1a, 0x9c]);
        for (index, byte) in body[16..144].iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(17).wrapping_add(9);
        }
        body[144..164].copy_from_slice(&[0xd3; 20]);

        let message = parse_message(&body).expect("well-formed M3");
        assert_eq!(message.phase, MessagePhase::KeyMessage);
        assert_eq!(message.key_mode, Some(3));
        assert_eq!(message.key_label, Some([0x8f, 0x1a, 0x9c]));
        assert_eq!(
            message.local_sap.as_deref(),
            Some(body[16..144].try_into().expect("128-byte local SAP"))
        );
        assert_eq!(message.key_response.as_deref(), Some(&[0xd3; 20]));
        assert_eq!(message.body.as_slice(), body.as_slice());

        // Parsing proves framing and field boundaries only. Provider
        // authentication remains a separate, mandatory state transition.
        let mut session = FairPlaySession::new();
        session
            .accept(parse_message(&initial_message(3)).unwrap())
            .unwrap();
        session.mark_challenge_sent(3, [0x55; 128]).unwrap();
        assert_eq!(
            session.accept(message).unwrap(),
            FairPlayState::KeyMessageReceivedUnverified
        );
    }

    #[test]
    fn m3_mode_and_label_are_not_accepted_as_authentication_proof() {
        let mut session = FairPlaySession::new();
        session
            .accept(parse_message(&initial_message(3)).unwrap())
            .unwrap();
        session.mark_challenge_sent(3, [0x66; 128]).unwrap();
        let mut m3 = key_message();
        m3[13..16].copy_from_slice(&[0xff, 0xff, 0xff]);
        let parsed = parse_message(&m3).expect("label is opaque framing data");
        assert_eq!(parsed.key_label, Some([0xff, 0xff, 0xff]));
        assert_eq!(
            session.accept(parsed).unwrap(),
            FairPlayState::KeyMessageReceivedUnverified
        );
    }

    #[test]
    fn rejects_duplicate_m1_and_challenge_transitions() {
        let mut session = FairPlaySession::new();
        session
            .accept(parse_message(&initial_message(3)).unwrap())
            .unwrap();
        assert!(
            session
                .accept(parse_message(&initial_message(3)).unwrap())
                .unwrap_err()
                .contains("already received")
        );

        let mut empty = FairPlaySession::new();
        assert!(
            empty
                .mark_challenge_sent(3, [0x11; 128])
                .unwrap_err()
                .contains("before initial")
        );
        empty
            .accept(parse_message(&initial_message(3)).unwrap())
            .unwrap();
        empty.mark_challenge_sent(3, [0x11; 128]).unwrap();
        assert!(
            empty
                .mark_challenge_sent(3, [0x22; 128])
                .unwrap_err()
                .contains("already sent")
        );
    }

    #[test]
    fn rejects_m2_with_unsupported_mode() {
        let mut body = build_m2(3, &[0x5a; 128]);
        body[13] = 4;
        assert_eq!(
            parse_message(&body).unwrap_err(),
            FairPlayParseError::UnsupportedChallengeMode(4)
        );
    }

    #[test]
    fn rejects_m3_mode_mismatch_without_poisoning_the_active_exchange() {
        let mut session = FairPlaySession::new();
        session
            .accept(parse_message(&initial_message(3)).unwrap())
            .expect("M1 accepted");
        session
            .mark_challenge_sent(3, [0x6b; 128])
            .expect("mode-3 challenge recorded");

        let mut wrong_mode = key_message();
        wrong_mode[12] = 1;
        let error = session
            .accept(parse_message(&wrong_mode).unwrap())
            .expect_err("M3 must use the negotiated M2 mode");
        assert!(error.contains("does not match negotiated mode"));
        assert!(!session.has_key_message());

        let valid_mode = key_message();
        assert_eq!(
            session
                .accept(parse_message(&valid_mode).unwrap())
                .expect("valid M3 remains acceptable after a rejected mismatch"),
            FairPlayState::KeyMessageReceivedUnverified
        );
        assert!(session.has_key_message());
    }

    #[test]
    fn rejects_m3_before_m2_and_duplicate_m3_records() {
        let mut without_challenge = FairPlaySession::new();
        without_challenge
            .accept(parse_message(&initial_message(3)).unwrap())
            .expect("M1 accepted");
        assert!(
            without_challenge
                .accept(parse_message(&key_message()).unwrap())
                .unwrap_err()
                .contains("before receiver challenge")
        );

        let mut complete_prefix = FairPlaySession::new();
        complete_prefix
            .accept(parse_message(&initial_message(3)).unwrap())
            .expect("M1 accepted");
        complete_prefix
            .mark_challenge_sent(3, [0x7c; 128])
            .expect("M2 recorded");
        complete_prefix
            .accept(parse_message(&key_message()).unwrap())
            .expect("first M3 accepted structurally");
        assert!(
            complete_prefix
                .accept(parse_message(&key_message()).unwrap())
                .unwrap_err()
                .contains("already received")
        );
    }

    #[test]
    fn rejects_truncated_and_extended_fairplay_records() {
        let m1 = initial_message(3);
        let m2 = build_m2(3, &[0x5a; 128]);
        let m3 = key_message();
        let m4 = build_m4(&[0xa5; 20]);

        for (record, expected_len) in [
            (m1.as_slice(), 16usize),
            (m2.as_slice(), 142usize),
            (m3.as_slice(), 164usize),
            (m4.as_slice(), 32usize),
        ] {
            assert!(parse_message(&record[..expected_len - 1]).is_err());
            let mut extended = record.to_vec();
            extended.push(0);
            assert!(parse_message(&extended).is_err());
        }
    }

    #[test]
    fn accepts_structural_m3_without_claiming_sap_authentication() {
        let mut session = FairPlaySession::new();
        session
            .accept(parse_message(&initial_message(3)).unwrap())
            .unwrap();
        session.mark_challenge_sent(3, [0x5a; 128]).unwrap();

        let state = session
            .accept(parse_message(&key_message()).unwrap())
            .unwrap();
        assert_eq!(state, FairPlayState::KeyMessageReceivedUnverified);
        assert!(session.has_key_message());
    }

    #[test]
    fn rejects_m3_when_mode_does_not_match_the_negotiated_m2_mode() {
        let mut session = FairPlaySession::new();
        let initial = parse_message(&initial_message(3)).unwrap();
        session.accept(initial).unwrap();
        session.mark_challenge_sent(3, [0x5a; 128]).unwrap();

        let mut mismatched = key_message();
        mismatched[12] = 2;
        let parsed = parse_message(&mismatched).unwrap();
        assert!(
            session
                .accept(parsed)
                .unwrap_err()
                .contains("does not match")
        );
        assert!(!session.has_key_message());
    }

    #[test]
    fn fairplay_negotiation_state_is_isolated_between_sessions() {
        let mut first = FairPlaySession::new();
        let mut second = FairPlaySession::new();

        first
            .accept(parse_message(&initial_message(3)).unwrap())
            .expect("first session accepts its own M1");
        second
            .accept(parse_message(&initial_message(3)).unwrap())
            .expect("second session accepts its own M1");

        let first_challenge = [0x11; 128];
        let second_challenge = [0x22; 128];
        first
            .mark_challenge_sent(3, first_challenge)
            .expect("first session records its challenge");
        second
            .mark_challenge_sent(3, second_challenge)
            .expect("second session records its challenge");

        assert_eq!(first.challenge(), Some(&first_challenge));
        assert_eq!(second.challenge(), Some(&second_challenge));

        let m3 = parse_message(&key_message()).expect("well-formed M3");
        assert_eq!(
            first.accept(m3.clone()).unwrap(),
            FairPlayState::KeyMessageReceivedUnverified
        );
        assert!(
            first
                .accept(m3.clone())
                .unwrap_err()
                .contains("already received"),
            "replaying M3 on the same session must be rejected"
        );

        // The same wire bytes are not a replay across independent control
        // connections: each connection owns a distinct negotiation state.
        assert_eq!(
            second.accept(m3.clone()).unwrap(),
            FairPlayState::KeyMessageReceivedUnverified
        );
        assert!(
            second.accept(m3).unwrap_err().contains("already received"),
            "the second session must independently reject its own replay"
        );

        assert!(first.has_key_message());
        assert!(second.has_key_message());
    }
}

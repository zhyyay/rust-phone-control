//! Guarded text framing over an already authenticated and encrypted stream.
//!
//! This module deliberately does not implement cryptography or pairing. A concrete
//! stream adapter must complete mutual authentication, encryption, peer-identity
//! verification, replay protection, and key lifecycle before implementing
//! `AuthenticatedEncryptedStream`. Do not implement this trait for a plaintext
//! TCP stream or an unauthenticated TLS connection.

use std::io::{self, Read, Write};

use super::pairing::PairingAuthorization;
use super::text_frame::{TextFrameError, read_text_frame, write_text_frame};
use super::text_protocol::{
    TEXT_PROTOCOL_VERSION, TextProtocolError, TextProtocolMessage, TextRequest,
};

/// Contract for a transport whose peer has already been authenticated and whose
/// bytes are protected by an authenticated-encryption protocol.
pub trait AuthenticatedEncryptedStream: Read + Write {
    /// Stable, non-empty identity for the authenticated remote peer (for example,
    /// a verified public-key fingerprint). This is metadata, not a trust decision.
    fn authenticated_peer_identity(&self) -> &str;

    /// Must be true only after the adapter has verified the peer and completed
    /// its encrypted-session handshake.
    fn is_peer_authenticated(&self) -> bool;

    /// Close the transport in both directions and release its connection resources.
    fn shutdown(&mut self) -> io::Result<()>;
}

#[derive(Debug)]
pub enum SecureTextChannelError {
    AuthenticationRequired,
    PeerIdentityMismatch,
    PairingRevoked,
    MissingPeerIdentity,
    Frame(TextFrameError),
    InvalidProtocol(TextProtocolError),
    TransportShutdown(io::Error),
}

impl std::fmt::Display for SecureTextChannelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthenticationRequired => {
                formatter.write_str("text channel requires an authenticated encrypted peer session")
            }
            Self::PeerIdentityMismatch => formatter
                .write_str("authenticated peer identity does not match the approved companion"),
            Self::PairingRevoked => {
                formatter.write_str("companion pairing authorization has been revoked")
            }
            Self::MissingPeerIdentity => {
                formatter.write_str("authenticated peer identity must not be empty")
            }
            Self::Frame(error) => write!(formatter, "text channel frame failed: {error}"),
            Self::InvalidProtocol(error) => {
                write!(
                    formatter,
                    "text channel protocol validation failed: {error}"
                )
            }
            Self::TransportShutdown(error) => {
                write!(formatter, "text transport shutdown failed: {error}")
            }
        }
    }
}

impl std::error::Error for SecureTextChannelError {}

impl From<TextFrameError> for SecureTextChannelError {
    fn from(error: TextFrameError) -> Self {
        Self::Frame(error)
    }
}

impl From<io::Error> for SecureTextChannelError {
    fn from(error: io::Error) -> Self {
        Self::TransportShutdown(error)
    }
}

impl From<TextProtocolError> for SecureTextChannelError {
    fn from(error: TextProtocolError) -> Self {
        Self::InvalidProtocol(error)
    }
}

/// A framed text channel that refuses streams without an authenticated peer.
///
/// The wrapper does not establish trust itself; it requires both the transport
/// adapter's authentication result and a live local-pairing authorization, then
/// validates protocol messages at the channel boundary.
pub struct SecureTextChannel<S> {
    stream: S,
    peer_identity: String,
    authorization: PairingAuthorization,
}

impl<S: AuthenticatedEncryptedStream> SecureTextChannel<S> {
    pub fn new(
        stream: S,
        authorization: PairingAuthorization,
    ) -> Result<Self, SecureTextChannelError> {
        if !stream.is_peer_authenticated() {
            return Err(SecureTextChannelError::AuthenticationRequired);
        }

        let peer_identity = stream.authenticated_peer_identity().trim().to_owned();
        if peer_identity.is_empty() {
            return Err(SecureTextChannelError::MissingPeerIdentity);
        }
        if authorization.fingerprint() != peer_identity {
            return Err(SecureTextChannelError::PeerIdentityMismatch);
        }
        if !authorization.is_valid() {
            return Err(SecureTextChannelError::PairingRevoked);
        }

        Ok(Self {
            stream,
            peer_identity,
            authorization,
        })
    }

    pub fn peer_identity(&self) -> &str {
        &self.peer_identity
    }

    /// Send a validated request to the authenticated companion.
    pub fn send_text(&mut self, request: &TextRequest) -> Result<(), SecureTextChannelError> {
        self.ensure_authorized()?;
        request.validate()?;
        write_text_frame(
            &mut self.stream,
            &TextProtocolMessage::SendText(request.clone()),
        )?;
        Ok(())
    }

    /// Receive one frame and validate its protocol version and request identity.
    pub fn receive(&mut self) -> Result<TextProtocolMessage, SecureTextChannelError> {
        self.ensure_authorized()?;
        let message = read_text_frame(&mut self.stream)?;
        match &message {
            TextProtocolMessage::SendText(request) => request.validate()?,
            TextProtocolMessage::Result(response) => {
                if response.version != TEXT_PROTOCOL_VERSION {
                    return Err(TextProtocolError::UnsupportedVersion(response.version).into());
                }
                if response.request_id == 0 {
                    return Err(TextProtocolError::InvalidRequestId.into());
                }
                if response
                    .message
                    .as_ref()
                    .is_some_and(|value| value.len() > super::text_protocol::MAX_TEXT_PAYLOAD_BYTES)
                {
                    return Err(TextProtocolError::PayloadTooLarge {
                        actual: response.message.as_ref().map_or(0, String::len),
                        maximum: super::text_protocol::MAX_TEXT_PAYLOAD_BYTES,
                    }
                    .into());
                }
            }
        }
        Ok(message)
    }

    fn ensure_authorized(&self) -> Result<(), SecureTextChannelError> {
        if self.authorization.is_valid() {
            Ok(())
        } else {
            Err(SecureTextChannelError::PairingRevoked)
        }
    }

    /// Close the authenticated transport and release its connection resources.
    /// Consuming the channel prevents accidental reuse after shutdown.
    pub fn shutdown(mut self) -> Result<(), SecureTextChannelError> {
        self.stream.shutdown()?;
        Ok(())
    }

    /// Return the underlying authenticated stream to its owner for custom
    /// transport lifecycle management. The caller becomes responsible for shutdown.
    pub fn into_inner(self) -> S {
        self.stream
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Cursor, Read, Write};

    use super::{AuthenticatedEncryptedStream, SecureTextChannel, SecureTextChannelError};
    use crate::input::pairing::{
        CompanionIdentity, CompanionTrustStore, PairingCoordinator, PairingDecision,
    };
    use crate::input::text_frame::write_text_frame;
    use crate::input::text_protocol::{TextProtocolMessage, TextRequest, TextResponse};

    #[derive(Default)]
    struct TestTrustStore(HashMap<String, String>);

    impl CompanionTrustStore for TestTrustStore {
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

    fn approved_authorization() -> super::PairingAuthorization {
        let identity = CompanionIdentity {
            device_id: "ios-test-device".into(),
            display_name: "Test iPhone".into(),
            fingerprint: "ed25519:ab12".into(),
        };
        let mut coordinator = PairingCoordinator::new(TestTrustStore::default());
        let PairingDecision::ApprovalRequired(request) = coordinator
            .request_pairing(identity.clone())
            .expect("first pairing request")
        else {
            panic!("new test peer must require approval");
        };
        coordinator
            .approve(request.request_id)
            .expect("approve test peer");
        coordinator
            .authorize_peer(&identity)
            .expect("authorized peer")
    }

    struct TestStream {
        cursor: Cursor<Vec<u8>>,
        authenticated: bool,
        identity: &'static str,
        shutdown: bool,
    }

    impl Read for TestStream {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.cursor.read(buffer)
        }
    }

    impl Write for TestStream {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.cursor.write(buffer)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.cursor.flush()
        }
    }

    impl AuthenticatedEncryptedStream for TestStream {
        fn authenticated_peer_identity(&self) -> &str {
            self.identity
        }

        fn is_peer_authenticated(&self) -> bool {
            self.authenticated
        }

        fn shutdown(&mut self) -> std::io::Result<()> {
            self.shutdown = true;
            Ok(())
        }
    }

    #[test]
    fn refuses_untrusted_streams() {
        let stream = TestStream {
            cursor: Cursor::new(Vec::new()),
            authenticated: false,
            identity: "ed25519:ab12",
            shutdown: false,
        };
        assert!(matches!(
            SecureTextChannel::new(stream, approved_authorization()),
            Err(SecureTextChannelError::AuthenticationRequired)
        ));
    }

    #[test]
    fn refuses_missing_peer_identity() {
        let stream = TestStream {
            cursor: Cursor::new(Vec::new()),
            authenticated: true,
            identity: "  ",
            shutdown: false,
        };
        assert!(matches!(
            SecureTextChannel::new(stream, approved_authorization()),
            Err(SecureTextChannelError::MissingPeerIdentity)
        ));
    }

    #[test]
    fn accepts_only_explicitly_authenticated_streams() {
        let stream = TestStream {
            cursor: Cursor::new(Vec::new()),
            authenticated: true,
            identity: "ed25519:ab12",
            shutdown: false,
        };
        let channel = SecureTextChannel::new(stream, approved_authorization())
            .expect("authenticated and locally approved stream");
        assert_eq!(channel.peer_identity(), "ed25519:ab12");
    }

    #[test]
    fn rejects_authenticated_peer_with_different_approved_fingerprint() {
        let stream = TestStream {
            cursor: Cursor::new(Vec::new()),
            authenticated: true,
            identity: "ed25519:attacker",
            shutdown: false,
        };
        assert!(matches!(
            SecureTextChannel::new(stream, approved_authorization()),
            Err(SecureTextChannelError::PeerIdentityMismatch)
        ));
    }

    #[test]
    fn validates_inbound_frames_before_returning_them() {
        let mut bytes = Vec::new();
        write_text_frame(
            &mut bytes,
            &TextProtocolMessage::SendText(TextRequest::new(3, "你好")),
        )
        .expect("encode request");

        let stream = TestStream {
            cursor: Cursor::new(bytes),
            authenticated: true,
            identity: "ed25519:ab12",
            shutdown: false,
        };
        let mut channel = SecureTextChannel::new(stream, approved_authorization())
            .expect("authenticated and locally approved stream");
        assert_eq!(
            channel.receive().expect("valid inbound request"),
            TextProtocolMessage::SendText(TextRequest::new(3, "你好"))
        );

        let mut bytes = Vec::new();
        write_text_frame(
            &mut bytes,
            &TextProtocolMessage::Result(TextResponse::accepted(0)),
        )
        .expect("encode invalid response");
        let stream = TestStream {
            cursor: Cursor::new(bytes),
            authenticated: true,
            identity: "ed25519:ab12",
            shutdown: false,
        };
        let mut channel = SecureTextChannel::new(stream, approved_authorization())
            .expect("authenticated and locally approved stream");
        assert!(matches!(
            channel.receive(),
            Err(SecureTextChannelError::InvalidProtocol(_))
        ));
    }

    #[test]
    fn sends_validated_unicode_request() {
        let stream = TestStream {
            cursor: Cursor::new(Vec::new()),
            authenticated: true,
            identity: "ed25519:ab12",
            shutdown: false,
        };
        let mut channel = SecureTextChannel::new(stream, approved_authorization())
            .expect("authenticated and locally approved stream");
        channel
            .send_text(&TextRequest::new(8, "繁體中文"))
            .expect("send text");
        let stream = channel.into_inner();
        assert!(!stream.cursor.into_inner().is_empty());
    }

    #[test]
    fn revoking_companion_disables_an_existing_text_channel() {
        let identity = CompanionIdentity {
            device_id: "ios-test-device".into(),
            display_name: "Test iPhone".into(),
            fingerprint: "ed25519:ab12".into(),
        };
        let mut coordinator = PairingCoordinator::new(TestTrustStore::default());
        let PairingDecision::ApprovalRequired(request) = coordinator
            .request_pairing(identity.clone())
            .expect("first pairing request")
        else {
            panic!("new test peer must require approval");
        };
        coordinator
            .approve(request.request_id)
            .expect("approve test peer");
        let authorization = coordinator
            .authorize_peer(&identity)
            .expect("authorized peer");
        let stream = TestStream {
            cursor: Cursor::new(Vec::new()),
            authenticated: true,
            identity: "ed25519:ab12",
            shutdown: false,
        };
        let mut channel =
            SecureTextChannel::new(stream, authorization).expect("approved authenticated stream");

        assert!(
            coordinator
                .revoke(&identity.device_id)
                .expect("revoke peer")
        );
        assert!(matches!(
            channel.send_text(&TextRequest::new(9, "must not send")),
            Err(SecureTextChannelError::PairingRevoked)
        ));
        assert!(matches!(
            channel.receive(),
            Err(SecureTextChannelError::PairingRevoked)
        ));
    }

    #[test]
    fn shutdown_closes_underlying_transport() {
        let stream = TestStream {
            cursor: Cursor::new(Vec::new()),
            authenticated: true,
            identity: "ed25519:ab12",
            shutdown: false,
        };
        let channel = SecureTextChannel::new(stream, approved_authorization())
            .expect("authenticated and locally approved stream");
        channel.shutdown().expect("transport shutdown succeeds");
    }


}
//! Versioned message types for a future paired-companion Unicode text channel.
//!
//! This module defines the wire contract only. It does not open a socket or
//! provide authentication. A production transport must use an authenticated,
//! encrypted session and must never expose this protocol to an untrusted LAN.

use serde::{Deserialize, Serialize};

/// Current companion text protocol version.
pub const TEXT_PROTOCOL_VERSION: u16 = 1;

/// Maximum UTF-8 payload size accepted by one text request.
pub const MAX_TEXT_PAYLOAD_BYTES: usize = 16 * 1024;

/// Versioned message exchanged with a paired companion application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TextProtocolMessage {
    SendText(TextRequest),
    Result(TextResponse),
}

/// A single Unicode text insertion request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextRequest {
    pub version: u16,
    pub request_id: u64,
    pub text: String,
}

impl TextRequest {
    pub fn new(request_id: u64, text: impl Into<String>) -> Self {
        Self {
            version: TEXT_PROTOCOL_VERSION,
            request_id,
            text: text.into(),
        }
    }

    /// Validate version, request identity, and UTF-8 payload size before dispatch.
    pub fn validate(&self) -> Result<(), TextProtocolError> {
        if self.version != TEXT_PROTOCOL_VERSION {
            return Err(TextProtocolError::UnsupportedVersion(self.version));
        }
        if self.request_id == 0 {
            return Err(TextProtocolError::InvalidRequestId);
        }
        if self.text.is_empty() {
            return Err(TextProtocolError::EmptyText);
        }
        if self.text.len() > MAX_TEXT_PAYLOAD_BYTES {
            return Err(TextProtocolError::PayloadTooLarge {
                actual: self.text.len(),
                maximum: MAX_TEXT_PAYLOAD_BYTES,
            });
        }
        Ok(())
    }
}

/// Acknowledgement for a text insertion request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextResponse {
    pub version: u16,
    pub request_id: u64,
    pub accepted: bool,
    pub message: Option<String>,
}

impl TextResponse {
    pub fn accepted(request_id: u64) -> Self {
        Self {
            version: TEXT_PROTOCOL_VERSION,
            request_id,
            accepted: true,
            message: None,
        }
    }

    pub fn rejected(request_id: u64, message: impl Into<String>) -> Self {
        Self {
            version: TEXT_PROTOCOL_VERSION,
            request_id,
            accepted: false,
            message: Some(message.into()),
        }
    }
}

/// Validation failures for the companion text protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextProtocolError {
    UnsupportedVersion(u16),
    InvalidRequestId,
    EmptyText,
    PayloadTooLarge { actual: usize, maximum: usize },
}

impl std::fmt::Display for TextProtocolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedVersion(version) => {
                write!(formatter, "unsupported text protocol version: {version}")
            }
            Self::InvalidRequestId => formatter.write_str("text request ID must be non-zero"),
            Self::EmptyText => formatter.write_str("text request must not be empty"),
            Self::PayloadTooLarge { actual, maximum } => {
                write!(
                    formatter,
                    "text payload is {actual} bytes; maximum is {maximum}"
                )
            }
        }
    }
}

impl std::error::Error for TextProtocolError {}

#[cfg(test)]
mod tests {
    use super::{
        MAX_TEXT_PAYLOAD_BYTES, TEXT_PROTOCOL_VERSION, TextProtocolError, TextProtocolMessage,
        TextRequest, TextResponse,
    };

    #[test]
    fn validates_and_round_trips_unicode_text() {
        let request = TextRequest::new(7, "你好，iPhone 👋");
        request.validate().expect("valid Unicode request");

        let encoded = serde_json::to_string(&TextProtocolMessage::SendText(request.clone()))
            .expect("serialize request");
        let decoded: TextProtocolMessage =
            serde_json::from_str(&encoded).expect("deserialize request");

        assert_eq!(decoded, TextProtocolMessage::SendText(request));
    }

    #[test]
    fn rejects_unknown_version_zero_id_and_empty_text() {
        let mut request = TextRequest::new(1, "hello");
        request.version = TEXT_PROTOCOL_VERSION + 1;
        assert_eq!(
            request.validate(),
            Err(TextProtocolError::UnsupportedVersion(
                TEXT_PROTOCOL_VERSION + 1
            ))
        );

        request.version = TEXT_PROTOCOL_VERSION;
        request.request_id = 0;
        assert_eq!(request.validate(), Err(TextProtocolError::InvalidRequestId));

        request.request_id = 1;
        request.text.clear();
        assert_eq!(request.validate(), Err(TextProtocolError::EmptyText));
    }

    #[test]
    fn enforces_payload_limit_in_utf8_bytes() {
        let request = TextRequest::new(2, "你".repeat(MAX_TEXT_PAYLOAD_BYTES / 3 + 1));
        assert!(matches!(
            request.validate(),
            Err(TextProtocolError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn response_preserves_request_id_and_result() {
        let accepted = TextResponse::accepted(42);
        assert_eq!(accepted.request_id, 42);
        assert!(accepted.accepted);

        let rejected = TextResponse::rejected(42, "no active text field");
        assert_eq!(rejected.request_id, 42);
        assert!(!rejected.accepted);
        assert_eq!(rejected.message.as_deref(), Some("no active text field"));
    }
}

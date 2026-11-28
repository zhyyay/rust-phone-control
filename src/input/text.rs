//! Unicode text input is intentionally separate from USB HID key events.
//!
//! A BLE HID keyboard transports key usages, modifiers, and key state. It cannot
//! represent arbitrary Unicode text or perform system-wide iOS text injection.
//! A future companion-app/LAN transport may implement this trait for text fields
//! owned by that companion app.

use std::fmt;

/// Whether a backend can inject Unicode text (as distinct from physical keys).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnicodeTextCapability {
    Unsupported,
    Supported,
}

/// Failure returned by a Unicode text transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnicodeTextError {
    /// The selected backend has no Unicode text channel.
    Unsupported,
    /// The transport rejected the text payload.
    Transport(String),
}

impl fmt::Display for UnicodeTextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                formatter.write_str("Unicode text input is not supported by this backend")
            }
            Self::Transport(message) => {
                write!(formatter, "Unicode text transport failed: {message}")
            }
        }
    }
}

impl std::error::Error for UnicodeTextError {}

/// Sends Unicode text through a text-capable transport.
///
/// Implementations must preserve the supplied UTF-8 text. They must not
/// reinterpret Unicode scalar values as USB HID usage IDs.
pub trait UnicodeTextTransport: Send + Sync {
    fn capability(&self) -> UnicodeTextCapability;

    fn send_text(&self, text: &str) -> Result<(), UnicodeTextError>;
}

/// Explicit unsupported implementation used until a real text channel exists.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedUnicodeTextTransport;

impl UnicodeTextTransport for UnsupportedUnicodeTextTransport {
    fn capability(&self) -> UnicodeTextCapability {
        UnicodeTextCapability::Unsupported
    }

    fn send_text(&self, _text: &str) -> Result<(), UnicodeTextError> {
        Err(UnicodeTextError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        UnicodeTextCapability, UnicodeTextError, UnicodeTextTransport,
        UnsupportedUnicodeTextTransport,
    };

    #[test]
    fn unsupported_transport_reports_capability_and_rejects_unicode() {
        let transport = UnsupportedUnicodeTextTransport;

        assert_eq!(transport.capability(), UnicodeTextCapability::Unsupported);
        assert_eq!(
            transport.send_text("你好，iPhone"),
            Err(UnicodeTextError::Unsupported)
        );
    }

    #[test]
    fn unsupported_transport_rejects_ascii_too_instead_of_faking_hid_text() {
        let transport = UnsupportedUnicodeTextTransport;

        assert_eq!(
            transport.send_text("hello"),
            Err(UnicodeTextError::Unsupported)
        );
    }
}

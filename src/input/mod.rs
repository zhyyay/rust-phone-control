//! Platform-independent input types shared by desktop capture and device backends.

pub mod ble;
pub mod event;
pub mod pairing;
pub mod secure_text;
pub mod text;
pub mod text_frame;
pub mod text_protocol;
pub mod text_session;
pub mod trust_store;

/// Unified transport-independent HID contract.
pub use ::hid;

pub use event::{InputEvent, KeyModifiers, MouseButtons};
pub use text::{
    UnicodeTextCapability, UnicodeTextError, UnicodeTextTransport, UnsupportedUnicodeTextTransport,
};

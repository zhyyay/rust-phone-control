//! Platform-independent input types shared by desktop capture and device backends.

pub mod ble;
pub mod event;
pub mod text;
pub mod text_protocol;

pub use event::{InputEvent, KeyModifiers, MouseButtons};
pub use text::{
    UnicodeTextCapability, UnicodeTextError, UnicodeTextTransport, UnsupportedUnicodeTextTransport,
};

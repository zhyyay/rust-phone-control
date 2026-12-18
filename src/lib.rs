pub mod ictrl;
pub mod input;
pub mod ocr;
#[cfg(windows)]
pub mod platform;
pub use ictrl::{IctrlClient, IctrlProbe};

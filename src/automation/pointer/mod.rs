//! OpenCV-based visual pointer detection.
mod cursor_detector;

pub use cursor_detector::{CursorDetection, detect_cursor_in_file, detect_cursor_in_file_near};

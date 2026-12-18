//! Shared game-automation primitives. Game-specific rules belong in game crates.
pub mod color;
pub mod coordinate;
pub mod frame;
pub mod geometry;

pub use color::{ColorBounds, ColorRegion, find_green_regions};
pub use coordinate::{NormalizedPoint, normalize_point};
pub use frame::GameFrame;
pub use geometry::Rect;

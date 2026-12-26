#![forbid(unsafe_code)]

//! Single terminal view identity, viewport geometry, and grid/PTY
//! synchronization.

pub mod geometry;
pub mod id;
pub mod rect;
pub mod sync;

pub use geometry::ViewMetrics;
pub use geometry::ViewMousePosition;
pub use geometry::ViewViewport;
pub use geometry::compute_gutter_width;
pub use geometry::fitted_cell_pitch;
pub use geometry::font_grid_pixel;
pub use geometry::terminal_cell_pitch;
pub use geometry::terminal_columns;
pub use geometry::view_grid_dimensions;
pub use id::ViewId;
pub use rect::ViewRect;
#[cfg(feature = "pty")]
pub use sync::ViewGridStamp;
#[cfg(feature = "pty")]
pub use sync::ViewSyncOutcome;
pub use sync::apply_grid;
pub use sync::matches_grid;
#[cfg(feature = "pty")]
pub use sync::pty_geometry;
#[cfg(feature = "pty")]
pub use sync::retry_view_pty_size;
#[cfg(feature = "pty")]
pub use sync::sync_view_cell_dimensions;
#[cfg(feature = "pty")]
pub use sync::sync_view_grid;
pub use sync::update_cell_dimensions;

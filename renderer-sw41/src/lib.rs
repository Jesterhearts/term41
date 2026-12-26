#![deny(unsafe_code)]

//! Software rendering for startup and for sessions without GPU rendering.

#[cfg(feature = "window")]
#[macro_use]
extern crate log;

mod startup;

pub use startup::DragPreviewImage;
pub use startup::DragPreviewImages;
pub use startup::FrameResult;
#[cfg(feature = "window")]
pub use startup::ImeCursorTracker;
pub use startup::Painter;
#[cfg(feature = "window")]
pub use startup::PresentError;
#[cfg(feature = "window")]
pub use startup::StartupPresenter;
pub use startup::drag_preview;
#[cfg(feature = "window")]
pub use startup::startup_grid_dimensions;

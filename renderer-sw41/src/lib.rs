#![forbid(unsafe_code)]

//! Software rendering for startup and for sessions without GPU rendering.

#[macro_use]
extern crate log;

mod startup;

pub use startup::DragPreviewImage;
pub use startup::DragPreviewImages;
pub use startup::StartupPresenter;
pub use startup::drag_preview;
pub use startup::startup_grid_dimensions;

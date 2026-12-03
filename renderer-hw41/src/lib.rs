//! GPU rendering for terminal snapshots using wgpu.

#[macro_use]
extern crate log;

mod renderer;

pub use renderer::AcquiredFrame;
pub use renderer::PreparedRenderer;
pub use renderer::Renderer;
pub use renderer::WindowControls;

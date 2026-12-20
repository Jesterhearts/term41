//! Native operations needed to snapshot client-owned graphics buffers.

#[cfg(any(target_os = "macos", windows))]
mod mapped;
#[cfg(windows)]
pub use mapped::delete_on_close;
#[cfg(windows)]
pub use mapped::open_temporary;
#[cfg(any(target_os = "macos", windows))]
pub use mapped::snapshot;

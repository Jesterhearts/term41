//! Native operations needed to snapshot client-owned graphics buffers.

#[cfg(any(target_os = "macos", windows, test))]
mod mapped;
#[cfg(target_os = "macos")]
pub use mapped::SharedMemoryCleanup;
#[cfg(windows)]
pub use mapped::delete_on_close;
#[cfg(windows)]
pub use mapped::open_temporary;
#[cfg(any(target_os = "macos", windows))]
pub use mapped::snapshot;
#[cfg(target_os = "macos")]
pub use mapped::snapshot_with_cleanup;

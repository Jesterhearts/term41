//! Helpers for borrowing foreign X11 and Wayland handles on Linux.
//!
//! Callers pass raw display and window handles owned by winit or another
//! windowing host. The unsafe constructors return non-owning connections or
//! proxies that require the caller to keep the owning display or window alive
//! until after the returned handle, any clones of its underlying connection or
//! backend (including event queues), and any derived proxies drop.

#![deny(unsafe_code)]

#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod wayland;
#[cfg(all(target_os = "linux", feature = "x11"))]
pub mod x11;

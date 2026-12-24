//! Desktop notifications. Keep native identifiers opaque to callers.
//!
//! Closing an ID from another service or an earlier connection is a no-op.
//! Showing with such an ID creates a new notification.

use std::num::NonZeroUsize;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::Id;
#[cfg(target_os = "linux")]
pub use linux::Service;

#[cfg(any(target_os = "macos", windows))]
mod native;
#[cfg(any(target_os = "macos", windows))]
pub use native::Id;
#[cfg(any(target_os = "macos", windows))]
pub use native::Service;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod fallback;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub use fallback::Id;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub use fallback::Service;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Features the delivery backend can request. Desktop policy can still
/// suppress individual alerts or controls.
pub enum Capabilities {
    Text,
    ImagesAndClose,
    Interactive,
}

pub fn capabilities() -> Capabilities {
    #[cfg(target_os = "linux")]
    return Capabilities::Interactive;
    #[cfg(windows)]
    return Capabilities::ImagesAndClose;
    #[cfg(target_os = "macos")]
    if native::bundled() {
        Capabilities::ImagesAndClose
    } else {
        Capabilities::Text
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    return Capabilities::Text;
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

#[derive(Default)]
pub struct Banner {
    pub title: String,
    pub body: String,
    pub urgency: Urgency,
    pub icon_name: Option<String>,
    pub icon: Option<Icon>,
    pub buttons: Vec<String>,
    pub report: bool,
    pub timeout_ms: Option<i32>,
}

pub struct Icon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct Event {
    pub id: Id,
    pub kind: EventKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventKind {
    Closed,
    Activated,
    /// The one-based index of the button.
    Button(NonZeroUsize),
}

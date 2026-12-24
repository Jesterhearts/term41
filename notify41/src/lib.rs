//! Desktop notifications. Keep native identifiers opaque to callers.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::Id;
#[cfg(target_os = "linux")]
pub use linux::Service;

#[cfg(not(target_os = "linux"))]
mod native;
#[cfg(not(target_os = "linux"))]
pub use native::Id;
#[cfg(not(target_os = "linux"))]
pub use native::Service;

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
}

#[derive(Default)]
pub struct Banner {
    pub title: String,
    pub body: String,
    pub urgency: u8,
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
    /// None means closed, zero means activated, other values are one-based.
    pub button: Option<usize>,
}

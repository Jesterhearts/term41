#[cfg(feature = "file-media")]
mod load;
use std::time::Duration;

#[cfg(feature = "file-media")]
pub use load::BackgroundLoad;
#[cfg(feature = "file-media")]
pub use load::LoadedBackground;
#[cfg(feature = "file-media")]
mod playback;
#[cfg(feature = "file-media")]
pub use playback::*;
mod upload;

pub use upload::BackgroundUpload;

pub struct BackgroundFrame {
    /// True only when the source guarantees every alpha byte is 255.
    pub known_opaque: bool,
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Time to show this frame. A static image has no delay.
    pub delay: Option<Duration>,
}

impl BackgroundFrame {
    /// Bound the work needed to read and paint a preview on the window thread.
    pub fn preview(
        &self,
        max_side: u32,
    ) -> Option<BackgroundFrame> {
        let (width, height) = BackgroundUpload::new((self.width, self.height), max_side)?.size();
        let source = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(
            self.width,
            self.height,
            self.pixels.as_slice(),
        )?;
        let pixels = image::imageops::thumbnail(&source, width, height).into_raw();
        Some(BackgroundFrame {
            known_opaque: false,
            pixels,
            width,
            height,
            delay: None,
        })
    }
}

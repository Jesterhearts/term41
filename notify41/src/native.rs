use std::collections::VecDeque;

use tempfile::NamedTempFile;

use super::Banner;
use super::Event;
use super::Icon;
use super::Result;

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(target_os = "macos")]
pub(crate) use platform::bundled;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

#[derive(Clone, PartialEq, Eq)]
pub struct Id(String);

#[derive(Default)]
pub struct Service {
    // Windows loads image URLs after Show returns, even for unnamed banners.
    icons: VecDeque<NamedTempFile>,
    serial: u32,
}

impl Service {
    pub fn is_current(
        &self,
        _: &Id,
    ) -> bool {
        true
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        std::future::pending().await
    }

    pub async fn close(
        &mut self,
        id: Id,
    ) -> Result<()> {
        tokio::task::spawn_blocking(move || platform::close(&id.0)).await?
    }

    pub async fn show(
        &mut self,
        previous: Option<Id>,
        banner: Banner,
    ) -> Result<Id> {
        let id = previous.unwrap_or_else(|| {
            self.serial = self.serial.wrapping_add(1);
            // Windows limits tags to 16 characters. OSC identifiers are
            // untrusted and have a different length limit.
            Id(format!("{:08x}{:08x}", std::process::id(), self.serial))
        });
        let (id, icon) = tokio::task::spawn_blocking(move || {
            let icon = banner.icon.as_ref().and_then(|icon| encode_icon(icon).ok());
            platform::show(&id.0, &banner, icon.as_ref().map(|file| file.path()))?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((id, icon))
        })
        .await??;
        if let Some(icon) = icon {
            if self.icons.len() >= 128 {
                self.icons.pop_front();
            }
            self.icons.push_back(icon);
        }
        Ok(id)
    }
}

fn encode_icon(icon: &Icon) -> Result<NamedTempFile> {
    let mut output = tempfile::Builder::new().suffix(".png").tempfile()?;
    let mut encoder = png::Encoder::new(&mut output, icon.width, icon.height);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&icon.rgba)?;
    writer.finish()?;
    Ok(output)
}

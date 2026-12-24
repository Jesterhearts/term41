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
        // The blocking call may outlive the worker during shutdown. Keep
        // ownership of the file in this future so cancellation removes it.
        let icon = banner.icon.as_ref().and_then(|icon| encode_icon(icon).ok());
        let icon_path = icon.as_ref().map(|file| file.path().to_path_buf());
        let name = id.0.clone();
        tokio::task::spawn_blocking(move || platform::show(&name, &banner, icon_path.as_deref()))
            .await??;
        if let Some(icon) = icon {
            self.retain_icon(icon);
        }
        Ok(id)
    }

    fn retain_icon(
        &mut self,
        icon: NamedTempFile,
    ) {
        if self.icons.len() >= 128 {
            self.icons.pop_front();
        }
        self.icons.push_back(icon);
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

#[test]
fn dropping_the_service_removes_retained_notification_icons() {
    let file = encode_icon(&Icon {
        width: 1,
        height: 1,
        rgba: vec![255; 4],
    })
    .unwrap();
    let path = file.path().to_owned();
    let mut service = Service::default();
    service.retain_icon(file);
    assert!(path.is_file());
    drop(service);
    assert!(!path.exists());
}

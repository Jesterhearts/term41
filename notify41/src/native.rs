use std::collections::VecDeque;

use tempfile::NamedTempFile;
use tokio::task::JoinHandle;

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
    // Keep the current job here so canceling Show does not lose track of it.
    pending_icon: Option<PendingIcon>,
    serial: u32,
}

enum PendingIcon {
    Encoding(JoinHandle<Option<NamedTempFile>>),
    Ready(NamedTempFile),
    Removing(JoinHandle<()>),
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
        mut banner: Banner,
    ) -> Result<Id> {
        self.discard_pending_icon().await?;
        let id = previous.unwrap_or_else(|| {
            self.serial = self.serial.wrapping_add(1);
            // Windows limits tags to 16 characters. OSC identifiers are
            // untrusted and have a different length limit.
            Id(format!("{:08x}{:08x}", std::process::id(), self.serial))
        });
        if let Some(icon) = banner.icon.take() {
            self.pending_icon = Some(PendingIcon::Encoding(tokio::task::spawn_blocking(
                move || encode_icon(&icon).ok(),
            )));
            self.finish_icon_encoding().await?;
        }
        let icon_path = match &self.pending_icon {
            Some(PendingIcon::Ready(icon)) => Some(icon.path().to_path_buf()),
            _ => None,
        };
        let name = id.0.clone();
        // The desktop call may outlive cancellation, so it receives only the
        // path. The service can still remove the file during shutdown.
        let delivery = tokio::task::spawn_blocking(move || {
            platform::show(&name, &banner, icon_path.as_deref())
        })
        .await;
        if matches!(&delivery, Ok(Ok(())))
            && let Some(PendingIcon::Ready(icon)) = self.pending_icon.take()
        {
            self.icons.push_back(icon);
            if self.icons.len() > 128 {
                self.pending_icon = self.icons.pop_front().map(PendingIcon::Ready);
            }
        }
        self.discard_pending_icon().await?;
        delivery??;
        Ok(id)
    }

    async fn finish_icon_encoding(&mut self) -> Result<()> {
        if let Some(PendingIcon::Encoding(task)) = &mut self.pending_icon {
            let result = task.await;
            self.pending_icon = None;
            self.pending_icon = result?.map(PendingIcon::Ready);
        }
        Ok(())
    }

    async fn discard_pending_icon(&mut self) -> Result<()> {
        self.finish_icon_encoding().await?;
        if let Some(PendingIcon::Ready(icon)) = self
            .pending_icon
            .take_if(|icon| matches!(icon, PendingIcon::Ready(_)))
        {
            self.pending_icon = Some(PendingIcon::Removing(tokio::task::spawn_blocking(
                move || drop(icon),
            )));
        }
        if let Some(PendingIcon::Removing(task)) = &mut self.pending_icon {
            let result = task.await;
            self.pending_icon = None;
            result?;
        }
        Ok(())
    }

    /// Remove temporary icons without waiting for desktop delivery to return.
    pub async fn shutdown(mut self) -> Result<()> {
        let icons = std::mem::take(&mut self.icons);
        // Start removing retained icons even if in-flight encoding is stalled.
        let cleanup = (!icons.is_empty()).then(|| tokio::task::spawn_blocking(move || drop(icons)));
        let pending = self.discard_pending_icon().await;
        if let Some(cleanup) = cleanup {
            cleanup.await?;
        }
        pending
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
fn shutdown_removes_retained_and_pending_notification_icons() {
    let icon = Icon {
        width: 1,
        height: 1,
        rgba: vec![255; 4],
    };
    let file = encode_icon(&icon).unwrap();
    let path = file.path().to_owned();
    let (encoded, pending_path) = std::sync::mpsc::channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut service = Service::default();
        service.icons.push_back(file);
        service.pending_icon = Some(PendingIcon::Encoding(tokio::task::spawn_blocking(
            move || {
                let file = encode_icon(&icon).unwrap();
                encoded.send(file.path().to_owned()).unwrap();
                Some(file)
            },
        )));
        service.shutdown().await.unwrap();
    });
    assert!(!path.exists());
    assert!(!pending_path.recv().unwrap().exists());
}

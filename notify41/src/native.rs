use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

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
pub struct Id {
    serial: u32,
    owner: Arc<()>,
}

impl Id {
    fn tag(&self) -> String {
        // Windows limits tags to 16 characters. The process ID separates
        // notifications from concurrent processes using the same app identity.
        format!("{:08x}{:08x}", std::process::id(), self.serial)
    }
}

static NOTIFICATION_SERIAL: AtomicU32 = AtomicU32::new(0);

#[derive(Default)]
pub struct Service {
    // Windows loads image URLs after Show returns, even for unnamed banners.
    icons: VecDeque<NamedTempFile>,
    // Keep the current job here so canceling Show does not lose track of it.
    pending_icon: Option<PendingIcon>,
    owner: Arc<()>,
}

enum PendingIcon {
    Encoding(JoinHandle<Option<NamedTempFile>>),
    Ready(NamedTempFile),
    Removing(JoinHandle<()>),
}

impl Service {
    pub fn is_current(
        &self,
        id: &Id,
    ) -> bool {
        Arc::ptr_eq(&id.owner, &self.owner)
    }

    fn validate_id(
        &self,
        id: &Id,
    ) -> io::Result<()> {
        if !self.is_current(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "notification belongs to another service",
            ));
        }
        Ok(())
    }

    fn id_for_show(
        &self,
        previous: Option<Id>,
    ) -> io::Result<Id> {
        if let Some(id) = previous {
            self.validate_id(&id)?;
            return Ok(id);
        }
        let serial = NOTIFICATION_SERIAL
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |serial| {
                serial.checked_add(1)
            })
            .map_err(|_| io::Error::other("notification IDs exhausted"))?;
        Ok(Id {
            serial,
            owner: self.owner.clone(),
        })
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        std::future::pending().await
    }

    pub async fn close(
        &mut self,
        id: Id,
    ) -> Result<()> {
        self.validate_id(&id)?;
        let tag = id.tag();
        tokio::task::spawn_blocking(move || platform::close(&tag)).await?
    }

    pub async fn show(
        &mut self,
        previous: Option<Id>,
        mut banner: Banner,
    ) -> Result<Id> {
        let id = self.id_for_show(previous)?;
        self.discard_pending_icon().await?;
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
        let tag = id.tag();
        // The desktop call may outlive cancellation, so it receives only the
        // path. The service can still remove the file during shutdown.
        let delivery = tokio::task::spawn_blocking(move || {
            platform::show(&tag, &banner, icon_path.as_deref())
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
fn notification_tags_are_process_wide_and_ids_belong_to_one_service() {
    let first = Service::default();
    let second = Service::default();
    let first_id = first.id_for_show(None).unwrap();
    let second_id = second.id_for_show(None).unwrap();
    assert_ne!(first_id.tag(), second_id.tag());
    assert_eq!(first_id.tag().len(), 16);
    assert!(first.is_current(&first_id));
    assert!(!second.is_current(&first_id));
    assert_eq!(
        first.id_for_show(Some(first_id.clone())).unwrap().tag(),
        first_id.tag()
    );
    assert!(second.id_for_show(Some(first_id.clone())).is_err());
    assert!(second.validate_id(&first_id).is_err());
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

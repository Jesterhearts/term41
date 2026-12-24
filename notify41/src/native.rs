use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use tempfile::NamedTempFile;
use tokio::sync::oneshot;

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
    Encoding(oneshot::Receiver<Option<NamedTempFile>>),
    Ready(NamedTempFile),
    Removing(oneshot::Receiver<()>),
}

impl Service {
    pub fn is_current(
        &self,
        id: &Id,
    ) -> bool {
        Arc::ptr_eq(&id.owner, &self.owner)
    }

    fn id_for_show(
        &self,
        previous: Option<Id>,
    ) -> io::Result<Id> {
        if let Some(id) = previous.filter(|id| self.is_current(id)) {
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
        if !self.is_current(&id) {
            return Ok(());
        }
        let tag = id.tag();
        runtime41::spawn_blocking_join(move || platform::close(&tag))?.await?
    }

    pub async fn show(
        &mut self,
        previous: Option<Id>,
        mut banner: Banner,
    ) -> Result<Id> {
        let id = self.id_for_show(previous)?;
        self.discard_pending_icon().await?;
        let icon = banner.icon.take();
        if !matches!(crate::capabilities(), crate::Capabilities::Text)
            && let Some(icon) = icon
        {
            self.pending_icon = Some(PendingIcon::Encoding(runtime41::spawn_blocking_join(
                move || encode_icon(&icon).ok(),
            )?));
            self.finish_icon_encoding().await?;
        }
        let icon_path = match &self.pending_icon {
            Some(PendingIcon::Ready(icon)) => Some(icon.path().to_path_buf()),
            _ => None,
        };
        let tag = id.tag();
        // The desktop call may outlive cancellation, so it receives only the
        // path. The service can still remove the file during shutdown.
        let delivery = runtime41::spawn_blocking_join(move || {
            platform::show(&tag, &banner, icon_path.as_deref())
        });
        let delivery = match delivery {
            Ok(task) => task.await.map_err(io::Error::other),
            Err(error) => Err(error),
        };
        if matches!(&delivery, Ok(Ok(())))
            && let Some(PendingIcon::Ready(icon)) = self.pending_icon.take()
        {
            self.icons.push_back(icon);
            if self.icons.len() > 128 {
                self.pending_icon = self.icons.pop_front().map(PendingIcon::Ready);
            }
        }
        // If submission fails, dropping the cleanup job still drops its icon.
        // The desktop delivery result determines whether the caller gets the
        // ID.
        let _ = self.discard_pending_icon().await;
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
            self.pending_icon = Some(PendingIcon::Removing(runtime41::spawn_blocking_join(
                move || drop(icon),
            )?));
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
        let cleanup =
            (!icons.is_empty()).then(|| runtime41::spawn_blocking_join(move || drop(icons)));
        let pending = self.discard_pending_icon().await;
        if let Some(cleanup) = cleanup.transpose()? {
            cleanup.await?;
        }
        pending
    }
}

fn encode_icon(icon: &Icon) -> Result<NamedTempFile> {
    let mut output = tempfile::Builder::new().suffix(".png").tempfile()?;
    utils41::encode_png_rgba(
        &mut output,
        icon.width,
        icon.height,
        &icon.rgba,
        png::Compression::default(),
    )?;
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
    let fresh = second.id_for_show(Some(first_id.clone())).unwrap();
    assert!(second.is_current(&fresh));
    assert_ne!(first_id.tag(), fresh.tag());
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
        service.pending_icon = Some(PendingIcon::Encoding(
            runtime41::spawn_blocking_join(move || {
                let file = encode_icon(&icon).unwrap();
                encoded.send(file.path().to_owned()).unwrap();
                Some(file)
            })
            .unwrap(),
        ));
        service.shutdown().await.unwrap();
    });
    assert!(!path.exists());
    assert!(!pending_path.recv().unwrap().exists());
}

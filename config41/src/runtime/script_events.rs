#[cfg(target_os = "linux")]
use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;

#[cfg(target_os = "linux")]
use super::WATCH_DEBOUNCE;
#[cfg(target_os = "linux")]
use super::publication::read_lease;
use super::watch_event::WatchEventImpact;

#[derive(Default)]
pub(super) struct ScriptEvents {
    deadline: Option<Instant>,
    #[cfg(target_os = "linux")]
    creations: BTreeSet<PathBuf>,
    #[cfg(target_os = "linux")]
    creation_deadline: Option<Instant>,
}

impl ScriptEvents {
    pub(super) fn deadline(&self) -> Option<Instant> {
        #[cfg(target_os = "linux")]
        {
            self.deadline
                .into_iter()
                .chain(self.creation_deadline)
                .min()
        }
        #[cfg(not(target_os = "linux"))]
        self.deadline
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        *self = Self {
            deadline: Some(deadline),
            ..Self::default()
        };
    }

    pub(super) fn record(
        &mut self,
        event: &Event,
        impact: &WatchEventImpact,
        deadline: Instant,
    ) {
        #[cfg(not(target_os = "linux"))]
        let _ = event;
        if impact.scripts_changed {
            self.deadline = Some(deadline);
        }
        #[cfg(target_os = "linux")]
        {
            if impact.scripts_changed || impact.path_tree_changed {
                self.creations
                    .retain(|pending| !event.paths.iter().any(|path| pending.starts_with(path)));
            }
            if !impact.created_scripts.is_empty() {
                self.creations
                    .extend(impact.created_scripts.iter().cloned());
                self.creation_deadline = Some(deadline);
            }
            if self.creations.is_empty() {
                self.creation_deadline = None;
            }
        }
    }

    pub(super) fn flush(
        &mut self,
        queued_at: Instant,
    ) -> bool {
        let saved = self.deadline.take_if(|at| *at <= queued_at).is_some();
        #[cfg(target_os = "linux")]
        {
            let created = self.flush_creations(queued_at);
            saved || created
        }
        #[cfg(not(target_os = "linux"))]
        saved
    }

    #[cfg(target_os = "linux")]
    fn flush_creations(
        &mut self,
        queued_at: Instant,
    ) -> bool {
        if self
            .creation_deadline
            .take_if(|at| *at <= queued_at)
            .is_none()
        {
            return false;
        }
        // Linux reports hard-link publication as creation, even if the source
        // name is already gone. A lease distinguishes it from an open writer.
        let mut busy = false;
        self.creations.retain(|path| match confirm_creation(path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                busy = true;
                true
            }
            // Without a lease, wait for the normal close-write or rename event.
            Err(_) => false,
        });
        if busy {
            // The callback scans the whole directory, so wait for all
            // candidates.
            self.creation_deadline = Some(Instant::now() + WATCH_DEBOUNCE);
            return false;
        }
        !std::mem::take(&mut self.creations).is_empty()
    }
}

#[cfg(target_os = "linux")]
fn confirm_creation(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let file = crate::open_regular_file(path)?;
    read_lease::acquire(&file)?;
    let opened = file.metadata()?;
    let current = path.metadata()?;
    if opened.dev() != current.dev() || opened.ino() != current.ino() {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    Ok(())
}

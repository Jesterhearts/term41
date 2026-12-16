use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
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
    rescan: Option<Instant>,
    saves: BTreeMap<PathBuf, Instant>,
    #[cfg(target_os = "linux")]
    creations: BTreeMap<PathBuf, Instant>,
}

impl ScriptEvents {
    pub(super) fn deadline(&self) -> Option<Instant> {
        let deadlines = self.rescan.into_iter().chain(self.saves.values().copied());
        #[cfg(target_os = "linux")]
        let deadlines = deadlines.chain(self.creations.values().copied());
        deadlines.min()
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        *self = Self {
            rescan: Some(deadline),
            ..Self::default()
        };
    }

    pub(super) fn record(
        &mut self,
        event: &Event,
        impact: &WatchEventImpact,
        deadline: Instant,
    ) {
        if impact.scripts_changed {
            if impact.base_changed {
                // Moving the config directory away and back can report several
                // paths for one replacement. Debounce them as one rescan.
                self.rescan = Some(deadline);
            } else {
                self.saves
                    .extend(event.paths.iter().cloned().map(|path| (path, deadline)));
            }
        }
        #[cfg(target_os = "linux")]
        {
            if impact.scripts_changed || impact.path_tree_changed {
                self.creations
                    .retain(|pending, _| !event.paths.iter().any(|path| pending.starts_with(path)));
            }
            self.creations.extend(
                impact
                    .created_scripts
                    .iter()
                    .cloned()
                    .map(|path| (path, deadline)),
            );
        }
    }

    pub(super) fn flush(
        &mut self,
        queued_at: Instant,
    ) -> bool {
        let rescan = self.rescan.take_if(|at| *at <= queued_at).is_some();
        let pending = self.saves.len();
        self.saves.retain(|_, at| *at > queued_at);
        let changed = rescan || self.saves.len() < pending;
        #[cfg(target_os = "linux")]
        let changed = self.flush_creations(queued_at) || changed;
        changed
    }

    #[cfg(target_os = "linux")]
    fn flush_creations(
        &mut self,
        queued_at: Instant,
    ) -> bool {
        // Linux reports hard-link publication as creation, even if the source
        // name is already gone. A lease distinguishes it from an open writer.
        let mut completed = false;
        self.creations.retain(|path, at| {
            if *at > queued_at {
                return true;
            }
            match confirm_creation(path) {
                Ok(()) => {
                    completed = true;
                    false
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    *at = Instant::now() + WATCH_DEBOUNCE;
                    true
                }
                // Without a lease, wait for the normal close-write or rename
                // event.
                Err(_) => false,
            }
        });
        completed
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

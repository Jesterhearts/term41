use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;

#[cfg(target_os = "linux")]
use super::SpawnBackoff;
#[cfg(target_os = "linux")]
use super::WATCH_DEBOUNCE;
#[cfg(target_os = "linux")]
use super::WatchEvents;
#[cfg(target_os = "linux")]
use super::WatchMessage;
use super::watch_event::WatchEventImpact;
#[cfg(target_os = "linux")]
use crate::regular_file::open_regular_file;
#[cfg(target_os = "linux")]
use crate::regular_file::read_lease;

#[cfg(target_os = "linux")]
struct PendingCreation {
    ready_at: Instant,
    backoff: SpawnBackoff,
}

#[cfg(target_os = "linux")]
impl PendingCreation {
    fn new(ready_at: Instant) -> Self {
        Self {
            ready_at,
            backoff: SpawnBackoff::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct ScriptEvents {
    rescan: Option<Instant>,
    saves: BTreeMap<PathBuf, Instant>,
    #[cfg(target_os = "linux")]
    creations: BTreeMap<PathBuf, PendingCreation>,
    #[cfg(target_os = "linux")]
    checking: BTreeMap<PathBuf, bool>,
}

impl ScriptEvents {
    #[cfg(target_os = "linux")]
    const MAX_CHECKS: usize = 8;

    pub(super) fn deadline(&self) -> Option<Instant> {
        let deadlines = self.rescan.into_iter().chain(self.saves.values().copied());
        #[cfg(target_os = "linux")]
        let deadlines = deadlines.chain(self.next_creation_deadline());
        deadlines.min()
    }

    #[cfg(target_os = "linux")]
    fn next_creation_deadline(&self) -> Option<Instant> {
        if self.checking.len() >= Self::MAX_CHECKS {
            return None;
        }
        self.creations
            .iter()
            .filter(|(path, _)| !self.checking.contains_key(*path))
            .map(|(_, pending)| pending.ready_at)
            .min()
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        self.rescan = Some(deadline);
        self.saves.clear();
        #[cfg(target_os = "linux")]
        {
            self.creations.clear();
            // Invalidated checks still occupy a slot until they return.
            self.checking
                .values_mut()
                .for_each(|current| *current = false);
        }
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
                let affected =
                    |entry: &Path| event.paths.iter().any(|path| entry.starts_with(path));
                self.creations.retain(|pending, _| !affected(pending));
                for (path, current) in &mut self.checking {
                    *current &= !affected(path);
                }
            }
            self.creations.extend(
                impact
                    .created_scripts
                    .iter()
                    .cloned()
                    .map(|path| (path, PendingCreation::new(deadline))),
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
        rescan || self.saves.len() < pending
    }

    #[cfg(target_os = "linux")]
    pub(super) fn start_creation_checks(
        &mut self,
        queued_at: Instant,
        events: &WatchEvents,
        confirm: impl Fn(&Path) -> io::Result<()> + Clone + Send + 'static,
    ) {
        // Linux reports hard-link publication as creation, even if the source
        // name is already gone. Check for writers without blocking the watcher
        // or letting stalled paths accumulate unbounded workers.
        let slots = Self::MAX_CHECKS - self.checking.len();
        let ready = self
            .creations
            .extract_if(.., |path, pending| {
                pending.ready_at <= queued_at && !self.checking.contains_key(path)
            })
            .take(slots)
            .collect::<Vec<_>>();
        for (path, mut pending) in ready {
            let sender = events.sender.clone();
            let worker_path = path.clone();
            let confirm = confirm.clone();
            match std::thread::Builder::new()
                .name("script-creation-check".into())
                .spawn(move || {
                    let result = confirm(&worker_path);
                    if let Some(sender) = sender.upgrade() {
                        let _ =
                            sender.send(WatchMessage::ScriptCreationChecked(worker_path, result));
                    }
                }) {
                Ok(_) => {
                    self.checking.insert(path, true);
                }
                Err(error) => {
                    warn!("failed to start script creation check: {error}");
                    pending.ready_at = pending.backoff.retry_at(Instant::now());
                    self.creations.insert(path, pending);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn finish_creation_check(
        &mut self,
        path: PathBuf,
        result: io::Result<()>,
    ) -> bool {
        if self.checking.remove(&path) != Some(true) {
            return false;
        }
        match result {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                self.creations
                    .insert(path, PendingCreation::new(Instant::now() + WATCH_DEBOUNCE));
                false
            }
            // Without a lease, wait for the normal close-write or rename event.
            Err(_) => false,
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn confirm_creation(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    // Creating a symlink publishes its name; the target has its own watches.
    if path.symlink_metadata()?.is_symlink() {
        return Ok(());
    }
    let file = open_regular_file(path)?;
    read_lease::acquire(&file)?;
    let opened = file.metadata()?;
    let current = path.metadata()?;
    if opened.dev() != current.dev() || opened.ino() != current.ino() {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    Ok(())
}

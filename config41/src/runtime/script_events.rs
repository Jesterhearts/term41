use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;
#[cfg(target_os = "linux")]
use utils41::regular_file::open_regular_file;
#[cfg(target_os = "linux")]
use utils41::regular_file::read_lease;

#[cfg(target_os = "linux")]
use super::RetryBackoff;
#[cfg(target_os = "linux")]
use super::WatchEvents;
#[cfg(target_os = "linux")]
use super::WatchMessage;
#[cfg(target_os = "linux")]
use super::inode_watches::FileIdentity;
#[cfg(target_os = "linux")]
use super::inode_watches::InodeFile;
use super::watch_event::WatchEventImpact;

#[cfg(target_os = "linux")]
struct PendingCreation {
    ready_at: Instant,
    backoff: RetryBackoff,
    expected_inode: Option<FileIdentity>,
}

#[cfg(target_os = "linux")]
impl PendingCreation {
    fn new(ready_at: Instant) -> Self {
        Self {
            ready_at,
            backoff: RetryBackoff::default(),
            expected_inode: None,
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) enum CreationCheck {
    Stale,
    Ready,
    Busy(Option<InodeFile>),
    Failed,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct ScriptCreationResult {
    confirmation: io::Result<()>,
    inode: Option<InodeFile>,
}

#[derive(Default)]
pub(super) struct ScriptEvents {
    rescan: Option<Instant>,
    saves: BTreeMap<PathBuf, Instant>,
    #[cfg(target_os = "linux")]
    creations: BTreeMap<PathBuf, PendingCreation>,
    #[cfg(target_os = "linux")]
    checking: BTreeMap<PathBuf, Option<PendingCreation>>,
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
                .for_each(|current| *current = None);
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
                self.retain_creations(|path| !affected(path));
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

    #[cfg(target_os = "linux")]
    pub(super) fn retain_creations(
        &mut self,
        keep: impl Fn(&Path) -> bool,
    ) {
        self.creations.retain(|path, _| keep(path));
        for (path, current) in &mut self.checking {
            if !keep(path) {
                // The job still owns a slot, but its result is obsolete.
                *current = None;
            }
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
            let expected_inode = pending.expected_inode;
            match runtime41::spawn_blocking(move || {
                let still_current =
                    || expected_inode.is_none_or(|id| id.matches_path(&worker_path));
                let confirmation = if still_current() {
                    confirm(&worker_path)
                } else {
                    Err(io::ErrorKind::NotFound.into())
                };
                let confirmation = confirmation.and_then(|()| {
                    still_current()
                        .then_some(())
                        .ok_or_else(|| io::ErrorKind::NotFound.into())
                });
                let inode = confirmation
                    .as_ref()
                    .err()
                    .filter(|error| error.kind() == io::ErrorKind::WouldBlock)
                    .and_then(|_| InodeFile::open(&worker_path));
                let result = ScriptCreationResult {
                    confirmation,
                    inode,
                };
                if let Some(sender) = sender.upgrade() {
                    let _ = sender.send(WatchMessage::ScriptCreationChecked(worker_path, result));
                }
            }) {
                Ok(_) => {
                    self.checking.insert(path, Some(pending));
                }
                Err(error) => {
                    warn!("failed to start script creation check: {error}");
                    if let Some(at) = pending.backoff.retry_at(Instant::now()) {
                        pending.ready_at = at;
                        self.creations.insert(path, pending);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn recheck_creation(
        &mut self,
        path: PathBuf,
        ready_at: Instant,
        expected_inode: Option<FileIdentity>,
    ) {
        if let Some(running) = self.checking.get_mut(&path) {
            *running = None;
        }
        let mut pending = PendingCreation::new(ready_at);
        pending.expected_inode = expected_inode;
        self.creations.insert(path, pending);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn recheck_after_attach(
        &mut self,
        path: PathBuf,
    ) {
        let now = Instant::now();
        if let Some(pending) = self.creations.get_mut(&path) {
            pending.ready_at = now;
        } else {
            self.recheck_creation(path, now, None);
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn finish_creation_check(
        &mut self,
        path: &Path,
        result: ScriptCreationResult,
    ) -> CreationCheck {
        let Some(Some(mut pending)) = self.checking.remove(path) else {
            return CreationCheck::Stale;
        };
        match result.confirmation {
            Ok(()) => CreationCheck::Ready,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if let Some(at) = pending.backoff.retry_at(Instant::now()) {
                    pending.ready_at = at;
                    self.creations.insert(path.to_owned(), pending);
                }
                CreationCheck::Busy(result.inode)
            }
            // Without a lease, wait for the normal close-write or rename event.
            Err(_) => CreationCheck::Failed,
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

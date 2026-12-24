use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use notify::EventKindMask;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::WatchPathConfig;
use notify::Watcher as _;

use super::RetryBackoff;
use super::WatchEvents;
use super::WatchMessage;
use super::publication::ConfigGeneration;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum InodeListener {
    Catalog(PathBuf),
    Script(PathBuf),
}

impl InodeListener {
    fn path(&self) -> &Path {
        match self {
            Self::Catalog(path) | Self::Script(path) => path,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    fn regular(metadata: std::fs::Metadata) -> Option<Self> {
        metadata.is_file().then(|| Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    pub(super) fn matches_path(
        self,
        path: &Path,
    ) -> bool {
        path.metadata().ok().and_then(Self::regular) == Some(self)
    }

    pub(super) fn matches_generation(
        self,
        generation: &ConfigGeneration,
    ) -> bool {
        generation.matches_identity(self.device, self.inode)
    }
}

#[derive(Debug)]
pub(super) struct InodeFile {
    file: File,
    identity: FileIdentity,
}

impl InodeFile {
    pub(super) fn open(path: &Path) -> Option<Self> {
        // O_PATH pins the inode without opening it for reading or writing.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(path)
            .ok()?;
        let identity = FileIdentity::regular(file.metadata().ok()?)?;
        identity
            .matches_path(path)
            .then_some(Self { file, identity })
    }

    pub(super) fn matches_path(
        &self,
        path: &Path,
    ) -> bool {
        self.identity.matches_path(path)
    }
}

struct WatchedInode {
    identity: FileIdentity,
    registration: Registration,
    listeners: BTreeSet<InodeListener>,
}

enum Registration {
    Pending(InodeFile),
    Registering,
    Attached,
}

enum WatchJob {
    Attach(u64, InodeFile),
    Remove(u64),
}

#[derive(Debug)]
pub(super) enum WatchResult {
    Attached(u64, notify::Result<()>),
    Removed,
}

#[derive(Default)]
pub(super) struct InodeWatches {
    next_id: u64,
    watched: BTreeMap<u64, WatchedInode>,
    retired: Vec<u64>,
    jobs: Option<Arc<mpsc::Sender<WatchJob>>>,
    in_flight: bool,
}

impl InodeWatches {
    /// Return true if this listener joined a watch that was already attached.
    pub(super) fn request(
        &mut self,
        listener: InodeListener,
        inode: Option<InodeFile>,
    ) -> bool {
        let identity = inode.as_ref().map(|inode| inode.identity);
        if self.watched.values().any(|watched| {
            Some(watched.identity) == identity && watched.listeners.contains(&listener)
        }) {
            return false;
        }
        self.remove(&listener);
        let Some(inode) = inode else {
            return false;
        };
        // Inotify has one watch per inode on this backend. Share it across
        // catalog and script listeners, including those using hard links.
        if let Some(watched) = self
            .watched
            .values_mut()
            .find(|watch| watch.identity == inode.identity)
        {
            watched.listeners.insert(listener);
            return matches!(watched.registration, Registration::Attached);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.watched.insert(
            id,
            WatchedInode {
                identity: inode.identity,
                registration: Registration::Pending(inode),
                listeners: BTreeSet::from([listener]),
            },
        );
        false
    }

    pub(super) fn remove(
        &mut self,
        listener: &InodeListener,
    ) {
        self.retain(|current| current != listener);
    }

    pub(super) fn retain(
        &mut self,
        mut keep: impl FnMut(&InodeListener) -> bool,
    ) {
        self.watched.retain(|id, watched| {
            watched.listeners.retain(&mut keep);
            if !watched.listeners.is_empty() {
                return true;
            }
            if !matches!(watched.registration, Registration::Pending(_)) {
                // Forget listeners now. Only the worker may remove the watch
                // for this ID, even if its registration is still in flight.
                self.retired.push(*id);
            }
            false
        });
    }

    pub(super) fn start_pending(
        &mut self,
        events: &WatchEvents,
    ) -> bool {
        // Keep pending jobs here so replacements can discard obsolete work
        // while the worker is blocked in notify.
        if self.in_flight {
            return true;
        }
        let Some(job) = self.next_job() else {
            return false;
        };
        if self.jobs.is_none() {
            match start_worker(events.sender.clone()) {
                Ok(jobs) => self.jobs = Some(jobs),
                Err(error) => warn!("failed to start busy inode watcher: {error}"),
            }
        }
        self.in_flight = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(job).is_ok());
        if !self.in_flight {
            self.jobs = None;
            self.watched.clear();
            self.retired.clear();
        }
        self.in_flight
    }

    fn next_job(&mut self) -> Option<WatchJob> {
        // Remove old registrations before attaching a new ID to the same
        // inode, so unwatch cannot remove its replacement.
        if let Some(id) = self.retired.pop() {
            return Some(WatchJob::Remove(id));
        }
        let (id, watched) = self
            .watched
            .iter_mut()
            .find(|(_, watched)| matches!(watched.registration, Registration::Pending(_)))?;
        let Registration::Pending(inode) =
            std::mem::replace(&mut watched.registration, Registration::Registering)
        else {
            unreachable!("selected a pending registration");
        };
        Some(WatchJob::Attach(*id, inode))
    }

    pub(super) fn finish(
        &mut self,
        result: WatchResult,
    ) -> Vec<InodeListener> {
        self.in_flight = false;
        let WatchResult::Attached(id, result) = result else {
            return Vec::new();
        };
        let Some(watched) = self.watched.get_mut(&id) else {
            return Vec::new();
        };
        if let Err(error) = result {
            for listener in &watched.listeners {
                warn!(
                    "failed to watch file inode at {}: {error}",
                    listener.path().display()
                );
            }
            self.watched.remove(&id);
            return Vec::new();
        }
        watched.registration = Registration::Attached;
        watched.listeners.iter().cloned().collect()
    }

    pub(super) fn script_paths(&self) -> Vec<(PathBuf, FileIdentity)> {
        self.watched
            .values()
            .flat_map(|watch| {
                watch
                    .listeners
                    .iter()
                    .filter_map(|listener| match listener {
                        InodeListener::Script(path) => Some((path.clone(), watch.identity)),
                        InodeListener::Catalog(_) => None,
                    })
            })
            .collect()
    }

    pub(super) fn listeners(
        &self,
        id: Option<u64>,
    ) -> Vec<(InodeListener, FileIdentity)> {
        let watched = match id {
            Some(id) => self.watched.range(id..=id),
            None => self.watched.range(..),
        };
        watched
            .filter(|(_, entry)| matches!(entry.registration, Registration::Attached))
            .flat_map(|(_, watched)| {
                watched
                    .listeners
                    .iter()
                    .cloned()
                    .map(|listener| (listener, watched.identity))
            })
            .collect()
    }
}

fn start_worker(
    events: Weak<mpsc::Sender<WatchMessage>>
) -> notify::Result<Arc<mpsc::Sender<WatchJob>>> {
    let event_sender = events.clone();
    let watcher = RecommendedWatcher::new(
        move |event| {
            if let Some(sender) = event_sender.upgrade() {
                let _ = sender.send(WatchMessage::BusyInodeEvent(event));
            }
        },
        notify::Config::default().with_event_kinds(EventKindMask::ACCESS_CLOSE),
    )?;
    let (jobs, work) = mpsc::channel();
    let jobs = Arc::new(jobs);
    let owner = Arc::downgrade(&jobs);
    thread::Builder::new()
        .name("busy-inode-watches".into())
        .spawn(move || run_worker(watcher, owner, work, events))
        .map_err(notify::Error::io)?;
    Ok(jobs)
}

fn run_worker(
    mut watcher: RecommendedWatcher,
    owner: Weak<mpsc::Sender<WatchJob>>,
    work: mpsc::Receiver<WatchJob>,
    events: Weak<mpsc::Sender<WatchMessage>>,
) {
    let mut watched = BTreeMap::<u64, InodeFile>::new();
    while let Ok(job) = work.recv()
        && owner.strong_count() > 0
    {
        let result = match job {
            WatchJob::Attach(id, inode) => {
                let result = watch_inode(&mut watcher, id, &inode);
                if result.is_ok() {
                    watched.insert(id, inode);
                }
                WatchResult::Attached(id, result)
            }
            WatchJob::Remove(id) => {
                if let Some(inode) = watched.remove(&id) {
                    let _ = watcher.unwatch(&fd_path(&inode.file));
                }
                WatchResult::Removed
            }
        };
        let Some(sender) = events.upgrade() else {
            break;
        };
        if sender
            .send(WatchMessage::BusyInodeWatchFinished(result))
            .is_err()
        {
            break;
        }
    }
    // Dropping the job sender stops this worker without waiting for a busy
    // filesystem. The backend closes all watches when the worker exits.
    drop(watcher);
}

#[derive(Default)]
pub(super) struct ConfigInodeProbe {
    // A replacement invalidates the old result without starting another
    // worker while the previous lookup may still be blocked.
    revision: u64,
    running: bool,
    ready_at: Option<Instant>,
    backoff: RetryBackoff,
    watched: Option<(u64, InodeFile)>,
}

impl ConfigInodeProbe {
    pub(super) fn request(&mut self) {
        self.revision += 1;
        self.ready_at = Some(Instant::now());
        self.backoff = RetryBackoff::default();
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.ready_at.filter(|_| !self.running)
    }

    pub(super) fn start(
        &mut self,
        path: &Path,
        events: &WatchEvents,
    ) {
        if !self.deadline().is_some_and(|at| at <= Instant::now()) {
            return;
        }
        let revision = self.revision;
        let path = path.to_owned();
        let sender = events.sender.clone();
        match runtime41::spawn_blocking(move || {
            let inode = InodeFile::open(&path);
            if let Some(sender) = sender.upgrade() {
                let _ = sender.send(WatchMessage::ConfigInodeProbed(revision, inode));
            }
        }) {
            Ok(()) => {
                self.running = true;
                self.ready_at = None;
            }
            Err(error) => {
                self.ready_at = self.backoff.retry_at(Instant::now());
                warn!("failed to start config inode probe: {error}");
            }
        }
    }

    pub(super) fn finish(
        &mut self,
        watcher: &mut RecommendedWatcher,
        path: &Path,
        revision: u64,
        inode: Option<InodeFile>,
    ) -> bool {
        self.running = false;
        if revision != self.revision {
            return false;
        }
        if let Some((_, watched)) = &self.watched
            && inode
                .as_ref()
                .is_some_and(|inode| inode.identity == watched.identity)
        {
            return false;
        }
        self.clear_watch(watcher);
        let Some(inode) = inode else {
            return false;
        };
        if let Err(error) = watch_inode(watcher, revision, &inode) {
            warn!(
                "failed to watch config inode at {}: {error}",
                path.display()
            );
            return false;
        }
        self.watched = Some((revision, inode));
        true
    }

    pub(super) fn clear_watch(
        &mut self,
        watcher: &mut RecommendedWatcher,
    ) {
        if let Some((_, inode)) = self.watched.take() {
            let _ = watcher.unwatch(&fd_path(&inode.file));
        }
    }

    pub(super) fn matches_watch(
        &self,
        id: u64,
        generation: &ConfigGeneration,
    ) -> bool {
        self.watched.as_ref().is_some_and(|(revision, inode)| {
            *revision == id && inode.identity.matches_generation(generation)
        })
    }
}

fn watch_inode(
    watcher: &mut RecommendedWatcher,
    id: u64,
    inode: &InodeFile,
) -> notify::Result<()> {
    let options = WatchPathConfig::new(RecursiveMode::NonRecursive)
        .with_dereference_symlinks(true)
        .with_user_data(id);
    watcher.watch_with(&fd_path(&inode.file), options)
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::tests::receive;
    use crate::runtime::watch_event_channel;

    fn completed_job(events: &WatchEvents) -> WatchResult {
        loop {
            if let WatchMessage::BusyInodeWatchFinished(result) = receive(&events.receiver) {
                return result;
            }
        }
    }

    #[test]
    fn hard_link_listeners_share_a_watch_until_replaced_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("catalog.json");
        let script = dir.path().join("script.lua");
        std::fs::write(&catalog, "original").unwrap();
        std::fs::hard_link(&catalog, &script).unwrap();

        let (_sender, events) = watch_event_channel();
        let mut watches = InodeWatches::default();
        let catalog_listener = InodeListener::Catalog(catalog.clone());
        let script_listener = InodeListener::Script(script.clone());
        assert!(!watches.request(catalog_listener.clone(), InodeFile::open(&catalog)));
        assert!(!watches.request(script_listener.clone(), InodeFile::open(&script)));
        assert!(watches.start_pending(&events));
        assert_eq!(
            watches.finish(completed_job(&events)),
            [catalog_listener.clone(), script_listener.clone()]
        );
        assert!(!watches.start_pending(&events));

        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, "new script").unwrap();
        std::fs::rename(replacement, &script).unwrap();
        assert!(!watches.request(script_listener.clone(), InodeFile::open(&script)));
        assert_eq!(
            watches
                .listeners(None)
                .into_iter()
                .map(|(listener, _)| listener)
                .collect::<Vec<_>>(),
            std::slice::from_ref(&catalog_listener)
        );
        assert!(watches.start_pending(&events));
        assert_eq!(
            watches.finish(completed_job(&events)),
            std::slice::from_ref(&script_listener)
        );

        watches.remove(&catalog_listener);
        watches.remove(&script_listener);
        assert!(watches.listeners(None).is_empty());
        while watches.start_pending(&events) {
            assert!(matches!(
                watches.finish(completed_job(&events)).as_slice(),
                []
            ));
        }
    }

    #[test]
    fn retiring_an_in_flight_watch_preserves_a_new_request_for_the_same_inode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.lua");
        std::fs::write(&path, "return true").unwrap();
        let listener = InodeListener::Script(path.clone());
        let (_sender, events) = watch_event_channel();
        let mut watches = InodeWatches::default();
        assert!(!watches.request(listener.clone(), InodeFile::open(&path)));
        assert!(watches.start_pending(&events));
        let old_result = completed_job(&events);
        let WatchResult::Attached(old_id, Ok(())) = old_result else {
            panic!("expected a successful registration, got {old_result:?}");
        };

        watches.remove(&listener);
        assert!(!watches.request(listener.clone(), InodeFile::open(&path)));
        assert!(watches.finish(old_result).is_empty());
        assert!(watches.start_pending(&events));
        let removed = completed_job(&events);
        assert!(matches!(removed, WatchResult::Removed));
        assert!(watches.finish(removed).is_empty());
        assert!(watches.start_pending(&events));
        let new_result = completed_job(&events);
        let WatchResult::Attached(new_id, Ok(())) = new_result else {
            panic!("expected a successful registration, got {new_result:?}");
        };
        assert_ne!(old_id, new_id);
        assert_eq!(watches.finish(new_result), [listener]);

        std::fs::write(path, "return false").unwrap();
        let WatchMessage::BusyInodeEvent(Ok(event)) = receive(&events.receiver) else {
            panic!("expected a close event");
        };
        assert_eq!(event.user_data(), Some(new_id));
    }
}

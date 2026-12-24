use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Weak;
use std::sync::mpsc;
use std::time::Instant;

use super::RetryBackoff;
use super::WatchMessage;
#[cfg(target_os = "linux")]
use super::inode_watches::FileIdentity;
#[cfg(target_os = "linux")]
use super::inode_watches::InodeFile;
use super::watch_paths::CompletionWatchPaths;
use super::watch_paths::completion_watch_paths;
use crate::command_editor::CommandCompletionConfig;

pub(super) type CatalogResult = (PathBuf, u64, CatalogLoad);

#[derive(Debug)]
pub(super) enum CatalogLoad {
    Resolved(CompletionWatchPaths),
    Loaded(std::io::Result<Option<Vec<CommandCompletionConfig>>>),
    #[cfg(target_os = "linux")]
    Busy(Option<InodeFile>),
    #[cfg(target_os = "linux")]
    InodeChanged,
}

enum CatalogWork {
    Resolve,
    Read,
}

struct PendingCatalog {
    revision: u64,
    work: CatalogWork,
    ready_at: Instant,
    backoff: RetryBackoff,
    #[cfg(target_os = "linux")]
    expected_inode: Option<FileIdentity>,
}

impl PendingCatalog {
    fn new(
        revision: u64,
        work: CatalogWork,
        ready_at: Instant,
    ) -> Self {
        Self {
            revision,
            work,
            ready_at,
            backoff: RetryBackoff::default(),
            #[cfg(target_os = "linux")]
            expected_inode: None,
        }
    }

    fn defer(
        &mut self,
        now: Instant,
    ) -> bool {
        if let Some(at) = self.backoff.retry_at(now) {
            self.ready_at = at;
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
pub(super) enum CatalogSink {
    Watched(Weak<mpsc::Sender<WatchMessage>>),
    Direct(mpsc::Sender<CatalogResult>),
}

impl CatalogSink {
    fn send(
        self,
        result: CatalogResult,
    ) {
        match self {
            Self::Watched(sender) => {
                if let Some(sender) = sender.upgrade() {
                    let _ = sender.send(WatchMessage::CatalogLoaded(result));
                }
            }
            Self::Direct(sender) => {
                let _ = sender.send(result);
            }
        }
    }
}

pub(super) enum CatalogOutcome {
    Ignored,
    Resolved(PathBuf, CompletionWatchPaths),
    Loaded(PathBuf, Option<Vec<CommandCompletionConfig>>),
    RetryScheduled,
    #[cfg(target_os = "linux")]
    Busy(PathBuf, Option<InodeFile>),
    #[cfg(target_os = "linux")]
    Failed(PathBuf),
}

pub(super) struct CatalogLoads {
    sink: CatalogSink,
    pending: BTreeMap<PathBuf, PendingCatalog>,
    configured: BTreeMap<PathBuf, u64>,
    next_revision: u64,
    running: BTreeMap<PathBuf, PendingCatalog>,
    awaiting_directories: BTreeSet<PathBuf>,
}

impl CatalogLoads {
    const MAX_RUNNING: usize = 8;

    pub(super) fn new(sink: CatalogSink) -> Self {
        Self {
            sink,
            pending: BTreeMap::new(),
            configured: BTreeMap::new(),
            next_revision: 0,
            running: BTreeMap::new(),
            awaiting_directories: BTreeSet::new(),
        }
    }

    pub(super) fn direct() -> (Self, mpsc::Receiver<CatalogResult>) {
        let (sender, results) = mpsc::channel();
        (Self::new(CatalogSink::Direct(sender)), results)
    }

    pub(super) fn request(
        &mut self,
        paths: &[PathBuf],
        reload: impl Fn(&Path) -> bool,
    ) {
        let membership: HashSet<_> = paths.iter().map(PathBuf::as_path).collect();
        self.configured
            .retain(|path, _| membership.contains(path.as_path()));
        self.pending
            .retain(|path, _| membership.contains(path.as_path()));
        for path in paths {
            if reload(path) || !self.configured.contains_key(path) {
                self.next_revision += 1;
                self.configured.insert(path.clone(), self.next_revision);
                let work = if matches!(self.sink, CatalogSink::Watched(_)) {
                    CatalogWork::Resolve
                } else {
                    CatalogWork::Read
                };
                self.pending.insert(
                    path.clone(),
                    PendingCatalog::new(self.next_revision, work, Instant::now()),
                );
            }
        }
    }

    pub(super) fn next_check_at(&self) -> Option<Instant> {
        self.retry_deadline()
    }

    pub(super) fn set_awaiting_directories(
        &mut self,
        paths: BTreeSet<PathBuf>,
    ) {
        self.awaiting_directories = paths;
    }

    #[cfg(test)]
    pub(super) fn take_pending_paths(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.pending).into_keys().collect()
    }

    fn retry_deadline(&self) -> Option<Instant> {
        if self.running.len() >= Self::MAX_RUNNING {
            return None;
        }
        self.pending
            .iter()
            .filter(|(path, pending)| self.can_start(path, pending))
            .map(|(_, pending)| pending.ready_at)
            .min()
    }

    fn next_ready_path(
        &self,
        now: Instant,
    ) -> Option<PathBuf> {
        self.pending.iter().find_map(|(path, pending)| {
            (self.can_start(path, pending) && pending.ready_at <= now).then(|| path.clone())
        })
    }

    fn can_start(
        &self,
        path: &Path,
        pending: &PendingCatalog,
    ) -> bool {
        // Resolve paths independently. Once resolved, wait for their watch
        // attempts before reading so the first read covers earlier edits.
        !self.running.contains_key(path)
            && (matches!(pending.work, CatalogWork::Resolve)
                || !self.awaiting_directories.contains(path))
    }

    pub(super) fn start_pending(
        &mut self,
        watched_paths: &BTreeMap<PathBuf, CompletionWatchPaths>,
        now: Instant,
        read: impl Fn(&Path) -> std::io::Result<Option<Vec<CommandCompletionConfig>>>
        + Clone
        + Send
        + 'static,
    ) {
        // Separate reads so one blocked path does not hold other catalogs
        // or the watcher. Bound the number of threads if storage never
        // responds.
        while self.running.len() < Self::MAX_RUNNING {
            let Some(path) = self.next_ready_path(now) else {
                break;
            };
            let mut pending = self.pending.remove(&path).unwrap();
            let revision = pending.revision;
            #[cfg(target_os = "linux")]
            let expected_inode = pending.expected_inode;
            let sink = self.sink.clone();
            let read = read.clone();
            let worker_path = path.clone();
            let watched = match pending.work {
                CatalogWork::Resolve => None,
                CatalogWork::Read => watched_paths.get(&path).cloned(),
            };
            match runtime41::spawn_blocking(move || {
                let result = if matches!(sink, CatalogSink::Watched(_)) {
                    load_watched_catalog(
                        &worker_path,
                        watched.as_ref(),
                        #[cfg(target_os = "linux")]
                        expected_inode,
                        read,
                    )
                } else {
                    CatalogLoad::Loaded(read(&worker_path))
                };
                sink.send((worker_path, revision, result));
            }) {
                Ok(()) => {
                    self.running.insert(path, pending);
                }
                Err(error) => {
                    warn!("failed to start completion catalog reader: {error}");
                    if pending.defer(Instant::now()) {
                        self.pending.insert(path, pending);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn revise(
        &mut self,
        path: &Path,
    ) -> Option<u64> {
        let revision = self.configured.get_mut(path)?;
        self.next_revision += 1;
        *revision = self.next_revision;
        Some(*revision)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn invalidate(
        &mut self,
        path: &Path,
    ) {
        self.revise(path);
        self.pending.remove(path);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn recheck(
        &mut self,
        path: PathBuf,
        ready_at: Instant,
        expected_inode: Option<FileIdentity>,
    ) {
        let running_revision = if expected_inode.is_some() {
            // A close on the retiring inode can arrive after a handoff has
            // requested a reload of whatever file is now at this path.
            if let Some(pending) = self.pending.get_mut(&path)
                && pending.expected_inode.is_none()
            {
                pending.ready_at = pending.ready_at.min(ready_at);
                return;
            }
            // Let the unconditional load finish, then check the inode that
            // reported the close. The running load can still find a writer.
            self.running
                .get(&path)
                .filter(|running| {
                    running.expected_inode.is_none()
                        && self.configured.get(&path) == Some(&running.revision)
                })
                .map(|running| running.revision)
        } else {
            None
        };
        let Some(revision) = running_revision.or_else(|| self.revise(&path)) else {
            return;
        };
        let mut pending = PendingCatalog::new(revision, CatalogWork::Read, ready_at);
        pending.expected_inode = expected_inode;
        self.pending.insert(path, pending);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn recheck_after_attach(
        &mut self,
        path: PathBuf,
    ) {
        let now = Instant::now();
        if let Some(pending) = self.pending.get_mut(&path) {
            pending.ready_at = now;
        } else {
            self.recheck(path, now, None);
        }
    }

    fn schedule_read_retry(
        &mut self,
        path: &Path,
        mut retry: PendingCatalog,
    ) -> bool {
        if !retry.defer(Instant::now()) {
            return false;
        }
        retry.work = CatalogWork::Read;
        if let Some(queued) = self.pending.get(path) {
            // Use the earlier deadline and keep the retry's scope so it can
            // still read a replacement inode.
            retry.ready_at = retry.ready_at.min(queued.ready_at);
        }
        self.pending.insert(path.to_owned(), retry);
        true
    }

    pub(super) fn apply_result(
        &mut self,
        (path, revision, result): CatalogResult,
    ) -> CatalogOutcome {
        let Some(pending) = self.running.remove(&path) else {
            return CatalogOutcome::Ignored;
        };
        if self.configured.get(&path) != Some(&revision) {
            return CatalogOutcome::Ignored;
        }
        match result {
            CatalogLoad::Resolved(watched) => {
                self.pending.insert(
                    path.clone(),
                    PendingCatalog::new(revision, CatalogWork::Read, Instant::now()),
                );
                CatalogOutcome::Resolved(path, watched)
            }
            CatalogLoad::Loaded(Ok(entries)) => CatalogOutcome::Loaded(path, entries),
            #[cfg(target_os = "linux")]
            CatalogLoad::Busy(inode) => {
                self.schedule_read_retry(&path, pending);
                CatalogOutcome::Busy(path, inode)
            }
            #[cfg(target_os = "linux")]
            CatalogLoad::InodeChanged => CatalogOutcome::Failed(path),
            CatalogLoad::Loaded(Err(error)) => {
                if error.kind() == std::io::ErrorKind::WouldBlock
                    && self.schedule_read_retry(&path, pending)
                {
                    return CatalogOutcome::RetryScheduled;
                }
                warn!(
                    "could not load completion catalog {}: {error}",
                    path.display()
                );
                #[cfg(target_os = "linux")]
                if matches!(self.sink, CatalogSink::Watched(_)) {
                    return CatalogOutcome::Failed(path);
                }
                CatalogOutcome::Ignored
            }
        }
    }
}

pub(super) fn next_direct_result(
    loads: &CatalogLoads,
    results: &mpsc::Receiver<CatalogResult>,
) -> Option<CatalogResult> {
    match loads.retry_deadline() {
        Some(at) => results
            .recv_timeout(at.saturating_duration_since(Instant::now()))
            .ok(),
        None if !loads.running.is_empty() => results.recv().ok(),
        None => None,
    }
}

pub(super) fn has_work(loads: &CatalogLoads) -> bool {
    !loads.running.is_empty() || !loads.pending.is_empty()
}

fn load_watched_catalog(
    path: &Path,
    watched: Option<&CompletionWatchPaths>,
    #[cfg(target_os = "linux")] expected_inode: Option<FileIdentity>,
    read: impl Fn(&Path) -> std::io::Result<Option<Vec<CommandCompletionConfig>>>,
) -> CatalogLoad {
    #[cfg(target_os = "linux")]
    if expected_inode.is_some_and(|identity| !identity.matches_path(path)) {
        return CatalogLoad::InodeChanged;
    }
    // A link can change before its directory watch is installed. Return the
    // new watch paths first so the next read covers edits at the new target.
    let resolved = completion_watch_paths(path);
    if watched != Some(&resolved) {
        return CatalogLoad::Resolved(resolved);
    }

    // Read the resolved target so a later retarget cannot send the open
    // through the configured link to a different catalog.
    let read_path = resolved.target.as_deref().unwrap_or(path);
    let result = read(read_path);

    // Still report read failures for paths that could not be resolved. If
    // the path became accessible, install its watches before publishing it.
    if resolved.target.is_none() && matches!(result, Ok(Some(_))) {
        let refreshed = completion_watch_paths(path);
        if refreshed != resolved {
            return CatalogLoad::Resolved(refreshed);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if expected_inode.is_some_and(|identity| !identity.matches_path(path)) {
            return CatalogLoad::InodeChanged;
        }
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
        {
            let inode = InodeFile::open(read_path)
                .filter(|inode| read_path == path || inode.matches_path(path));
            return CatalogLoad::Busy(inode);
        }
    }
    CatalogLoad::Loaded(result)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    use parking_lot::Mutex;

    use crate::command_editor::CompletionCatalogs;
    #[cfg(unix)]
    use crate::command_editor::read_catalog;
    use crate::runtime::WATCH_DEBOUNCE;
    use crate::runtime::watch_event_channel;
    use crate::runtime::watch_paths::WatchPaths;

    fn receive_watched(events: &super::super::WatchEvents) -> CatalogResult {
        let WatchMessage::CatalogLoaded(result) = receive(&events.receiver) else {
            panic!("expected catalog completion");
        };
        result
    }

    fn apply(
        loads: &mut CatalogLoads,
        result: CatalogResult,
        catalogs: &mut CompletionCatalogs,
        paths: &mut WatchPaths,
    ) -> (bool, bool) {
        match loads.apply_result(result) {
            CatalogOutcome::Resolved(path, watched) => {
                paths.completions.insert(path, watched);
                (true, false)
            }
            CatalogOutcome::Loaded(path, entries) => {
                catalogs.apply(path, entries);
                (false, true)
            }
            CatalogOutcome::Ignored | CatalogOutcome::RetryScheduled => (false, false),
            #[cfg(target_os = "linux")]
            CatalogOutcome::Busy(..) | CatalogOutcome::Failed(_) => (false, false),
        }
    }

    use super::*;
    use crate::runtime::tests::receive;
    #[cfg(unix)]
    use crate::runtime::watch_config_dir;

    #[test]
    fn spawn_backoff_keeps_pending_work_and_allows_other_paths_to_start() {
        let path = PathBuf::from("blocked.json");
        let healthy = PathBuf::from("healthy.json");
        let (_sender, events) = watch_event_channel();
        let mut loads = CatalogLoads::new(CatalogSink::Watched(events.sender.clone()));
        loads.request(std::slice::from_ref(&path), |_| false);
        let revision = loads.configured[&path];
        let mut now = Instant::now();

        for delay_ms in [100, 200, 400, 800, 1000, 1000] {
            let pending = loads.pending.get_mut(&path).unwrap();
            assert!(pending.defer(now));
            let deadline = now + Duration::from_millis(delay_ms);
            assert_eq!(loads.retry_deadline(), Some(deadline));
            assert_eq!(loads.next_ready_path(now), None);
            assert_eq!(loads.next_ready_path(deadline), Some(path.clone()));
            now = deadline;
        }
        loads.request(&[path.clone(), healthy.clone()], |_| false);
        let now = Instant::now();
        assert!(loads.pending.get_mut(&path).unwrap().defer(now));
        assert_eq!(loads.next_ready_path(now), Some(healthy.clone()));
        let pending = &loads.pending[&path];
        assert_eq!(pending.revision, revision);
        assert!(matches!(pending.work, CatalogWork::Resolve));

        let resolved = completion_watch_paths(&path);
        let pending = loads.pending.remove(&path).unwrap();
        loads.running.insert(path.clone(), pending);
        assert!(matches!(
            loads.apply_result((path.clone(), revision, CatalogLoad::Resolved(resolved))),
            CatalogOutcome::Resolved(resolved_path, _) if resolved_path == path
        ));
        let pending = loads.pending.get_mut(&path).unwrap();
        assert!(pending.defer(now));
        assert_eq!(pending.revision, revision);
        assert!(matches!(pending.work, CatalogWork::Read));
        assert_eq!(pending.ready_at, now + WATCH_DEBOUNCE);

        loads.request(std::slice::from_ref(&healthy), |_| false);
        assert!(!loads.pending.contains_key(&path));
    }

    #[test]
    fn busy_catalog_retries_keep_their_backoff_and_stop_until_a_new_request() {
        use std::io::ErrorKind;

        let path = PathBuf::from("busy.json");
        let paths = std::slice::from_ref(&path);
        let (mut loads, _) = CatalogLoads::direct();
        loads.request(paths, |_| false);
        let revision = loads.configured[&path];
        for delay_ms in [100, 200, 400, 800, 1000, 1000, 1000, 1000] {
            let pending = loads.pending.remove(&path).unwrap();
            loads.running.insert(path.clone(), pending);
            let started = Instant::now();
            let busy = CatalogLoad::Loaded(Err(ErrorKind::WouldBlock.into()));
            assert!(matches!(
                loads.apply_result((path.clone(), revision, busy)),
                CatalogOutcome::RetryScheduled
            ));
            let delay = Duration::from_millis(delay_ms);
            let next = loads.retry_deadline().unwrap();
            assert!(next >= started + delay && next <= Instant::now() + delay);
        }
        let pending = loads.pending.remove(&path).unwrap();
        loads.running.insert(path.clone(), pending);
        let busy = CatalogLoad::Loaded(Err(ErrorKind::WouldBlock.into()));
        assert!(matches!(
            loads.apply_result((path.clone(), revision, busy)),
            CatalogOutcome::Ignored
        ));
        assert!(!has_work(&loads));
        loads.request(paths, |_| true);
        assert!(has_work(&loads));
    }

    #[test]
    fn unwatched_catalogs_publish_while_another_read_is_stalled() {
        let stalled = PathBuf::from("a-stalled.json");
        let ready = PathBuf::from("b-ready.json");
        let files = [stalled.clone(), ready.clone()];
        let (mut loads, results) = CatalogLoads::direct();
        let mut catalogs = CompletionCatalogs::default();
        let mut paths = WatchPaths::default();
        let (started, start) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = std::sync::Arc::new(Mutex::new(wait));
        loads.request(&files, |_| false);
        loads.start_pending(&paths.completions, Instant::now(), move |path| {
            let command = if path == stalled {
                started.send(()).unwrap();
                receive(&wait.lock());
                "stalled"
            } else {
                "ready"
            };
            Ok(Some(vec![CommandCompletionConfig {
                command: command.into(),
                subcommands: Vec::new(),
            }]))
        });

        receive(&start);
        let result = receive(&results);
        assert_eq!(result.0, ready);
        assert_eq!(
            apply(&mut loads, result, &mut catalogs, &mut paths),
            (false, true)
        );
        assert_eq!(catalogs.merge(&files)[0].command, "ready");
        release.send(()).unwrap();
        let result = receive(&results);
        assert_eq!(
            apply(&mut loads, result, &mut catalogs, &mut paths),
            (false, true)
        );
        let entries = catalogs.merge(&files);
        assert_eq!(entries[0].command, "stalled");
        assert_eq!(entries[1].command, "ready");
        assert_eq!(loads.next_check_at(), None);
    }

    #[cfg(unix)]
    #[test]
    fn catalog_retargeted_before_watch_installation_is_watched_before_reading() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config/config.toml");
        let routing = root.path().join("routing");
        let old = root.path().join("old");
        let new = root.path().join("new");
        for dir in [&routing, &old, &new] {
            std::fs::create_dir(dir).unwrap();
        }
        let catalog = routing.join("catalog.json");
        let old_target = old.join("commands.json");
        let new_target = new.join("commands.json");
        std::fs::write(&old_target, r#"{"command":"old"}"#).unwrap();
        std::fs::write(&new_target, r#"{"command":"new"}"#).unwrap();
        symlink(&old_target, &catalog).unwrap();
        let files = [catalog.clone()];
        let mut watcher = watch_config_dir(&config_path, |_| {}).unwrap();
        let (_sender, events) = watch_event_channel();
        let mut loads = CatalogLoads::new(CatalogSink::Watched(events.sender.clone()));
        let mut catalogs = CompletionCatalogs::default();
        let mut paths = WatchPaths::default();
        let next = || receive_watched(&events);

        loads.request(&files, |_| false);
        loads.start_pending(&paths.completions, Instant::now(), |_| {
            panic!("must resolve before reading")
        });
        let initial = next();
        std::fs::remove_file(&catalog).unwrap();
        symlink(&new_target, &catalog).unwrap();

        assert_eq!(
            apply(&mut loads, initial, &mut catalogs, &mut paths),
            (true, false)
        );
        paths.refresh(&mut watcher, &config_path, Some(&files));
        let directories = paths.external_file_directories(&config_path);
        assert!(directories.contains(&old.canonicalize().unwrap()));
        assert!(!directories.contains(&new.canonicalize().unwrap()));

        loads.start_pending(&paths.completions, Instant::now(), |_| {
            panic!("must watch the new target before reading")
        });
        assert_eq!(
            apply(&mut loads, next(), &mut catalogs, &mut paths),
            (true, false)
        );
        paths.refresh(&mut watcher, &config_path, Some(&files));
        assert!(
            paths
                .external_file_directories(&config_path)
                .contains(&new.canonicalize().unwrap())
        );
        assert!(catalogs.merge(&files).is_empty());

        let new_target = new_target.canonicalize().unwrap();
        loads.start_pending(&paths.completions, Instant::now(), move |path| {
            assert_eq!(path, new_target);
            read_catalog(path)
        });
        assert_eq!(
            apply(&mut loads, next(), &mut catalogs, &mut paths),
            (false, true)
        );
        assert_eq!(catalogs.merge(&files)[0].command, "new");
    }

    #[cfg(unix)]
    #[test]
    fn catalog_read_uses_the_watched_target_if_the_link_changes_after_validation() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("catalog.json");
        let old = dir.path().join("old.json");
        let new = dir.path().join("new.json");
        std::fs::write(&old, r#"{"command":"old"}"#).unwrap();
        std::fs::write(&new, r#"{"command":"new"}"#).unwrap();
        symlink(&old, &catalog).unwrap();
        let watched = completion_watch_paths(&catalog);

        let result = load_watched_catalog(
            &catalog,
            Some(&watched),
            #[cfg(target_os = "linux")]
            None,
            |path| {
                std::fs::remove_file(&catalog).unwrap();
                symlink(&new, &catalog).unwrap();
                read_catalog(path)
            },
        );

        assert!(matches!(
            result,
            CatalogLoad::Loaded(Ok(Some(entries))) if entries[0].command == "old"
        ));
    }

    #[test]
    fn repeated_reloads_of_a_blocked_catalog_leave_other_worker_slots_free() {
        let path = PathBuf::from("catalog.json");
        let healthy = PathBuf::from("healthy.json");
        let (_sender, events) = watch_event_channel();
        let mut loads = CatalogLoads::new(CatalogSink::Watched(events.sender.clone()));
        let mut catalogs = CompletionCatalogs::default();
        let mut watches = WatchPaths::default();
        let (release, wait) = mpsc::channel();
        let wait = std::sync::Arc::new(Mutex::new(wait));
        let config = |command: &str| CommandCompletionConfig {
            command: command.into(),
            subcommands: Vec::new(),
        };
        let next = || receive_watched(&events);
        loads.request(std::slice::from_ref(&path), |_| true);
        loads.start_pending(&watches.completions, Instant::now(), |_| {
            panic!("must register watches before reading")
        });
        let resolved = next();
        assert_eq!(
            apply(&mut loads, resolved, &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(&watches.completions, Instant::now(), move |_| {
            receive(&wait.lock());
            Ok(Some(vec![config("old")]))
        });
        for _ in 0..CatalogLoads::MAX_RUNNING {
            loads.request(std::slice::from_ref(&path), |_| true);
            loads.start_pending(&watches.completions, Instant::now(), |_| {
                panic!("replacement must wait for the existing worker")
            });
            assert_eq!(loads.running.len(), 1);
            assert_eq!(loads.pending.len(), 1);
        }
        loads.request(&[path.clone(), healthy.clone()], |_| false);
        loads.start_pending(&watches.completions, Instant::now(), |_| {
            panic!("must register watches before reading")
        });
        let resolved = next();
        assert_eq!(resolved.0, healthy);
        assert_eq!(
            apply(&mut loads, resolved, &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(&watches.completions, Instant::now(), move |_| {
            Ok(Some(vec![config("healthy")]))
        });
        assert_eq!(
            apply(&mut loads, next(), &mut catalogs, &mut watches),
            (false, true)
        );
        assert_eq!(loads.retry_deadline(), None);
        release.send(()).unwrap();
        let older = next();
        assert_eq!(
            apply(&mut loads, older, &mut catalogs, &mut watches),
            (false, false)
        );
        assert!(loads.running.is_empty());
        loads.start_pending(&watches.completions, Instant::now(), |_| {
            panic!("must register watches before reading")
        });
        assert_eq!(
            apply(&mut loads, next(), &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(&watches.completions, Instant::now(), move |_| {
            Ok(Some(vec![config("latest")]))
        });
        assert_eq!(
            apply(&mut loads, next(), &mut catalogs, &mut watches),
            (false, true)
        );

        let mut editor = crate::CommandEditorConfig {
            completion_files: vec![path, healthy],
            ..Default::default()
        };
        catalogs.update_editor(&mut editor);
        assert_eq!(editor.command_completions[0].command, "latest");
        assert_eq!(editor.command_completions[1].command, "healthy");
    }
}

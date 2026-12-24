use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use super::CompletionWatchPaths;
use super::SpawnBackoff;
use super::WATCH_DEBOUNCE;
use super::WatchPaths;
use super::completion_watch_paths;
use crate::command_editor::CommandCompletionConfig;
use crate::command_editor::CompletionCatalogs;
use crate::command_editor::read_catalog;

type CatalogResult = (PathBuf, u64, CatalogLoad);

enum CatalogLoad {
    Resolved(CompletionWatchPaths),
    Loaded(std::io::Result<Option<Vec<CommandCompletionConfig>>>),
}

enum CatalogWork {
    Resolve,
    Read,
}

struct PendingCatalog {
    revision: u64,
    work: CatalogWork,
    ready_at: Instant,
    backoff: SpawnBackoff,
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
            backoff: SpawnBackoff::default(),
        }
    }

    fn defer_spawn(
        &mut self,
        now: Instant,
    ) {
        self.ready_at = self.backoff.retry_at(now);
    }
}

pub(super) struct CatalogLoads {
    watch: bool,
    pending: BTreeMap<PathBuf, PendingCatalog>,
    configured: BTreeMap<PathBuf, u64>,
    next_revision: u64,
    running: BTreeSet<PathBuf>,
    sender: mpsc::Sender<CatalogResult>,
    results: mpsc::Receiver<CatalogResult>,
}

impl CatalogLoads {
    const MAX_RUNNING: usize = 8;

    pub(super) fn new() -> Self {
        let (sender, results) = mpsc::channel();
        Self {
            watch: true,
            pending: BTreeMap::new(),
            configured: BTreeMap::new(),
            next_revision: 0,
            running: BTreeSet::new(),
            sender,
            results,
        }
    }

    fn without_watcher() -> Self {
        Self {
            watch: false,
            ..Self::new()
        }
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
                let work = if self.watch {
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
        let check_results =
            (!self.running.is_empty()).then(|| Instant::now() + Duration::from_millis(25));
        self.retry_deadline().into_iter().chain(check_results).min()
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
            .filter(|(path, _)| !self.running.contains(*path))
            .map(|(_, pending)| pending.ready_at)
            .min()
    }

    fn next_ready_path(
        &self,
        now: Instant,
    ) -> Option<PathBuf> {
        self.pending.iter().find_map(|(path, pending)| {
            (!self.running.contains(path) && pending.ready_at <= now).then(|| path.clone())
        })
    }

    pub(super) fn start_pending(
        &mut self,
        paths: &WatchPaths,
        read: impl Fn(&Path) -> std::io::Result<Option<Vec<CommandCompletionConfig>>>
        + Clone
        + Send
        + 'static,
    ) {
        // Separate reads so one blocked path does not hold other catalogs
        // or the watcher. Bound the number of threads if storage never
        // responds.
        let now = Instant::now();
        while self.running.len() < Self::MAX_RUNNING {
            let Some(path) = self.next_ready_path(now) else {
                break;
            };
            let pending = self.pending.get_mut(&path).unwrap();
            let revision = pending.revision;
            let sender = self.sender.clone();
            let read = read.clone();
            let watch = self.watch;
            let worker_path = path.clone();
            let watched = match pending.work {
                CatalogWork::Resolve => None,
                CatalogWork::Read => paths.completions.get(&path).cloned(),
            };
            match std::thread::Builder::new()
                .name("completion-catalog".into())
                .spawn(move || {
                    let result = if watch {
                        load_watched_catalog(&worker_path, watched.as_ref(), read)
                    } else {
                        CatalogLoad::Loaded(read(&worker_path))
                    };
                    let _ = sender.send((worker_path, revision, result));
                }) {
                Ok(_) => {
                    self.pending.remove(&path);
                    self.running.insert(path);
                }
                Err(error) => {
                    pending.defer_spawn(Instant::now());
                    warn!("failed to start completion catalog reader: {error}");
                }
            }
        }
    }

    pub(super) fn collect(
        &mut self,
        catalogs: &mut CompletionCatalogs,
        paths: &mut WatchPaths,
    ) -> (bool, bool) {
        let mut watches_updated = false;
        let mut entries_updated = false;
        while let Ok(result) = self.results.try_recv() {
            let (watch, entries) = self.apply_result(result, catalogs, paths);
            watches_updated |= watch;
            entries_updated |= entries;
        }
        (watches_updated, entries_updated)
    }

    fn apply_result(
        &mut self,
        (path, revision, result): CatalogResult,
        catalogs: &mut CompletionCatalogs,
        paths: &mut WatchPaths,
    ) -> (bool, bool) {
        self.running.remove(&path);
        if self.configured.get(&path) != Some(&revision) {
            return (false, false);
        }
        match result {
            CatalogLoad::Resolved(watched) => {
                paths.completions.insert(path.clone(), watched);
                self.pending.insert(
                    path,
                    PendingCatalog::new(revision, CatalogWork::Read, Instant::now()),
                );
                (true, false)
            }
            CatalogLoad::Loaded(Ok(entries)) => {
                catalogs.apply(path, entries);
                (false, true)
            }
            CatalogLoad::Loaded(Err(_)) => {
                // A writer using another hard link might never generate a
                // close event at the configured path.
                let retry_at = Instant::now() + WATCH_DEBOUNCE;
                self.pending.insert(
                    path,
                    PendingCatalog::new(revision, CatalogWork::Read, retry_at),
                );
                (false, false)
            }
        }
    }
}

pub(super) fn load_unwatched_catalogs(
    files: &[PathBuf],
    publish: impl Fn(&mut CompletionCatalogs),
) {
    let mut loads = CatalogLoads::without_watcher();
    loads.request(files, |_| false);
    let mut catalogs = CompletionCatalogs::default();
    let mut paths = WatchPaths::default();
    loop {
        loads.start_pending(&paths, read_catalog);
        let result = match loads.retry_deadline() {
            Some(at) => loads
                .results
                .recv_timeout(at.saturating_duration_since(Instant::now()))
                .ok(),
            None if !loads.running.is_empty() => loads.results.recv().ok(),
            None => return,
        };
        if let Some(result) = result {
            let (_, first_updated) = loads.apply_result(result, &mut catalogs, &mut paths);
            let (_, more_updated) = loads.collect(&mut catalogs, &mut paths);
            if first_updated || more_updated {
                publish(&mut catalogs);
            }
        }
    }
}

fn load_watched_catalog(
    path: &Path,
    watched: Option<&CompletionWatchPaths>,
    read: impl Fn(&Path) -> std::io::Result<Option<Vec<CommandCompletionConfig>>>,
) -> CatalogLoad {
    // A link can change before its directory watch is installed. Return the
    // new watch paths first so the next read covers edits at the new target.
    let resolved = completion_watch_paths(path);
    if watched != Some(&resolved) {
        return CatalogLoad::Resolved(resolved);
    }

    // Read the resolved target so a later retarget cannot send the open
    // through the configured link to a different catalog.
    if let Some(target) = &resolved.target {
        return CatalogLoad::Loaded(read(target));
    }

    // Still report read failures for paths that could not be resolved. If
    // the path became accessible, install its watches before publishing it.
    let result = read(path);
    if matches!(result, Ok(Some(_))) {
        let refreshed = completion_watch_paths(path);
        if refreshed != resolved {
            return CatalogLoad::Resolved(refreshed);
        }
    }
    CatalogLoad::Loaded(result)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use parking_lot::Mutex;

    use super::*;
    use crate::runtime::tests::receive;
    #[cfg(unix)]
    use crate::runtime::watch_config_dir;

    #[test]
    fn spawn_backoff_keeps_pending_work_and_allows_other_paths_to_start() {
        let path = PathBuf::from("blocked.json");
        let healthy = PathBuf::from("healthy.json");
        let mut loads = CatalogLoads::new();
        let mut paths = WatchPaths::default();
        let mut catalogs = CompletionCatalogs::default();
        loads.request(std::slice::from_ref(&path), |_| false);
        let revision = loads.configured[&path];
        let mut now = Instant::now();

        for delay_ms in [100, 200, 400, 800, 1000, 1000] {
            let pending = loads.pending.get_mut(&path).unwrap();
            pending.defer_spawn(now);
            let deadline = now + Duration::from_millis(delay_ms);
            assert_eq!(loads.retry_deadline(), Some(deadline));
            assert_eq!(loads.next_ready_path(now), None);
            assert_eq!(loads.next_ready_path(deadline), Some(path.clone()));
            now = deadline;
        }
        loads.request(&[path.clone(), healthy.clone()], |_| false);
        let now = Instant::now();
        loads.pending.get_mut(&path).unwrap().defer_spawn(now);
        assert_eq!(loads.next_ready_path(now), Some(healthy.clone()));
        let pending = &loads.pending[&path];
        assert_eq!(pending.revision, revision);
        assert!(matches!(pending.work, CatalogWork::Resolve));

        let resolved = completion_watch_paths(&path);
        assert_eq!(
            loads.apply_result(
                (path.clone(), revision, CatalogLoad::Resolved(resolved)),
                &mut catalogs,
                &mut paths,
            ),
            (true, false)
        );
        let pending = loads.pending.get_mut(&path).unwrap();
        pending.defer_spawn(now);
        assert_eq!(pending.revision, revision);
        assert!(matches!(pending.work, CatalogWork::Read));
        assert_eq!(pending.ready_at, now + WATCH_DEBOUNCE);

        loads.request(std::slice::from_ref(&healthy), |_| false);
        assert!(!loads.pending.contains_key(&path));
    }

    #[test]
    fn unwatched_catalogs_publish_while_another_read_is_stalled() {
        let stalled = PathBuf::from("a-stalled.json");
        let ready = PathBuf::from("b-ready.json");
        let files = [stalled.clone(), ready.clone()];
        let mut loads = CatalogLoads::without_watcher();
        let mut catalogs = CompletionCatalogs::default();
        let mut paths = WatchPaths::default();
        let (started, start) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = std::sync::Arc::new(Mutex::new(wait));
        loads.request(&files, |_| false);
        loads.start_pending(&paths, move |path| {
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
        let result = receive(&loads.results);
        assert_eq!(result.0, ready);
        assert_eq!(
            loads.apply_result(result, &mut catalogs, &mut paths),
            (false, true)
        );
        assert_eq!(catalogs.merge(&files)[0].command, "ready");
        release.send(()).unwrap();
        let result = receive(&loads.results);
        assert_eq!(
            loads.apply_result(result, &mut catalogs, &mut paths),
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
        let mut loads = CatalogLoads::new();
        let mut catalogs = CompletionCatalogs::default();
        let mut paths = WatchPaths::default();
        let next = |loads: &CatalogLoads| receive(&loads.results);

        loads.request(&files, |_| false);
        loads.start_pending(&paths, |_| panic!("must resolve before reading"));
        let initial = next(&loads);
        std::fs::remove_file(&catalog).unwrap();
        symlink(&new_target, &catalog).unwrap();

        assert_eq!(
            loads.apply_result(initial, &mut catalogs, &mut paths),
            (true, false)
        );
        paths.refresh(&mut watcher, &config_path, Some(&files));
        assert!(paths.external_dirs.contains(&old.canonicalize().unwrap()));
        assert!(!paths.external_dirs.contains(&new.canonicalize().unwrap()));

        loads.start_pending(&paths, |_| {
            panic!("must watch the new target before reading")
        });
        assert_eq!(
            loads.apply_result(next(&loads), &mut catalogs, &mut paths),
            (true, false)
        );
        paths.refresh(&mut watcher, &config_path, Some(&files));
        assert!(paths.external_dirs.contains(&new.canonicalize().unwrap()));
        assert!(catalogs.merge(&files).is_empty());

        let new_target = new_target.canonicalize().unwrap();
        loads.start_pending(&paths, move |path| {
            assert_eq!(path, new_target);
            read_catalog(path)
        });
        assert_eq!(
            loads.apply_result(next(&loads), &mut catalogs, &mut paths),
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

        let result = load_watched_catalog(&catalog, Some(&watched), |path| {
            std::fs::remove_file(&catalog).unwrap();
            symlink(&new, &catalog).unwrap();
            read_catalog(path)
        });

        assert!(matches!(
            result,
            CatalogLoad::Loaded(Ok(Some(entries))) if entries[0].command == "old"
        ));
    }

    #[test]
    fn repeated_reloads_of_a_blocked_catalog_leave_other_worker_slots_free() {
        let path = PathBuf::from("catalog.json");
        let healthy = PathBuf::from("healthy.json");
        let mut loads = CatalogLoads::new();
        let mut catalogs = CompletionCatalogs::default();
        let mut watches = WatchPaths::default();
        let (release, wait) = mpsc::channel();
        let wait = std::sync::Arc::new(Mutex::new(wait));
        let config = |command: &str| CommandCompletionConfig {
            command: command.into(),
            subcommands: Vec::new(),
        };
        let next = |loads: &CatalogLoads| receive(&loads.results);
        loads.request(std::slice::from_ref(&path), |_| true);
        loads.start_pending(&watches, |_| panic!("must register watches before reading"));
        let resolved = next(&loads);
        assert_eq!(
            loads.apply_result(resolved, &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(&watches, move |_| {
            receive(&wait.lock());
            Ok(Some(vec![config("old")]))
        });
        for _ in 0..CatalogLoads::MAX_RUNNING {
            loads.request(std::slice::from_ref(&path), |_| true);
            loads.start_pending(&watches, |_| {
                panic!("replacement must wait for the existing worker")
            });
            assert_eq!(loads.running.len(), 1);
            assert_eq!(loads.pending.len(), 1);
        }
        loads.request(&[path.clone(), healthy.clone()], |_| false);
        loads.start_pending(&watches, |_| panic!("must register watches before reading"));
        let resolved = next(&loads);
        assert_eq!(resolved.0, healthy);
        assert_eq!(
            loads.apply_result(resolved, &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(&watches, move |_| Ok(Some(vec![config("healthy")])));
        assert_eq!(
            loads.apply_result(next(&loads), &mut catalogs, &mut watches),
            (false, true)
        );
        assert_eq!(loads.retry_deadline(), None);
        release.send(()).unwrap();
        let older = next(&loads);
        assert_eq!(
            loads.apply_result(older, &mut catalogs, &mut watches),
            (false, false)
        );
        assert!(loads.running.is_empty());
        loads.start_pending(&watches, |_| panic!("must register watches before reading"));
        assert_eq!(
            loads.apply_result(next(&loads), &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(&watches, move |_| Ok(Some(vec![config("latest")])));
        assert_eq!(
            loads.apply_result(next(&loads), &mut catalogs, &mut watches),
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

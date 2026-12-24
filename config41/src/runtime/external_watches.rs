use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::mpsc;
use std::thread;

use notify::Event;
use notify::RecommendedWatcher;
use notify::Watcher as _;

use super::WatchEvents;
use super::WatchMessage;
use super::watch_paths::discard_directory_watches;
use super::watch_paths::sync_directory_watches;

struct DirectoryUpdate {
    desired: BTreeSet<PathBuf>,
    invalidated: BTreeSet<PathBuf>,
}

#[derive(Debug)]
pub(super) struct DirectoryUpdateResult {
    added: BTreeSet<PathBuf>,
    failed: bool,
}

#[derive(Default)]
pub(super) struct ExternalWatches {
    desired: BTreeSet<PathBuf>,
    attempted: BTreeSet<PathBuf>,
    invalidated: BTreeSet<PathBuf>,
    jobs: Option<Arc<mpsc::Sender<DirectoryUpdate>>>,
    requested: bool,
    in_flight: Option<BTreeSet<PathBuf>>,
    failed: bool,
}

impl ExternalWatches {
    pub(super) fn update(
        &mut self,
        desired: BTreeSet<PathBuf>,
    ) -> BTreeSet<PathBuf> {
        // A returning directory may still be registered if the worker has
        // not processed its removal. In that case it reports no new watch.
        let handoffs = self
            .desired
            .difference(&desired)
            .chain(
                desired
                    .difference(&self.desired)
                    .filter(|dir| self.attempted.contains(*dir)),
            )
            .cloned()
            .collect();
        self.requested |= self.desired != desired || (self.in_flight.is_none() && self.failed);
        self.desired = desired;
        handoffs
    }

    pub(super) fn invalidate(
        &mut self,
        discard: impl Fn(&Path) -> bool,
    ) {
        // An in-flight registration may have opened the directory just before
        // it was replaced. Retire it even if the new path has the same name.
        self.invalidated.extend(
            self.desired
                .iter()
                .chain(&self.attempted)
                .chain(self.in_flight.iter().flatten())
                .filter(|dir| discard(dir))
                .cloned(),
        );
        self.attempted.retain(|dir| !self.invalidated.contains(dir));
        self.requested |= !self.invalidated.is_empty();
    }

    pub(super) fn awaiting(
        &self,
        dirs: &BTreeSet<PathBuf>,
    ) -> bool {
        dirs.intersection(&self.desired)
            .any(|dir| !self.attempted.contains(dir))
    }

    pub(super) fn covers_event(
        &self,
        event: &Event,
    ) -> bool {
        event.paths.iter().any(|path| {
            self.desired.contains(path)
                || path.parent().is_some_and(|dir| self.desired.contains(dir))
        })
    }

    pub(super) fn start_pending(
        &mut self,
        events: &WatchEvents,
    ) {
        if self.in_flight.is_some() || !self.requested {
            return;
        }
        // Keep newer requests here while a filesystem call is in flight.
        let update = DirectoryUpdate {
            desired: self.desired.clone(),
            invalidated: std::mem::take(&mut self.invalidated),
        };
        self.requested = false;
        if self.jobs.is_none() {
            match start_worker(events.sender.clone()) {
                Ok(jobs) => self.jobs = Some(jobs),
                Err(error) => warn!("failed to start external directory watcher: {error}"),
            }
        }
        if self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(update).is_ok())
        {
            self.in_flight = Some(self.desired.clone());
        } else {
            self.jobs = None;
            self.attempted = self.desired.clone();
            self.failed = true;
        }
    }

    pub(super) fn finish(
        &mut self,
        result: DirectoryUpdateResult,
    ) -> BTreeSet<PathBuf> {
        let Some(attempted) = self.in_flight.take() else {
            return BTreeSet::new();
        };
        self.failed = result.failed;
        self.attempted = attempted;
        self.attempted.retain(|dir| !self.invalidated.contains(dir));
        // Only catch up paths that still use the reported registrations.
        result
            .added
            .into_iter()
            .filter(|dir| self.desired.contains(dir) && self.attempted.contains(dir))
            .collect()
    }
}

fn start_worker(
    events: Weak<mpsc::Sender<WatchMessage>>
) -> std::io::Result<Arc<mpsc::Sender<DirectoryUpdate>>> {
    let (jobs, work) = mpsc::channel();
    let jobs = Arc::new(jobs);
    let owner = Arc::downgrade(&jobs);
    thread::Builder::new()
        .name("external-directory-watches".into())
        .spawn(move || run_worker(owner, work, events))?;
    Ok(jobs)
}

fn run_worker(
    owner: Weak<mpsc::Sender<DirectoryUpdate>>,
    work: mpsc::Receiver<DirectoryUpdate>,
    events: Weak<mpsc::Sender<WatchMessage>>,
) {
    let mut watcher = None;
    let mut watched = BTreeSet::new();
    while let Ok(update) = work.recv()
        && owner.strong_count() > 0
    {
        if watcher.is_none() {
            let event_sender = events.clone();
            match RecommendedWatcher::new(
                move |event| {
                    if let Some(sender) = event_sender.upgrade() {
                        let _ = sender.send(WatchMessage::ExternalDirectoryEvent(event));
                    }
                },
                notify::Config::default().with_follow_symlinks(false),
            ) {
                Ok(backend) => watcher = Some(backend),
                Err(error) => warn!("failed to create external directory watcher: {error}"),
            }
        }
        let added = if let Some(watcher) = &mut watcher {
            discard_directory_watches(watcher, &mut watched, |dir| {
                update.invalidated.contains(dir)
            });
            sync_directory_watches(watcher, &mut watched, &update.desired)
        } else {
            BTreeSet::new()
        };
        let Some(sender) = events.upgrade() else {
            break;
        };
        let result = DirectoryUpdateResult {
            failed: watched != update.desired,
            added,
        };
        if sender
            .send(WatchMessage::ExternalDirectoriesUpdated(result))
            .is_err()
        {
            break;
        }
    }
    // Dropping the job sender lets the config watcher exit even if a filesystem
    // call is still running. This worker drops the backend when the call
    // returns.
}

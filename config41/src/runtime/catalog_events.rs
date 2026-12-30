use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;

use super::catalog_loads::CatalogLoads;
use super::watch_event::write_complete;
use super::watch_paths::CompletionWatchPaths;
use super::watch_paths::touches_link_or_ancestor;

enum CatalogEventState {
    Pending(Instant),
    Writing,
}

#[derive(Default)]
pub(super) struct CatalogEvents {
    states: BTreeMap<PathBuf, CatalogEventState>,
    rescan_deadline: Option<Instant>,
}

impl CatalogEvents {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.states
            .values()
            .filter_map(|state| match *state {
                CatalogEventState::Pending(at) => Some(at),
                CatalogEventState::Writing => None,
            })
            .chain(self.rescan_deadline)
            .min()
    }

    /// Schedule a debounced reload for a catalog whose directory watch just
    /// changed owners or finished attaching. A handoff can drop a retiring
    /// watcher's `Close(Write)`, so clear `Writing` and let the new watcher's
    /// debounce window catch either a completed save or further writes.
    /// Without Linux read leases, a writer paused across a handoff for longer
    /// than the debounce window matches macOS debounced behavior.
    pub(super) fn handoff(
        &mut self,
        loads: &mut CatalogLoads,
        catalog: &Path,
        deadline: Instant,
    ) {
        loads.invalidate(catalog);
        self.states
            .insert(catalog.to_owned(), CatalogEventState::Pending(deadline));
    }

    pub(super) fn rescan(
        &mut self,
        loads: &mut CatalogLoads,
        deadline: Instant,
    ) {
        // Lost events may include a new write, invalidating earlier
        // confirmations and in-flight reads.
        loads.invalidate_all();
        self.states.clear();
        self.rescan_deadline = Some(deadline);
    }

    pub(super) fn record(
        &mut self,
        loads: &mut CatalogLoads,
        event: &Event,
        watched_catalogs: &BTreeMap<PathBuf, CompletionWatchPaths>,
        path_tree_changed: bool,
        data_write: bool,
        deadline: Instant,
    ) {
        for (catalog, watched) in watched_catalogs {
            let touches_file = event.paths.iter().any(|path| watched.files.contains(path));
            let touches_parent = path_tree_changed
                && event.paths.iter().any(|path| {
                    touches_link_or_ancestor(path, watched.files.iter(), &watched.links)
                });
            let topology_changed = touches_parent || (touches_file && path_tree_changed);
            if topology_changed || (touches_file && write_complete(event.kind)) {
                loads.invalidate(catalog);
                self.states
                    .insert(catalog.clone(), CatalogEventState::Pending(deadline));
            } else if touches_file && data_write {
                loads.invalidate(catalog);
                self.states
                    .insert(catalog.clone(), CatalogEventState::Writing);
            }
        }
    }

    pub(super) fn flush(
        &mut self,
        loads: &mut CatalogLoads,
        configured: Option<&[PathBuf]>,
        queued_at: Instant,
        config_changed: bool,
    ) {
        let from_rescan = self
            .rescan_deadline
            .take_if(|deadline| *deadline <= queued_at)
            .is_some();
        let ready: BTreeSet<_> = self
            .states
            .extract_if(.., |_, state| {
                matches!(*state, CatalogEventState::Pending(deadline) if deadline <= queued_at)
            })
            .map(|(path, _)| path)
            .collect();
        if ready.is_empty() && !from_rescan && !config_changed {
            return;
        }
        if let Some(files) = configured {
            if config_changed {
                let configured_set: BTreeSet<&Path> = files.iter().map(PathBuf::as_path).collect();
                self.states
                    .retain(|path, _| configured_set.contains(path.as_path()));
            }
            // A save or active write observed after a rescan waits for its own
            // completion while unrelated catalogs flush on schedule.
            loads.request(files, |path| {
                ready.contains(path) || (from_rescan && !self.states.contains_key(path))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use notify::EventKind;
    use notify::event::ModifyKind;
    use notify::event::RenameMode;

    use super::*;

    #[test]
    fn repeated_catalog_saves_do_not_postpone_another_catalog() {
        let mut events = CatalogEvents::default();
        let mut loads = CatalogLoads::new(super::super::catalog_loads::CatalogSink::Watched(
            std::sync::Weak::new(),
        ));
        let frequent = PathBuf::from("frequent.toml");
        let stable = PathBuf::from("stable.toml");
        let configured = [frequent.clone(), stable.clone()];
        let watches = configured
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    CompletionWatchPaths {
                        files: BTreeSet::from([path.clone()]),
                        ..Default::default()
                    },
                )
            })
            .collect();
        loads.request(&configured, |_| false);
        loads.take_pending_paths();
        let due = Instant::now() + Duration::from_millis(100);
        let saved = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        for (path, deadline) in [
            (&frequent, due),
            (&stable, due),
            (&frequent, due + Duration::from_millis(50)),
            (&frequent, due + Duration::from_millis(90)),
        ] {
            events.record(
                &mut loads,
                &Event::new(saved).add_path(path.clone()),
                &watches,
                true,
                false,
                deadline,
            );
        }

        assert_eq!(events.deadline(), Some(due));
        events.flush(&mut loads, Some(&configured), due, false);
        assert_eq!(loads.take_pending_paths(), [stable]);

        let frequent_due = due + Duration::from_millis(90);
        assert_eq!(events.deadline(), Some(frequent_due));
        events.flush(&mut loads, Some(&configured), frequent_due, false);
        assert_eq!(loads.take_pending_paths(), [frequent]);
        assert_eq!(events.deadline(), None);
    }

    #[test]
    fn config_only_flush_does_not_consume_pending_catalog_rescan() {
        let mut events = CatalogEvents::default();
        let mut loads = CatalogLoads::new(super::super::catalog_loads::CatalogSink::Watched(
            std::sync::Weak::new(),
        ));
        let existing = PathBuf::from("existing.toml");
        let added = PathBuf::from("added.toml");
        loads.request(std::slice::from_ref(&existing), |_| false);
        loads.take_pending_paths();

        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        events.rescan(&mut loads, deadline);
        let configured = [existing.clone(), added.clone()];

        events.flush(&mut loads, Some(&configured), now, true);
        assert_eq!(loads.take_pending_paths(), std::slice::from_ref(&added));
        assert_eq!(events.deadline(), Some(deadline));

        events.flush(&mut loads, Some(&configured), deadline, false);
        assert_eq!(loads.take_pending_paths(), [added, existing]);
        assert_eq!(events.deadline(), None);
    }

    #[test]
    fn path_changes_and_rescans_invalidate_in_flight_catalog_loads() {
        use std::sync::mpsc;

        use parking_lot::Mutex;

        use super::super::catalog_loads::CatalogOutcome;
        use super::super::tests::receive;
        use crate::command_editor::CommandCompletionConfig;

        let catalog = PathBuf::from("catalog.json");
        let configured = [catalog.clone()];
        let watches = BTreeMap::from([(
            catalog.clone(),
            CompletionWatchPaths {
                files: BTreeSet::from([catalog.clone()]),
                ..Default::default()
            },
        )]);
        let mut events = CatalogEvents::default();
        let (mut loads, results) = CatalogLoads::direct();
        let entry = |name: &str| {
            Ok(Some(vec![CommandCompletionConfig {
                command: name.into(),
                subcommands: Vec::new(),
            }]))
        };

        // Start a load, then record a replacement event before the worker
        // finishes. The retired read must be ignored and replaced after flush.
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = std::sync::Arc::new(Mutex::new(release_rx));
        loads.request(&configured, |_| false);
        loads.start_pending(&watches, Instant::now(), move |_| {
            started_tx.send(()).unwrap();
            receive(&release_rx.lock());
            entry("stale")
        });
        receive(&started_rx);

        let due = Instant::now() + Duration::from_millis(100);
        let replaced = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(catalog.clone());
        events.record(&mut loads, &replaced, &watches, true, false, due);
        release_tx.send(()).unwrap();
        assert!(matches!(
            loads.apply_result(receive(&results)),
            CatalogOutcome::Ignored
        ));

        events.flush(&mut loads, Some(&configured), due, false);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = std::sync::Arc::new(Mutex::new(release_rx));
        loads.start_pending(&watches, Instant::now(), move |_| {
            started_tx.send(()).unwrap();
            receive(&release_rx.lock());
            entry("before-rescan")
        });
        receive(&started_rx);

        let rescan_due = due + Duration::from_millis(100);
        events.rescan(&mut loads, rescan_due);
        release_tx.send(()).unwrap();
        assert!(matches!(
            loads.apply_result(receive(&results)),
            CatalogOutcome::Ignored
        ));

        events.flush(&mut loads, Some(&configured), rescan_due, false);
        loads.start_pending(&watches, Instant::now(), move |_| entry("fresh"));
        assert!(matches!(
            loads.apply_result(receive(&results)),
            CatalogOutcome::Loaded(path, Some(entries))
                if path == catalog && entries[0].command == "fresh"
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pending_rescan_skips_catalog_with_active_write_until_close() {
        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::DataChange;

        let active = PathBuf::from("active.json");
        let idle = PathBuf::from("idle.json");
        let configured = [active.clone(), idle.clone()];
        let watches: BTreeMap<_, _> = configured
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    CompletionWatchPaths {
                        files: BTreeSet::from([path.clone()]),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let mut events = CatalogEvents::default();
        let mut loads = CatalogLoads::new(super::super::catalog_loads::CatalogSink::Watched(
            std::sync::Weak::new(),
        ));
        loads.request(&configured, |_| false);
        loads.take_pending_paths();

        let rescan_due = Instant::now() + Duration::from_millis(100);
        events.rescan(&mut loads, rescan_due);

        let write = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(active.clone());
        events.record(
            &mut loads,
            &write,
            &watches,
            false,
            true,
            rescan_due + Duration::from_millis(50),
        );

        events.flush(&mut loads, Some(&configured), rescan_due, false);
        assert_eq!(loads.take_pending_paths(), [idle]);
        assert_eq!(events.deadline(), None);

        let close_due = rescan_due + Duration::from_millis(200);
        let close = Event::new(EventKind::Access(AccessKind::Close(AccessMode::Write)))
            .add_path(active.clone());
        events.record(&mut loads, &close, &watches, false, false, close_due);
        assert_eq!(events.deadline(), Some(close_due));

        events.flush(&mut loads, Some(&configured), close_due, false);
        assert_eq!(loads.take_pending_paths(), std::slice::from_ref(&active));
    }
}

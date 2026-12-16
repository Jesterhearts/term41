use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;

use super::CatalogLoads;
use super::CompletionWatchPaths;
use super::watch_event::LinuxFileEvent;
use super::watch_event::write_complete;

#[derive(Default)]
pub(super) struct CatalogEvents {
    pending: BTreeMap<PathBuf, Instant>,
    rescan_deadline: Option<Instant>,
}

impl CatalogEvents {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .copied()
            .chain(self.rescan_deadline)
            .min()
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        // Lost events may include a new write, invalidating earlier
        // confirmations.
        self.pending.clear();
        self.rescan_deadline = Some(deadline);
    }

    pub(super) fn record(
        &mut self,
        event: &Event,
        watched_catalogs: &BTreeMap<PathBuf, CompletionWatchPaths>,
        path_tree_changed: bool,
        removed: bool,
        activity: LinuxFileEvent,
        deadline: Instant,
    ) -> bool {
        let mut paths_changed = false;
        for (catalog, watched) in watched_catalogs {
            let touches_file = event.paths.iter().any(|path| watched.files.contains(path));
            let touches_parent = path_tree_changed
                && event.paths.iter().any(|path| {
                    watched.links.iter().any(|link| link.starts_with(path))
                        || watched
                            .files
                            .iter()
                            .any(|file| file != path && file.starts_with(path))
                });
            paths_changed |= touches_parent || (touches_file && path_tree_changed);
            if (touches_file
                && (write_complete(event.kind, false)
                    || removed
                    || activity == LinuxFileEvent::Create))
                || (touches_parent && !touches_file)
            {
                self.pending.insert(catalog.clone(), deadline);
            } else if touches_file && activity == LinuxFileEvent::Write {
                self.pending.remove(catalog);
            }
        }
        paths_changed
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
            .pending
            .extract_if(.., |_, deadline| *deadline <= queued_at)
            .map(|(path, _)| path)
            .collect();
        if ready.is_empty() && !from_rescan && !config_changed {
            return;
        }
        if let Some(files) = configured {
            // A save observed after a rescan keeps its own quiet period.
            loads.request(files, |path| {
                ready.contains(path) || (from_rescan && !self.pending.contains_key(path))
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
        let mut loads = CatalogLoads::new();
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
        loads.pending.clear();
        let due = Instant::now() + Duration::from_millis(100);
        let saved = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        for (path, deadline) in [
            (&frequent, due),
            (&stable, due),
            (&frequent, due + Duration::from_millis(50)),
            (&frequent, due + Duration::from_millis(90)),
        ] {
            events.record(
                &Event::new(saved).add_path(path.clone()),
                &watches,
                true,
                false,
                LinuxFileEvent::Other,
                deadline,
            );
        }

        assert_eq!(events.deadline(), Some(due));
        events.flush(&mut loads, Some(&configured), due, false);
        assert_eq!(loads.pending.keys().collect::<Vec<_>>(), [&stable]);
        loads.pending.clear();

        let frequent_due = due + Duration::from_millis(90);
        assert_eq!(events.deadline(), Some(frequent_due));
        events.flush(&mut loads, Some(&configured), frequent_due, false);
        assert_eq!(loads.pending.keys().collect::<Vec<_>>(), [&frequent]);
        assert_eq!(events.deadline(), None);
    }

    #[test]
    fn config_only_flush_does_not_consume_pending_catalog_rescan() {
        let mut events = CatalogEvents::default();
        let mut loads = CatalogLoads::new();
        let existing = PathBuf::from("existing.toml");
        let added = PathBuf::from("added.toml");
        loads.request(std::slice::from_ref(&existing), |_| false);
        loads.pending.clear();

        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        events.rescan(deadline);
        let configured = [existing.clone(), added.clone()];

        events.flush(&mut loads, Some(&configured), now, true);
        assert_eq!(loads.pending.keys().collect::<Vec<_>>(), [&added]);
        assert_eq!(events.deadline(), Some(deadline));
        loads.pending.clear();

        events.flush(&mut loads, Some(&configured), deadline, false);
        assert_eq!(
            loads.pending.keys().collect::<Vec<_>>(),
            [&added, &existing]
        );
        assert_eq!(events.deadline(), None);
    }
}

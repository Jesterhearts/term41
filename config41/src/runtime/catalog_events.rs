use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;
use notify::EventKind;

use super::CatalogLoads;
use super::CompletionWatchPaths;
use super::PendingCreate;
use super::watch_event::LinuxFileEvent;
use super::watch_event::file_is_empty;
use super::watch_event::write_complete;

#[derive(Default)]
pub(super) struct CatalogEvents {
    changed: BTreeSet<PathBuf>,
    creating: BTreeMap<PathBuf, PendingCreate>,
    possible_links: BTreeSet<PathBuf>,
    batch: Option<CatalogBatch>,
}

struct CatalogBatch {
    deadline: Instant,
    from_rescan: bool,
}

#[derive(Default)]
pub(super) struct CatalogEventChange {
    pub(super) paths_changed: bool,
    pub(super) debounce: bool,
}

impl CatalogEvents {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.batch.as_ref().map(|batch| batch.deadline)
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        // Lost events may include a new write, invalidating earlier
        // confirmations.
        *self = Self {
            batch: Some(CatalogBatch {
                deadline,
                from_rescan: true,
            }),
            ..Self::default()
        };
    }

    pub(super) fn debounce(
        &mut self,
        deadline: Instant,
    ) {
        self.batch
            .get_or_insert(CatalogBatch {
                deadline,
                from_rescan: false,
            })
            .deadline = deadline;
    }

    pub(super) fn record(
        &mut self,
        event: &Event,
        watched_catalogs: &BTreeMap<PathBuf, CompletionWatchPaths>,
        path_tree_changed: bool,
        removed: bool,
        activity: LinuxFileEvent,
    ) -> CatalogEventChange {
        let mut change = CatalogEventChange::default();
        for (catalog, watched) in watched_catalogs {
            let touches_file = event.paths.iter().any(|path| watched.files.contains(path));
            let touches_parent = path_tree_changed
                && event.paths.iter().any(|path| {
                    watched.links.contains(path)
                        || watched
                            .files
                            .iter()
                            .any(|file| file != path && file.starts_with(path))
                });
            change.paths_changed |= touches_parent || (touches_file && path_tree_changed);
            let catalog_linked = matches!(event.kind, EventKind::Create(_))
                && event.paths.iter().any(|path| {
                    watched.links.contains(path)
                        && path.symlink_metadata().is_ok_and(|meta| meta.is_symlink())
                });
            if (touches_file && (write_complete(event.kind, catalog_linked) || removed))
                || (touches_parent && !touches_file)
            {
                self.creating.remove(catalog);
                self.changed.insert(catalog.clone());
                change.debounce = true;
            } else if touches_file {
                change.debounce |= self.record_file_activity(catalog, watched, event, activity);
            }
        }
        change
    }

    fn record_file_activity(
        &mut self,
        catalog: &Path,
        watched: &CompletionWatchPaths,
        event: &Event,
        activity: LinuxFileEvent,
    ) -> bool {
        match activity {
            LinuxFileEvent::Create => {
                self.changed.remove(catalog);
                self.creating
                    .insert(catalog.to_owned(), PendingCreate::default());
                self.possible_links.insert(catalog.to_owned());
                true
            }
            LinuxFileEvent::Write => {
                self.creating.remove(catalog);
                self.changed.remove(catalog);
                false
            }
            LinuxFileEvent::Open => {
                if let Some(create) = self.creating.get_mut(catalog) {
                    let empty = event
                        .paths
                        .iter()
                        .any(|path| watched.files.contains(path) && file_is_empty(path));
                    create.opened(empty);
                }
                false
            }
            LinuxFileEvent::CloseRead => self
                .creating
                .get_mut(catalog)
                .is_some_and(PendingCreate::closed_read),
            LinuxFileEvent::Other => false,
        }
    }

    pub(super) fn flush(
        &mut self,
        loads: &mut CatalogLoads,
        configured: Option<&[PathBuf]>,
        queued_at: Instant,
        config_changed: bool,
    ) {
        let batch = self.batch.take_if(|batch| batch.deadline <= queued_at);
        if batch.is_none() && !config_changed {
            return;
        }

        // A config-only retry can change the configured files before the
        // catalog batch is due.
        let (changed, links, from_rescan) = if let Some(batch) = batch {
            let mut changed = std::mem::take(&mut self.changed);
            self.creating.retain(|path, create| {
                if create.ready() {
                    changed.insert(path.clone());
                    false
                } else {
                    true
                }
            });
            (
                changed,
                std::mem::take(&mut self.possible_links),
                batch.from_rescan,
            )
        } else {
            (BTreeSet::new(), BTreeSet::new(), false)
        };
        if let Some(files) = configured {
            self.creating.retain(|path, _| files.contains(path));
            loads.request(
                files,
                |path| from_rescan || changed.contains(path),
                |path| links.contains(path),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn config_only_flush_does_not_consume_pending_catalog_rescan() {
        let mut events = CatalogEvents::default();
        let mut loads = CatalogLoads::new();
        let existing = PathBuf::from("existing.toml");
        let added = PathBuf::from("added.toml");
        loads.request(std::slice::from_ref(&existing), |_| false, |_| false);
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

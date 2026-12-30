use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;
use notify::EventKind;
use notify::event::ModifyKind;
use notify::event::RenameMode;

use super::watch_event::WatchEventImpact;

#[derive(Default)]
pub(super) struct ScriptEvents {
    rescan: Option<Instant>,
    saves: BTreeMap<PathBuf, Instant>,
}

impl ScriptEvents {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.rescan
            .into_iter()
            .chain(self.saves.values().copied())
            .min()
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        self.rescan = Some(deadline);
        self.saves.clear();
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
            } else if matches!(
                event.kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both))
            ) && let [from, to] = event.paths.as_slice()
            {
                // Track a rename under a single path so a later in-place write
                // to the script cancels the pending reload until Close(Write).
                self.saves.remove(from);
                let key = if impact.script_moved_away { from } else { to };
                self.saves.insert(key.clone(), deadline);
            } else {
                self.saves
                    .extend(event.paths.iter().cloned().map(|path| (path, deadline)));
            }
        } else if impact.data_write {
            for path in &event.paths {
                self.saves.remove(path);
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
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use notify::event::AccessKind;
    use notify::event::AccessMode;
    use notify::event::CreateKind;
    use notify::event::DataChange;

    use super::*;
    use crate::runtime::watch_event::classify_watch_event;
    use crate::runtime::watch_paths::WatchPaths;

    #[test]
    fn rename_into_script_is_cancelled_by_subsequent_data_write() {
        let base = Path::new("config");
        let config_path = base.join("config.toml");
        let scripts_dir = base.join("scripts");
        let script = scripts_dir.join("demo.lua");
        let paths = WatchPaths::default();
        let due = Instant::now() + Duration::from_millis(100);

        for source in [scripts_dir.join("tmp.part"), scripts_dir.join("tmp.lua")] {
            let mut events = ScriptEvents::default();
            let create = Event::new(EventKind::Create(CreateKind::File)).add_path(source.clone());
            let impact = classify_watch_event(&create, &paths, &config_path, base, &scripts_dir);
            events.record(&create, &impact, due);

            let rename = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(source)
                .add_path(script.clone());
            let impact = classify_watch_event(&rename, &paths, &config_path, base, &scripts_dir);
            events.record(&rename, &impact, due);
            assert_eq!(events.deadline(), Some(due));

            let write = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(script.clone());
            let impact = classify_watch_event(&write, &paths, &config_path, base, &scripts_dir);
            events.record(&write, &impact, due);
            assert_eq!(events.deadline(), None);
            assert!(!events.flush(due));

            let close = Event::new(EventKind::Access(AccessKind::Close(AccessMode::Write)))
                .add_path(script.clone());
            let impact = classify_watch_event(&close, &paths, &config_path, base, &scripts_dir);
            events.record(&close, &impact, due);
            assert_eq!(events.deadline(), Some(due));
            assert!(events.flush(due));
        }
    }

    #[test]
    fn moving_script_away_is_cancelled_when_replacement_write_starts() {
        let base = Path::new("config");
        let config_path = base.join("config.toml");
        let scripts_dir = base.join("scripts");
        let script = scripts_dir.join("demo.lua");
        let backup = scripts_dir.join("demo.lua~");
        let paths = WatchPaths::default();
        let due = Instant::now() + Duration::from_millis(100);
        let mut events = ScriptEvents::default();

        let move_away = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(script.clone())
            .add_path(backup);
        let impact = classify_watch_event(&move_away, &paths, &config_path, base, &scripts_dir);
        events.record(&move_away, &impact, due);
        assert_eq!(events.deadline(), Some(due));

        let write =
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content))).add_path(script);
        let impact = classify_watch_event(&write, &paths, &config_path, base, &scripts_dir);
        events.record(&write, &impact, due);
        assert_eq!(events.deadline(), None);
        assert!(!events.flush(due));
    }
}

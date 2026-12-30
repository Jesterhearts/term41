use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;
use notify::EventKind;
use notify::event::AccessKind;
use notify::event::AccessMode;
use notify::event::ModifyKind;
use notify::event::RenameMode;

use super::publication::ConfigPublication;
use super::publication::confirmed_save;
use super::watch_paths::WatchPaths;
use super::watch_paths::is_script_file_in;
use super::watch_paths::touches_strict_ancestor;

pub(super) struct WatchEventImpact {
    pub(super) path_tree_changed: bool,
    pub(super) base_changed: bool,
    pub(super) base_ancestor_changed: bool,
    pub(super) removed: bool,
    pub(super) data_write: bool,
    pub(super) refresh_config_paths: bool,
    pub(super) refresh_script_paths: bool,
    pub(super) scripts_changed: bool,
    pub(super) script_moved_away: bool,
    touches_config: bool,
    config_moved_away: bool,
    write_complete: bool,
}

pub(super) fn classify_watch_event(
    event: &Event,
    previous_paths: &WatchPaths,
    config_path: &Path,
    base: &Path,
    scripts_dir: &Path,
) -> WatchEventImpact {
    let path_tree_changed = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    );
    let removed = matches!(
        event.kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    );
    let (base_changed, base_ancestor_changed) =
        classify_base_impact(event, previous_paths, base, path_tree_changed);
    let config = classify_config_impact(
        event,
        previous_paths,
        config_path,
        base,
        path_tree_changed,
        base_changed,
    );
    let write_complete = write_complete(event.kind);
    let data_write =
        cfg!(target_os = "linux") && matches!(event.kind, EventKind::Modify(ModifyKind::Data(_)));
    let impact = WatchEventImpact {
        path_tree_changed,
        base_changed,
        base_ancestor_changed,
        removed,
        data_write,
        refresh_config_paths: config.refresh_paths,
        refresh_script_paths: false,
        scripts_changed: false,
        script_moved_away: false,
        touches_config: config.touches_config,
        config_moved_away: config.moved_away,
        write_complete,
    };
    let scripts = classify_script_impact(event, previous_paths, scripts_dir, &impact);
    WatchEventImpact {
        refresh_script_paths: scripts.refresh_paths,
        scripts_changed: scripts.changed,
        script_moved_away: scripts.moved_away,
        ..impact
    }
}

fn classify_base_impact(
    event: &Event,
    paths: &WatchPaths,
    base: &Path,
    tree_changed: bool,
) -> (bool, bool) {
    let base_path = |path: &PathBuf| paths.touches_base(path, base);
    let changed = tree_changed && event.paths.iter().any(base_path);
    let ancestor_changed = changed
        && event.paths.iter().any(|path| {
            path != base && paths.base_target.as_ref() != Some(path) && base_path(path)
        });
    (changed, ancestor_changed)
}

struct ConfigImpact {
    refresh_paths: bool,
    touches_config: bool,
    moved_away: bool,
}

fn classify_config_impact(
    event: &Event,
    paths: &WatchPaths,
    config_path: &Path,
    base: &Path,
    tree_changed: bool,
    base_changed: bool,
) -> ConfigImpact {
    let config_file = |path: &PathBuf| paths.is_config_file(path, config_path);
    let config_parent = |path: &PathBuf| paths.touches_config_parent(path, config_path);
    let touches_target_parent = tree_changed && event.paths.iter().any(config_parent);
    let touches_config_file = event.paths.iter().any(config_file);
    let moved_away = matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both))
    ) && event.paths.last().is_some_and(|path| {
        !paths.touches_base(path, base) && !config_file(path) && !config_parent(path)
    });
    ConfigImpact {
        // A replacement can point to a directory outside the current watches.
        refresh_paths: base_changed
            || touches_target_parent
            || (tree_changed && touches_config_file),
        touches_config: base_changed || touches_target_parent || touches_config_file,
        moved_away,
    }
}

struct ScriptImpact {
    refresh_paths: bool,
    changed: bool,
    moved_away: bool,
}

fn classify_script_impact(
    event: &Event,
    previous_paths: &WatchPaths,
    scripts_dir: &Path,
    impact: &WatchEventImpact,
) -> ScriptImpact {
    let WatchEventImpact {
        path_tree_changed,
        base_changed,
        write_complete,
        removed,
        ..
    } = *impact;
    let script_tree_changed =
        path_tree_changed && event.paths.iter().any(|path| path == scripts_dir);
    let script_file = |path: &PathBuf| is_script_file_in(path, scripts_dir);
    let script_target = |path: &PathBuf| {
        previous_paths.scripts.files.contains(path)
            || previous_paths
                .scripts
                .directory
                .as_deref()
                .is_some_and(|directory| is_script_file_in(path, directory))
    };
    let script_target_ancestor = |path: &PathBuf| {
        touches_strict_ancestor(
            path,
            previous_paths
                .scripts
                .files
                .iter()
                .chain(&previous_paths.scripts.links),
        ) || previous_paths
            .scripts
            .directory
            .as_ref()
            .is_some_and(|dir| dir.starts_with(path))
    };
    let touches_script = event.paths.iter().any(script_file);
    let script_target_changed = event.paths.iter().any(|path| {
        script_target(path) || (path_tree_changed && previous_paths.scripts.links.contains(path))
    });
    let script_target_parent_changed =
        path_tree_changed && event.paths.iter().any(script_target_ancestor);
    let moved_away = matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both))
    ) && event.paths.last().is_some_and(|path| {
        path != scripts_dir
            && !script_file(path)
            && !script_target(path)
            && !previous_paths.scripts.links.contains(path)
            && !script_target_ancestor(path)
    });
    ScriptImpact {
        refresh_paths: base_changed
            || script_tree_changed
            || script_target_parent_changed
            || (path_tree_changed && (touches_script || script_target_changed)),
        changed: script_tree_changed
            || script_target_parent_changed
            || ((touches_script || script_target_changed || base_changed)
                && (write_complete || removed)),
        moved_away,
    }
}

pub(super) fn record_config_publication(
    publication: &mut ConfigPublication,
    deadline: Instant,
    event: &Event,
    impact: &WatchEventImpact,
) {
    if !impact.touches_config {
        return;
    }

    if impact.removed || impact.data_write || impact.config_moved_away {
        publication.cancel();
        return;
    }
    // Linux intentionally matches macOS by scheduling a debounced reload on
    // `Create(_)` without `ACCESS_CLOSE_NOWRITE` / `F_SETLEASE` open tracking.
    // This ensures empty symlink and hard-link replacements always reload; an
    // active write after creation still cancels the debounce via `data_write`
    // until `Close(Write)` arrives.
    if impact.write_complete {
        publication.saved(event.kind, deadline);
    }
}

pub(super) fn write_complete(kind: EventKind) -> bool {
    if cfg!(target_os = "linux") {
        // On Linux inotify reports in-place writes separately from
        // Close(Write), so wait for Close(Write), rename, or creation before
        // starting the debounce timer.
        matches!(
            kind,
            EventKind::Access(AccessKind::Close(AccessMode::Write))
                | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
                | EventKind::Create(_)
        )
    } else {
        confirmed_save(kind) || matches!(kind, EventKind::Modify(_) | EventKind::Create(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_the_previous_target_away_cancels_a_pending_save() {
        let base = Path::new("config");
        let config_path = base.join("config.toml");
        let old_target = PathBuf::from("external/old.toml");
        let new_target = PathBuf::from("external/new.toml");
        let previous_paths = WatchPaths {
            config_target: Some(old_target.clone()),
            ..WatchPaths::default()
        };
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(old_target)
            .add_path(new_target);
        let impact = classify_watch_event(
            &event,
            &previous_paths,
            &config_path,
            base,
            &base.join("scripts"),
        );

        let mut publication = ConfigPublication::default();
        let deadline = Instant::now();
        publication.saved(EventKind::Any, deadline);
        record_config_publication(&mut publication, deadline, &event, &impact);
        assert_eq!(publication.deadline(), None);
    }
}

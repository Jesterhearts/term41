use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use notify::Event;
use notify::EventKind;
use notify::event::CreateKind;
use notify::event::ModifyKind;
use notify::event::RenameMode;

use super::publication::ConfigGeneration;
use super::publication::ConfigPublication;
use super::publication::confirmed_save;
#[cfg(target_os = "linux")]
use super::publication::renamed_into_place;
use super::watch_paths::WatchPaths;
use super::watch_paths::is_script_file_in;
use super::watch_paths::touches_strict_ancestor;

pub(super) struct WatchEventImpact {
    pub(super) path_tree_changed: bool,
    pub(super) base_changed: bool,
    pub(super) base_ancestor_changed: bool,
    pub(super) activity: LinuxFileEvent,
    pub(super) removed: bool,
    pub(super) refresh_config_paths: bool,
    pub(super) refresh_script_paths: bool,
    pub(super) scripts_changed: bool,
    #[cfg(target_os = "linux")]
    pub(super) created_scripts: Vec<PathBuf>,
    touches_config: bool,
    config_moved_away: bool,
    config_directory_created: bool,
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
    let impact = WatchEventImpact {
        path_tree_changed,
        base_changed,
        base_ancestor_changed,
        activity: LinuxFileEvent::from_kind(event.kind),
        removed,
        refresh_config_paths: config.refresh_paths,
        refresh_script_paths: false,
        scripts_changed: false,
        #[cfg(target_os = "linux")]
        created_scripts: Vec::new(),
        touches_config: config.touches_config,
        config_moved_away: config.moved_away,
        config_directory_created: config.directory_created,
        write_complete,
    };
    let scripts = classify_script_impact(event, previous_paths, scripts_dir, &impact);
    WatchEventImpact {
        refresh_script_paths: scripts.refresh_paths,
        scripts_changed: scripts.changed,
        #[cfg(target_os = "linux")]
        created_scripts: scripts.created,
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
    directory_created: bool,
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
        directory_created: (base_changed || touches_target_parent)
            && matches!(event.kind, EventKind::Create(CreateKind::Folder)),
    }
}

struct ScriptImpact {
    refresh_paths: bool,
    changed: bool,
    #[cfg(target_os = "linux")]
    created: Vec<PathBuf>,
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
        config_directory_created,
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
    let touches_script = event.paths.iter().any(script_file);
    let script_target_changed = event.paths.iter().any(|path| {
        script_target(path) || (path_tree_changed && previous_paths.scripts.links.contains(path))
    });
    let script_target_parent_changed = path_tree_changed
        && event.paths.iter().any(|path| {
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
        });
    ScriptImpact {
        refresh_paths: base_changed
            || script_tree_changed
            || script_target_parent_changed
            || (path_tree_changed && (touches_script || script_target_changed)),
        changed: script_tree_changed
            || script_target_parent_changed
            || (base_changed && config_directory_created)
            || ((touches_script || script_target_changed || base_changed)
                && (write_complete || removed)),
        #[cfg(target_os = "linux")]
        created: if matches!(event.kind, EventKind::Create(_)) {
            event
                .paths
                .iter()
                .filter(|path| {
                    script_file(path)
                        || script_target(path)
                        || previous_paths.scripts.links.contains(path.as_path())
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        },
    }
}

#[cfg(target_os = "linux")]
fn is_symlink(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_symlink())
}

pub(super) fn record_config_publication(
    publication: &mut ConfigPublication,
    deadline: Instant,
    event: &Event,
    event_generation: Option<ConfigGeneration>,
    impact: &WatchEventImpact,
    config_path: &Path,
    refreshed_paths: &WatchPaths,
) {
    if !impact.touches_config {
        return;
    }

    // A link replacement can publish a different file. Match the event's
    // destination against the paths resolved after restoring the watches.
    if impact.removed || impact.activity == LinuxFileEvent::Write || impact.config_moved_away {
        publication.cancel();
        return;
    }
    #[cfg(target_os = "linux")]
    {
        let is_config_file = |path: &PathBuf| refreshed_paths.is_config_file(path, config_path);
        let is_config_link = |path: &PathBuf| {
            (is_config_file(path) || refreshed_paths.config_links.contains(path))
                && is_symlink(path)
        };
        let renamed_link =
            renamed_into_place(event.kind) && event.paths.last().is_some_and(is_config_link);
        if (impact.activity == LinuxFileEvent::Create && !impact.config_directory_created)
            || renamed_link
        {
            let published_file = event
                .paths
                .iter()
                .any(|path| is_config_file(path) || is_config_link(path));
            let generation = if renamed_link {
                event_generation
            } else if published_file {
                ConfigGeneration::read(config_path)
            } else {
                None
            };
            publication.created(generation, deadline);

            return;
        }
        if impact.activity == LinuxFileEvent::Open && event.paths.iter().any(is_config_file) {
            publication.opened(|| {
                event
                    .paths
                    .iter()
                    .any(|path| is_config_file(path) && file_is_empty(path))
            });
        } else if impact.activity == LinuxFileEvent::CloseRead {
            publication.closed_read(deadline);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (config_path, refreshed_paths);
    if impact.write_complete || impact.config_directory_created {
        // A new directory may already contain a saved config. Create and write
        // events on the refreshed watch can still postpone reload until close.
        publication.saved(event.kind, event_generation, deadline);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LinuxFileEvent {
    Create,
    Write,
    Open,
    CloseRead,
    Other,
}

impl LinuxFileEvent {
    fn from_kind(kind: EventKind) -> Self {
        use notify::event::AccessKind;
        use notify::event::AccessMode;

        if !cfg!(target_os = "linux") {
            return Self::Other;
        }
        match kind {
            // Hard links are published without open or close-write events under
            // the new name.
            EventKind::Create(_) => Self::Create,
            EventKind::Modify(ModifyKind::Data(_)) => Self::Write,
            EventKind::Access(AccessKind::Open(_)) => Self::Open,
            EventKind::Access(AccessKind::Close(AccessMode::Read)) => Self::CloseRead,
            _ => Self::Other,
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn file_is_empty(path: &Path) -> bool {
    // IN_OPEN does not include the access mode. An empty new file might still
    // be waiting for its first write. A later data modification invalidates a
    // populated publication.
    !path.metadata().is_ok_and(|metadata| metadata.len() != 0)
}

pub(super) fn write_complete(kind: EventKind) -> bool {
    confirmed_save(kind)
        || (!cfg!(target_os = "linux")
            && matches!(kind, EventKind::Modify(_) | EventKind::Create(_)))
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
            .add_path(new_target.clone());
        let impact = classify_watch_event(
            &event,
            &previous_paths,
            &config_path,
            base,
            &base.join("scripts"),
        );

        let refreshed_paths = WatchPaths {
            config_target: Some(new_target),
            ..WatchPaths::default()
        };
        let mut publication = ConfigPublication::default();
        let deadline = Instant::now();
        publication.saved(EventKind::Any, None, deadline);
        record_config_publication(
            &mut publication,
            deadline,
            &event,
            None,
            &impact,
            &config_path,
            &refreshed_paths,
        );
        assert_eq!(publication.deadline(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_create_at_a_previous_link_cannot_confirm_the_refreshed_target() {
        use std::fs;
        use std::os::unix::fs::symlink;

        use super::super::watch_paths::collect_link_paths;
        use super::super::watch_paths::watched_file_target;
        use crate::ConfigReload;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let config_path = base.join("config.toml");
        let old_target = base.join("old.toml");
        let new_target = base.join("new.toml");
        let old_link = base.join("old-link");
        fs::write(&old_target, "font_size = 18").unwrap();
        symlink(&old_target, &old_link).unwrap();
        symlink(&old_link, &config_path).unwrap();
        let snapshot_paths = || {
            let mut paths = WatchPaths {
                config_target: watched_file_target(&config_path),
                ..WatchPaths::default()
            };
            collect_link_paths(&config_path, &mut paths.config_links);
            paths
        };
        let previous_paths = snapshot_paths();
        fs::remove_file(&old_link).unwrap();
        symlink(&old_target, &old_link).unwrap();
        let event = Event::new(EventKind::Create(CreateKind::File)).add_path(old_link);

        fs::write(&new_target, "font_size = 22").unwrap();
        let replacement = base.join("replacement");
        symlink(&new_target, &replacement).unwrap();
        fs::rename(&replacement, &config_path).unwrap();
        let impact = classify_watch_event(
            &event,
            &previous_paths,
            &config_path,
            &base,
            &base.join("scripts"),
        );
        assert!(impact.touches_config);
        assert!(impact.refresh_config_paths);

        let refreshed_paths = snapshot_paths();
        let mut publication = ConfigPublication::default();
        let deadline = Instant::now();
        record_config_publication(
            &mut publication,
            deadline,
            &event,
            None,
            &impact,
            &config_path,
            &refreshed_paths,
        );
        // This reload has no generation attached, so it can read a newer file.
        fs::write(&replacement, "font_size = 24").unwrap();
        fs::rename(replacement, new_target).unwrap();
        let (replacement, status) = publication.flush(&config_path, deadline).unwrap();
        assert_eq!(replacement.unwrap().config.font_size, 24.0);
        assert_eq!(status.confidence(), ConfigReload::Unconfirmed);
    }
}

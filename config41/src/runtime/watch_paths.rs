use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
use notify::EventKind;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;

#[cfg(target_os = "linux")]
use super::publication::ConfigGeneration;

#[derive(Default)]
pub(super) struct WatchPaths {
    pub(super) base_target: Option<PathBuf>,
    pub(super) base_links: BTreeSet<PathBuf>,
    pub(super) config_target: Option<PathBuf>,
    pub(super) config_links: BTreeSet<PathBuf>,
    #[cfg(target_os = "linux")]
    pub(super) config_file: ConfigFileWatch,
    pub(super) completions: BTreeMap<PathBuf, CompletionWatchPaths>,
    pub(super) scripts: ScriptWatchPaths,
    pub(super) external_dirs: BTreeSet<PathBuf>,
}

#[derive(Debug, Default)]
pub(super) struct ScriptWatchPaths {
    pub(super) files: BTreeSet<PathBuf>,
    pub(super) links: BTreeSet<PathBuf>,
    pub(super) directory: Option<PathBuf>,
    pub(super) directories: BTreeSet<PathBuf>,
}

pub(super) fn is_script_file_in(
    path: &Path,
    directory: &Path,
) -> bool {
    path.parent() == Some(directory) && path.extension().is_some_and(|ext| ext == "lua")
}

impl ScriptWatchPaths {
    pub(super) fn adds_external_paths(
        &self,
        previous: &Self,
        scripts_dir: &Path,
    ) -> bool {
        self.files
            .difference(&previous.files)
            .chain(self.links.difference(&previous.links))
            .chain(
                self.directory
                    .iter()
                    .filter(|_| self.directory != previous.directory),
            )
            .any(|path| path != scripts_dir && !is_script_file_in(path, scripts_dir))
    }

    pub(super) fn resolve(scripts_dir: &Path) -> Self {
        let mut paths = Self::default();
        collect_link_paths(scripts_dir, &mut paths.links);
        paths.directory = scripts_dir.canonicalize().ok();
        if let Ok(entries) = scripts_dir.read_dir() {
            for path in entries.flatten().map(|entry| entry.path()) {
                if path.extension().is_some_and(|ext| ext == "lua") {
                    collect_link_paths(&path, &mut paths.links);
                    paths.files.extend(watched_file_target(&path));
                }
            }
        }
        paths.directories = watch_directories(
            paths
                .files
                .iter()
                .chain(&paths.links)
                .filter_map(|path| path.parent())
                .chain(paths.directory.as_deref()),
        )
        .collect();
        paths
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CompletionWatchPaths {
    pub(super) target: Option<PathBuf>,
    pub(super) files: BTreeSet<PathBuf>,
    pub(super) links: BTreeSet<PathBuf>,
    pub(super) directories: BTreeSet<PathBuf>,
}

pub(super) fn collect_link_paths(
    path: &Path,
    links: &mut BTreeSet<PathBuf>,
) {
    // Each read_link can extend the traversal even when canonicalize would
    // reject the full chain. Bound target reads while keeping watch points
    // already found, including missing components that might be created.
    const MAX_LINK_TARGETS: usize = 64;
    let mut remaining = MAX_LINK_TARGETS;
    let mut pending = vec![path.to_owned()];
    while let Some(path) = pending.pop() {
        for component in path.ancestors() {
            let (Some(parent), Some(name)) = (component.parent(), component.file_name()) else {
                continue;
            };
            let Ok(parent) = parent.canonicalize() else {
                continue;
            };
            let entry = parent.join(name);
            match entry.symlink_metadata() {
                Ok(metadata) if metadata.is_symlink() => {
                    if links.insert(entry.clone()) && remaining > 0 {
                        remaining -= 1;
                        if let Ok(target) = entry.read_link() {
                            pending.push(parent.join(target));
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    links.insert(entry);
                }
                _ => {}
            }
        }
    }
}

pub(super) fn watched_file_target(path: &Path) -> Option<PathBuf> {
    path.canonicalize()
        .ok()
        .or_else(|| dangling_file_target(path))
}

fn dangling_file_target(path: &Path) -> Option<PathBuf> {
    let target = path.parent()?.join(std::fs::read_link(path).ok()?);
    canonicalize_existing_ancestor(&target)
}

fn canonicalize_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let ancestor = path.parent()?.ancestors().find(|dir| dir.is_dir())?;
    let suffix = path.strip_prefix(ancestor).ok()?;
    Some(ancestor.canonicalize().ok()?.join(suffix))
}

pub(super) fn completion_watch_paths(path: &Path) -> CompletionWatchPaths {
    let mut links = BTreeSet::new();
    collect_link_paths(path, &mut links);
    let normalized = canonicalize_existing_ancestor(path);
    let target = path.canonicalize().ok();
    let watched_target = target.clone().or_else(|| dangling_file_target(path));
    let files: BTreeSet<_> = [Some(path.to_owned()), normalized, watched_target]
        .into_iter()
        .flatten()
        .collect();
    let parents = files.iter().chain(&links).filter_map(|path| path.parent());
    let directories = watch_directories(parents).collect();
    CompletionWatchPaths {
        target,
        files,
        links,
        directories,
    }
}

fn watch_directories<'a>(parents: impl Iterator<Item = &'a Path>) -> impl Iterator<Item = PathBuf> {
    #[cfg(target_os = "linux")]
    return existing_watch_parents(parents).flat_map(|dir| {
        // Inotify stays attached to the old inode when an ancestor is renamed.
        // Watch every ancestor so we can detect replacements and reattach.
        std::iter::successors(Some(dir), |dir| dir.parent().map(Path::to_path_buf))
    });
    #[cfg(not(target_os = "linux"))]
    existing_watch_parents(parents).flat_map(|dir| {
        let parent = dir.parent().map(Path::to_path_buf);
        std::iter::once(dir).chain(parent)
    })
}

fn existing_watch_parents<'a>(
    parents: impl Iterator<Item = &'a Path>
) -> impl Iterator<Item = PathBuf> {
    parents
        .filter_map(|parent| parent.ancestors().find(|dir| dir.is_dir()))
        .filter_map(|dir| dir.canonicalize().ok())
}

impl WatchPaths {
    pub(super) fn is_config_file(
        &self,
        path: &Path,
        configured: &Path,
    ) -> bool {
        path == configured || self.config_target.as_deref() == Some(path)
    }

    pub(super) fn touches_base(
        &self,
        path: &Path,
        base: &Path,
    ) -> bool {
        base.starts_with(path)
            || self
                .base_target
                .as_ref()
                .is_some_and(|target| target.starts_with(path))
            || self.base_links.iter().any(|link| link.starts_with(path))
    }

    pub(super) fn touches_config_parent(
        &self,
        path: &Path,
        configured: &Path,
    ) -> bool {
        path != configured
            && touches_link_or_ancestor(path, self.config_target.iter(), &self.config_links)
    }

    pub(super) fn refresh(
        &mut self,
        watcher: &mut RecommendedWatcher,
        config_path: &Path,
        files: Option<&[PathBuf]>,
    ) {
        self.base_target = config_path
            .parent()
            .and_then(|base| base.canonicalize().ok());
        self.base_links.clear();
        if let Some(base) = config_path.parent() {
            collect_link_paths(base, &mut self.base_links);
        }
        self.config_target = watched_file_target(config_path);
        self.config_links.clear();
        collect_link_paths(config_path, &mut self.config_links);
        let files = files.unwrap_or_default();
        let membership: HashSet<_> = files.iter().map(PathBuf::as_path).collect();
        self.completions
            .retain(|path, _| membership.contains(path.as_path()));
        for path in files {
            self.completions
                .entry(path.clone())
                .or_insert_with(|| CompletionWatchPaths {
                    files: BTreeSet::from([path.clone()]),
                    ..Default::default()
                });
        }
        self.refresh_external_dirs(watcher, config_path);
        #[cfg(target_os = "linux")]
        self.config_file.refresh(watcher, config_path);
    }

    pub(super) fn refresh_external_dirs(
        &mut self,
        watcher: &mut RecommendedWatcher,
        config_path: &Path,
    ) {
        // Watch directories so atomic replacements still produce events after
        // the original inode is gone. The config directory is already watched
        // recursively.
        let base = config_path.parent();
        let parent = base.and_then(Path::parent);
        let dirs: BTreeSet<_> = watch_directories(
            self.config_target
                .iter()
                .chain(&self.config_links)
                .filter_map(|path| path.parent())
                .chain(base),
        )
        .chain(self.scripts.directories.iter().cloned())
        .chain(
            self.completions
                .values()
                .flat_map(|watched| watched.directories.iter().cloned()),
        )
        .filter(|dir| {
            self.base_target
                .as_ref()
                .is_none_or(|base| !dir.starts_with(base))
                && parent != Some(dir.as_path())
        })
        .collect();
        for dir in self.external_dirs.difference(&dirs) {
            let _ = watcher.unwatch(dir);
        }
        self.external_dirs.retain(|dir| dirs.contains(dir));
        for dir in dirs {
            if self.external_dirs.contains(&dir) {
                continue;
            }
            match watcher.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.external_dirs.insert(dir);
                }
                Err(error) => warn!(
                    "failed to watch configuration files in {}: {error}",
                    dir.display()
                ),
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct ConfigFileWatch {
    next_id: u64,
    active: Option<(u64, ConfigGeneration, std::fs::File)>,
}

#[cfg(target_os = "linux")]
impl ConfigFileWatch {
    pub(super) fn refresh(
        &mut self,
        watcher: &mut notify::RecommendedWatcher,
        config_path: &Path,
    ) {
        use std::os::unix::fs::OpenOptionsExt as _;

        use notify::Watcher as _;

        let generation = ConfigGeneration::read(config_path);
        if let Some((_, watched, _)) = &self.active
            && generation
                .as_ref()
                .is_some_and(|file| watched.same_file(file))
        {
            return;
        }
        self.clear(watcher);
        let Some(generation) = generation else {
            return;
        };
        // Pin the inode while registering the watch. O_PATH does not count
        // as a reader or writer, so it does not interfere with read leases.
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(config_path)
        else {
            return;
        };
        if !generation.matches_file(&file) {
            return;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let options = notify::WatchPathConfig::new(notify::RecursiveMode::NonRecursive)
            .with_dereference_symlinks(true)
            .with_user_data(id);
        match watcher.watch_with(&fd_path(&file), options) {
            Ok(()) => self.active = Some((id, generation, file)),
            Err(error) => warn!(
                "failed to watch config inode at {}: {error}",
                config_path.display()
            ),
        }
    }

    pub(super) fn clear(
        &mut self,
        watcher: &mut notify::RecommendedWatcher,
    ) {
        use notify::Watcher as _;

        if let Some((_, _, file)) = self.active.take() {
            let _ = watcher.unwatch(&fd_path(&file));
        }
    }

    pub(super) fn matches_close(
        &self,
        id: u64,
        kind: EventKind,
        generation: &ConfigGeneration,
    ) -> bool {
        use notify::event::AccessKind;
        use notify::event::AccessMode;

        kind == EventKind::Access(AccessKind::Close(AccessMode::Write))
            && self.active.as_ref().is_some_and(|(active_id, watched, _)| {
                *active_id == id && watched.same_file(generation)
            })
    }
}

#[cfg(target_os = "linux")]
fn fd_path(file: &std::fs::File) -> PathBuf {
    use std::os::fd::AsRawFd as _;

    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(super) fn touches_strict_ancestor<'a>(
    path: &Path,
    entries: impl IntoIterator<Item = &'a PathBuf>,
) -> bool {
    entries
        .into_iter()
        .any(|entry| entry != path && entry.starts_with(path))
}

pub(super) fn touches_link_or_ancestor<'a>(
    path: &Path,
    files: impl IntoIterator<Item = &'a PathBuf>,
    links: &BTreeSet<PathBuf>,
) -> bool {
    links.iter().any(|link| link.starts_with(path)) || touches_strict_ancestor(path, files)
}

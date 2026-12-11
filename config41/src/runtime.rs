use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use notify::Event;
use notify::EventKind;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;
use parking_lot::Mutex;

use crate::Config;
use crate::command_editor::CompletionCatalogs;
use crate::schema::parse_config;

static CONFIG: Mutex<Option<Config>> = Mutex::new(None);

#[derive(Debug)]
enum ConfigLoadError {
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "failed to read {}: {source}", path.display()),
            Self::Parse { path, source } => {
                write!(f, "failed to parse {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
        }
    }
}

fn load_from(path: &Path) -> Result<Config, ConfigLoadError> {
    let contents = std::fs::read_to_string(path).map_err(|source| ConfigLoadError::Read {
        path: path.to_owned(),
        source,
    })?;
    parse_config(&contents, &path.display()).map_err(|source| ConfigLoadError::Parse {
        path: path.to_owned(),
        source,
    })
}

fn reload_from_with_catalogs(
    current: &Mutex<Option<Config>>,
    path: &Path,
    catalogs: &mut CompletionCatalogs,
    reload_catalog: impl Fn(&Path) -> bool,
    preserve_scrollback: bool,
) -> Result<(), ConfigLoadError> {
    let mut replacement = load_from(path)?;
    catalogs.refresh(&mut replacement.command_editor, reload_catalog);
    let mut current = current.lock();
    if preserve_scrollback && let Some(previous) = current.as_ref() {
        replacement.scrollback_lines = replacement.scrollback_lines.max(previous.scrollback_lines);
    }
    *current = Some(replacement);
    Ok(())
}

#[cfg(test)]
fn reload_from(
    current: &Mutex<Option<Config>>,
    path: &Path,
) -> Result<(), ConfigLoadError> {
    reload_from_with_catalogs(
        current,
        path,
        &mut CompletionCatalogs::default(),
        |_| true,
        false,
    )
}

pub(crate) fn dedupe_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for path in paths {
        if !path.as_os_str().is_empty() && !out.iter().any(|existing| existing == &path) {
            out.push(path);
        }
    }
    out
}

/// Resolve `~` and `$VAR` / `${VAR}` references in a config-supplied
/// path. Without this, `background_image = "~/foo.png"` is opened
/// literally and fails with ENOENT, since Rust's `PathBuf` (unlike a
/// shell) doesn't expand `~`. `shellexpand::full` also accepts
/// `${XDG_CONFIG_HOME}/term41/wall.png` and similar, which is useful
/// because terminals are exactly where users expect shell-style paths.
///
/// On a lookup failure (referenced env var unset), we log the error and
/// fall back to the literal path so the downstream loader reports a
/// clean "no such file" diagnostic against what the user actually wrote.
pub(crate) fn expand_path(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    match shellexpand::full(&raw) {
        Ok(expanded) => PathBuf::from(expanded.as_ref()),
        Err(e) => {
            warn!("path: failed to expand {raw:?}: {e}");
            path
        }
    }
}

/// Directory for Term41's local application data.
pub fn data_dir_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("term41"))
}

pub fn scripts_dir_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("term41").join("scripts"))
}

/// Load configuration and notify the caller when config or scripts change.
pub fn init_config(on_change: impl Fn() + Send + 'static) -> Config {
    let mut current = CONFIG.lock();
    if let Some(config) = current.as_ref() {
        warn!("Init config called twice");
        return config.clone();
    }

    let Some(config_path) = config_path() else {
        error!("Failed to initialize config watcher");
        let defaults = Config::default();
        *current = Some(defaults.clone());
        return defaults;
    };

    // Queue events before reading the file so changes during startup are not
    // missed.
    let (sender, events) = mpsc::channel();
    let mut watcher = config_path
        .parent()
        .and_then(|dir| watch_config_dir(dir, sender));
    let mut paths = WatchPaths::default();
    if let Some(watcher) = &mut watcher {
        paths.refresh(watcher, &config_path, current.as_ref());
    }
    let mut config = match load_from(&config_path) {
        Ok(config) => config,
        Err(ConfigLoadError::Read { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Config::default()
        }
        Err(error) => {
            warn!("{error}; using startup defaults");
            Config::default()
        }
    };
    let mut catalogs = CompletionCatalogs::default();
    catalogs.refresh(&mut config.command_editor, |_| true);
    *current = Some(config.clone());
    drop(current);

    if let Some(mut watcher) = watcher {
        paths.refresh(&mut watcher, &config_path, Some(&config));
        spawn_config_watcher(watcher, events, config_path, paths, catalogs, on_change);
    }
    config
}

pub fn config() -> Config {
    CONFIG.lock().clone().unwrap_or_default()
}

fn config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("term41").join("config.toml"))
}

fn watch_config_dir(
    dir: &Path,
    handler: impl notify::EventHandler,
) -> Option<RecommendedWatcher> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        warn!("failed to create config dir {}: {e}", dir.display());
        return None;
    }

    let mut watcher = match notify::recommended_watcher(handler) {
        Ok(watcher) => watcher,
        Err(e) => {
            warn!("failed to create config watcher: {e}");
            return None;
        }
    };
    if let Some(parent) = dir.parent()
        && let Err(error) = watcher.watch(parent, RecursiveMode::NonRecursive)
    {
        warn!(
            "failed to watch parent of config dir {}: {error}",
            dir.display()
        );
    }
    if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
        warn!("failed to watch config dir {}: {e}", dir.display());
        return None;
    }
    Some(watcher)
}

fn spawn_config_watcher(
    watcher: RecommendedWatcher,
    events: mpsc::Receiver<notify::Result<Event>>,
    config_path: PathBuf,
    paths: WatchPaths,
    catalogs: CompletionCatalogs,
    on_change: impl Fn() + Send + 'static,
) {
    std::thread::Builder::new()
        .name("config-watcher".into())
        .spawn(move || {
            watch_config_events(
                watcher,
                events,
                &config_path,
                &CONFIG,
                paths,
                catalogs,
                on_change,
            );
        })
        .expect("spawn config watcher");
}

fn watch_config_events(
    mut watcher: RecommendedWatcher,
    events: mpsc::Receiver<notify::Result<Event>>,
    config_path: &Path,
    current: &Mutex<Option<Config>>,
    mut paths: WatchPaths,
    mut catalogs: CompletionCatalogs,
    on_change: impl Fn(),
) {
    const DEBOUNCE: Duration = Duration::from_millis(100);
    let scripts_dir = config_path.with_file_name("scripts");
    let base = config_path
        .parent()
        .expect("configuration file has a parent");
    paths.refresh(&mut watcher, config_path, current.lock().as_ref());
    let mut pending_config = false;
    let mut pending_rescan = false;
    let mut pending_completion = BTreeSet::new();
    let mut pending_scripts = false;
    let mut deadline: Option<Instant> = None;
    loop {
        let result = match deadline {
            Some(at) => events.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => events
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        let event = match result {
            Ok(Ok(event)) => event,
            Ok(Err(e)) => {
                warn!("config watcher error: {e}");
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let reload_needed = std::mem::take(&mut pending_config);
                let from_rescan = std::mem::take(&mut pending_rescan);
                let completions_changed = std::mem::take(&mut pending_completion);
                let changed = match reload_needed || from_rescan {
                    true => match reload_from_with_catalogs(
                        current,
                        config_path,
                        &mut catalogs,
                        |path| from_rescan || completions_changed.contains(path),
                        from_rescan && !reload_needed,
                    ) {
                        Ok(()) => {
                            paths.refresh(&mut watcher, config_path, current.lock().as_ref());
                            true
                        }
                        Err(error) => {
                            warn!("{error}; keeping the last valid configuration");
                            false
                        }
                    },
                    false => false,
                };
                if !completions_changed.is_empty() && !changed {
                    let config = current.lock().as_ref().cloned();
                    if let Some(mut config) = config {
                        catalogs.refresh(&mut config.command_editor, |path| {
                            completions_changed.contains(path)
                        });
                        *current.lock() = Some(config);
                    }
                }
                let scripts_changed = std::mem::take(&mut pending_scripts);
                if scripts_changed && !changed {
                    paths.refresh(&mut watcher, config_path, current.lock().as_ref());
                }
                if scripts_changed || !completions_changed.is_empty() || changed {
                    on_change();
                }
                deadline = None;
                continue;
            }
        };
        if event.need_rescan() {
            for dir in std::mem::take(&mut paths.external_dirs) {
                let _ = watcher.unwatch(&dir);
            }
            let _ = watcher.unwatch(base);
            if base.is_dir()
                && let Err(error) = watcher.watch(base, RecursiveMode::Recursive)
            {
                warn!(
                    "failed to restore config directory watch {}: {error}",
                    base.display()
                );
            }
            paths.refresh(&mut watcher, config_path, current.lock().as_ref());
            pending_completion.extend(paths.completions.keys().cloned());
            pending_rescan = true;
            pending_scripts = true;
            deadline = Some(Instant::now() + DEBOUNCE);
            continue;
        }
        let touches_link = event.paths.iter().any(|path| path == config_path);
        let path_tree_changed = matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Remove(_)
                | EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
        if path_tree_changed {
            let replaced: Vec<_> = paths
                .external_dirs
                .iter()
                .filter(|dir| event.paths.iter().any(|path| dir.starts_with(path)))
                .cloned()
                .collect();
            for dir in replaced {
                let _ = watcher.unwatch(&dir);
                paths.external_dirs.remove(&dir);
            }
        }
        let base_changed = path_tree_changed && event.paths.iter().any(|path| path == base);
        if base_changed {
            let _ = watcher.unwatch(base);
            if base.is_dir()
                && let Err(error) = watcher.watch(base, RecursiveMode::Recursive)
            {
                warn!(
                    "failed to restore config directory watch {}: {error}",
                    base.display()
                );
            }
        }
        let touches_target_parent = path_tree_changed
            && event.paths.iter().any(|path| {
                path != config_path
                    && (paths.config_links.contains(path)
                        || paths
                            .config_target
                            .as_ref()
                            .is_some_and(|file| file != path && file.starts_with(path)))
            });
        let touches_config = touches_link
            || touches_target_parent
            || paths
                .config_target
                .as_ref()
                .is_some_and(|path| event.paths.contains(path));
        let removed = matches!(
            event.kind,
            EventKind::Remove(_)
                | EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::From
                ))
        );
        let script_tree_changed = path_tree_changed && event.paths.contains(&scripts_dir);
        let touches_script = event.paths.iter().any(|path| {
            path.parent() == Some(scripts_dir.as_path())
                && path.extension().is_some_and(|ext| ext == "lua")
        });
        let script_target_changed = event.paths.iter().any(|path| {
            paths.scripts.contains(path)
                || (path_tree_changed && paths.script_links.contains(path))
                || (path.parent() == paths.script_directory.as_deref()
                    && path.extension().is_some_and(|ext| ext == "lua"))
        });
        let script_target_parent_changed = path_tree_changed
            && event.paths.iter().any(|path| {
                paths
                    .scripts
                    .iter()
                    .any(|file| file != path && file.starts_with(path))
                    || paths
                        .script_directory
                        .as_ref()
                        .is_some_and(|dir| dir.starts_with(path))
            });
        let link = event
            .paths
            .iter()
            .any(|path| path.symlink_metadata().is_ok_and(|meta| meta.is_symlink()));
        let mut completion_tree_changed = false;
        for (catalog, watched) in &paths.completions {
            let touches_file = event.paths.iter().any(|path| watched.files.contains(path));
            let touches_parent = path_tree_changed
                && event.paths.iter().any(|path| {
                    watched.links.contains(path)
                        || watched
                            .files
                            .iter()
                            .any(|file| file != path && file.starts_with(path))
                });
            completion_tree_changed |= touches_parent || (touches_file && path_tree_changed);
            if (touches_file && (write_complete(event.kind, link) || removed))
                || (touches_parent && !touches_file)
            {
                pending_completion.insert(catalog.clone());
                deadline = Some(Instant::now() + DEBOUNCE);
            } else if touches_file
                && cfg!(target_os = "linux")
                && matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(notify::event::ModifyKind::Data(_))
                )
            {
                pending_completion.remove(catalog);
            }
        }
        if base_changed
            || (touches_link && path_tree_changed)
            || touches_target_parent
            || completion_tree_changed
            || script_tree_changed
            || script_target_parent_changed
            || (path_tree_changed && (touches_script || script_target_changed))
        {
            paths.refresh(&mut watcher, config_path, current.lock().as_ref());
        }
        if touches_config || base_changed {
            // A newly visible directory can contain an already saved file
            // before we can add its watch. File create and write events on
            // the refreshed watch still postpone reload until close.
            let appeared_in_directory = (base_changed || touches_target_parent)
                && matches!(
                    event.kind,
                    EventKind::Create(notify::event::CreateKind::Folder)
                );
            if write_complete(event.kind, link) || appeared_in_directory {
                pending_config = true;
                deadline = Some(Instant::now() + DEBOUNCE);
            } else if cfg!(target_os = "linux")
                && matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(notify::event::ModifyKind::Data(_))
                )
            {
                // Another in-place save began before the debounce expired.
                pending_config = false;
            }
        }
        if script_tree_changed
            || script_target_parent_changed
            || ((touches_script || script_target_changed || base_changed)
                && (write_complete(event.kind, link) || removed))
        {
            pending_scripts = true;
            deadline = Some(Instant::now() + DEBOUNCE);
        }
    }
}

fn write_complete(
    kind: EventKind,
    symlink: bool,
) -> bool {
    use notify::event::AccessKind;
    use notify::event::AccessMode;
    use notify::event::ModifyKind;
    use notify::event::RenameMode;

    match kind {
        EventKind::Access(AccessKind::Close(AccessMode::Write))
        | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both)) => true,
        EventKind::Create(_) if symlink => true,
        EventKind::Modify(_) | EventKind::Create(_) => !cfg!(target_os = "linux"),
        _ => false,
    }
}

#[derive(Default)]
struct WatchPaths {
    config_target: Option<PathBuf>,
    config_links: BTreeSet<PathBuf>,
    completions: BTreeMap<PathBuf, CompletionWatchPaths>,
    scripts: BTreeSet<PathBuf>,
    script_links: BTreeSet<PathBuf>,
    script_directory: Option<PathBuf>,
    external_dirs: BTreeSet<PathBuf>,
}

struct CompletionWatchPaths {
    files: BTreeSet<PathBuf>,
    links: BTreeSet<PathBuf>,
}

fn collect_link_paths(
    path: &Path,
    links: &mut BTreeSet<PathBuf>,
) {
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
                if links.insert(entry.clone())
                    && let Ok(target) = entry.read_link()
                {
                    collect_link_paths(&parent.join(target), links);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                links.insert(entry);
            }
            _ => {}
        }
    }
}

fn watched_file_target(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok().or_else(|| {
        let target = path.parent()?.join(std::fs::read_link(path).ok()?);
        let ancestor = target.parent()?.ancestors().find(|path| path.is_dir())?;
        Some(
            ancestor
                .canonicalize()
                .ok()?
                .join(target.strip_prefix(ancestor).ok()?),
        )
    })
}

impl WatchPaths {
    fn refresh(
        &mut self,
        watcher: &mut RecommendedWatcher,
        config_path: &Path,
        current: Option<&Config>,
    ) {
        self.config_target = watched_file_target(config_path);
        self.config_links.clear();
        collect_link_paths(config_path, &mut self.config_links);
        let files = current.map_or(&[][..], |config| {
            config.command_editor.completion_files.as_slice()
        });
        self.completions = files
            .iter()
            .map(|path| {
                let mut links = BTreeSet::new();
                collect_link_paths(path, &mut links);
                let normalized = path.parent().and_then(|parent| {
                    let ancestor = parent.ancestors().find(|dir| dir.is_dir())?;
                    let suffix = path.strip_prefix(ancestor).ok()?;
                    Some(ancestor.canonicalize().ok()?.join(suffix))
                });
                let files = [Some(path.clone()), normalized, watched_file_target(path)]
                    .into_iter()
                    .flatten()
                    .collect();
                (path.clone(), CompletionWatchPaths { files, links })
            })
            .collect();
        self.scripts.clear();
        self.script_links.clear();
        let scripts_dir = config_path.with_file_name("scripts");
        collect_link_paths(&scripts_dir, &mut self.script_links);
        self.script_directory = scripts_dir.canonicalize().ok();
        if let Ok(entries) = scripts_dir.read_dir() {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "lua") {
                    collect_link_paths(&path, &mut self.script_links);
                    self.scripts.extend(watched_file_target(&path));
                }
            }
        }

        // Watch directories so atomic replacements still produce events after
        // the original inode is gone. The config directory is already watched
        // recursively.
        let base = config_path.parent().and_then(|dir| dir.canonicalize().ok());
        let dirs: BTreeSet<_> = self
            .completions
            .values()
            .flat_map(|watched| watched.files.iter().chain(&watched.links))
            .chain(self.config_target.iter())
            .chain(&self.config_links)
            .chain(&self.scripts)
            .chain(&self.script_links)
            .filter_map(|path| path.parent())
            .chain(self.script_directory.as_deref())
            .filter_map(|parent| parent.ancestors().find(|dir| dir.is_dir()))
            .filter_map(|dir| dir.canonicalize().ok())
            .flat_map(|dir| {
                let parent = dir.parent().map(Path::to_path_buf);
                std::iter::once(dir).chain(parent)
            })
            .filter(|dir| base.as_ref().is_none_or(|base| !dir.starts_with(base)))
            .filter(|dir| {
                config_path
                    .parent()
                    .and_then(Path::parent)
                    .is_none_or(|parent| parent != dir)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_watcher_reads_the_completed_split_save() {
        use std::io::Write;

        with_watched_config("split-save", |path, current, changes| {
            std::fs::write(path, "scrollback_lines = 50000\n").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().scrollback_lines, 50_000);
            let mut draft = std::fs::File::create(path).unwrap();
            writeln!(draft, "font_size = 23").unwrap();
            draft.flush().unwrap();
            let interim = changes.recv_timeout(Duration::from_millis(350));
            if cfg!(target_os = "linux") {
                assert_eq!(interim, Err(mpsc::RecvTimeoutError::Timeout));
            }
            writeln!(draft, "scrollback_lines = 50000").unwrap();
            writeln!(draft, "opacity = 0.7").unwrap();
            drop(draft);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                changes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                let current = current.lock();
                let config = current.as_ref().unwrap();
                if config.opacity == 0.7 {
                    assert_eq!(config.scrollback_lines, 50_000);
                    break;
                }
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn config_uses_complete_writes_and_recovers_its_directory_watch() {
        use std::io::Write;

        with_watched_config("replace-directory", |path, current, changes| {
            let mut draft = std::fs::File::create(path).unwrap();
            writeln!(draft, "font_size = 23").unwrap();
            assert_eq!(
                changes.recv_timeout(Duration::from_millis(350)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            writeln!(draft, "opacity = 0.7").unwrap();
            drop(draft);
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().font_size, 23.0);
            assert_eq!(current.lock().as_ref().unwrap().opacity, 0.7);

            let base = path.parent().unwrap();
            let staged = base.with_file_name("staged");
            std::fs::create_dir(&staged).unwrap();
            std::fs::write(staged.join("config.toml"), "font_size = 28").unwrap();
            std::fs::rename(base, base.with_file_name("retired")).unwrap();
            std::fs::rename(staged, base).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().font_size, 28.0);
            for size in [33, 34] {
                std::fs::write(path, format!("font_size = {size}")).unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(current.lock().as_ref().unwrap().font_size, size as f32);
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn follows_a_completion_entry_replaced_by_a_symlink() {
        with_watched_config("completion-entry", |path, current, changes| {
            let external = path.parent().unwrap().with_file_name("external");
            std::fs::create_dir(&external).unwrap();
            let entry = path.with_file_name("commands.json");
            let target = external.join("commands.json");
            std::fs::write(&entry, r#"{"command":"initial"}"#).unwrap();
            std::fs::write(&target, r#"{"command":"linked"}"#).unwrap();
            std::fs::write(
                path,
                format!(
                    "[command_editor]\ncompletion_files = ['{}']",
                    entry.display()
                ),
            )
            .unwrap();
            let wait_for = |expected: &str| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    changes
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .unwrap();
                    let config = current.lock();
                    if config
                        .as_ref()
                        .unwrap()
                        .command_editor
                        .command_completions
                        .first()
                        .is_some_and(|entry| entry.command == expected)
                    {
                        break;
                    }
                }
            };
            wait_for("initial");
            let replacement = path.with_file_name("replacement");
            std::os::unix::fs::symlink(&target, &replacement).unwrap();
            std::fs::rename(&replacement, &entry).unwrap();
            wait_for("linked");
            for command in ["first-save", "second-save"] {
                let replacement = target.with_file_name("replacement");
                std::fs::write(&replacement, format!(r#"{{"command":"{command}"}}"#)).unwrap();
                std::fs::rename(&replacement, &target).unwrap();
                wait_for(command);
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn follows_catalog_directory_replacement_and_subsequent_saves() {
        with_watched_config("completion-directory", |path, current, changes| {
            let directory = path.parent().unwrap().with_file_name("external");
            let staged = directory.with_file_name("replacement");
            std::fs::create_dir(&directory).unwrap();
            std::fs::create_dir(&staged).unwrap();
            let catalog = directory.join("commands.json");
            std::fs::write(&catalog, r#"{"command":"old"}"#).unwrap();
            std::fs::write(
                path,
                format!(
                    "[command_editor]\ncompletion_files = ['{}']",
                    catalog.display()
                ),
            )
            .unwrap();
            let wait_for = |command| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    changes
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .unwrap();
                    if current
                        .lock()
                        .as_ref()
                        .unwrap()
                        .command_editor
                        .command_completions
                        .iter()
                        .any(|entry| entry.command == command)
                    {
                        break;
                    }
                }
            };
            wait_for("old");
            std::fs::write(staged.join("commands.json"), r#"{"command":"replaced"}"#).unwrap();
            std::fs::rename(&directory, directory.with_file_name("retired")).unwrap();
            std::fs::rename(&staged, &directory).unwrap();
            wait_for("replaced");
            for command in ["first-save", "second-save"] {
                std::fs::write(&catalog, format!(r#"{{"command":"{command}"}}"#)).unwrap();
                wait_for(command);
            }
        });
    }

    #[test]
    fn invalid_catalog_retains_its_entries_alongside_other_updates() {
        with_watched_config("invalid-catalog", |path, _, _| {
            let first = path.with_file_name("first.json");
            let second = path.with_file_name("second.json");
            std::fs::write(&first, r#"{"command":"first"}"#).unwrap();
            std::fs::write(&second, r#"{"command":"second"}"#).unwrap();
            let mut editor = crate::CommandEditorConfig {
                completion_files: vec![first.clone(), second.clone()],
                ..Default::default()
            };
            let mut catalogs = CompletionCatalogs::default();
            catalogs.refresh(&mut editor, |_| true);
            std::fs::write(&first, "{").unwrap();
            std::fs::write(&second, r#"{"command":"updated"}"#).unwrap();
            catalogs.refresh(&mut editor, |_| true);
            let commands = |editor: &crate::CommandEditorConfig| {
                editor
                    .command_completions
                    .iter()
                    .map(|entry| entry.command.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(commands(&editor), ["first", "updated"]);
            editor.completion_files.remove(0);
            catalogs.refresh(&mut editor, |_| true);
            assert_eq!(commands(&editor), ["updated"]);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn saving_one_catalog_does_not_reload_another_still_open_for_writing() {
        use std::io::Write;

        with_watched_config("independent-catalog-saves", |path, current, changes| {
            let first = path.with_file_name("first.json");
            let second = path.with_file_name("second.json");
            std::fs::write(&first, r#"{"command":"old-a"}"#).unwrap();
            std::fs::write(&second, r#"{"command":"old-b"}"#).unwrap();
            std::fs::write(
                path,
                format!(
                    "[command_editor]\ncompletion_files = ['{}', '{}']",
                    first.display(),
                    second.display(),
                ),
            )
            .unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            let commands = || {
                current
                    .lock()
                    .as_ref()
                    .unwrap()
                    .command_editor
                    .command_completions
                    .iter()
                    .map(|entry| entry.command.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(commands(), ["old-a", "old-b"]);

            let mut draft = std::fs::File::create(&first).unwrap();
            draft.write_all(b"[]").unwrap();
            std::fs::write(&second, r#"{"command":"new-b"}"#).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(commands(), ["old-a", "new-b"]);

            draft.write_all(b"{").unwrap();
            drop(draft);
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(commands(), ["old-a", "new-b"]);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reloads_external_script_targets_after_each_atomic_save() {
        with_watched_config("external-script", |path, _, changes| {
            let dir = path.parent().unwrap();
            let scripts = dir.join("scripts");
            let external = dir.with_file_name("external");
            std::fs::create_dir(&scripts).unwrap();
            std::fs::create_dir(&external).unwrap();
            let target = external.join("example.lua");
            std::fs::write(&target, "return 'initial'").unwrap();
            std::os::unix::fs::symlink(&target, scripts.join("example.lua")).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            for text in ["return 'first'", "return 'second'"] {
                let replacement = external.join("replacement");
                std::fs::write(&replacement, text).unwrap();
                std::fs::rename(&replacement, &target).unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        });
    }

    fn with_watched_config(
        name: &str,
        exercise: impl FnOnce(&Path, &Mutex<Option<Config>>, &mpsc::Receiver<()>),
    ) {
        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let root =
            std::env::temp_dir().join(format!("term41-{name}-{}-{stamp}", std::process::id()));
        let base = root.join("config");
        let path = base.join("config.toml");
        let current = Mutex::new(Some(Config::default()));
        std::thread::scope(|scope| {
            let (sender, events) = mpsc::channel();
            let sender = std::sync::Arc::new(sender);
            let weak = std::sync::Arc::downgrade(&sender);
            let watcher = watch_config_dir(&base, move |event| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(event);
                }
            })
            .unwrap();
            let (changed, changes) = mpsc::channel();
            let watched_path = &path;
            let shared_config = &current;
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    watched_path,
                    shared_config,
                    WatchPaths::default(),
                    CompletionCatalogs::default(),
                    || {
                        let _ = changed.send(());
                    },
                );
            });
            exercise(&path, &current, &changes);
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reloading_an_invalid_replacement_does_not_enable_default_shortcuts() {
        use winit::keyboard::Key;
        use winit::keyboard::ModifiersState;

        let current = Mutex::new(None);
        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!(
            "term41-keybinding-reload-{}-{stamp}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "").unwrap();
        reload_from(&current, &path).unwrap();
        let key = Key::Character("w".into());
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let binding = || {
            current
                .lock()
                .as_ref()
                .unwrap()
                .keybindings
                .lookup(&key, mods)
        };
        assert_eq!(binding(), Some(crate::keybindings::Action::CloseActiveTab));

        std::fs::write(
            &path,
            r#"keybindings = [{ keys = "Ctrl+Shift+W", action = "typo" }]"#,
        )
        .unwrap();
        reload_from(&current, &path).unwrap();
        assert_eq!(binding(), None);
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reloads_config_after_an_intermediate_symlink_is_replaced() {
        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!(
            "term41-config-link-switch-{}-{stamp}",
            std::process::id()
        ));
        let base = root.join("config");
        let external = root.join("external");
        let path = base.join("config.toml");
        std::fs::create_dir_all(&base).unwrap();
        for (version, size) in [("old", 12), ("new", 22)] {
            let dir = external.join(version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("config.toml"), format!("font_size = {size}")).unwrap();
        }
        std::os::unix::fs::symlink("old", external.join("current")).unwrap();
        std::os::unix::fs::symlink(external.join("current/config.toml"), &path).unwrap();
        let current = Mutex::new(None);
        reload_from(&current, &path).unwrap();
        assert_eq!(current.lock().as_ref().unwrap().font_size, 12.0);
        std::thread::scope(|scope| {
            let (sender, events) = mpsc::channel();
            let sender = std::sync::Arc::new(sender);
            let weak = std::sync::Arc::downgrade(&sender);
            let mut watcher = watch_config_dir(&base, move |event| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(event);
                }
            })
            .unwrap();
            let mut paths = WatchPaths::default();
            paths.refresh(&mut watcher, &path, current.lock().as_ref());
            let (changed, changes) = mpsc::channel();
            scope.spawn(|| {
                watch_config_events(
                    watcher,
                    events,
                    &path,
                    &current,
                    paths,
                    CompletionCatalogs::default(),
                    move || {
                        let _ = changed.send(());
                    },
                )
            });
            let replacement = external.join("replacement");
            std::os::unix::fs::symlink("new", &replacement).unwrap();
            std::fs::rename(replacement, external.join("current")).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().font_size, 22.0);
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reloads_when_the_external_target_of_a_dangling_config_link_is_created() {
        check_dangling_config_link(false);
    }

    #[cfg(unix)]
    #[test]
    fn reloads_when_regular_config_is_replaced_with_a_dangling_link() {
        check_dangling_config_link(true);
    }

    #[cfg(unix)]
    fn check_dangling_config_link(replace: bool) {
        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!(
            "term41-dangling-config-{}-{stamp}",
            std::process::id()
        ));
        let base = root.join("config");
        let external = root.join("external");
        let path = base.join("config.toml");
        let target = external.join("missing/config.toml");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir(&external).unwrap();
        if replace {
            std::fs::write(&path, "font_size = 19").unwrap();
        } else {
            std::os::unix::fs::symlink(&target, &path).unwrap();
        }
        let current = Mutex::new(Some(Config::default()));
        std::thread::scope(|scope| {
            let (sender, events) = mpsc::channel();
            let keep_events_open = std::sync::Arc::new(sender);
            let event_sender = std::sync::Arc::downgrade(&keep_events_open);
            let mut watcher = watch_config_dir(&base, move |event| {
                if let Some(sender) = event_sender.upgrade() {
                    let _ = sender.send(event);
                }
            })
            .unwrap();
            let mut paths = WatchPaths::default();
            paths.refresh(&mut watcher, &path, current.lock().as_ref());
            assert_eq!(
                replace,
                !paths
                    .external_dirs
                    .contains(&external.canonicalize().unwrap())
            );
            let (changed, changes) = mpsc::channel();
            scope.spawn(|| {
                watch_config_events(
                    watcher,
                    events,
                    &path,
                    &current,
                    paths,
                    CompletionCatalogs::default(),
                    move || {
                        let _ = changed.send(());
                    },
                );
            });
            if replace {
                reload_from(&current, &path).unwrap();
                let replacement = base.join("replacement");
                std::os::unix::fs::symlink(&target, &replacement).unwrap();
                std::fs::rename(replacement, &path).unwrap();
                assert!(changes.recv_timeout(Duration::from_millis(350)).is_err());
                assert_eq!(current.lock().as_ref().unwrap().font_size, 19.0);
            }
            std::fs::create_dir(target.parent().unwrap()).unwrap();
            std::fs::write(target, "font_size = 33").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().font_size, 33.0);
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reloads_config_created_after_startup_without_a_config_directory() {
        use std::thread;
        use std::time::Duration;
        use std::time::Instant;
        use std::time::SystemTime;

        let timestamp = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!(
            "term41-config-watch-{}-{timestamp}",
            std::process::id()
        ));
        let dir = root.join("term41");
        let path = dir.join("config.toml");
        let current = Mutex::new(Some(Config::default()));

        thread::scope(|scope| {
            let (sender, events) = mpsc::channel();
            // The scoped thread must see the channel close even if an assertion
            // panics.
            let sender = std::sync::Arc::new(sender);
            let event_sender = std::sync::Arc::downgrade(&sender);
            let watcher = watch_config_dir(&dir, move |event| {
                if let Some(sender) = event_sender.upgrade() {
                    let _ = sender.send(event);
                }
            })
            .expect("watch missing config directory");
            let (changed, changes) = mpsc::channel();
            let changed_path = &path;
            let changed_config = &current;
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    changed_path,
                    changed_config,
                    WatchPaths::default(),
                    CompletionCatalogs::default(),
                    || {
                        let _ = changed.send(());
                    },
                );
            });

            assert!(!path.exists());
            std::fs::write(&path, "font_size = 37").unwrap();

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                changes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("config reload timed out");
                if current.lock().as_ref().unwrap().font_size == 37.0 {
                    break;
                }
            }
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loads_completion_file_created_below_a_missing_external_directory() {
        check_completion_file_creation(false);
    }

    #[cfg(unix)]
    #[test]
    fn loads_completions_when_an_external_symlink_target_is_created() {
        check_completion_file_creation(true);
    }

    #[cfg(unix)]
    #[test]
    fn reloads_completions_when_an_external_parent_link_is_replaced() {
        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!(
            "term41-completion-link-{}-{stamp}",
            std::process::id()
        ));
        let base = root.join("config");
        let external = root.join("external");
        let path = base.join("config.toml");
        let link = external.join("current");
        std::fs::create_dir_all(&base).unwrap();
        for name in ["alpha", "beta"] {
            let dir = external.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("commands.json"),
                format!(r#"[{{"command":"{name}","subcommands":{{"run":["--fast"]}}}}]"#),
            )
            .unwrap();
        }
        std::os::unix::fs::symlink("alpha", &link).unwrap();
        std::fs::write(
            &path,
            format!(
                "[command_editor]\ncompletion_files = ['{}']\n",
                link.join("commands.json").display()
            ),
        )
        .unwrap();
        let current = Mutex::new(None);
        reload_from(&current, &path).unwrap();
        let command = || {
            current
                .lock()
                .as_ref()
                .unwrap()
                .command_editor
                .command_completions[0]
                .command
                .clone()
        };
        assert_eq!(command(), "alpha");
        std::thread::scope(|scope| {
            let (sender, events) = mpsc::channel();
            let sender = std::sync::Arc::new(sender);
            let weak = std::sync::Arc::downgrade(&sender);
            let mut watcher = watch_config_dir(&base, move |event| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(event);
                }
            })
            .unwrap();
            let mut paths = WatchPaths::default();
            paths.refresh(&mut watcher, &path, current.lock().as_ref());
            let (changed, changes) = mpsc::channel();
            scope.spawn(|| {
                watch_config_events(
                    watcher,
                    events,
                    &path,
                    &current,
                    paths,
                    CompletionCatalogs::default(),
                    move || {
                        let _ = changed.send(());
                    },
                )
            });
            let replacement = external.join("next");
            std::os::unix::fs::symlink("beta", &replacement).unwrap();
            std::fs::rename(replacement, link).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(command(), "beta");
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    fn check_completion_file_creation(dangling_symlink: bool) {
        let timestamp = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "term41-completion-watch-{}-{timestamp}",
            std::process::id()
        ));
        let dir = root.join("config");
        let path = dir.join("config.toml");
        let parent = root.join("external");
        let completion = parent.join("missing").join("commands.json");
        std::fs::create_dir_all(&parent).unwrap();
        let current = Mutex::new(None);
        std::thread::scope(|scope| {
            let (sender, events) = mpsc::channel();
            let sender = std::sync::Arc::new(sender);
            let weak = std::sync::Arc::downgrade(&sender);
            let mut watcher = watch_config_dir(&dir, move |event| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(event);
                }
            })
            .unwrap();
            let configured_path = if dangling_symlink {
                #[cfg(unix)]
                {
                    let link = dir.join("commands.json");
                    std::os::unix::fs::symlink(&completion, &link).unwrap();
                    link
                }
                #[cfg(not(unix))]
                unreachable!("only Unix runs the dangling symlink test");
            } else {
                completion.clone()
            };
            std::fs::write(
                &path,
                format!(
                    "[command_editor]\ncompletion_files = ['{}']\n",
                    configured_path.display()
                ),
            )
            .unwrap();
            reload_from(&current, &path).unwrap();
            assert!(
                current
                    .lock()
                    .as_ref()
                    .unwrap()
                    .command_editor
                    .command_completions
                    .is_empty()
            );
            let mut paths = WatchPaths::default();
            paths.refresh(&mut watcher, &path, current.lock().as_ref());
            assert!(
                paths
                    .external_dirs
                    .contains(&parent.canonicalize().unwrap())
            );
            let (changed, changes) = mpsc::channel();
            scope.spawn(|| {
                watch_config_events(
                    watcher,
                    events,
                    &path,
                    &current,
                    paths,
                    CompletionCatalogs::default(),
                    move || {
                        let _ = changed.send(());
                    },
                );
            });
            std::fs::create_dir_all(completion.parent().unwrap()).unwrap();
            std::fs::write(
                &completion,
                r#"[{"command":"example","subcommands":{"run":["--fast"]}}]"#,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                changes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                let config = current.lock();
                if config
                    .as_ref()
                    .unwrap()
                    .command_editor
                    .command_completions
                    .first()
                    .is_some_and(|entry| entry.command == "example")
                {
                    break;
                }
            }
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_reload_preserves_config_and_a_later_valid_reload_applies() {
        let dir = std::env::temp_dir().join(format!("term41-config-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let current = Mutex::new(Some(Config {
            font_size: 37.0,
            gutter: false,
            ..Config::default()
        }));

        std::fs::write(&path, "font_size = [").unwrap();
        assert!(matches!(
            reload_from(&current, &path),
            Err(ConfigLoadError::Parse { .. })
        ));
        assert_eq!(current.lock().as_ref().unwrap().font_size, 37.0);
        assert!(!current.lock().as_ref().unwrap().gutter);

        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            reload_from(&current, &path),
            Err(ConfigLoadError::Read { .. })
        ));
        assert_eq!(current.lock().as_ref().unwrap().font_size, 37.0);

        std::fs::write(&path, "font_size = 19\ngutter = true").unwrap();
        reload_from(&current, &path).unwrap();
        assert_eq!(current.lock().as_ref().unwrap().font_size, 19.0);
        assert!(current.lock().as_ref().unwrap().gutter);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use notify::Event;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;
use parking_lot::Mutex;

use crate::Config;
use crate::command_editor::CommandCompletionConfig;
use crate::command_editor::CompletionCatalogs;
use crate::command_editor::KEEP_ALL_PERSISTENT_HISTORY;
use crate::command_editor::read_catalog;
use crate::schema::ParsedConfig;
use crate::schema::parse_config;

mod catalog_events;
pub(super) mod publication;
mod script_events;
mod watch_event;

use catalog_events::CatalogEvents;
use publication::ConfigGeneration;
use publication::ConfigPublication;
use publication::ReloadStatus;
use publication::confirmed_save;
use publication::read_config_excluding_writers;
use script_events::ScriptEvents;
#[cfg(target_os = "linux")]
use script_events::confirm_creation;
#[cfg(target_os = "linux")]
use watch_event::ConfigFileWatch;
use watch_event::classify_watch_event;
use watch_event::record_config_publication;

static CONFIG: Mutex<Option<Config>> = Mutex::new(None);
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;
const WATCH_DEBOUNCE: Duration = Duration::from_millis(100);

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

fn load_from(path: &Path) -> Result<ParsedConfig, ConfigLoadError> {
    let contents = crate::read_regular_text(path, MAX_CONFIG_BYTES).map_err(|source| {
        ConfigLoadError::Read {
            path: path.to_owned(),
            source,
        }
    })?;
    parse_loaded_config(path, &contents)
}

fn parse_loaded_config(
    path: &Path,
    contents: &str,
) -> Result<ParsedConfig, ConfigLoadError> {
    parse_config(contents, &path.display()).map_err(|source| ConfigLoadError::Parse {
        path: path.to_owned(),
        source,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfigReload {
    Confirmed,
    Debounced,
    #[default]
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigChange {
    /// Only report edits to this setting so other saves preserve a palette
    /// override.
    pub log_level: Option<log::LevelFilter>,
    pub persistent_history_trim: Option<usize>,
}

struct InstalledConfig {
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", target_os = "windows", test)),
        allow(dead_code)
    )]
    deferred: Vec<&'static str>,
    change: ConfigChange,
}

fn install_config(
    current: &Mutex<Option<Config>>,
    confirmed_history_limit: &mut usize,
    replacement: ParsedConfig,
    reload: ConfigReload,
) -> InstalledConfig {
    let mut current = current.lock();
    let has_configured_history_limit = replacement.configured_persistent_history_limit.is_some();
    let valid_history_limit = replacement.valid_persistent_history_limit();
    let mut replacement = replacement.resolve(current.as_ref());
    let mut deferred = Vec::new();
    let mut change = ConfigChange::default();
    if current
        .as_ref()
        .is_some_and(|old| old.log_level != replacement.log_level)
    {
        change.log_level = Some(replacement.log_level);
    }
    if reload == ConfigReload::Unconfirmed
        && let Some(previous) = current.as_ref()
    {
        macro_rules! defer {
            ($comparison:tt; $field:ident $(.$nested:ident)*) => {
                if replacement.$field$(.$nested)* $comparison previous.$field$(.$nested)* {
                    replacement.$field$(.$nested)*.clone_from(&previous.$field$(.$nested)*);
                    deferred.push(concat!(stringify!($field) $(, ".", stringify!($nested))*));
                }
            };
        }
        defer!(<; scrollback_lines);
        defer!(<; command_editor.max_history);
        defer!(<; command_editor.max_persistent_history_per_dir);

        // Resizing or reflowing the live grid can discard rows even when the
        // scrollback limit stays the same.
        defer!(!=; fonts);
        defer!(!=; font_size);
        defer!(!=; font_supersampling);
        defer!(!=; gutter);
        defer!(!=; status_line);
    } else if reload == ConfigReload::Debounced
        && let Some(previous) = current.as_ref()
    {
        let previous_limit = previous.command_editor.max_persistent_history_per_dir;
        if replacement.command_editor.max_persistent_history_per_dir < previous_limit {
            replacement.command_editor.max_persistent_history_per_dir = previous_limit;
            deferred.push("command_editor.max_persistent_history_per_dir");
        }
    }
    if reload == ConfigReload::Confirmed
        && let Some(limit) = valid_history_limit
    {
        // Tentative increases can change the live limit. Only a confirmed
        // reduction authorizes pruning every directory's existing history.
        // Restoring the default after tentative startup does not authorize it.
        if limit < *confirmed_history_limit
            && (*confirmed_history_limit != KEEP_ALL_PERSISTENT_HISTORY
                || has_configured_history_limit)
        {
            change.persistent_history_trim = Some(limit);
        }
        *confirmed_history_limit = limit;
    }
    replacement.reload = reload;
    *current = Some(replacement);
    InstalledConfig { deferred, change }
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
pub fn init_config(on_change: impl Fn(ConfigChange) + Send + 'static) -> (Config, ConfigChange) {
    let mut current = CONFIG.lock();
    if let Some(config) = current.as_ref() {
        warn!("Init config called twice");
        return (config.clone(), ConfigChange::default());
    }

    let Some(config_path) = config_path() else {
        error!("Failed to initialize config watcher");
        let defaults = Config::default();
        *current = Some(defaults.clone());
        return (defaults, ConfigChange::default());
    };

    // Queue events before reading the file so changes during startup are not
    // missed.
    let (sender, events) = watch_event_channel();
    let mut watcher = watch_config_dir(&config_path, move |message| {
        let _ = sender.send(message);
    });
    let mut paths = WatchPaths::default();
    if let Some(watcher) = &mut watcher {
        paths.refresh(watcher, &config_path, None);
    }
    let (config, startup_change, startup_retry) = load_startup_config(&config_path);
    *current = Some(config.clone());
    drop(current);

    if let Some(watcher) = watcher {
        spawn_config_watcher(
            watcher,
            events,
            config_path,
            paths,
            startup_retry,
            on_change,
        );
    } else if !config.command_editor.completion_files.is_empty() {
        let files = config.command_editor.completion_files.clone();
        let _ = std::thread::Builder::new()
            .name("completion-catalogs".into())
            .spawn(move || load_catalogs_without_watcher(&files, &CONFIG, on_change));
    }
    (config, startup_change)
}

fn load_catalogs_without_watcher(
    files: &[PathBuf],
    current: &Mutex<Option<Config>>,
    on_change: impl Fn(ConfigChange),
) {
    let mut catalogs = CompletionCatalogs::default();
    let mut pending: Vec<_> = files.iter().collect();
    while !pending.is_empty() {
        let before = pending.len();
        // Try every pending catalog before waiting for an open writer.
        pending.retain(|path| {
            let Ok(entries) = read_catalog(path) else {
                return true;
            };
            catalogs.apply((*path).clone(), entries);
            false
        });
        if pending.len() < before {
            let completions = catalogs.merge(files);
            if let Some(config) = current.lock().as_mut() {
                config.command_editor.command_completions = completions.into();
            }
            on_change(ConfigChange::default());
        }
        if !pending.is_empty() {
            std::thread::sleep(WATCH_DEBOUNCE);
        }
    }
}

fn load_startup_config(path: &Path) -> (Config, ConfigChange, bool) {
    resolve_startup_config(path, read_config_excluding_writers(path))
}

fn resolve_startup_config(
    path: &Path,
    read: std::io::Result<String>,
) -> (Config, ConfigChange, bool) {
    use std::io::ErrorKind;

    let retry = read
        .as_ref()
        .is_err_and(|e| e.kind() == ErrorKind::WouldBlock);
    let confirmed = read.is_ok();
    let parsed = match &read {
        Ok(contents) => parse_loaded_config(path, contents),
        Err(_) => load_from(path),
    };
    let missing = matches!(&parsed, Err(ConfigLoadError::Read { source, .. })
        if source.kind() == ErrorKind::NotFound);
    let unparseable = matches!(&parsed, Err(ConfigLoadError::Parse { .. }));
    let (mut config, change) = match parsed {
        Ok(parsed) => {
            let change = ConfigChange {
                log_level: None,
                persistent_history_trim: parsed
                    .configured_persistent_history_limit
                    .filter(|_| confirmed),
            };
            (parsed.resolve(None), change)
        }
        Err(error) => {
            if !missing {
                warn!("{error}; using startup defaults");
            }
            (Config::default(), ConfigChange::default())
        }
    };
    if unparseable || (!confirmed && (!missing || retry)) {
        // Command writes enforce the live limit too, including against history
        // saved under a higher limit in an earlier session.
        config.command_editor.max_persistent_history_per_dir = KEEP_ALL_PERSISTENT_HISTORY;
        if let Err(error) = read
            && !retry
        {
            warn!(
                "Persistent history pruning deferred: cannot confirm {}: {error}",
                path.display()
            );
        }
    }
    (config, change, retry)
}

pub fn config() -> Config {
    CONFIG.lock().clone().unwrap_or_default()
}

/// Read the live shell settings without cloning the full config on each window
/// tick.
pub fn shell_integration() -> crate::ShellIntegrationConfig {
    CONFIG
        .lock()
        .as_ref()
        .map(|config| config.shell_integration)
        .unwrap_or_default()
}

fn config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("term41").join("config.toml"))
}

fn watch_config_dir(
    config_path: &Path,
    mut handler: impl FnMut(WatchMessage) + Send + 'static,
) -> Option<RecommendedWatcher> {
    let dir = config_path.parent()?;
    if let Err(e) = std::fs::create_dir_all(dir) {
        warn!("failed to create config dir {}: {e}", dir.display());
        return None;
    }

    // Watch symlink targets explicitly. Walking them as part of the recursive
    // watch could block before the script resolver has even started.
    let options = notify::Config::default().with_follow_symlinks(false);
    #[cfg(target_os = "linux")]
    let options = {
        let events = options.event_kinds() | notify::EventKindMask::ACCESS_CLOSE_NOWRITE;
        options.with_event_kinds(events)
    };
    let watched = config_path.to_owned();
    let mut watcher = match RecommendedWatcher::new(
        move |event| handler(WatchMessage::event(event, &watched)),
        options,
    ) {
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

#[derive(Debug)]
enum WatchMessage {
    Event(notify::Result<Event>, Option<ConfigGeneration>),
    Flush(Instant),
    ScriptPaths(ScriptWatchPaths),
    #[cfg(target_os = "linux")]
    ScriptCreationChecked(PathBuf, std::io::Result<()>),
}

#[derive(Default)]
struct ScriptPathScan {
    running: bool,
    requested: bool,
}

impl ScriptPathScan {
    fn start(
        &mut self,
        scripts_dir: &Path,
        events: &WatchEvents,
        resolve: impl FnOnce(&Path) -> ScriptWatchPaths + Send + 'static,
    ) {
        if self.running || !std::mem::take(&mut self.requested) {
            return;
        }
        let scripts_dir = scripts_dir.to_owned();
        let sender = events.sender.clone();
        match std::thread::Builder::new()
            .name("script-watch-paths".into())
            .spawn(move || {
                let paths = resolve(&scripts_dir);
                if let Some(sender) = sender.upgrade() {
                    let _ = sender.send(WatchMessage::ScriptPaths(paths));
                }
            }) {
            Ok(_) => self.running = true,
            Err(error) => warn!("failed to start script path scan: {error}"),
        }
    }
}

impl WatchMessage {
    fn event(
        event: notify::Result<Event>,
        config_path: &Path,
    ) -> Self {
        let generation = if cfg!(target_os = "linux")
            && event.as_ref().is_ok_and(|event| confirmed_save(event.kind))
        {
            ConfigGeneration::read(config_path)
        } else {
            None
        };
        Self::Event(event, generation)
    }
}

struct WatchEvents {
    receiver: mpsc::Receiver<WatchMessage>,
    sender: Weak<mpsc::Sender<WatchMessage>>,
    flush_queued: bool,
}

fn watch_event_channel() -> (Arc<mpsc::Sender<WatchMessage>>, WatchEvents) {
    let (sender, receiver) = mpsc::channel();
    let sender = Arc::new(sender);
    let events = WatchEvents {
        receiver,
        sender: Arc::downgrade(&sender),
        flush_queued: false,
    };
    (sender, events)
}

impl WatchEvents {
    fn recv(
        &mut self,
        now: Instant,
        deadline: Option<Instant>,
        wait_until: Option<Instant>,
    ) -> Result<WatchMessage, mpsc::RecvTimeoutError> {
        if !self.flush_queued
            && deadline.is_some_and(|at| at <= now)
            && let Some(sender) = self.sender.upgrade()
        {
            self.flush_queued = sender.send(WatchMessage::Flush(now)).is_ok();
        }
        let message = match wait_until {
            Some(at) => self
                .receiver
                .recv_timeout(at.saturating_duration_since(now)),
            None => self
                .receiver
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        if matches!(message, Ok(WatchMessage::Flush(_))) {
            self.flush_queued = false;
        }
        message
    }
}

fn spawn_config_watcher(
    watcher: RecommendedWatcher,
    events: WatchEvents,
    config_path: PathBuf,
    paths: WatchPaths,
    startup_retry: bool,
    on_change: impl Fn(ConfigChange) + Send + 'static,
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
                startup_retry,
                ScriptWatchPaths::resolve,
                on_change,
            );
        })
        .expect("spawn config watcher");
}

type CatalogResult = (PathBuf, u64, CatalogLoad);

enum CatalogLoad {
    Resolved(CompletionWatchPaths),
    Loaded(std::io::Result<Option<Vec<CommandCompletionConfig>>>),
}

enum CatalogWork {
    Resolve,
    Read(Instant),
}

struct CatalogLoads {
    pending: BTreeMap<PathBuf, (u64, CatalogWork)>,
    configured: BTreeMap<PathBuf, u64>,
    next_revision: u64,
    running: BTreeSet<PathBuf>,
    sender: mpsc::Sender<CatalogResult>,
    results: mpsc::Receiver<CatalogResult>,
}

impl CatalogLoads {
    const MAX_RUNNING: usize = 8;

    fn new() -> Self {
        let (sender, results) = mpsc::channel();
        Self {
            pending: BTreeMap::new(),
            configured: BTreeMap::new(),
            next_revision: 0,
            running: BTreeSet::new(),
            sender,
            results,
        }
    }

    fn request(
        &mut self,
        paths: &[PathBuf],
        reload: impl Fn(&Path) -> bool,
    ) {
        self.configured.retain(|path, _| paths.contains(path));
        self.pending.retain(|path, _| paths.contains(path));
        for path in paths {
            if reload(path) || !self.configured.contains_key(path) {
                self.next_revision += 1;
                self.configured.insert(path.clone(), self.next_revision);
                self.pending
                    .insert(path.clone(), (self.next_revision, CatalogWork::Resolve));
            }
        }
    }

    fn retry_deadline(&self) -> Option<Instant> {
        if self.running.len() >= Self::MAX_RUNNING {
            return None;
        }
        self.pending
            .iter()
            .filter(|(path, _)| !self.running.contains(*path))
            .filter_map(|(_, (_, work))| match work {
                CatalogWork::Read(at) => Some(*at),
                CatalogWork::Resolve => None,
            })
            .min()
    }

    fn start_pending(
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
            let Some(path) = self.pending.iter().find_map(|(path, (_, work))| {
                (!self.running.contains(path)
                    && !matches!(work, CatalogWork::Read(at) if *at > now))
                .then(|| path.clone())
            }) else {
                break;
            };
            let (revision, work) = self.pending.remove(&path).unwrap();
            let sender = self.sender.clone();
            let read = read.clone();
            let worker_path = path.clone();
            let watched = match work {
                CatalogWork::Resolve => None,
                CatalogWork::Read(_) => paths.completions.get(&path).cloned(),
            };
            match std::thread::Builder::new()
                .name("completion-catalog".into())
                .spawn(move || {
                    let result = load_watched_catalog(&worker_path, watched.as_ref(), read);
                    let _ = sender.send((worker_path, revision, result));
                }) {
                Ok(_) => {
                    self.running.insert(path);
                }
                Err(error) => warn!("failed to start completion catalog reader: {error}"),
            }
        }
    }

    fn collect(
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
                self.pending
                    .insert(path, (revision, CatalogWork::Read(Instant::now())));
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
                self.pending
                    .insert(path, (revision, CatalogWork::Read(retry_at)));
                (false, false)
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

fn refresh_watches(
    paths: &mut WatchPaths,
    watcher: &mut RecommendedWatcher,
    config_path: &Path,
    current: &Mutex<Option<Config>>,
) {
    let files = current
        .lock()
        .as_ref()
        .map(|config| config.command_editor.completion_files.clone());
    paths.refresh(watcher, config_path, files.as_deref());
}

fn discard_external_watches(
    paths: &mut WatchPaths,
    watcher: &mut RecommendedWatcher,
    discard: impl Fn(&Path) -> bool,
) {
    paths.external_dirs.retain(|dir| {
        if discard(dir) {
            let _ = watcher.unwatch(dir);
            false
        } else {
            true
        }
    });
}

fn restore_dir_watch(
    watcher: &mut RecommendedWatcher,
    dir: &Path,
    mode: RecursiveMode,
) {
    let _ = watcher.unwatch(dir);
    if dir.is_dir()
        && let Err(error) = watcher.watch(dir, mode)
    {
        warn!(
            "failed to restore directory watch {}: {error}",
            dir.display()
        );
    }
}

fn publish_config(
    current: &Mutex<Option<Config>>,
    confirmed_history_limit: &mut usize,
    _config_path: &Path,
    catalogs: &mut CompletionCatalogs,
    replacement: Result<ParsedConfig, ConfigLoadError>,
    status: ReloadStatus,
) -> Option<ConfigChange> {
    let mut replacement = match replacement {
        Ok(replacement) => replacement,
        Err(error) => {
            warn!("{error}; keeping the last valid configuration");
            #[cfg(target_os = "linux")]
            if matches!(status, ReloadStatus::MetadataChanged) {
                tracing::warn!(
                    target: "term41::user_notification",
                    "Config changed after saving and could not be reloaded; check its permissions and save again."
                );
            }
            return None;
        }
    };

    catalogs.update_editor(&mut replacement.config.command_editor);
    let installed = install_config(
        current,
        confirmed_history_limit,
        replacement,
        status.confidence(),
    );
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    if let Some(warning) = status.deferred_settings_warning(_config_path, &installed.deferred) {
        warn!("{warning}");
        let advice = match status {
            #[cfg(target_os = "linux")]
            ReloadStatus::MetadataChanged => "save the config again.",
            #[cfg(target_os = "linux")]
            ReloadStatus::LeaseUnavailable(_) => "a read lease was unavailable.",
            #[cfg(target_os = "macos")]
            _ => "macOS could not confirm the save.",
            #[cfg(not(target_os = "macos"))]
            _ => "restart term41 after saving.",
        };
        tracing::warn!(target: "term41::user_notification", "Config settings deferred; {advice}");
    }
    Some(installed.change)
}

#[derive(Default)]
struct PendingCreate {
    opens: usize,
}

impl PendingCreate {
    fn ready(&self) -> bool {
        self.opens == 0
    }

    fn opened(
        &mut self,
        empty: bool,
    ) {
        if !self.ready() || empty {
            self.opens = self.opens.saturating_add(1);
        }
    }

    /// A read-only close can make a tentative create eligible for reload.
    /// Inotify can coalesce opens, so this is never proof of a completed save.
    fn closed_read(&mut self) -> bool {
        if self.ready() {
            return false;
        }
        self.opens -= 1;
        self.ready()
    }
}

fn watch_config_events(
    mut watcher: RecommendedWatcher,
    mut events: WatchEvents,
    config_path: &Path,
    current: &Mutex<Option<Config>>,
    mut paths: WatchPaths,
    startup_retry: bool,
    resolve_script_paths: impl Fn(&Path) -> ScriptWatchPaths + Clone + Send + 'static,
    on_change: impl Fn(ConfigChange),
) {
    let scripts_dir = config_path.with_file_name("scripts");
    let base = config_path
        .parent()
        .expect("configuration file has a parent");
    let mut loads = CatalogLoads::new();
    let mut confirmed_history_limit = KEEP_ALL_PERSISTENT_HISTORY;
    if let Some(config) = current.lock().as_ref() {
        loads.request(&config.command_editor.completion_files, |_| false);
        confirmed_history_limit = config.command_editor.max_persistent_history_per_dir;
    }
    refresh_watches(&mut paths, &mut watcher, config_path, current);
    let mut publication = ConfigPublication::new(startup_retry);
    let mut catalogs = CompletionCatalogs::default();
    let mut catalog_events = CatalogEvents::default();
    let mut script_events = ScriptEvents::default();
    let mut script_scan = ScriptPathScan {
        requested: true,
        ..Default::default()
    };
    loop {
        script_scan.start(&scripts_dir, &events, resolve_script_paths.clone());
        let (watches_updated, entries_updated) = loads.collect(&mut catalogs, &mut paths);
        if watches_updated {
            refresh_watches(&mut paths, &mut watcher, config_path, current);
        }
        if entries_updated {
            let files = current
                .lock()
                .as_ref()
                .map(|config| config.command_editor.completion_files.clone());
            if let Some(files) = files {
                let merged = catalogs.merge(&files);
                if let Some(config) = current.lock().as_mut() {
                    config.command_editor.command_completions = merged.into();
                }
            }
            on_change(ConfigChange::default());
        }
        loads.start_pending(&paths, read_catalog);
        let due = [
            publication.deadline(),
            catalog_events.deadline(),
            script_events.deadline(),
        ]
        .into_iter()
        .flatten()
        .min();
        let check_results =
            (!loads.running.is_empty()).then(|| Instant::now() + Duration::from_millis(25));
        let wait_until = due
            .into_iter()
            .chain(check_results)
            .chain(loads.retry_deadline())
            .min();
        let (event, event_generation) = match events.recv(Instant::now(), due, wait_until) {
            Ok(WatchMessage::Event(Ok(event), generation)) => (event, generation),
            Ok(WatchMessage::Event(Err(e), _)) => {
                warn!("config watcher error: {e}");
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Ok(WatchMessage::ScriptPaths(resolved)) => {
                script_scan.running = false;
                if !script_scan.requested {
                    let catch_up = resolved.adds_external_paths(&paths.scripts, &scripts_dir);
                    paths.scripts = resolved;
                    paths.refresh_external_dirs(&mut watcher, config_path);
                    if catch_up {
                        // A change at a newly resolved target may have arrived
                        // before the watcher could recognize it.
                        on_change(ConfigChange::default());
                    }
                }
                continue;
            }
            #[cfg(target_os = "linux")]
            Ok(WatchMessage::ScriptCreationChecked(path, result)) => {
                if script_events.finish_creation_check(path, result) {
                    on_change(ConfigChange::default());
                }
                continue;
            }
            Ok(WatchMessage::Flush(queued_at)) => {
                let change =
                    publication
                        .flush(config_path, queued_at)
                        .and_then(|(replacement, status)| {
                            publish_config(
                                current,
                                &mut confirmed_history_limit,
                                config_path,
                                &mut catalogs,
                                replacement,
                                status,
                            )
                        });
                let config_changed = change.is_some();
                let scripts_changed = script_events.flush(queued_at);
                #[cfg(target_os = "linux")]
                script_events.start_creation_checks(queued_at, &events, confirm_creation);
                if config_changed {
                    refresh_watches(&mut paths, &mut watcher, config_path, current);
                }
                catalog_events.flush(
                    &mut loads,
                    current
                        .lock()
                        .as_ref()
                        .map(|config| config.command_editor.completion_files.as_slice()),
                    queued_at,
                    config_changed,
                );
                if config_changed || scripts_changed {
                    on_change(change.unwrap_or_default());
                }
                continue;
            }
        };
        if event.need_rescan() {
            #[cfg(target_os = "linux")]
            paths.config_file.clear(&mut watcher);
            discard_external_watches(&mut paths, &mut watcher, |_| true);
            if let Some(parent) = base.parent() {
                restore_dir_watch(&mut watcher, parent, RecursiveMode::NonRecursive);
            }
            restore_dir_watch(&mut watcher, base, RecursiveMode::Recursive);
            refresh_watches(&mut paths, &mut watcher, config_path, current);
            let deadline = Instant::now() + WATCH_DEBOUNCE;
            publication.rescan(deadline);
            catalog_events.rescan(deadline);
            script_events.rescan(deadline);
            script_scan.requested = true;
            continue;
        }
        #[cfg(target_os = "linux")]
        if let Some(id) = event.user_data() {
            paths.config_file.record(
                &mut publication,
                id,
                event.kind,
                event_generation,
                Instant::now() + WATCH_DEBOUNCE,
            );
            continue;
        }
        // A replacement can remove paths from the next watch set. Classify
        // relevance and moves against the paths that were already watched.
        let impact = classify_watch_event(&event, &paths, config_path, base, &scripts_dir);
        script_scan.requested |= impact.refresh_script_paths;
        if impact.path_tree_changed {
            discard_external_watches(&mut paths, &mut watcher, |dir| {
                event.paths.iter().any(|path| dir.starts_with(path))
            });
        }
        // A watch can remain attached to a renamed inode. Restore the parent
        // first so it can report another replacement of the config directory.
        if impact.base_ancestor_changed
            && let Some(parent) = base.parent()
        {
            restore_dir_watch(&mut watcher, parent, RecursiveMode::NonRecursive);
        }
        if impact.base_changed {
            restore_dir_watch(&mut watcher, base, RecursiveMode::Recursive);
        }
        let catalog_paths_changed = catalog_events.record(
            &event,
            &paths.completions,
            impact.path_tree_changed,
            impact.removed,
            impact.activity,
            Instant::now() + WATCH_DEBOUNCE,
        );
        if impact.refresh_config_paths || catalog_paths_changed {
            refresh_watches(&mut paths, &mut watcher, config_path, current);
        }
        let deadline = Instant::now() + WATCH_DEBOUNCE;
        let refreshed_paths = &paths;
        record_config_publication(
            &mut publication,
            deadline,
            &event,
            event_generation,
            &impact,
            config_path,
            refreshed_paths,
        );
        script_events.record(&event, &impact, deadline);
    }
}

#[derive(Default)]
struct WatchPaths {
    base_target: Option<PathBuf>,
    base_links: BTreeSet<PathBuf>,
    config_target: Option<PathBuf>,
    config_links: BTreeSet<PathBuf>,
    #[cfg(target_os = "linux")]
    config_file: ConfigFileWatch,
    completions: BTreeMap<PathBuf, CompletionWatchPaths>,
    scripts: ScriptWatchPaths,
    external_dirs: BTreeSet<PathBuf>,
}

#[derive(Debug, Default)]
struct ScriptWatchPaths {
    files: BTreeSet<PathBuf>,
    links: BTreeSet<PathBuf>,
    directory: Option<PathBuf>,
    directories: BTreeSet<PathBuf>,
}

fn is_script_file_in(
    path: &Path,
    directory: &Path,
) -> bool {
    path.parent() == Some(directory) && path.extension().is_some_and(|ext| ext == "lua")
}

impl ScriptWatchPaths {
    fn adds_external_paths(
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

    fn resolve(scripts_dir: &Path) -> Self {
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

#[derive(Clone, Default, PartialEq, Eq)]
struct CompletionWatchPaths {
    target: Option<PathBuf>,
    files: BTreeSet<PathBuf>,
    links: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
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
    path.canonicalize()
        .ok()
        .or_else(|| dangling_file_target(path))
}

fn dangling_file_target(path: &Path) -> Option<PathBuf> {
    let target = path.parent()?.join(std::fs::read_link(path).ok()?);
    let ancestor = target.parent()?.ancestors().find(|path| path.is_dir())?;
    Some(
        ancestor
            .canonicalize()
            .ok()?
            .join(target.strip_prefix(ancestor).ok()?),
    )
}

fn completion_watch_paths(path: &Path) -> CompletionWatchPaths {
    let mut links = BTreeSet::new();
    collect_link_paths(path, &mut links);
    let normalized = path.parent().and_then(|parent| {
        let ancestor = parent.ancestors().find(|dir| dir.is_dir())?;
        let suffix = path.strip_prefix(ancestor).ok()?;
        Some(ancestor.canonicalize().ok()?.join(suffix))
    });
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
    fn refresh(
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
        self.completions.retain(|path, _| files.contains(path));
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

    fn refresh_external_dirs(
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

#[cfg(test)]
mod tests {
    use notify::EventKind;

    use super::publication::save_confidence;
    #[cfg(target_os = "windows")]
    use super::watch_event::write_complete;
    use super::*;

    #[test]
    fn config_snapshot_keeps_the_confidence_of_its_save_event() {
        use notify::event::DataChange;
        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        let current = Mutex::new(Some(Config::default()));
        let replacement =
            || parse_loaded_config(Path::new("config.toml"), "scrollback_lines = 5").unwrap();
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        let mut confirmed_history_limit =
            crate::CommandEditorConfig::default().max_persistent_history_per_dir;
        install_config(
            &current,
            &mut confirmed_history_limit,
            replacement(),
            save_confidence(data),
        );
        {
            let current = current.lock();
            let config = current.as_ref().unwrap();
            if cfg!(target_os = "linux") {
                assert_eq!(config.reload, ConfigReload::Unconfirmed);
                assert_eq!(config.scrollback_lines, crate::DEFAULT_SCROLLBACK);
            } else {
                assert_eq!(config.reload, ConfigReload::Debounced);
                assert_eq!(config.scrollback_lines, 5);
            }
        }

        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        install_config(
            &current,
            &mut confirmed_history_limit,
            replacement(),
            save_confidence(rename),
        );
        let current = current.lock();
        let config = current.as_ref().unwrap();
        assert_eq!(config.reload, save_confidence(rename));
        assert_eq!(config.scrollback_lines, 5);
    }

    #[test]
    fn startup_trims_only_for_a_confirmed_explicit_valid_persistent_history_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let default_limit = Config::default()
            .command_editor
            .max_persistent_history_per_dir;
        let check = |limit, trim| {
            let (config, change, retry) = load_startup_config(&path);
            assert_eq!(config.command_editor.max_persistent_history_per_dir, limit);
            assert_eq!(change.persistent_history_trim, trim);
            assert!(!retry);
        };

        check(default_limit, None);
        std::fs::create_dir(&path).unwrap();
        check(usize::MAX, None);
        std::fs::remove_dir(&path).unwrap();
        for (text, limit, trim) in [
            (
                "[command_editor]\nmax_persistent_history_per_dir = 1\n[invalid",
                KEEP_ALL_PERSISTENT_HISTORY,
                None,
            ),
            ("[command_editor]\nenabled = true", default_limit, None),
            (
                "[command_editor]\nmax_persistent_history_per_dir = -1",
                KEEP_ALL_PERSISTENT_HISTORY,
                None,
            ),
            (
                "[command_editor]\nmax_persistent_history_per_dir = 400",
                400,
                Some(400),
            ),
            (
                "[command_editor]\nmax_persistent_history_per_dir = 0",
                1,
                Some(1),
            ),
        ] {
            std::fs::write(&path, text).unwrap();
            if cfg!(any(target_os = "linux", target_os = "windows")) {
                check(limit, trim);
            } else {
                check(usize::MAX, None);
            }
        }
    }

    #[test]
    fn startup_with_no_writer_exclusion_keeps_existing_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "opacity = 0.5\n[command_editor]\nmax_persistent_history_per_dir = 1",
        )
        .unwrap();
        let unavailable = Err(std::io::ErrorKind::PermissionDenied.into());
        let (config, change, retry) = resolve_startup_config(&path, unavailable);

        assert_eq!(config.opacity, 0.5);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
        assert_eq!(change.persistent_history_trim, None);
        assert!(!retry);
    }

    #[test]
    fn invalid_startup_retention_waits_for_a_valid_confirmed_reload() {
        let path = Path::new("config.toml");
        let invalid = "[command_editor]\nmax_persistent_history_per_dir = '5'";
        let valid = "[command_editor]\nmax_persistent_history_per_dir = 5";
        let (config, startup, _) = resolve_startup_config(path, Ok(invalid.into()));
        assert_eq!(startup.persistent_history_trim, None);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
        let mut confirmed = config.command_editor.max_persistent_history_per_dir;
        let current = Mutex::new(Some(config));
        for (text, confidence, expected_limit, expected_trim) in [
            (
                valid,
                ConfigReload::Unconfirmed,
                KEEP_ALL_PERSISTENT_HISTORY,
                None,
            ),
            (
                valid,
                ConfigReload::Debounced,
                KEEP_ALL_PERSISTENT_HISTORY,
                None,
            ),
            (
                invalid,
                ConfigReload::Confirmed,
                KEEP_ALL_PERSISTENT_HISTORY,
                None,
            ),
            (valid, ConfigReload::Confirmed, 5, Some(5)),
        ] {
            let replacement = parse_loaded_config(path, text).unwrap();
            let installed = install_config(&current, &mut confirmed, replacement, confidence);
            assert_eq!(installed.change.persistent_history_trim, expected_trim);
            let current = current.lock();
            assert_eq!(
                current
                    .as_ref()
                    .unwrap()
                    .command_editor
                    .max_persistent_history_per_dir,
                expected_limit
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn startup_keeps_history_until_a_split_save_finishes() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut writer = std::fs::File::create(&path).unwrap();
        write!(
            writer,
            "opacity = 0.5\n[command_editor]\nmax_persistent_history_per_dir = 1"
        )
        .unwrap();
        let (config, change, retry) = load_startup_config(&path);
        assert!(retry);
        assert_eq!(config.opacity, 0.5);
        assert_eq!(change.persistent_history_trim, None);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            usize::MAX
        );

        let current = Mutex::new(Some(config));
        let mut publication = ConfigPublication::new(retry);
        assert!(
            publication
                .flush(&path, publication.deadline().unwrap())
                .is_none()
        );
        write!(writer, "000").unwrap();
        drop(writer);

        let (replacement, status) = publication
            .flush(&path, publication.deadline().unwrap())
            .unwrap();
        let mut confirmed_history_limit = KEEP_ALL_PERSISTENT_HISTORY;
        let installed = install_config(
            &current,
            &mut confirmed_history_limit,
            replacement.unwrap(),
            status.confidence(),
        );
        assert_eq!(installed.change.persistent_history_trim, Some(1000));
        assert_eq!(
            current
                .lock()
                .as_ref()
                .unwrap()
                .command_editor
                .max_persistent_history_per_dir,
            1000
        );
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_completed_startup_save_without_a_limit_does_not_trim_all_history() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut writer = std::fs::File::create(&path).unwrap();
        let (config, change, retry) = load_startup_config(&path);
        assert!(retry);
        assert_eq!(change.persistent_history_trim, None);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
        let current = Mutex::new(Some(config));
        writeln!(writer, "opacity = 0.5").unwrap();
        drop(writer);

        let mut publication = ConfigPublication::new(retry);
        let timeout = Instant::now() + Duration::from_secs(5);
        let (replacement, status) = loop {
            if let Some(replacement) = publication.flush(&path, publication.deadline().unwrap()) {
                break replacement;
            }
            assert!(Instant::now() < timeout, "startup save was not confirmed");
            std::thread::sleep(WATCH_DEBOUNCE);
        };
        assert_eq!(status.confidence(), ConfigReload::Confirmed);
        let mut confirmed_history_limit = KEEP_ALL_PERSISTENT_HISTORY;
        let installed = install_config(
            &current,
            &mut confirmed_history_limit,
            replacement.unwrap(),
            status.confidence(),
        );
        assert_eq!(installed.change.persistent_history_trim, None);
        let config = current.lock();
        let config = config.as_ref().unwrap();
        assert_eq!(config.opacity, 0.5);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            Config::default()
                .command_editor
                .max_persistent_history_per_dir,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn catalog_fallback_publishes_ready_entries_and_retries_busy_files() {
        let dir = tempfile::tempdir().unwrap();
        let busy = dir.path().join("busy.json");
        let ready = dir.path().join("ready.json");
        std::fs::write(&ready, r#"{"command":"ready"}"#).unwrap();
        let files = [busy.clone(), ready];
        let mut config = Config::default();
        config.command_editor.completion_files = files.to_vec();
        let current = Mutex::new(Some(config));
        let (changed, changes) = mpsc::channel();

        std::thread::scope(|scope| {
            use std::io::Write as _;

            let mut writer = std::fs::File::create(&busy).unwrap();
            let files = &files;
            let current = &current;
            scope.spawn(move || {
                load_catalogs_without_watcher(files, current, |_| {
                    let _ = changed.send(());
                });
            });
            wait_for_first_catalog_command(current, &changes, "ready");

            write!(writer, r#"{{"command":"completed"}}"#).unwrap();
            drop(writer);
            wait_for_first_catalog_command(current, &changes, "completed");
        });
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_rename_does_not_confirm_a_config_with_an_open_writer() {
        use std::io::Write as _;

        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging.toml");
        let path = dir.path().join("config.toml");
        let mut writer = std::fs::File::create(&staging).unwrap();
        write!(
            writer,
            "[command_editor]\nmax_persistent_history_per_dir = 1"
        )
        .unwrap();
        std::fs::rename(staging, &path).unwrap();

        let mut publication = ConfigPublication::default();
        let now = Instant::now();
        publication.saved(
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            None,
            now,
        );
        assert!(publication.flush(&path, now).is_none());

        write!(writer, "00").unwrap();
        drop(writer);
        let (replacement, status) = publication
            .flush(&path, publication.deadline().unwrap())
            .unwrap();
        assert_eq!(status.confidence(), ConfigReload::Confirmed);
        assert_eq!(
            replacement.unwrap().configured_persistent_history_limit,
            Some(100)
        );
    }

    #[test]
    fn log_level_reload_reports_edits_and_removal_only() {
        let current = Mutex::new(Some(Config::default()));
        let mut confirmed_history_limit =
            crate::CommandEditorConfig::default().max_persistent_history_per_dir;
        let mut reload = |text| {
            let parsed = parse_loaded_config(Path::new("config.toml"), text).unwrap();
            install_config(
                &current,
                &mut confirmed_history_limit,
                parsed,
                ConfigReload::Confirmed,
            )
            .change
            .log_level
        };
        assert_eq!(reload("log_level = 'debug'"), Some(log::LevelFilter::Debug));
        assert_eq!(reload("log_level = 'debug'\ngutter = false"), None);
        assert_eq!(reload("gutter = false"), Some(log::LevelFilter::Warn));
    }

    #[test]
    fn only_a_confirmed_reduction_requests_persistent_history_trim() {
        let previous_limit = Config::default()
            .command_editor
            .max_persistent_history_per_dir;
        let current = Mutex::new(Some(Config::default()));
        let mut confirmed_history_limit = previous_limit;
        let mut reload = |value, confidence| {
            let text = format!("[command_editor]\nmax_persistent_history_per_dir = {value}");
            let parsed = parse_loaded_config(Path::new("config.toml"), &text).unwrap();
            install_config(&current, &mut confirmed_history_limit, parsed, confidence)
        };
        let limit = || {
            current
                .lock()
                .as_ref()
                .unwrap()
                .command_editor
                .max_persistent_history_per_dir
        };

        for confidence in [
            ConfigReload::Unconfirmed,
            ConfigReload::Debounced,
            save_confidence(EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::Any,
            ))),
        ] {
            let installed = reload("5", confidence);
            assert_eq!(installed.change.persistent_history_trim, None);
            assert_eq!(
                installed.deferred,
                ["command_editor.max_persistent_history_per_dir"]
            );
            assert_eq!(limit(), previous_limit);
        }
        let mut trim = |value| {
            reload(value, ConfigReload::Confirmed)
                .change
                .persistent_history_trim
        };
        for invalid in ["'5'", "-1", "[5]"] {
            assert_eq!(trim(invalid), None);
            assert_eq!(limit(), previous_limit);
        }
        assert_eq!(trim("5"), Some(5));
        assert_eq!(limit(), 5);
        assert_eq!(trim("5"), None);
        assert_eq!(trim("10"), None);
        assert_eq!(limit(), 10);
    }

    #[test]
    fn tentative_history_increases_do_not_raise_the_baseline_for_pruning() {
        for tentative in [ConfigReload::Unconfirmed, ConfigReload::Debounced] {
            let initial = Config::default();
            let default_limit = initial.command_editor.max_persistent_history_per_dir;
            let mut confirmed_history_limit = default_limit;
            let current = Mutex::new(Some(initial));
            let mut expect_reload = |setting: &str, confidence, live_limit, trim| {
                let parsed = parse_loaded_config(Path::new("config.toml"), setting).unwrap();
                let installed =
                    install_config(&current, &mut confirmed_history_limit, parsed, confidence);
                assert_eq!(installed.change.persistent_history_trim, trim);
                assert_eq!(
                    current
                        .lock()
                        .as_ref()
                        .unwrap()
                        .command_editor
                        .max_persistent_history_per_dir,
                    live_limit
                );
            };
            let raised = "[command_editor]\nmax_persistent_history_per_dir = 1000";
            expect_reload(raised, tentative, 1000, None);
            expect_reload(
                "[command_editor]\nmax_persistent_history_per_dir = -1",
                ConfigReload::Confirmed,
                1000,
                None,
            );
            expect_reload(
                &format!("[command_editor]\nmax_persistent_history_per_dir = {default_limit}"),
                ConfigReload::Confirmed,
                default_limit,
                None,
            );
            expect_reload(raised, tentative, 1000, None);
            expect_reload("", ConfigReload::Confirmed, default_limit, None);
            expect_reload(raised, ConfigReload::Confirmed, 1000, None);
            expect_reload(
                "",
                ConfigReload::Confirmed,
                default_limit,
                Some(default_limit),
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_in_place_save_reports_only_deferred_history_reductions() {
        use notify::event::CreateKind;
        use notify::event::DataChange;
        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        let path = Path::new(r"C:\Users\term41\AppData\Roaming\term41\config.toml");
        let previous = Config::default();
        let previous_limit = previous.command_editor.max_persistent_history_per_dir;
        for kind in [
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        ] {
            assert!(write_complete(kind));
            assert!(!confirmed_save(kind));
            let status = ReloadStatus::Confidence(save_confidence(kind));
            assert_eq!(status.confidence(), ConfigReload::Debounced);
            for value in ["5", "0", "'5'", "-1", "[5]", "true", "2.5", "500"] {
                let current = Mutex::new(Some(previous.clone()));
                let text = format!(
                    "opacity = 0.7\n[command_editor]\nmax_persistent_history_per_dir = {value}"
                );
                let parsed = parse_loaded_config(path, &text).unwrap();
                let mut confirmed_history_limit = previous_limit;
                let installed = install_config(
                    &current,
                    &mut confirmed_history_limit,
                    parsed,
                    status.confidence(),
                );
                assert_eq!(installed.change.persistent_history_trim, None);
                let warning = status.deferred_settings_warning(path, &installed.deferred);
                let config = current.lock().clone().unwrap();
                assert_eq!(config.opacity, 0.7);
                assert_eq!(config.reload, ConfigReload::Debounced);
                if matches!(value, "5" | "0") {
                    assert_eq!(
                        config.command_editor.max_persistent_history_per_dir,
                        previous_limit
                    );
                    assert_eq!(
                        installed.deferred,
                        ["command_editor.max_persistent_history_per_dir"]
                    );
                    let warning = warning.unwrap();
                    assert!(warning.contains("command_editor.max_persistent_history_per_dir"));
                    assert!(warning.contains(&path.display().to_string()));
                    assert!(warning.contains("Windows file watcher"));
                    assert!(warning.contains("Restart term41 after the save finishes"));
                    assert!(!warning.contains("Linux"));
                    assert!(!warning.contains("macOS"));
                } else {
                    assert!(installed.deferred.is_empty());
                    assert!(warning.is_none());
                    let expected = if value == "500" { 500 } else { previous_limit };
                    assert_eq!(
                        config.command_editor.max_persistent_history_per_dir,
                        expected
                    );
                }
            }
            assert!(status.deferred_settings_warning(path, &[]).is_none());
        }

        let current = Mutex::new(Some(previous));
        let mut confirmed_history_limit = previous_limit;
        for value in ["", "[command_editor]\nenabled = true"] {
            let parsed = parse_loaded_config(path, value).unwrap();
            let installed = install_config(
                &current,
                &mut confirmed_history_limit,
                parsed,
                ConfigReload::Debounced,
            );
            assert!(installed.deferred.is_empty());
            assert_eq!(installed.change.persistent_history_trim, None);
        }
        let unconfirmed = ReloadStatus::Confidence(ConfigReload::Unconfirmed);
        assert!(
            unconfirmed
                .deferred_settings_warning(path, &["command_editor.max_persistent_history_per_dir"])
                .unwrap()
                .contains("Restart term41 after the save finishes")
        );
        for mode in [RenameMode::To, RenameMode::Both] {
            let kind = EventKind::Modify(ModifyKind::Name(mode));
            assert!(confirmed_save(kind));
            assert_eq!(save_confidence(kind), ConfigReload::Confirmed);
        }
        let status = ReloadStatus::Confidence(ConfigReload::Confirmed);
        assert!(
            status
                .deferred_settings_warning(path, &["command_editor.max_persistent_history_per_dir"])
                .is_none()
        );
        let parsed =
            parse_loaded_config(path, "[command_editor]\nmax_persistent_history_per_dir = 5")
                .unwrap();
        let installed = install_config(
            &current,
            &mut confirmed_history_limit,
            parsed,
            status.confidence(),
        );
        assert_eq!(installed.change.persistent_history_trim, Some(5));
        assert!(installed.deferred.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_rename_does_not_confirm_persistent_history_reductions() {
        let path = Path::new("config.toml");
        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        let initial = Config::default();
        let mut confirmed_history_limit = initial.command_editor.max_persistent_history_per_dir;
        let current = Mutex::new(Some(initial));
        let mut install = |contents, confidence| {
            let parsed = parse_loaded_config(path, contents).unwrap();
            install_config(&current, &mut confirmed_history_limit, parsed, confidence)
        };
        for mode in [RenameMode::Any, RenameMode::To, RenameMode::Both] {
            let kind = EventKind::Modify(ModifyKind::Name(mode));
            let status = ReloadStatus::Confidence(save_confidence(kind));
            assert_eq!(status.confidence(), ConfigReload::Debounced);
            let installed = install(
                "[command_editor]\nmax_persistent_history_per_dir = 5",
                status.confidence(),
            );
            let warning = status
                .deferred_settings_warning(path, &installed.deferred)
                .unwrap();
            assert!(warning.contains("command_editor.max_persistent_history_per_dir"));
            assert!(warning.contains("Persistent history pruning stays deferred"));
            assert_eq!(installed.change.persistent_history_trim, None);
        }

        let installed = install(
            "[command_editor]\nmax_persistent_history_per_dir = 500",
            ConfigReload::Debounced,
        );
        assert!(installed.deferred.is_empty());
    }

    #[test]
    fn invalid_history_limits_keep_persistent_history_and_use_other_defaults() {
        let path = Path::new("config.toml");
        let parsed = parse_loaded_config(
            path,
            "scrollback_lines = '50000'\nopacity = 0.5\n[command_editor]\nmax_history = \
             true\nmax_persistent_history_per_dir = [4000]",
        )
        .unwrap();
        let config = parsed.resolve(None);
        let defaults = Config::default();
        assert_eq!(config.opacity, 0.5);
        assert_eq!(config.scrollback_lines, defaults.scrollback_lines);
        assert_eq!(
            config.command_editor.max_history,
            defaults.command_editor.max_history
        );
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
    }

    #[test]
    fn confirmed_reload_keeps_only_explicitly_invalid_history_limits() {
        let path = Path::new("config.toml");
        let original = parse_loaded_config(
            path,
            "scrollback_lines = 50000\n[command_editor]\nmax_history = \
             3000\nmax_persistent_history_per_dir = 4000",
        )
        .unwrap();
        let current = Mutex::new(Some(original.resolve(None)));
        let mut confirmed_history_limit = 4000;
        let mut reload = |contents| {
            let parsed = parse_loaded_config(path, contents).unwrap();
            assert!(
                install_config(
                    &current,
                    &mut confirmed_history_limit,
                    parsed,
                    ConfigReload::Confirmed,
                )
                .deferred
                .is_empty()
            );
            current.lock().as_ref().unwrap().clone()
        };

        let config = reload(
            "scrollback_lines = '50'\nopacity = 0.5\n[command_editor]\nmax_history = \
             2.5\nmax_persistent_history_per_dir = { limit = 2 }",
        );
        assert_eq!(config.reload, ConfigReload::Confirmed);
        assert_eq!(config.opacity, 0.5);
        assert_eq!(config.scrollback_lines, 50_000);
        assert_eq!(config.command_editor.max_history, 3000);
        assert_eq!(config.command_editor.max_persistent_history_per_dir, 4000);

        let config =
            reload("[command_editor]\nmax_history = -1\nmax_persistent_history_per_dir = 10");
        assert_eq!(config.scrollback_lines, crate::DEFAULT_SCROLLBACK);
        assert_eq!(config.command_editor.max_history, 3000);
        assert_eq!(config.command_editor.max_persistent_history_per_dir, 10);

        let config = reload("scrollback_lines = 0");
        let defaults = Config::default();
        assert_eq!(config.scrollback_lines, 0);
        assert_eq!(
            config.command_editor.max_history,
            defaults.command_editor.max_history
        );
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            defaults.command_editor.max_persistent_history_per_dir
        );
    }

    #[test]
    fn due_reload_keeps_its_place_in_a_busy_event_queue() {
        use notify::event::DataChange;
        use notify::event::ModifyKind;

        let (sender, mut events) = watch_event_channel();
        let now = Instant::now();
        let config = PathBuf::from("config.toml");
        let unrelated = PathBuf::from("unrelated");
        let kind = EventKind::Modify(ModifyKind::Data(DataChange::Any));
        let send = |path: &Path| {
            sender
                .send(WatchMessage::event(
                    Ok(Event::new(kind).add_path(path.to_owned())),
                    &config,
                ))
                .unwrap();
        };
        let recv = |events: &mut WatchEvents| events.recv(now, Some(now), Some(now)).unwrap();
        let assert_path = |message, path: &Path| match message {
            WatchMessage::Event(Ok(event), _) => assert_eq!(event.paths, [path]),
            other => panic!("expected filesystem event, got {other:?}"),
        };

        send(&unrelated);
        send(&config);
        assert_path(recv(&mut events), &unrelated);
        send(&unrelated);
        assert_path(recv(&mut events), &config);
        send(&unrelated);
        assert!(matches!(recv(&mut events), WatchMessage::Flush(at) if at == now));
        assert_path(events.receiver.try_recv().unwrap(), &unrelated);
        assert_path(events.receiver.try_recv().unwrap(), &unrelated);
        assert!(matches!(
            events.receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_stalled_script_scan_coalesces_requests_without_blocking_config_events() {
        let (sender, events) = watch_event_channel();
        let mut scan = ScriptPathScan {
            requested: true,
            ..Default::default()
        };
        let (started, start) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let scripts = Path::new("scripts");
        scan.start(scripts, &events, move |path| {
            assert_eq!(path, scripts);
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            ScriptWatchPaths::default()
        });
        start.recv_timeout(Duration::from_secs(5)).unwrap();
        scan.requested = true;
        scan.start(scripts, &events, |_| panic!("scan should still be running"));
        assert!(scan.requested);

        let config = PathBuf::from("config.toml");
        let event = Event::new(EventKind::Any).add_path(config.clone());
        sender.send(WatchMessage::Event(Ok(event), None)).unwrap();
        assert!(matches!(
            events.receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
            WatchMessage::Event(Ok(event), _) if event.paths == [config],
        ));

        release.send(()).unwrap();
        assert!(matches!(
            events
                .receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap(),
            WatchMessage::ScriptPaths(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn catalog_retargeted_before_watch_installation_is_watched_before_reading() {
        use std::os::unix::fs::symlink;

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
        let next =
            |loads: &CatalogLoads| loads.results.recv_timeout(Duration::from_secs(5)).unwrap();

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
        use std::os::unix::fs::symlink;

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
        let next =
            |loads: &CatalogLoads| loads.results.recv_timeout(Duration::from_secs(5)).unwrap();
        loads.request(std::slice::from_ref(&path), |_| true);
        loads.start_pending(&watches, |_| panic!("must register watches before reading"));
        let resolved = next(&loads);
        assert_eq!(
            loads.apply_result(resolved, &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(&watches, move |_| {
            wait.lock().recv_timeout(Duration::from_secs(5)).unwrap();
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
            wait_for_config(
                current,
                changes,
                "opacity 0.7 after a split save",
                |config| {
                    let saved = config.opacity == 0.7;
                    if saved {
                        assert_eq!(config.scrollback_lines, 50_000);
                    }
                    saved
                },
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_reads_config_and_catalog_installed_by_hard_link() {
        with_watched_config_events("hard-linked-files", |path, current, changes, delivery| {
            std::fs::write(path, "scrollback_lines = 50000\nfont_size = 31").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            let staged = path.parent().unwrap().with_file_name("staged");
            std::fs::create_dir(&staged).unwrap();
            let catalog = path.with_file_name("commands.json");
            let staged_config = staged.join("config.toml");
            std::fs::write(
                &staged_config,
                format!(
                    "opacity = 0.7\nscrollback_lines = 12000\nfont_size = \
                     25\n[command_editor]\ncompletion_files = ['{}']",
                    catalog.display()
                ),
            )
            .unwrap();
            {
                // The watcher must see the new name after it is the only link.
                let _delivery = delivery.lock();
                std::fs::remove_file(path).unwrap();
                std::fs::hard_link(&staged_config, path).unwrap();
                std::fs::remove_file(staged_config).unwrap();
                std::fs::read(path).unwrap();
            }
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            {
                let config = current.lock();
                let config = config.as_ref().unwrap();
                assert_eq!(config.opacity, 0.7);
                assert_eq!(config.scrollback_lines, 12_000);
                assert_eq!(config.font_size, 25.0);
            }

            let staged_catalog = staged.join("commands.json");
            std::fs::write(&staged_catalog, r#"{"command":"hardlinked"}"#).unwrap();
            {
                let _delivery = delivery.lock();
                std::fs::hard_link(&staged_catalog, &catalog).unwrap();
                std::fs::remove_file(staged_catalog).unwrap();
                std::fs::read(catalog).unwrap();
            }
            wait_for_catalog_command(current, changes, "hardlinked");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_retries_a_published_catalog_until_the_alias_writer_closes() {
        use std::io::Seek as _;
        use std::io::Write as _;

        with_watched_config("hard-linked-catalog-writer", |path, current, changes| {
            let catalog = path.with_file_name("commands.json");
            let healthy = path.with_file_name("healthy.json");
            std::fs::write(&healthy, r#"{"command":"first"}"#).unwrap();
            std::fs::write(
                path,
                format!(
                    "[command_editor]\ncompletion_files = ['{}', '{}']",
                    catalog.display(),
                    healthy.display()
                ),
            )
            .unwrap();
            wait_for_catalog_command(current, changes, "first");

            let source = path.parent().unwrap().with_file_name("draft.json");
            let mut writer = std::fs::File::create(&source).unwrap();
            // The first draft already parses, but has not been published by
            // closing the writer.
            writer.write_all(br#"{"command":"unfinished"}"#).unwrap();
            std::fs::hard_link(&source, &catalog).unwrap();
            let deadline = Instant::now() + Duration::from_millis(500);
            while changes
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_ok()
            {
                assert_eq!(
                    current
                        .lock()
                        .as_ref()
                        .unwrap()
                        .command_editor
                        .command_completions[0]
                        .command,
                    "first"
                );
            }

            std::fs::write(&healthy, r#"{"command":"second"}"#).unwrap();
            wait_for_catalog_command(current, changes, "second");
            assert_eq!(
                current
                    .lock()
                    .as_ref()
                    .unwrap()
                    .command_editor
                    .command_completions[0]
                    .command,
                "second"
            );

            writer.rewind().unwrap();
            writer.set_len(0).unwrap();
            writer.write_all(br#"{"command":"finished"}"#).unwrap();
            drop(writer);
            wait_for_first_catalog_command(current, changes, "finished");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_reloads_a_hard_link_after_the_original_writer_finishes() {
        use std::io::Write as _;

        with_watched_config("hard-link-writer", |path, current, changes| {
            std::fs::write(path, "font_size = 31").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            let staged = path.parent().unwrap().with_file_name("staged");
            std::fs::create_dir(&staged).unwrap();
            let source = staged.join("draft.toml");
            let mut draft = std::fs::File::create(&source).unwrap();
            writeln!(draft, "opacity = 0.7").unwrap();
            std::fs::remove_file(path).unwrap();
            std::fs::hard_link(&source, path).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().opacity, 0.7);

            // The remaining writes and close occur outside the watched
            // directories.
            writeln!(draft, "font_size = 25").unwrap();
            assert_eq!(
                changes.recv_timeout(Duration::from_millis(350)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            assert_eq!(current.lock().as_ref().unwrap().font_size, 31.0);
            drop(draft);

            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            let config = current.lock();
            let config = config.as_ref().unwrap();
            assert_eq!(config.font_size, 25.0);
            assert_eq!(config.reload, ConfigReload::Confirmed);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_retries_a_renamed_config_while_its_alias_writer_is_open() {
        use std::io::Write as _;

        for unlink_alias in [false, true] {
            with_watched_config("renamed-config-alias-writer", |path, current, changes| {
                std::fs::write(path, "font_size = 31").unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();

                let unwatched = path.parent().unwrap().with_file_name("unwatched");
                std::fs::create_dir(&unwatched).unwrap();
                let alias = unwatched.join("draft.toml");
                let mut writer = std::fs::File::create(&alias).unwrap();
                writeln!(writer, "opacity = 0.7").unwrap();
                let staging = path.with_file_name("staging.toml");
                std::fs::hard_link(&alias, &staging).unwrap();
                if unlink_alias {
                    std::fs::remove_file(alias).unwrap();
                }
                std::fs::rename(staging, path).unwrap();
                assert_eq!(
                    changes.recv_timeout(Duration::from_millis(350)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );

                writeln!(writer, "font_size = 25").unwrap();
                assert_eq!(
                    changes.recv_timeout(Duration::from_millis(350)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                assert_eq!(current.lock().as_ref().unwrap().font_size, 31.0);
                drop(writer);

                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                let config = current.lock();
                let config = config.as_ref().unwrap();
                assert_eq!(config.opacity, 0.7);
                assert_eq!(config.font_size, 25.0);
                assert_eq!(config.reload, ConfigReload::Confirmed);
            });
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_applies_deferred_fields_on_direct_symlink_publication() {
        with_watched_config("published-symlink", |path, current, changes| {
            std::fs::write(path, "scrollback_lines = 50000\nfont_size = 31").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            let target = path.parent().unwrap().with_file_name("target.toml");
            std::fs::write(
                &target,
                "scrollback_lines = 12000\nfont_size = 25\ngutter = false\nstatus_line = \
                 'indicator'\n[command_editor]\nmax_history = 2\nmax_persistent_history_per_dir = \
                 3",
            )
            .unwrap();
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink("../target.toml", path).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            let config = current.lock();
            let config = config.as_ref().unwrap();
            assert_eq!(config.scrollback_lines, 12_000);
            assert_eq!(config.font_size, 25.0);
            assert!(!config.gutter);
            assert_eq!(config.status_line, crate::StatusLineMode::Indicator);
            assert_eq!(config.command_editor.max_history, 2);
            assert_eq!(config.command_editor.max_persistent_history_per_dir, 3);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_defers_fields_while_published_inode_has_a_writer() {
        use std::io::Write as _;

        for kind in ["hard link", "symlink", "renamed symlink"] {
            with_watched_config("publish-open-inode", |path, current, changes| {
                std::fs::write(path, "scrollback_lines = 50000\nfont_size = 31").unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                let target = path.parent().unwrap().with_file_name("draft.toml");
                let mut draft = std::fs::File::create(&target).unwrap();
                write!(draft, "scrollback_lines = 12000\nfont_size = 25").unwrap();
                std::fs::remove_file(path).unwrap();
                match kind {
                    "hard link" => std::fs::hard_link(&target, path).unwrap(),
                    "symlink" => std::os::unix::fs::symlink(&target, path).unwrap(),
                    _ => {
                        let staged = path.with_file_name("staged-link");
                        std::os::unix::fs::symlink(&target, &staged).unwrap();
                        std::fs::rename(staged, path).unwrap();
                    }
                }
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                {
                    let config = current.lock();
                    let config = config.as_ref().unwrap();
                    assert_eq!(config.scrollback_lines, 50_000);
                    assert_eq!(config.font_size, 31.0);
                }
                assert_eq!(
                    changes.recv_timeout(Duration::from_millis(350)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                drop(draft);
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                let config = current.lock();
                let config = config.as_ref().unwrap();
                assert_eq!(config.scrollback_lines, 12_000);
                assert_eq!(config.font_size, 25.0);
            });
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_reads_empty_hard_link_after_read_only_close() {
        with_watched_config_events("empty-hard-link", |path, current, changes, delivery| {
            std::fs::write(path, "opacity = 0.7").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().opacity, 0.7);

            let staged = path.parent().unwrap().with_file_name("empty-config");
            std::fs::File::create_new(&staged).unwrap();
            let probe = {
                let _delivery = delivery.lock();
                std::fs::remove_file(path).unwrap();
                std::fs::hard_link(&staged, path).unwrap();
                std::fs::remove_file(staged).unwrap();
                std::fs::File::open(path).unwrap()
            };
            assert_eq!(
                changes.recv_timeout(Duration::from_millis(350)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            drop(probe);
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                current.lock().as_ref().unwrap().opacity,
                Config::default().opacity
            );
        });
    }

    #[cfg(target_os = "linux")]
    struct SyntheticEvents<'a> {
        config_path: &'a Path,
        sender: Arc<mpsc::Sender<WatchMessage>>,
    }

    #[cfg(target_os = "linux")]
    impl SyntheticEvents<'_> {
        fn report(
            &self,
            kind: EventKind,
            path: &Path,
        ) {
            self.event(Event::new(kind).add_path(path.to_owned()));
        }

        fn event(
            &self,
            event: Event,
        ) {
            self.sender
                .send(WatchMessage::event(Ok(event), self.config_path))
                .unwrap();
        }

        fn flush(&self) {
            self.sender
                .send(WatchMessage::Flush(
                    Instant::now() + Duration::from_secs(30),
                ))
                .unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    struct SyntheticWatcher<'a> {
        watcher: RecommendedWatcher,
        events: WatchEvents,
        input: SyntheticEvents<'a>,
    }

    #[cfg(target_os = "linux")]
    impl<'a> SyntheticWatcher<'a> {
        fn new(config_path: &'a Path) -> Self {
            let watcher = watch_config_dir(config_path, |_| {}).unwrap();
            let (sender, events) = watch_event_channel();
            let input = SyntheticEvents {
                config_path,
                sender,
            };
            Self {
                watcher,
                events,
                input,
            }
        }

        fn start<'scope>(
            self,
            scope: &'scope std::thread::Scope<'scope, '_>,
            current: &'scope Mutex<Option<Config>>,
        ) -> (SyntheticEvents<'a>, mpsc::Receiver<ConfigChange>)
        where
            'a: 'scope,
        {
            self.start_with_script_resolver(scope, current, ScriptWatchPaths::resolve)
        }

        fn start_with_script_resolver<'scope>(
            self,
            scope: &'scope std::thread::Scope<'scope, '_>,
            current: &'scope Mutex<Option<Config>>,
            resolve: impl Fn(&Path) -> ScriptWatchPaths + Clone + Send + 'static,
        ) -> (SyntheticEvents<'a>, mpsc::Receiver<ConfigChange>)
        where
            'a: 'scope,
        {
            let Self {
                watcher,
                events,
                input,
            } = self;
            let config_path = input.config_path;
            let (changed, changes) = mpsc::channel();
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    config_path,
                    current,
                    WatchPaths::default(),
                    false,
                    resolve,
                    |change| {
                        let _ = changed.send(change);
                    },
                );
            });
            (input, changes)
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn script_edits_and_deletions_notify_while_watch_path_resolution_is_stalled() {
        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::RemoveKind;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let script = base.path().join("scripts").join("script.lua");
        let current = Mutex::new(Some(Config::default()));
        std::thread::scope(|scope| {
            let (release, wait) = mpsc::channel::<()>();
            let wait = Arc::new(Mutex::new(wait));
            let (started, start) = mpsc::channel();
            let (input, changes) = SyntheticWatcher::new(&path).start_with_script_resolver(
                scope,
                &current,
                move |_| {
                    let _ = started.send(());
                    let _ = wait.lock().recv();
                    ScriptWatchPaths::default()
                },
            );
            start.recv_timeout(Duration::from_secs(5)).unwrap();

            for kind in [
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                EventKind::Remove(RemoveKind::File),
            ] {
                input.report(kind, &script);
                input.flush();
                assert_eq!(
                    changes.recv_timeout(Duration::from_secs(5)).unwrap(),
                    ConfigChange::default()
                );
            }
            drop(release);
        });
    }

    #[test]
    fn script_edits_and_deletions_settle_independently_of_continuous_saves() {
        use notify::event::ModifyKind;
        use notify::event::RemoveKind;
        use notify::event::RenameMode;

        let base = Path::new("config");
        let config = base.join("config.toml");
        let scripts = base.join("scripts");
        let saved = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        let paths = WatchPaths::default();
        for kind in [saved, EventKind::Remove(RemoveKind::File)] {
            let mut events = ScriptEvents::default();
            let deadline = Instant::now() + WATCH_DEBOUNCE;
            for (kind, name, at) in [
                (kind, "quiet.lua", deadline),
                (saved, "busy.lua", deadline + WATCH_DEBOUNCE / 2),
                (saved, "busy.lua", deadline + WATCH_DEBOUNCE),
            ] {
                let event = Event::new(kind).add_path(scripts.join(name));
                let impact = classify_watch_event(&event, &paths, &config, base, &scripts);
                events.record(&event, &impact, at);
            }

            assert_eq!(events.deadline(), Some(deadline));
            assert!(events.flush(deadline));
            assert!(!events.flush(deadline));
            assert_eq!(events.deadline(), Some(deadline + WATCH_DEBOUNCE));
            assert!(events.flush(deadline + WATCH_DEBOUNCE));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hard_link_publication_settles_despite_continuous_creations() {
        use notify::event::CreateKind;

        let base = tempfile::tempdir().unwrap();
        let base = base.path();
        let config = base.join("config.toml");
        let scripts = base.join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        let source = base.join("source");
        let published = scripts.join("ready.lua");
        std::fs::write(&source, "return 'ready'").unwrap();
        std::fs::hard_link(&source, &published).unwrap();
        let mut events = ScriptEvents::default();
        let paths = WatchPaths::default();
        let deadline = Instant::now() + WATCH_DEBOUNCE;
        for (path, at) in [
            (published, deadline),
            (scripts.join("busy.lua"), deadline + WATCH_DEBOUNCE / 2),
            (scripts.join("busy.lua"), deadline + WATCH_DEBOUNCE),
        ] {
            let event = Event::new(EventKind::Create(CreateKind::File)).add_path(path);
            let impact = classify_watch_event(&event, &paths, &config, base, &scripts);
            events.record(&event, &impact, at);
        }

        assert_eq!(events.deadline(), Some(deadline));
        let (_sender, channel) = watch_event_channel();
        events.start_creation_checks(deadline, &channel, confirm_creation);
        let WatchMessage::ScriptCreationChecked(path, result) = channel
            .receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
        else {
            panic!("expected script creation result");
        };
        assert!(events.finish_creation_check(path, result));
        assert_eq!(events.deadline(), Some(deadline + WATCH_DEBOUNCE));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stalled_script_creation_check_leaves_other_checks_and_saves_ready() {
        use notify::event::CreateKind;
        use notify::event::RemoveKind;

        let base = Path::new("config");
        let config = base.join("config.toml");
        let scripts = base.join("scripts");
        let blocked = scripts.join("blocked.lua");
        let ready = scripts.join("ready.lua");
        let paths = WatchPaths::default();
        let mut events = ScriptEvents::default();
        let deadline = Instant::now() + WATCH_DEBOUNCE;
        let record = |events: &mut ScriptEvents, path: &Path, kind| {
            let event = Event::new(kind).add_path(path.to_owned());
            let impact = classify_watch_event(&event, &paths, &config, base, &scripts);
            events.record(&event, &impact, deadline);
        };
        for path in [&blocked, &ready] {
            record(&mut events, path, EventKind::Create(CreateKind::File));
        }
        let (_sender, channel) = watch_event_channel();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let blocked_path = blocked.clone();
        events.start_creation_checks(deadline, &channel, move |path| {
            if path == blocked_path {
                let _ = wait.lock().recv();
            }
            Ok(())
        });

        let next_result = || {
            let WatchMessage::ScriptCreationChecked(path, result) = channel
                .receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
            else {
                panic!("expected script creation result");
            };
            (path, result)
        };
        let (path, result) = next_result();
        assert_eq!(path, ready);
        assert!(events.finish_creation_check(path, result));
        record(&mut events, &blocked, EventKind::Remove(RemoveKind::File));
        assert!(events.flush(deadline));
        record(&mut events, &blocked, EventKind::Create(CreateKind::File));
        assert!(events.deadline().is_none());

        drop(release);
        let (path, result) = next_result();
        assert_eq!(path, blocked);
        assert!(!events.finish_creation_check(path, result));
        assert_eq!(events.deadline(), Some(deadline));
        events.start_creation_checks(deadline, &channel, |_| Ok(()));
        let (path, result) = next_result();
        assert_eq!(path, blocked);
        assert!(events.finish_creation_check(path, result));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn config_publishes_before_continuous_script_changes_settle() {
        use notify::event::AccessKind;
        use notify::event::AccessMode;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let script = base.path().join("scripts").join("command.lua");
        let current = Mutex::new(Some(Config::default()));
        let watcher = SyntheticWatcher::new(&path);
        let saved = EventKind::Access(AccessKind::Close(AccessMode::Write));
        std::fs::write(
            &path,
            "opacity = 0.5\n[command_editor]\nmax_persistent_history_per_dir = 1",
        )
        .unwrap();
        watcher.input.report(saved, &path);
        watcher.input.report(saved, &script);

        std::thread::scope(|scope| {
            let (input, changes) = watcher.start(scope, &current);
            let wait_until = Instant::now() + Duration::from_secs(2);
            let config_change = loop {
                input.report(saved, &script);
                match changes.recv_timeout(WATCH_DEBOUNCE / 10) {
                    Ok(change) => break change,
                    Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < wait_until => {}
                    Err(error) => panic!("config did not publish during script changes: {error}"),
                }
            };
            assert_eq!(config_change.persistent_history_trim, Some(1));
            assert_eq!(current.lock().as_ref().unwrap().opacity, 0.5);
            assert_eq!(
                changes.recv_timeout(Duration::from_secs(5)).unwrap(),
                ConfigChange::default()
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn coalesced_opens_cannot_reduce_retention_before_a_confirmed_save() {
        use std::io::Write;

        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::CreateKind;
        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        use crate::CommandEditorConfig;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let current = Mutex::new(Some(Config {
            opacity: 0.7,
            font_size: 31.0,
            scrollback_lines: 50_000,
            command_editor: CommandEditorConfig {
                max_history: 1_000,
                max_persistent_history_per_dir: 2_000,
                ..Default::default()
            },
            ..Config::default()
        }));
        std::thread::scope(|scope| {
            // Feed the events Linux can deliver when two opens collapse into
            // one. A real writer remains open until the confirmed-save step.
            let (input, changes) = SyntheticWatcher::new(&path).start(scope, &current);
            let report = |kind| input.report(kind, &path);
            let mut draft = std::fs::File::create_new(&path).unwrap();
            std::fs::File::open(&path).unwrap();
            report(EventKind::Create(CreateKind::File));
            report(EventKind::Access(AccessKind::Open(AccessMode::Any)));
            report(EventKind::Access(AccessKind::Close(AccessMode::Read)));
            assert_eq!(
                changes
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .persistent_history_trim,
                None,
            );
            {
                let config = current.lock();
                let config = config.as_ref().unwrap();
                assert_eq!(config.opacity, Config::default().opacity);
                assert_eq!(config.scrollback_lines, 50_000);
                assert_eq!(config.font_size, 31.0);
                assert_eq!(config.command_editor.max_history, 1_000);
                assert_eq!(config.command_editor.max_persistent_history_per_dir, 2_000);
            }

            write!(
                draft,
                "scrollback_lines = 15000\nfont_size = 26\n[command_editor]\nmax_history = \
                 80\nmax_persistent_history_per_dir = 90\n"
            )
            .unwrap();
            drop(draft);
            report(EventKind::Access(AccessKind::Close(AccessMode::Write)));
            assert_eq!(
                changes
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .persistent_history_trim,
                Some(90),
            );
            {
                let config = current.lock();
                let config = config.as_ref().unwrap();
                assert_eq!(config.scrollback_lines, 15_000);
                assert_eq!(config.font_size, 26.0);
                assert_eq!(config.command_editor.max_history, 80);
                assert_eq!(config.command_editor.max_persistent_history_per_dir, 90);
            }

            let staged = base.path().join("staged.toml");
            std::fs::write(&staged, "scrollback_lines = 12000").unwrap();
            std::fs::rename(staged, &path).unwrap();
            report(EventKind::Modify(ModifyKind::Name(RenameMode::To)));
            assert_eq!(
                changes
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .persistent_history_trim,
                None,
            );
            assert_eq!(current.lock().as_ref().unwrap().scrollback_lines, 12_000);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn queued_save_does_not_confirm_a_later_in_place_write() {
        use std::io::Write as _;

        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::CreateKind;
        use notify::event::DataChange;
        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        for save in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        ] {
            for writer_open in [false, true] {
                let base = tempfile::tempdir().unwrap();
                let path = base.path().join("config.toml");
                let watcher = SyntheticWatcher::new(&path);
                std::fs::write(
                    &path,
                    "scrollback_lines = 50000\nfont_size = 31\n[command_editor]\nmax_history = \
                     1000\nmax_persistent_history_per_dir = 2000",
                )
                .unwrap();
                let current = Mutex::new(Some(load_from(&path).unwrap().resolve(None)));
                std::thread::scope(|scope| {
                    if !writer_open {
                        watcher.input.report(save, &path);
                    }
                    let mut draft = std::fs::File::create(&path).unwrap();
                    write!(
                        draft,
                        "scrollback_lines = 1000\nfont_size = 25\n[command_editor]\nmax_history = \
                         10\nmax_persistent_history_per_dir = 20"
                    )
                    .unwrap();
                    let draft = if writer_open {
                        watcher.input.report(save, &path);
                        Some(draft)
                    } else {
                        if matches!(save, EventKind::Modify(ModifyKind::Name(_))) {
                            // A write to the watched name cancels a rename.
                            // Without this event, the changes could come from a
                            // completed write through an unwatched alias.
                            watcher.input.report(
                                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                                &path,
                            );
                        }
                        drop(draft);
                        None
                    };
                    watcher.input.report(
                        EventKind::Create(CreateKind::Folder),
                        &base.path().join("scripts"),
                    );
                    watcher.input.flush();
                    let (input, changes) = watcher.start(scope, &current);
                    changes.recv_timeout(Duration::from_secs(5)).unwrap();
                    {
                        let config = current.lock();
                        let config = config.as_ref().unwrap();
                        assert_eq!(config.scrollback_lines, 50_000);
                        assert_eq!(config.font_size, 31.0);
                        assert_eq!(config.command_editor.max_history, 1_000);
                        assert_eq!(config.command_editor.max_persistent_history_per_dir, 2_000);
                    }
                    drop(draft);
                    if !writer_open {
                        input.report(
                            EventKind::Access(AccessKind::Close(AccessMode::Write)),
                            &path,
                        );
                    }
                    changes.recv_timeout(Duration::from_secs(5)).unwrap();
                    let config = current.lock();
                    let config = config.as_ref().unwrap();
                    assert_eq!(config.reload, ConfigReload::Confirmed);
                    assert_eq!(config.scrollback_lines, 1_000);
                    assert_eq!(config.font_size, 25.0);
                    assert_eq!(config.command_editor.max_history, 10);
                    assert_eq!(config.command_editor.max_persistent_history_per_dir, 20);
                });
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chmod_after_queued_save_retries_without_confirming_changed_metadata() {
        use std::os::unix::fs::PermissionsExt as _;

        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::CreateKind;
        use notify::event::MetadataKind;
        use notify::event::ModifyKind;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let watcher = SyntheticWatcher::new(&path);
        let current = Mutex::new(Some(Config {
            opacity: 0.7,
            scrollback_lines: 50_000,
            command_editor: crate::CommandEditorConfig {
                max_persistent_history_per_dir: 2_000,
                ..Default::default()
            },
            ..Config::default()
        }));
        std::thread::scope(|scope| {
            let save = EventKind::Access(AccessKind::Close(AccessMode::Write));
            std::fs::write(
                &path,
                "opacity = 0.5\nscrollback_lines = \
                 1000\n[command_editor]\nmax_persistent_history_per_dir = 20",
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            watcher.input.report(save, &path);
            let writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            watcher.input.report(
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                &path,
            );
            watcher.input.report(
                EventKind::Create(CreateKind::Folder),
                &base.path().join("scripts"),
            );
            watcher.input.flush();
            let (input, changes) = watcher.start(scope, &current);
            assert_eq!(
                changes
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .persistent_history_trim,
                None
            );
            assert_eq!(current.lock().as_ref().unwrap().opacity, 0.7);
            drop(writer);
            assert_eq!(
                changes
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .persistent_history_trim,
                None
            );
            {
                let config = current.lock();
                let config = config.as_ref().unwrap();
                assert_eq!(config.reload, ConfigReload::Unconfirmed);
                assert_eq!(config.opacity, 0.5);
                assert_eq!(config.scrollback_lines, 50_000);
                assert_eq!(config.command_editor.max_persistent_history_per_dir, 2_000);
            }

            input.report(save, &path);
            assert_eq!(
                changes
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .persistent_history_trim,
                Some(20)
            );
            let config = current.lock();
            let config = config.as_ref().unwrap();
            assert_eq!(config.reload, ConfigReload::Confirmed);
            assert_eq!(config.scrollback_lines, 1_000);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rescan_invalidates_queued_save_confirmation() {
        use std::io::Write;

        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::Flag;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let current = Mutex::new(Some(Config {
            scrollback_lines: 50_000,
            ..Config::default()
        }));
        let watcher = SyntheticWatcher::new(&path);
        std::thread::scope(|scope| {
            let save = EventKind::Access(AccessKind::Close(AccessMode::Write));

            // Queue events before starting the consumer. The write that
            // truncated the saved file is among the events lost before rescan.
            std::fs::write(&path, "scrollback_lines = 50000").unwrap();
            watcher.input.report(save, &path);
            let mut draft = std::fs::File::create(&path).unwrap();
            writeln!(draft, "scrollback_lines = 1000\nbackground_opacity = 0.7").unwrap();
            watcher
                .input
                .event(Event::new(EventKind::Other).set_flag(Flag::Rescan));

            let (input, changes) = watcher.start(scope, &current);
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            {
                let config = current.lock();
                let config = config.as_ref().unwrap();
                assert_eq!(config.background_opacity, 0.7);
                assert_eq!(config.scrollback_lines, 50_000);
            }

            drop(draft);
            input.report(save, &path);
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().scrollback_lines, 1_000);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_recovers_after_config_is_replaced_with_a_fifo() {
        with_watched_config("fifo-replacement", |path, current, changes| {
            std::fs::write(path, "font_size = 31").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            let fifo = path.with_file_name("staged-fifo");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            std::fs::rename(fifo, path).unwrap();
            assert_eq!(
                changes.recv_timeout(Duration::from_millis(350)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            assert_eq!(current.lock().as_ref().unwrap().font_size, 31.0);

            let replacement = path.with_file_name("staged-config");
            std::fs::write(&replacement, "font_size = 32").unwrap();
            std::fs::rename(replacement, path).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().font_size, 32.0);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_config_inode_watch_waits_for_alias_writers_and_follows_replacements() {
        use std::fs;
        use std::io::Write as _;

        let external = tempfile::tempdir().unwrap();
        let alias = external.path().join("alias");
        with_watched_config_setup(
            "config-inode",
            |path| {
                fs::create_dir(path.parent().unwrap()).unwrap();
                fs::write(path, "font_size = 23").unwrap();
            },
            |path, current, changes, _| {
                // A hard link may appear after the config was first loaded.
                fs::hard_link(path, &alias).unwrap();
                let mut draft = fs::File::create(&alias).unwrap();
                writeln!(draft, "font_size = 26\nopacity = 0.7").unwrap();
                assert_eq!(
                    changes.recv_timeout(Duration::from_millis(350)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                drop(fs::OpenOptions::new().write(true).open(&alias).unwrap());
                assert_eq!(
                    changes.recv_timeout(Duration::from_millis(350)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                assert_eq!(current.lock().as_ref().unwrap().font_size, 23.0);
                writeln!(draft, "background_opacity = 0.6").unwrap();
                drop(draft);
                wait_for_config(current, changes, "closed alias save", |config| {
                    config.font_size == 26.0
                        && config.opacity == 0.7
                        && config.background_opacity == 0.6
                        && config.reload == ConfigReload::Confirmed
                });

                let replacement = path.with_file_name("replacement");
                let replacement_alias = external.path().join("replacement-alias");
                fs::write(&replacement, "font_size = 28").unwrap();
                fs::hard_link(&replacement, &replacement_alias).unwrap();
                fs::rename(replacement, path).unwrap();
                wait_for_config(current, changes, "atomic replacement", |config| {
                    config.font_size == 28.0
                });

                fs::write(&alias, "font_size = 31").unwrap();
                assert_eq!(
                    changes.recv_timeout(Duration::from_millis(350)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                fs::write(replacement_alias, "font_size = 33").unwrap();
                wait_for_config(current, changes, "save to replacement inode", |config| {
                    config.font_size == 33.0 && config.reload == ConfigReload::Confirmed
                });
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn config_uses_complete_writes_and_recovers_its_directory_watch() {
        use std::io::Write;

        with_watched_config("replace-directory", |path, current, changes| {
            let mut draft = std::fs::File::create(path).unwrap();
            assert_eq!(
                changes.recv_timeout(Duration::from_millis(350)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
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
    fn replacing_the_config_ancestor_preserves_config_and_script_watches() {
        use std::fs;
        use std::io::Write;

        with_watched_config_setup(
            "config-ancestor",
            |path| {
                fs::create_dir_all(path.with_file_name("scripts")).unwrap();
                fs::write(path, "font_size = 23").unwrap();
            },
            |path, current, changes, _| {
                let ancestor = path.parent().unwrap().parent().unwrap();
                let staging = tempfile::tempdir().unwrap();
                let replacement = staging.path().join("replacement");
                let base = replacement.join("config");
                fs::create_dir_all(base.join("scripts")).unwrap();
                fs::write(base.join("scripts/test.lua"), "return true").unwrap();
                let mut draft = fs::File::create(base.join("config.toml")).unwrap();
                writeln!(draft, "font_size = 28\nopacity = 0.7").unwrap();
                fs::rename(ancestor, staging.path().join("retired")).unwrap();
                fs::rename(replacement, ancestor).unwrap();

                // The directory replacement can notify scripts before the
                // config writer is done. Keep the old config until it closes.
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                while changes.recv_timeout(Duration::from_millis(350)).is_ok() {}
                {
                    let current = current.lock();
                    let config = current.as_ref().unwrap();
                    assert_eq!(config.font_size, 23.0);
                    assert_eq!(config.opacity, Config::default().opacity);
                }
                writeln!(draft, "background_opacity = 0.6").unwrap();
                drop(draft);
                wait_for_config(
                    current,
                    changes,
                    "completed config after ancestor swap",
                    |config| {
                        config.font_size == 28.0
                            && config.opacity == 0.7
                            && config.background_opacity == 0.6
                            && config.reload == ConfigReload::Confirmed
                    },
                );

                for size in [33, 34] {
                    fs::write(path, format!("font_size = {size}")).unwrap();
                    wait_for_config(
                        current,
                        changes,
                        "subsequent confirmed config save",
                        |config| {
                            config.font_size == size as f32
                                && config.reload == ConfigReload::Confirmed
                        },
                    );
                }

                let script = path.with_file_name("scripts").join("test.lua");
                for text in ["return false", "return 42"] {
                    fs::write(&script, text).unwrap();
                    changes.recv_timeout(Duration::from_secs(5)).unwrap();
                }

                // The immediate parent watch must also follow the new inode.
                let next_config_dir = staging.path().join("next-config");
                fs::create_dir(&next_config_dir).unwrap();
                fs::write(next_config_dir.join("config.toml"), "font_size = 39").unwrap();
                let config_dir = path.parent().unwrap();
                fs::rename(config_dir, staging.path().join("retired-config")).unwrap();
                fs::rename(next_config_dir, config_dir).unwrap();
                wait_for_config(current, changes, "replacement config directory", |config| {
                    config.font_size == 39.0
                });
            },
        );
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
            let wait_for = |command| wait_for_first_catalog_command(current, changes, command);
            wait_for("initial");
            std::fs::remove_file(&entry).unwrap();
            std::os::unix::fs::symlink(&target, &entry).unwrap();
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
            let workspace = path.parent().unwrap().with_file_name("external");
            let project = workspace.join("project");
            let staged = project.with_file_name("replacement");
            let directory = project.join("config/catalogs");
            let staged_directory = staged.join("config/catalogs");
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::create_dir_all(&staged_directory).unwrap();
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
            let wait_for = |command| wait_for_catalog_command(current, changes, command);
            wait_for("old");
            std::fs::write(
                staged_directory.join("commands.json"),
                r#"{"command":"replaced"}"#,
            )
            .unwrap();
            std::fs::rename(&project, project.with_file_name("retired")).unwrap();
            std::fs::rename(&staged, &project).unwrap();
            wait_for("replaced");
            for command in ["first-save", "second-save"] {
                std::fs::write(&catalog, format!(r#"{{"command":"{command}"}}"#)).unwrap();
                wait_for(command);
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn follows_external_config_ancestor_replacement_and_subsequent_saves() {
        with_watched_config("external-config-ancestor", |path, current, changes| {
            let workspace = path.parent().unwrap().with_file_name("external");
            let project = workspace.join("project");
            let staged = project.with_file_name("replacement");
            let target = project.join("settings/local/config.toml");
            let staged_target = staged.join("settings/local/config.toml");
            for (file, size) in [(&target, 25), (&staged_target, 28)] {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, format!("font_size = {size}")).unwrap();
            }
            std::os::unix::fs::symlink(&target, path).unwrap();
            let wait_for_size = |size| {
                wait_for_config(current, changes, "confirmed external config", |config| {
                    config.font_size == size && config.reload == ConfigReload::Confirmed
                });
            };
            wait_for_size(25.0);

            std::fs::rename(&project, project.with_file_name("retired")).unwrap();
            std::fs::rename(&staged, &project).unwrap();
            wait_for_size(28.0);
            std::fs::write(&target, "font_size = 30").unwrap();
            wait_for_size(30.0);
        });
    }

    #[test]
    fn invalid_catalog_retains_its_entries_alongside_other_updates() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.json");
        let second = dir.path().join("second.json");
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
            let commands = |config: &Config| {
                config
                    .command_editor
                    .command_completions
                    .iter()
                    .map(|entry| entry.command.clone())
                    .collect::<Vec<_>>()
            };
            if commands(current.lock().as_ref().unwrap()) != ["old-a", "old-b"] {
                wait_for_config(current, changes, "catalogs [old-a, old-b]", |config| {
                    commands(config) == ["old-a", "old-b"]
                });
            }

            let mut draft = std::fs::File::create(&first).unwrap();
            draft.write_all(b"[]").unwrap();
            std::fs::write(&second, r#"{"command":"new-b"}"#).unwrap();
            wait_for_config(current, changes, "catalogs [old-a, new-b]", |config| {
                let loaded = commands(config);
                assert_eq!(loaded.first().map(String::as_str), Some("old-a"));
                loaded == ["old-a", "new-b"]
            });

            draft.write_all(b"{").unwrap();
            drop(draft);
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                commands(current.lock().as_ref().unwrap()),
                ["old-a", "new-b"]
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_waits_for_a_new_script_to_finish_writing() {
        use std::io::Write as _;

        with_watched_config_setup(
            "script-split-save",
            |path| std::fs::create_dir_all(path.with_file_name("scripts")).unwrap(),
            |path, _, changes, _| {
                let script = path.with_file_name("scripts").join("example.lua");
                let mut draft = std::fs::File::create(&script).unwrap();
                writeln!(draft, "local value = 'first'").unwrap();
                assert_eq!(
                    changes.recv_timeout(Duration::from_millis(350)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                writeln!(draft, "return value").unwrap();
                drop(draft);
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_notifies_about_a_script_published_by_hard_link() {
        with_watched_config_setup(
            "hard-linked-script",
            |path| std::fs::create_dir_all(path.with_file_name("scripts")).unwrap(),
            |path, _, changes, delivery| {
                let staged = path.parent().unwrap().with_file_name("staged");
                std::fs::create_dir(&staged).unwrap();
                let source = staged.join("draft.lua");
                std::fs::write(&source, "return 'published'").unwrap();
                {
                    let _delivery = delivery.lock();
                    let script = path.with_file_name("scripts").join("example.lua");
                    std::fs::hard_link(&source, &script).unwrap();
                    // A scan must still happen if the published name is already
                    // the only link.
                    std::fs::remove_file(source).unwrap();
                }

                changes.recv_timeout(Duration::from_secs(5)).unwrap();
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_notifies_about_completed_script_links_independently() {
        use std::io::Write as _;

        with_watched_config_setup(
            "hard-linked-script-writer",
            |path| std::fs::create_dir_all(path.with_file_name("scripts")).unwrap(),
            |path, _, changes, delivery| {
                let staged = path.parent().unwrap().with_file_name("staged");
                std::fs::create_dir(&staged).unwrap();
                let source = staged.join("draft.lua");
                let mut draft = std::fs::File::create(&source).unwrap();
                writeln!(draft, "local value = 'first'").unwrap();
                {
                    let _delivery = delivery.lock();
                    let script = path.with_file_name("scripts").join("example.lua");
                    std::fs::hard_link(&source, &script).unwrap();
                    std::fs::remove_file(source).unwrap();
                }
                assert_eq!(
                    changes.recv_timeout(Duration::from_millis(350)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                let ready = staged.join("ready.lua");
                std::fs::write(&ready, "return 'ready'").unwrap();
                std::fs::hard_link(ready, path.with_file_name("scripts").join("ready.lua"))
                    .unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();

                writeln!(draft, "return value").unwrap();
                drop(draft);
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reloads_external_script_targets_after_each_atomic_save() {
        let external_dir = |path: &Path| path.parent().unwrap().with_file_name("external");
        with_watched_config_setup(
            "external-script",
            |path| {
                let scripts = path.with_file_name("scripts");
                let external = external_dir(path);
                std::fs::create_dir_all(&scripts).unwrap();
                std::fs::create_dir(&external).unwrap();
                let target = external.join("example.lua");
                std::fs::write(&target, "return 'initial'").unwrap();
                std::os::unix::fs::symlink(&target, scripts.join("example.lua")).unwrap();
            },
            |path, _, changes, _| {
                // Watch installation requests discovery to catch up on any
                // external changes it did not have a watch for at startup.
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                let external = external_dir(path);
                let target = external.join("example.lua");
                for text in ["return 'first'", "return 'second'"] {
                    let replacement = external.join("replacement");
                    std::fs::write(&replacement, text).unwrap();
                    std::fs::rename(&replacement, &target).unwrap();
                    changes.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reloads_external_scripts_when_a_directory_containing_a_link_is_replaced() {
        with_watched_config_setup(
            "external-script-directory",
            |path| {
                let scripts = path.with_file_name("scripts");
                let root = path.parent().unwrap().parent().unwrap();
                std::fs::create_dir_all(&scripts).unwrap();
                for (routing, source) in [("routing", "old"), ("next", "new")] {
                    std::fs::create_dir(root.join(routing)).unwrap();
                    std::fs::create_dir(root.join(source)).unwrap();
                    std::fs::write(root.join(source).join("example.lua"), "return true").unwrap();
                    std::os::unix::fs::symlink(
                        root.join(source),
                        root.join(routing).join("current"),
                    )
                    .unwrap();
                }
                std::os::unix::fs::symlink(
                    root.join("routing/current/example.lua"),
                    scripts.join("example.lua"),
                )
                .unwrap();
            },
            |path, _, changes, _| {
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                let root = path.parent().unwrap().parent().unwrap();
                let routing = root.join("routing");
                std::fs::rename(&routing, root.join("retired")).unwrap();
                std::fs::rename(root.join("next"), routing).unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();

                // Let any notifications from the replacement settle before
                // checking that the new external target is watched.
                while changes.recv_timeout(Duration::from_millis(350)).is_ok() {}
                std::fs::write(root.join("new/example.lua"), "return false").unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn follows_external_scripts_ancestor_replacement_and_subsequent_saves() {
        let workspace = |path: &Path| path.parent().unwrap().with_file_name("external");
        with_watched_config_setup(
            "external-scripts-ancestor",
            |path| {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let workspace = workspace(path);
                for (project, script) in [("project", "return true"), ("staged", "return false")] {
                    let dir = workspace.join(project).join("settings/local/scripts");
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("example.lua"), script).unwrap();
                }
                std::os::unix::fs::symlink(
                    workspace.join("project/settings/local/scripts"),
                    path.with_file_name("scripts"),
                )
                .unwrap();
            },
            |path, _, changes, _| {
                // The initial notification follows installation of the external
                // watches.
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
                let workspace = workspace(path);
                let project = workspace.join("project");
                std::fs::rename(&project, workspace.join("retired")).unwrap();
                std::fs::rename(workspace.join("staged"), &project).unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();

                while changes.recv_timeout(Duration::from_millis(350)).is_ok() {}
                let script = project.join("settings/local/scripts/example.lua");
                std::fs::write(script, "return 42").unwrap();
                changes.recv_timeout(Duration::from_secs(5)).unwrap();
            },
        );
    }

    fn with_watched_config(
        name: &str,
        exercise: impl FnOnce(&Path, &Mutex<Option<Config>>, &mpsc::Receiver<()>),
    ) {
        with_watched_config_events(name, |path, current, changes, _| {
            exercise(path, current, changes);
        });
    }

    fn with_watched_config_events(
        name: &str,
        exercise: impl FnOnce(&Path, &Mutex<Option<Config>>, &mpsc::Receiver<()>, &Mutex<()>),
    ) {
        with_watched_config_setup(name, |_| {}, exercise);
    }

    fn with_watched_config_setup(
        name: &str,
        setup: impl FnOnce(&Path),
        exercise: impl FnOnce(&Path, &Mutex<Option<Config>>, &mpsc::Receiver<()>, &Mutex<()>),
    ) {
        let root = tempfile::Builder::new()
            .prefix(&format!("term41-{name}-"))
            .tempdir()
            .unwrap();
        let base = root.path().join("config");
        let path = base.join("config.toml");
        setup(&path);
        let current = Mutex::new(None);
        let delivery = std::sync::Arc::new(Mutex::new(()));
        std::thread::scope(|scope| {
            let (sender, events) = watch_event_channel();
            let weak = std::sync::Arc::downgrade(&sender);
            let event_delivery = delivery.clone();
            let mut watcher = watch_config_dir(&path, move |message| {
                let _delivery = event_delivery.lock();
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
                }
            })
            .unwrap();
            let mut paths = WatchPaths::default();
            paths.refresh(&mut watcher, &path, None);
            *current.lock() = Some(load_startup_config(&path).0);
            let (changed, changes) = mpsc::channel();
            let watched_path = &path;
            let shared_config = &current;
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    watched_path,
                    shared_config,
                    paths,
                    false,
                    ScriptWatchPaths::resolve,
                    |_| {
                        let _ = changed.send(());
                    },
                );
            });
            exercise(&path, &current, &changes, &delivery);
        });
    }

    #[track_caller]
    fn wait_for_config(
        current: &Mutex<Option<Config>>,
        changes: &mpsc::Receiver<()>,
        expected: &str,
        matches: impl Fn(&Config) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for {expected}");
            };
            if let Err(error) = changes.recv_timeout(remaining) {
                panic!("waiting for {expected}: {error}");
            }
            if matches(current.lock().as_ref().unwrap()) {
                return;
            }
        }
    }

    #[cfg(unix)]
    #[track_caller]
    fn wait_for_catalog_command(
        current: &Mutex<Option<Config>>,
        changes: &mpsc::Receiver<()>,
        command: &str,
    ) {
        wait_for_config(
            current,
            changes,
            &format!("catalog command {command:?}"),
            |config| {
                config
                    .command_editor
                    .command_completions
                    .iter()
                    .any(|entry| entry.command == command)
            },
        );
    }

    #[track_caller]
    fn wait_for_first_catalog_command(
        current: &Mutex<Option<Config>>,
        changes: &mpsc::Receiver<()>,
        command: &str,
    ) {
        wait_for_config(
            current,
            changes,
            &format!("first catalog command {command:?}"),
            |config| {
                config
                    .command_editor
                    .command_completions
                    .first()
                    .is_some_and(|entry| entry.command == command)
            },
        );
    }

    #[test]
    fn reloading_an_invalid_replacement_does_not_enable_default_shortcuts() {
        use winit::keyboard::Key;
        use winit::keyboard::ModifiersState;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let current = Mutex::new(Some(load_startup_config(&path).0));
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
        let mut confirmed_history_limit =
            crate::CommandEditorConfig::default().max_persistent_history_per_dir;
        assert_eq!(
            publish_config(
                &current,
                &mut confirmed_history_limit,
                &path,
                &mut CompletionCatalogs::default(),
                load_from(&path),
                ReloadStatus::Confidence(ConfigReload::Confirmed),
            ),
            Some(ConfigChange::default())
        );
        assert_eq!(binding(), None);
    }

    #[cfg(unix)]
    #[test]
    fn reloads_config_after_an_intermediate_symlink_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("config");
        let external = root.path().join("external");
        let routing = root.path().join("routing");
        let path = base.join("config.toml");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir(&routing).unwrap();
        for (version, size) in [("old", 12), ("new", 22), ("latest", 32)] {
            let dir = external.join(version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("config.toml"), format!("font_size = {size}")).unwrap();
        }
        std::os::unix::fs::symlink(external.join("old"), routing.join("current")).unwrap();
        std::os::unix::fs::symlink(routing.join("current/config.toml"), &path).unwrap();
        let current = Mutex::new(Some(load_startup_config(&path).0));
        assert_eq!(current.lock().as_ref().unwrap().font_size, 12.0);
        std::thread::scope(|scope| {
            let (sender, events) = watch_event_channel();
            let weak = std::sync::Arc::downgrade(&sender);
            let mut watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
                }
            })
            .unwrap();
            let mut paths = WatchPaths::default();
            refresh_watches(&mut paths, &mut watcher, &path, &current);
            let (changed, changes) = mpsc::channel();
            scope.spawn(|| {
                watch_config_events(
                    watcher,
                    events,
                    &path,
                    &current,
                    paths,
                    false,
                    ScriptWatchPaths::resolve,
                    move |_| {
                        let _ = changed.send(());
                    },
                )
            });
            let replacement = routing.join("replacement");
            std::os::unix::fs::symlink(external.join("new"), &replacement).unwrap();
            std::fs::rename(replacement, routing.join("current")).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().font_size, 22.0);

            std::fs::write(external.join("new/config.toml"), "opacity = 0.7").unwrap();
            wait_for_config(
                &current,
                &changes,
                "opacity 0.7 after editing the new target",
                |config| config.opacity == 0.7,
            );

            let next = root.path().join("next");
            std::fs::create_dir(&next).unwrap();
            std::os::unix::fs::symlink(external.join("latest"), next.join("current")).unwrap();
            std::fs::rename(&routing, root.path().join("retired")).unwrap();
            std::fs::rename(next, &routing).unwrap();
            wait_for_config(
                &current,
                &changes,
                "config through replaced directory",
                |config| config.font_size == 32.0,
            );
            std::fs::write(external.join("latest/config.toml"), "opacity = 0.8").unwrap();
            wait_for_config(
                &current,
                &changes,
                "save at new external config",
                |config| config.opacity == 0.8,
            );
        });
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
    #[test]
    fn reloads_when_an_external_config_target_is_replaced_by_a_dangling_link() {
        use std::fs;
        use std::os::unix::fs::symlink;

        with_watched_config("external-target-replaced", |path, current, changes| {
            let root = path.parent().unwrap().parent().unwrap();
            let old_dir = root.join("old");
            let new_dir = root.join("new");
            fs::create_dir(&old_dir).unwrap();
            fs::create_dir(&new_dir).unwrap();
            let old_target = old_dir.join("config.toml");
            let new_target = new_dir.join("config.toml");
            fs::write(&old_target, "opacity = 0.7").unwrap();
            symlink(&old_target, path).unwrap();
            wait_for_config(current, changes, "the original external config", |config| {
                config.opacity == 0.7
            });

            let replacement = old_dir.join("link");
            symlink(&new_target, &replacement).unwrap();
            fs::rename(replacement, old_target).unwrap();
            assert_eq!(
                changes.recv_timeout(Duration::from_millis(350)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );

            fs::write(new_target, "opacity = 0.5").unwrap();
            wait_for_config(current, changes, "the new external config", |config| {
                config.opacity == 0.5
            });
        });
    }

    #[cfg(unix)]
    fn check_dangling_config_link(replace: bool) {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("config");
        let external = root.path().join("external");
        let path = base.join("config.toml");
        let target = external.join("missing/config.toml");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir(&external).unwrap();
        if replace {
            std::fs::write(&path, "font_size = 19").unwrap();
        } else {
            std::os::unix::fs::symlink(&target, &path).unwrap();
        }
        let current = Mutex::new(Some(load_startup_config(&path).0));
        std::thread::scope(|scope| {
            let (keep_events_open, events) = watch_event_channel();
            let event_sender = std::sync::Arc::downgrade(&keep_events_open);
            let mut watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = event_sender.upgrade() {
                    let _ = sender.send(message);
                }
            })
            .unwrap();
            let mut paths = WatchPaths::default();
            refresh_watches(&mut paths, &mut watcher, &path, &current);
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
                    false,
                    ScriptWatchPaths::resolve,
                    move |_| {
                        let _ = changed.send(());
                    },
                );
            });
            if replace {
                let replacement = base.join("replacement");
                std::os::unix::fs::symlink(&target, &replacement).unwrap();
                std::fs::rename(replacement, &path).unwrap();
                assert!(changes.recv_timeout(Duration::from_millis(350)).is_err());
                assert_eq!(current.lock().as_ref().unwrap().font_size, 19.0);
            }
            std::fs::create_dir(target.parent().unwrap()).unwrap();
            std::fs::write(&target, "background_opacity = 0.7").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().background_opacity, 0.7);

            // The initial load may only have seen the directory appear.
            // Once watched, a complete save can also change the live grid.
            std::fs::write(&target, "font_size = 33").unwrap();
            if current.lock().as_ref().unwrap().font_size != 33.0 {
                wait_for_config(
                    &current,
                    &changes,
                    "font size 33 after editing the target",
                    |config| config.font_size == 33.0,
                );
            }
        });
    }

    #[test]
    fn reloads_config_created_after_startup_without_a_config_directory() {
        use std::thread;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("term41");
        assert!(!dir.exists());
        let path = dir.join("config.toml");
        let current = Mutex::new(Some(Config::default()));

        thread::scope(|scope| {
            // The scoped thread must see the channel close even if an assertion
            // panics.
            let (sender, events) = watch_event_channel();
            let event_sender = std::sync::Arc::downgrade(&sender);
            let watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = event_sender.upgrade() {
                    let _ = sender.send(message);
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
                    false,
                    ScriptWatchPaths::resolve,
                    |_| {
                        let _ = changed.send(());
                    },
                );
            });

            assert!(!path.exists());
            std::fs::write(&path, "font_size = 37").unwrap();

            wait_for_config(
                &current,
                &changes,
                "font size 37 from the new config",
                |config| config.font_size == 37.0,
            );
        });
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
        with_watched_config_setup(
            "completion-link",
            |path| {
                let base = path.parent().unwrap();
                let external = base.with_file_name("external");
                std::fs::create_dir_all(base).unwrap();
                for command in ["alpha", "beta", "gamma"] {
                    let dir = external.join(command);
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(
                        dir.join("commands.json"),
                        format!(r#"{{"command":"{command}"}}"#),
                    )
                    .unwrap();
                }
                let routing = external.join("routing");
                std::fs::create_dir(&routing).unwrap();
                let link = routing.join("current");
                std::os::unix::fs::symlink("../alpha", &link).unwrap();
                let catalog = base.join("catalog.json");
                std::os::unix::fs::symlink(link.join("commands.json"), &catalog).unwrap();
                std::fs::write(
                    path,
                    format!(
                        "[command_editor]\ncompletion_files = ['{}']\n",
                        catalog.display()
                    ),
                )
                .unwrap();
            },
            |path, current, changes, _| {
                let external = path.parent().unwrap().with_file_name("external");
                let routing = external.join("routing");
                wait_for_catalog_command(current, changes, "alpha");
                let replacement = routing.join("next");
                std::os::unix::fs::symlink("../beta", &replacement).unwrap();
                std::fs::rename(replacement, routing.join("current")).unwrap();
                wait_for_catalog_command(current, changes, "beta");

                let next = external.join("next");
                std::fs::create_dir(&next).unwrap();
                std::os::unix::fs::symlink("../gamma", next.join("current")).unwrap();
                std::fs::rename(&routing, external.join("retired")).unwrap();
                std::fs::rename(next, routing).unwrap();
                wait_for_catalog_command(current, changes, "gamma");
                std::fs::write(
                    external.join("gamma/commands.json"),
                    r#"{"command":"delta"}"#,
                )
                .unwrap();
                wait_for_catalog_command(current, changes, "delta");
            },
        );
    }

    fn check_completion_file_creation(dangling_symlink: bool) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("config");
        let path = dir.join("config.toml");
        let parent = root.path().join("external");
        let completion = parent.join("missing").join("commands.json");
        std::fs::create_dir_all(&parent).unwrap();
        let current = Mutex::new(None);
        std::thread::scope(|scope| {
            let (sender, events) = watch_event_channel();
            let weak = std::sync::Arc::downgrade(&sender);
            let mut watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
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
            *current.lock() = Some(load_startup_config(&path).0);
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
            paths.completions.insert(
                configured_path.clone(),
                completion_watch_paths(&configured_path),
            );
            refresh_watches(&mut paths, &mut watcher, &path, &current);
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
                    false,
                    ScriptWatchPaths::resolve,
                    move |_| {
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
            wait_for_first_catalog_command(&current, &changes, "example");
        });
    }

    #[test]
    fn failed_publications_keep_the_last_config_until_a_valid_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let catalog_path = dir.path().join("commands.json");
        std::fs::write(&catalog_path, r#"{"command":"example"}"#).unwrap();
        let entries = read_catalog(&catalog_path).unwrap().unwrap();
        let mut catalogs = CompletionCatalogs::default();
        catalogs.apply(catalog_path.clone(), Some(entries.clone()));
        let previous_editor = crate::CommandEditorConfig {
            completion_files: vec![catalog_path.clone()],
            command_completions: entries.clone().into(),
            max_persistent_history_per_dir: 50,
            ..Default::default()
        };
        let current = Mutex::new(Some(Config {
            font_size: 37.0,
            gutter: false,
            command_editor: previous_editor.clone(),
            ..Config::default()
        }));
        let mut confirmed_history_limit = previous_editor.max_persistent_history_per_dir;
        let mut publish = |replacement| {
            publish_config(
                &current,
                &mut confirmed_history_limit,
                &path,
                &mut catalogs,
                replacement,
                ReloadStatus::Confidence(ConfigReload::Confirmed),
            )
        };
        let assert_unchanged = || {
            let current = current.lock();
            let config = current.as_ref().unwrap();
            assert_eq!(config.font_size, 37.0);
            assert!(!config.gutter);
            assert_eq!(config.reload, ConfigReload::Unconfirmed);
            assert_eq!(config.command_editor, previous_editor);
        };

        let replacement = load_from(&path);
        assert!(matches!(
            &replacement,
            Err(ConfigLoadError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound
        ));
        assert_eq!(publish(replacement), None);
        assert_unchanged();

        std::fs::write(&path, "font_size = [").unwrap();
        let replacement = load_from(&path);
        assert!(matches!(&replacement, Err(ConfigLoadError::Parse { .. })));
        assert_eq!(publish(replacement), None);
        assert_unchanged();

        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_CONFIG_BYTES + 1)
            .unwrap();
        let replacement = load_from(&path);
        assert!(matches!(
            &replacement,
            Err(ConfigLoadError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::InvalidData
        ));
        assert_eq!(publish(replacement), None);
        assert_unchanged();

        let catalog_path = toml::Value::try_from(&catalog_path).unwrap();
        std::fs::write(
            &path,
            format!(
                "font_size = 19\ngutter = true\n[command_editor]\nmax_persistent_history_per_dir \
                 = 10\ncompletion_files = [{catalog_path}]"
            ),
        )
        .unwrap();
        assert_eq!(
            publish(load_from(&path)),
            Some(ConfigChange {
                log_level: None,
                persistent_history_trim: Some(10),
            })
        );
        let current = current.lock();
        let config = current.as_ref().unwrap();
        assert_eq!(config.font_size, 19.0);
        assert!(config.gutter);
        assert_eq!(config.reload, ConfigReload::Confirmed);
        assert_eq!(config.command_editor.max_persistent_history_per_dir, 10);
        assert_eq!(config.command_editor.command_completions.as_ref(), entries);
    }

    #[cfg(unix)]
    #[test]
    fn config_fifo_is_rejected_without_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || send.send(load_from(&path)).unwrap());
        let result = receive.recv_timeout(Duration::from_secs(5));
        assert!(matches!(
            result.unwrap(),
            Err(ConfigLoadError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::InvalidData
        ));
    }
}

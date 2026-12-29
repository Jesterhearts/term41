use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Deref;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Weak;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use arc_swap::ArcSwap;
use notify::Event;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;
use parking_lot::Mutex;

use crate::Config;
use crate::command_editor::CompletionCatalogs;
use crate::command_editor::read_catalog;
use crate::schema::ParsedConfig;

mod catalog_events;
mod catalog_loads;
mod external_watches;
#[cfg(target_os = "linux")]
mod inode_watches;
mod installation;
pub(super) mod publication;
mod script_events;
mod watch_event;
mod watch_paths;

use catalog_events::CatalogEvents;
use catalog_loads::CatalogLoads;
use catalog_loads::CatalogOutcome;
use catalog_loads::CatalogResult;
use catalog_loads::CatalogSink;
use catalog_loads::has_work;
use catalog_loads::next_direct_result;
use external_watches::DirectoryUpdateResult;
use external_watches::ExternalWatches;
#[cfg(target_os = "linux")]
use inode_watches::ConfigInodeProbe;
#[cfg(target_os = "linux")]
use inode_watches::InodeFile;
#[cfg(target_os = "linux")]
use inode_watches::InodeListener;
#[cfg(target_os = "linux")]
use inode_watches::WatchResult;
pub use installation::ConfigChange;
use installation::ConfigLoadError;
use installation::ConfigObservation;
pub use installation::ConfigReload;
use installation::install_config;
use installation::load_startup_config;
use publication::ConfigGeneration;
use publication::ConfigPublication;
use publication::ReloadStatus;
#[cfg(target_os = "linux")]
use publication::confirmed_save;
#[cfg(target_os = "linux")]
use script_events::CreationCheck;
#[cfg(target_os = "linux")]
use script_events::ScriptCreationResult;
use script_events::ScriptEvents;
#[cfg(target_os = "linux")]
use script_events::confirm_creation;
use watch_event::WatchEventImpact;
use watch_event::classify_watch_event;
use watch_event::record_config_publication;
use watch_paths::ScriptWatchPaths;
use watch_paths::WatchPaths;
#[cfg(all(test, unix))]
use watch_paths::collect_link_paths;
#[cfg(test)]
use watch_paths::completion_watch_paths;
use watch_paths::discard_directory_watches;

/// Explicit limits from the last successfully parsed file. Missing and
/// invalid values never authorize deletion through the manual action.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLimits {
    pub scrollback: Option<u32>,
    pub commands: Option<usize>,
    pub per_directory: Option<usize>,
}

/// One publication of file settings and their reload and approval state.
#[derive(Debug, Clone, Default)]
pub struct ConfigSnapshot {
    pub settings: Arc<Config>,
    pub pending_limits: HistoryLimits,
    pub approved_limits: HistoryLimits,
    pub reload: ConfigReload,
}

impl ConfigSnapshot {
    /// Whether these settings may discard existing scrollback.
    pub fn allows_scrollback_trim(&self) -> bool {
        self.reload == ConfigReload::Confirmed
            || self.approved_limits.scrollback == Some(self.scrollback_lines)
    }
}

impl From<Config> for ConfigSnapshot {
    fn from(settings: Config) -> Self {
        Self {
            settings: Arc::new(settings),
            pending_limits: HistoryLimits::default(),
            approved_limits: HistoryLimits::default(),
            reload: ConfigReload::default(),
        }
    }
}

impl Deref for ConfigSnapshot {
    type Target = Config;

    fn deref(&self) -> &Config {
        &self.settings
    }
}

struct LiveConfig {
    config: Arc<ConfigSnapshot>,
    confirmed_history_limit: usize,
}

impl LiveConfig {
    fn new(config: ConfigSnapshot) -> Self {
        let confirmed_history_limit = config.command_editor.max_persistent_history_per_dir;
        Self {
            config: Arc::new(config),
            confirmed_history_limit,
        }
    }
}

#[derive(Default)]
struct ConfigRuntime {
    live: Mutex<Option<LiveConfig>>,
    published: ArcSwap<ConfigSnapshot>,
}

impl ConfigRuntime {
    #[cfg(test)]
    fn with_config(config: Config) -> Self {
        Self::with_snapshot(config.into())
    }

    #[cfg(test)]
    fn with_snapshot(config: ConfigSnapshot) -> Self {
        let runtime = Self::default();
        runtime.publish(&mut runtime.lock(), LiveConfig::new(config));
        runtime
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Option<LiveConfig>> {
        self.live.lock()
    }

    fn publish(
        &self,
        current: &mut Option<LiveConfig>,
        live: LiveConfig,
    ) {
        self.published.store(Arc::clone(&live.config));
        *current = Some(live);
    }
}

static CONFIG: LazyLock<ConfigRuntime> = LazyLock::new(ConfigRuntime::default);

/// Apply only the values shown in the confirmation. Reject stale or
/// repeated approvals. The caller must publish the returned change.
pub fn apply_history_limits(reviewed: crate::HistoryLimits) -> Option<ConfigChange> {
    let mut current = CONFIG.lock();
    let live = current.as_mut()?;
    let change = approve_limits(live, reviewed)?;
    CONFIG.published.store(Arc::clone(&live.config));
    Some(change)
}

fn approve_limits(
    live: &mut LiveConfig,
    reviewed: crate::HistoryLimits,
) -> Option<ConfigChange> {
    if reviewed == crate::HistoryLimits::default() || live.config.pending_limits != reviewed {
        return None;
    }
    let snapshot = Arc::make_mut(&mut live.config);
    let config = Arc::make_mut(&mut snapshot.settings);
    if let Some(lines) = reviewed.scrollback {
        config.scrollback_lines = lines;
    }
    if let Some(count) = reviewed.commands {
        config.command_editor.max_history = count;
    }
    if let Some(count) = reviewed.per_directory {
        config.command_editor.max_persistent_history_per_dir = count;
        live.confirmed_history_limit = count;
    }
    snapshot.pending_limits = Default::default();
    snapshot.approved_limits = reviewed;
    Some(ConfigChange {
        persistent_history_trim: reviewed.per_directory,
        ..ConfigChange::SETTINGS
    })
}
const WATCH_DEBOUNCE: Duration = Duration::from_millis(100);

#[derive(Default)]
struct RetryBackoff {
    attempts: u32,
}

impl RetryBackoff {
    fn retry_at(
        &mut self,
        now: Instant,
    ) -> Option<Instant> {
        const MAX_RETRIES: u32 = 8;
        if self.attempts == MAX_RETRIES {
            return None;
        }
        let delay = (WATCH_DEBOUNCE * (1 << self.attempts)).min(Duration::from_secs(1));
        self.attempts += 1;
        Some(now + delay)
    }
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

/// Optional absolute root for this process's configuration, data and logs.
pub fn profile_dir() -> Option<PathBuf> {
    std::env::var_os("TERM41_PROFILE_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Directory for Term41's local application data.
pub fn data_dir_path() -> Option<PathBuf> {
    profile_dir()
        .map(|dir| dir.join("data"))
        .or_else(|| dirs::data_dir().map(|dir| dir.join("term41")))
}

fn config_dir_path() -> Option<PathBuf> {
    profile_dir()
        .map(|dir| dir.join("config"))
        .or_else(|| dirs::config_dir().map(|dir| dir.join("term41")))
}

/// Directory for Lua scripts.
pub fn scripts_dir_path() -> Option<PathBuf> {
    config_dir_path().map(|dir| dir.join("scripts"))
}

/// Directory for file logs.
pub fn logs_dir_path() -> Option<PathBuf> {
    if let Some(profile) = profile_dir() {
        return Some(profile.join("logs"));
    }
    #[cfg(target_os = "macos")]
    let path = dirs::home_dir()?.join("Library/Logs/term41");
    #[cfg(windows)]
    let path = dirs::data_local_dir()?.join("term41/logs");
    #[cfg(not(any(target_os = "macos", windows)))]
    let path = dirs::state_dir()?.join("term41/logs");
    Some(path)
}

/// Directory for cached data.
pub fn cache_dir_path() -> Option<PathBuf> {
    profile_dir()
        .map(|dir| dir.join("cache"))
        .or_else(|| dirs::cache_dir().map(|dir| dir.join("term41")))
}

/// Directory for output recordings. Profiles keep recordings with their data.
pub fn recordings_dir_path() -> Option<PathBuf> {
    let directory = match profile_dir() {
        Some(profile) => profile.join("data"),
        None => dirs::cache_dir()?.join("term41"),
    };
    Some(directory.join("recordings"))
}

/// Path to the persistent command history database.
pub fn history_db_path() -> Option<PathBuf> {
    data_dir_path().map(|dir| dir.join("history.sqlite3"))
}

/// Load configuration and notify the caller when config or scripts change.
pub fn init_config(
    on_change: impl Fn(ConfigChange) + Send + 'static
) -> (Arc<Config>, ConfigChange) {
    let mut current = CONFIG.lock();
    if let Some(live) = current.as_ref() {
        warn!("Init config called twice");
        return (Arc::clone(&live.config.settings), ConfigChange::default());
    }

    let Some(config_path) = config_path() else {
        error!("Failed to initialize config watcher");
        CONFIG.publish(&mut current, LiveConfig::new(ConfigSnapshot::default()));
        return (config(), ConfigChange::default());
    };

    let startup = load_startup_config(&config_path);
    let live = LiveConfig::new(startup.config);
    let config = Arc::clone(&live.config.settings);
    CONFIG.publish(&mut current, live);
    drop(current);

    let on_change = Arc::new(Mutex::new(on_change));
    let notify = on_change.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("config-watcher".into())
        .spawn(move || {
            run_config_watcher(config_path, startup.observed, |change| {
                notify.lock()(change)
            });
        })
    {
        warn!("failed to start config watcher: {error}");
        if !config.command_editor.completion_files.is_empty() {
            let files = config.command_editor.completion_files.clone();
            if let Err(error) = runtime41::spawn_blocking(move || {
                load_catalogs_without_watcher(&files, &CONFIG, |change| on_change.lock()(change));
            }) {
                warn!("failed to schedule completion catalog loading: {error}");
            }
        }
    }
    (config, startup.change)
}

fn run_config_watcher(
    config_path: PathBuf,
    startup: ConfigObservation,
    on_change: impl Fn(ConfigChange),
) {
    let (sender, events) = watch_event_channel();
    if let Some(watcher) = watch_config_dir(&config_path, move |message| {
        let _ = sender.send(message);
    }) {
        watch_config_events(
            watcher,
            events,
            &config_path,
            &CONFIG,
            WatchPaths::default(),
            Some(startup),
            ScriptWatchPaths::resolve,
            on_change,
        );
    } else {
        let config = config();
        load_catalogs_without_watcher(&config.command_editor.completion_files, &CONFIG, on_change);
    }
}

fn load_catalogs_without_watcher(
    files: &[PathBuf],
    current: &ConfigRuntime,
    on_change: impl Fn(ConfigChange),
) {
    load_unwatched_catalogs(files, |catalogs| {
        publish_catalogs(current, catalogs);
        on_change(ConfigChange::CATALOGS);
    });
}

fn load_unwatched_catalogs(
    files: &[PathBuf],
    publish: impl Fn(&mut CompletionCatalogs),
) {
    let (mut loads, results) = CatalogLoads::direct();
    loads.request(files, |_| false);
    let mut catalogs = CompletionCatalogs::default();
    let watches = BTreeMap::new();
    while has_work(&loads) {
        loads.start_pending(&watches, Instant::now(), read_catalog);
        if let Some(result) = next_direct_result(&loads, &results) {
            let mut updated = false;
            for result in std::iter::once(result).chain(results.try_iter()) {
                if let CatalogOutcome::Loaded(path, entries) = loads.apply_result(result) {
                    catalogs.apply(path, entries);
                    updated = true;
                }
            }
            if updated {
                publish(&mut catalogs);
            }
        }
    }
}

fn publish_catalogs(
    current: &ConfigRuntime,
    catalogs: &mut CompletionCatalogs,
) {
    let mut state = current.lock();
    if let Some(live) = state.as_mut() {
        let merged = catalogs.merge(&live.config.command_editor.completion_files);
        let snapshot = Arc::make_mut(&mut live.config);
        Arc::make_mut(&mut snapshot.settings)
            .command_editor
            .command_completions = merged.into();
        current.published.store(Arc::clone(&live.config));
    }
}

/// Return the current settings. The returned settings stay valid across
/// reloads.
pub fn config() -> Arc<Config> {
    Arc::clone(&CONFIG.published.load().settings)
}

/// Return the current settings and their matching reload and approval state.
pub fn config_snapshot() -> Arc<ConfigSnapshot> {
    CONFIG.published.load_full()
}

fn config_path() -> Option<PathBuf> {
    config_dir_path().map(|dir| dir.join("config.toml"))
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
    ExternalDirectoryEvent(notify::Result<Event>),
    ExternalDirectoriesUpdated(DirectoryUpdateResult),
    Flush(Instant),
    ScriptPaths(ScriptWatchPaths),
    CatalogLoaded(CatalogResult),
    #[cfg(target_os = "linux")]
    ScriptCreationChecked(PathBuf, ScriptCreationResult),
    #[cfg(target_os = "linux")]
    ConfigInodeProbed(u64, Option<InodeFile>),
    #[cfg(target_os = "linux")]
    BusyInodeEvent(notify::Result<Event>),
    #[cfg(target_os = "linux")]
    BusyInodeWatchFinished(WatchResult),
}

#[derive(Default)]
struct ScriptPathScan {
    running: bool,
    requested: bool,
    catch_up: bool,
    retry_at: Option<Instant>,
    backoff: RetryBackoff,
}

impl ScriptPathScan {
    fn ready(
        &self,
        now: Instant,
    ) -> bool {
        self.requested && !self.running && self.retry_at.is_none_or(|at| at <= now)
    }

    fn defer_start(
        &mut self,
        now: Instant,
    ) {
        self.retry_at = self.backoff.retry_at(now);
        if self.retry_at.is_none() {
            self.requested = false;
            self.backoff = RetryBackoff::default();
        }
    }

    fn start(
        &mut self,
        scripts_dir: &Path,
        events: &WatchEvents,
        resolve: impl FnOnce(&Path) -> ScriptWatchPaths + Send + 'static,
    ) {
        if !self.ready(Instant::now()) {
            return;
        }
        let scripts_dir = scripts_dir.to_owned();
        let sender = events.sender.clone();
        match runtime41::spawn_blocking(move || {
            let paths = resolve(&scripts_dir);
            if let Some(sender) = sender.upgrade() {
                let _ = sender.send(WatchMessage::ScriptPaths(paths));
            }
        }) {
            Ok(_) => {
                self.running = true;
                self.requested = false;
                self.retry_at = None;
                self.backoff = RetryBackoff::default();
            }
            Err(error) => {
                self.defer_start(Instant::now());
                warn!("failed to start script path scan: {error}");
            }
        }
    }
}

impl WatchMessage {
    fn event(
        event: notify::Result<Event>,
        config_path: &Path,
    ) -> Self {
        #[cfg(target_os = "linux")]
        let generation = event
            .as_ref()
            .ok()
            .filter(|event| confirmed_save(event.kind))
            .and_then(|_| ConfigGeneration::read(config_path));
        #[cfg(not(target_os = "linux"))]
        let generation = {
            let _ = config_path;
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

fn refresh_watches(
    paths: &mut WatchPaths,
    watcher: &mut RecommendedWatcher,
    config_path: &Path,
    current: &ConfigRuntime,
) {
    let config = current.published.load();
    paths.refresh(
        watcher,
        config_path,
        Some(&config.command_editor.completion_files),
    );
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
    current: &ConfigRuntime,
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
    let installed = install_config(current, replacement, status.confidence());
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    if let Some(warning) = status.deferred_settings_warning(_config_path, &installed.deferred) {
        warn!("{}", warning.log);
        tracing::warn!(target: "term41::user_notification", "{}", warning.notification);
    }
    Some(installed.change)
}

struct WatcherState {
    watcher: RecommendedWatcher,
    events: WatchEvents,
    paths: WatchPaths,
    external_watches: ExternalWatches,
    loads: CatalogLoads,
    publication: ConfigPublication,
    catalogs: CompletionCatalogs,
    catalog_events: CatalogEvents,
    script_events: ScriptEvents,
    script_scan: ScriptPathScan,
    #[cfg(target_os = "linux")]
    config_inode: ConfigInodeProbe,
    #[cfg(target_os = "linux")]
    config_observation: Option<ConfigObservation>,
}

fn initialize_watcher(
    watcher: RecommendedWatcher,
    events: WatchEvents,
    paths: WatchPaths,
    current: &ConfigRuntime,
    startup_retry: bool,
) -> WatcherState {
    let mut loads = CatalogLoads::new(CatalogSink::Watched(events.sender.clone()));
    loads.request(
        &current.published.load().command_editor.completion_files,
        |_| false,
    );
    #[cfg(target_os = "linux")]
    let config_inode = {
        let mut probe = ConfigInodeProbe::default();
        probe.request();
        probe
    };
    WatcherState {
        watcher,
        events,
        paths,
        external_watches: ExternalWatches::default(),
        loads,
        publication: ConfigPublication::new(startup_retry),
        catalogs: CompletionCatalogs::default(),
        catalog_events: CatalogEvents::default(),
        script_events: ScriptEvents::default(),
        script_scan: ScriptPathScan {
            requested: true,
            ..Default::default()
        },
        #[cfg(target_os = "linux")]
        config_inode,
        #[cfg(target_os = "linux")]
        config_observation: None,
    }
}

fn watch_config_events(
    watcher: RecommendedWatcher,
    events: WatchEvents,
    config_path: &Path,
    current: &ConfigRuntime,
    paths: WatchPaths,
    startup: Option<ConfigObservation>,
    resolve_script_paths: impl Fn(&Path) -> ScriptWatchPaths + Clone + Send + 'static,
    on_change: impl Fn(ConfigChange),
) {
    let scripts_dir = config_path.with_file_name("scripts");
    let base = config_path
        .parent()
        .expect("configuration file has a parent");
    let startup_retry = startup.as_ref().is_some_and(|startup| startup.retry);
    let mut state = initialize_watcher(watcher, events, paths, current, startup_retry);
    refresh_watches(&mut state.paths, &mut state.watcher, config_path, current);
    update_external_watches(&mut state, config_path, current);
    if let Some(startup) = &startup {
        if startup.file_changed(config_path) {
            state.publication.catch_up(Instant::now() + WATCH_DEBOUNCE);
        }
        // Lua may already have been loaded before the directory watch began.
        // Refresh even when all of the local scripts were removed.
        on_change(ConfigChange::SCRIPTS);
    }
    #[cfg(target_os = "linux")]
    {
        state.config_observation =
            Some(startup.unwrap_or_else(|| ConfigObservation::before_read(config_path)));
    }
    loop {
        state.external_watches.start_pending(&state.events);
        state.loads.set_awaiting_directories(
            state
                .paths
                .completions
                .iter()
                .filter(|(_, watched)| state.external_watches.awaiting(&watched.directories))
                .map(|(path, _)| path.clone())
                .collect(),
        );
        if state.script_scan.catch_up
            && !state.script_scan.requested
            && !state.script_scan.running
            && !state
                .external_watches
                .awaiting(&state.paths.scripts.directories)
        {
            state.script_scan.catch_up = false;
            on_change(ConfigChange::SCRIPTS);
        }
        state
            .script_scan
            .start(&scripts_dir, &state.events, resolve_script_paths.clone());
        state
            .loads
            .start_pending(&state.paths.completions, Instant::now(), read_catalog);
        #[cfg(target_os = "linux")]
        {
            state.config_inode.start(config_path, &state.events);
            state.paths.inodes.start_pending(&state.events);
        }
        let due = [
            state.publication.deadline(),
            state.catalog_events.deadline(),
            state.script_events.deadline(),
        ]
        .into_iter()
        .flatten()
        .min();
        let waits = due
            .into_iter()
            .chain(state.loads.next_check_at())
            .chain(state.script_scan.retry_at);
        #[cfg(target_os = "linux")]
        let waits = waits.chain(state.config_inode.deadline());
        let wait_until = waits.min();
        match state.events.recv(Instant::now(), due, wait_until) {
            Ok(WatchMessage::Event(Ok(event), generation)) => handle_fs_event(
                &mut state,
                config_path,
                base,
                &scripts_dir,
                current,
                event,
                generation,
            ),
            Ok(WatchMessage::Event(Err(error), _)) => warn!("config watcher error: {error}"),
            Ok(WatchMessage::ExternalDirectoryEvent(Ok(event))) => {
                handle_external_directory_event(&mut state, config_path, base, &scripts_dir, event);
            }
            Ok(WatchMessage::ExternalDirectoryEvent(Err(error))) => {
                warn!("external directory watcher error: {error}");
            }
            Ok(WatchMessage::ExternalDirectoriesUpdated(result)) => {
                finish_external_directory_update(&mut state, current, result);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(WatchMessage::ScriptPaths(resolved)) => {
                state.script_scan.catch_up |=
                    apply_script_paths(&mut state, config_path, &scripts_dir, current, resolved);
            }
            Ok(WatchMessage::CatalogLoaded(result)) => {
                if handle_catalog_result(&mut state, config_path, current, result) {
                    on_change(ConfigChange::CATALOGS);
                }
            }
            #[cfg(target_os = "linux")]
            Ok(WatchMessage::ScriptCreationChecked(path, result)) => {
                if handle_script_check_result(&mut state, path, result) {
                    on_change(ConfigChange::SCRIPTS);
                }
            }
            #[cfg(target_os = "linux")]
            Ok(WatchMessage::ConfigInodeProbed(revision, inode)) => {
                finish_config_inode_probe(&mut state, config_path, revision, inode);
            }
            #[cfg(target_os = "linux")]
            Ok(WatchMessage::BusyInodeEvent(event)) => handle_busy_inode_event(&mut state, event),
            #[cfg(target_os = "linux")]
            Ok(WatchMessage::BusyInodeWatchFinished(result)) => {
                finish_busy_inode_watch(&mut state, result)
            }
            Ok(WatchMessage::Flush(queued_at)) => {
                if let Some(change) = handle_flush(&mut state, config_path, current, queued_at) {
                    on_change(change);
                }
            }
        }
    }
}

fn update_external_watches(
    state: &mut WatcherState,
    config_path: &Path,
    current: &ConfigRuntime,
) {
    let handoffs = state
        .external_watches
        .update(state.paths.external_file_directories(config_path));
    // The receiving watch may miss a save that the retiring watch queued.
    reload_catalogs_in_directories(state, current, &handoffs);
}

fn finish_external_directory_update(
    state: &mut WatcherState,
    current: &ConfigRuntime,
    result: DirectoryUpdateResult,
) {
    let added = state.external_watches.finish(result);
    // Re-resolve after attachment so replacements before registration are
    // visible even if the original read or scan has already finished.
    if !added.is_disjoint(&state.paths.scripts.directories) {
        state.script_scan.requested = true;
        state.script_scan.catch_up = true;
    }
    reload_catalogs_in_directories(state, current, &added);
}

fn reload_catalogs_in_directories(
    state: &mut WatcherState,
    current: &ConfigRuntime,
    directories: &BTreeSet<PathBuf>,
) {
    if directories.is_empty() {
        return;
    }
    let config = current.published.load();
    state
        .loads
        .request(&config.command_editor.completion_files, |path| {
            state
                .paths
                .completions
                .get(path)
                .is_some_and(|watched| !directories.is_disjoint(&watched.directories))
        });
}

#[cfg(target_os = "linux")]
fn finish_config_inode_probe(
    state: &mut WatcherState,
    config_path: &Path,
    revision: u64,
    inode: Option<InodeFile>,
) {
    if state
        .config_inode
        .finish(&mut state.watcher, config_path, revision, inode)
    {
        // The directory watches cannot see writes through an untracked hard
        // link.
        state.publication.catch_up_after_attachment(
            config_path,
            state.config_observation.as_ref(),
            Instant::now() + WATCH_DEBOUNCE,
        );
    }
}

fn apply_script_paths(
    state: &mut WatcherState,
    config_path: &Path,
    scripts_dir: &Path,
    current: &ConfigRuntime,
    resolved: ScriptWatchPaths,
) -> bool {
    state.script_scan.running = false;
    if state.script_scan.requested {
        return false;
    }
    let catch_up = resolved.adds_external_paths(&state.paths.scripts, scripts_dir);
    #[cfg(target_os = "linux")]
    {
        state.paths.inodes.retain(
            |listener| !matches!(listener, InodeListener::Script(path) if !resolved.contains(path)),
        );
        state
            .script_events
            .retain_creations(|path| resolved.contains(path));
    }
    state.paths.scripts = resolved;
    update_external_watches(state, config_path, current);
    catch_up
}

fn handle_catalog_result(
    state: &mut WatcherState,
    config_path: &Path,
    current: &ConfigRuntime,
    result: CatalogResult,
) -> bool {
    match state.loads.apply_result(result) {
        CatalogOutcome::Resolved(path, watched) => {
            state.paths.completions.insert(path, watched);
            update_external_watches(state, config_path, current);
        }
        CatalogOutcome::Loaded(path, entries) => {
            #[cfg(target_os = "linux")]
            state
                .paths
                .inodes
                .remove(&InodeListener::Catalog(path.clone()));
            state.catalogs.apply(path, entries);
            publish_catalogs(current, &mut state.catalogs);
            return true;
        }
        #[cfg(target_os = "linux")]
        CatalogOutcome::Busy(path, inode) => {
            if state
                .paths
                .inodes
                .request(InodeListener::Catalog(path.clone()), inode)
            {
                state.loads.recheck_after_attach(path);
            }
        }
        #[cfg(target_os = "linux")]
        CatalogOutcome::Failed(path) => {
            state.paths.inodes.remove(&InodeListener::Catalog(path));
        }
        CatalogOutcome::Ignored | CatalogOutcome::RetryScheduled => {}
    }
    false
}

#[cfg(target_os = "linux")]
fn handle_script_check_result(
    state: &mut WatcherState,
    path: PathBuf,
    result: ScriptCreationResult,
) -> bool {
    match state.script_events.finish_creation_check(&path, result) {
        CreationCheck::Ready => {
            state.paths.inodes.remove(&InodeListener::Script(path));
            true
        }
        CreationCheck::Busy(inode) => {
            if state
                .paths
                .inodes
                .request(InodeListener::Script(path.clone()), inode)
            {
                state.script_events.recheck_after_attach(path);
            }
            false
        }
        CreationCheck::Failed => {
            state.paths.inodes.remove(&InodeListener::Script(path));
            false
        }
        CreationCheck::Stale => false,
    }
}

#[cfg(target_os = "linux")]
fn finish_busy_inode_watch(
    state: &mut WatcherState,
    result: WatchResult,
) {
    // A writer could have closed before attachment. Recheck even when the
    // new watch has no close event to report.
    for listener in state.paths.inodes.finish(result) {
        match listener {
            InodeListener::Catalog(path) => state.loads.recheck_after_attach(path),
            InodeListener::Script(path) => state.script_events.recheck_after_attach(path),
        }
    }
}

#[cfg(target_os = "linux")]
fn handle_busy_inode_event(
    state: &mut WatcherState,
    event: notify::Result<Event>,
) {
    let event = match event {
        Ok(event) => event,
        Err(error) => {
            warn!("busy inode watcher error: {error}");
            return;
        }
    };
    let id = if event.need_rescan() {
        None
    } else if confirmed_save(event.kind)
        && let Some(id) = event.user_data()
    {
        Some(id)
    } else {
        return;
    };
    let deadline = Instant::now() + WATCH_DEBOUNCE;
    for (listener, identity) in state.paths.inodes.listeners(id) {
        match listener {
            InodeListener::Catalog(path) => state.loads.recheck(path, deadline, Some(identity)),
            InodeListener::Script(path) => {
                state
                    .script_events
                    .recheck_creation(path, deadline, Some(identity))
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn handle_config_inode_event(
    state: &mut WatcherState,
    id: u64,
    event: &Event,
    generation: Option<ConfigGeneration>,
    deadline: Instant,
) {
    use notify::event::AccessKind;
    use notify::event::AccessMode;

    if event.kind != notify::EventKind::Access(AccessKind::Close(AccessMode::Write)) {
        return;
    }
    if let Some(generation) = generation
        && state.config_inode.matches_watch(id, &generation)
    {
        state.publication.saved_by_inode(generation, deadline);
    }
}

fn handle_flush(
    state: &mut WatcherState,
    config_path: &Path,
    current: &ConfigRuntime,
    queued_at: Instant,
) -> Option<ConfigChange> {
    // Keep the stamp from before this flush, even if publication fails.
    // Inode attachment uses it to distinguish a later save from chmod.
    #[cfg(target_os = "linux")]
    let observed = state
        .publication
        .deadline()
        .filter(|deadline| *deadline <= queued_at)
        .map(|_| ConfigObservation::before_read(config_path));
    let change =
        state
            .publication
            .flush(config_path, queued_at)
            .and_then(|(replacement, status)| {
                publish_config(
                    current,
                    config_path,
                    &mut state.catalogs,
                    replacement,
                    status,
                )
            });
    let config_changed = change.is_some();
    #[cfg(target_os = "linux")]
    if let Some(observed) = observed {
        state.config_observation = Some(observed);
    }
    let scripts_changed = state.script_events.flush(queued_at);
    #[cfg(target_os = "linux")]
    state
        .script_events
        .start_creation_checks(queued_at, &state.events, confirm_creation);
    if config_changed {
        refresh_watches(&mut state.paths, &mut state.watcher, config_path, current);
        update_external_watches(state, config_path, current);
    }
    let config = current.published.load();
    state.catalog_events.flush(
        &mut state.loads,
        Some(&config.command_editor.completion_files),
        queued_at,
        config_changed,
    );
    (config_changed || scripts_changed).then(|| ConfigChange {
        scripts_changed,
        ..change.unwrap_or_default()
    })
}

fn handle_rescan(
    state: &mut WatcherState,
    config_path: &Path,
    base: &Path,
    current: &ConfigRuntime,
) {
    #[cfg(target_os = "linux")]
    {
        state.config_inode.request();
        state.config_inode.clear_watch(&mut state.watcher);
    }
    discard_directory_watches(
        &mut state.watcher,
        &mut state.paths.external_config_dirs,
        |_| true,
    );
    if let Some(parent) = base.parent() {
        restore_dir_watch(&mut state.watcher, parent, RecursiveMode::NonRecursive);
    }
    restore_dir_watch(&mut state.watcher, base, RecursiveMode::Recursive);
    refresh_watches(&mut state.paths, &mut state.watcher, config_path, current);
    update_external_watches(state, config_path, current);
    let deadline = Instant::now() + WATCH_DEBOUNCE;
    state.publication.rescan(deadline);
    rescan_scripts_and_catalogs(state, deadline);
}

fn rescan_scripts_and_catalogs(
    state: &mut WatcherState,
    deadline: Instant,
) {
    state.external_watches.invalidate(|_| true);
    #[cfg(target_os = "linux")]
    {
        state
            .paths
            .inodes
            .retain(|listener| matches!(listener, InodeListener::Script(_)));
        for path in state.paths.completions.keys() {
            state.loads.invalidate(path);
        }
    }
    state.catalog_events.rescan(deadline);
    state.script_events.rescan(deadline);
    #[cfg(target_os = "linux")]
    {
        for (path, identity) in state.paths.inodes.script_paths() {
            state
                .script_events
                .recheck_creation(path, deadline, Some(identity));
        }
    }
    state.script_scan.requested = true;
}

fn handle_fs_event(
    state: &mut WatcherState,
    config_path: &Path,
    base: &Path,
    scripts_dir: &Path,
    current: &ConfigRuntime,
    event: Event,
    event_generation: Option<ConfigGeneration>,
) {
    if event.need_rescan() {
        handle_rescan(state, config_path, base, current);
        return;
    }
    let deadline = Instant::now() + WATCH_DEBOUNCE;
    #[cfg(target_os = "linux")]
    if let Some(id) = event.user_data() {
        handle_config_inode_event(state, id, &event, event_generation, deadline);
        return;
    }
    // A replacement can remove paths from the next watch set. Classify
    // relevance and moves against the paths that were already watched.
    let impact = classify_watch_event(&event, &state.paths, config_path, base, scripts_dir);
    if impact.path_tree_changed {
        discard_directory_watches(
            &mut state.watcher,
            &mut state.paths.external_config_dirs,
            |dir| event.paths.iter().any(|path| dir.starts_with(path)),
        );
    }
    record_script_and_catalog_events(state, &event, &impact, deadline);
    // A watch can remain attached to a renamed inode. Restore the parent
    // first so it can report another replacement of the config directory.
    if impact.base_ancestor_changed
        && let Some(parent) = base.parent()
    {
        restore_dir_watch(&mut state.watcher, parent, RecursiveMode::NonRecursive);
    }
    if impact.base_changed {
        restore_dir_watch(&mut state.watcher, base, RecursiveMode::Recursive);
    }
    if impact.refresh_config_paths {
        #[cfg(target_os = "linux")]
        state.config_inode.request();
        refresh_watches(&mut state.paths, &mut state.watcher, config_path, current);
        update_external_watches(state, config_path, current);
    }

    record_config_publication(
        &mut state.publication,
        deadline,
        &event,
        event_generation,
        &impact,
        config_path,
        &state.paths,
    );
}

fn handle_external_directory_event(
    state: &mut WatcherState,
    config_path: &Path,
    base: &Path,
    scripts_dir: &Path,
    event: Event,
) {
    let deadline = Instant::now() + WATCH_DEBOUNCE;
    if event.need_rescan() {
        rescan_scripts_and_catalogs(state, deadline);
    } else if state.external_watches.covers_event(&event) {
        let impact = classify_watch_event(&event, &state.paths, config_path, base, scripts_dir);
        record_script_and_catalog_events(state, &event, &impact, deadline);
    }
}

fn record_script_and_catalog_events(
    state: &mut WatcherState,
    event: &Event,
    impact: &WatchEventImpact,
    deadline: Instant,
) {
    state.script_scan.requested |= impact.refresh_script_paths;
    if impact.path_tree_changed {
        state
            .external_watches
            .invalidate(|dir| event.paths.iter().any(|path| dir.starts_with(path)));
    }
    let catalog_paths_changed = state.catalog_events.record(
        event,
        &state.paths.completions,
        impact.path_tree_changed,
        impact.activity,
        deadline,
    );
    #[cfg(target_os = "linux")]
    if !catalog_paths_changed.is_empty() {
        for path in &catalog_paths_changed {
            state.loads.invalidate(path);
        }
        state.paths.inodes.retain(|listener| {
            !matches!(listener, InodeListener::Catalog(path) if catalog_paths_changed.contains(path))
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = catalog_paths_changed;
    state.script_events.record(event, impact, deadline);
    #[cfg(target_os = "linux")]
    if impact.scripts_changed || impact.path_tree_changed {
        state.paths.inodes.retain(|listener| match listener {
            InodeListener::Script(script) => {
                !event.paths.iter().any(|path| script.starts_with(path))
            }
            _ => true,
        });
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::collections::BTreeSet;
    #[cfg(unix)]
    use std::fs;
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use notify::EventKind;
    #[cfg(target_os = "linux")]
    use notify::event::AccessKind;
    #[cfg(target_os = "linux")]
    use notify::event::AccessMode;
    #[cfg(target_os = "linux")]
    use notify::event::CreateKind;
    use notify::event::DataChange;
    use notify::event::ModifyKind;
    use notify::event::RemoveKind;
    use notify::event::RenameMode;

    use super::installation::MAX_CONFIG_BYTES;
    use super::installation::load_from;
    use super::*;

    pub(super) const TEST_TIMEOUT: Duration = Duration::from_secs(5);
    const QUIET_PERIOD: Duration = Duration::from_millis(350);

    #[track_caller]
    pub(super) fn receive<T>(channel: &mpsc::Receiver<T>) -> T {
        channel.recv_timeout(TEST_TIMEOUT).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn watch_paths_bound_long_symlink_chains() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for index in 0..128 {
            symlink(
                format!("link-{}", index + 1),
                root.join(format!("link-{index}")),
            )
            .unwrap();
        }
        let mut links = BTreeSet::new();
        collect_link_paths(&root.join("link-0"), &mut links);
        assert_eq!(
            links,
            (0..=64)
                .map(|index| root.join(format!("link-{index}")))
                .collect()
        );
    }

    #[cfg(unix)]
    #[test]
    fn watch_paths_keep_each_link_in_a_symlink_cycle() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let first = root.join("first");
        let second = root.join("second");
        symlink("second", &first).unwrap();
        symlink("first", &second).unwrap();
        let mut links = BTreeSet::new();
        collect_link_paths(&first, &mut links);
        assert_eq!(links, BTreeSet::from([first, second]));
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
        let current = ConfigRuntime::with_config(config);
        let (changed, changes) = mpsc::channel();

        std::thread::scope(|scope| {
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
    fn each_windows_rename_can_retry_after_its_writer_closes() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging.toml");
        let path = dir.path().join("config.toml");
        let mut publication = ConfigPublication::default();

        for save in 1..=10 {
            let mut writer = std::fs::File::create(&staging).unwrap();
            write!(
                writer,
                "[command_editor]\nmax_persistent_history_per_dir = {save}"
            )
            .unwrap();
            std::fs::rename(&staging, &path).unwrap();

            let now = Instant::now();
            publication.saved(
                EventKind::Modify(ModifyKind::Name(RenameMode::To)),
                None,
                now,
            );
            assert!(publication.flush(&path, now).is_none());
            let retry_at = publication.deadline().unwrap();
            assert!(retry_at >= now + WATCH_DEBOUNCE);
            assert!(retry_at <= Instant::now() + WATCH_DEBOUNCE);

            write!(writer, "00").unwrap();
            drop(writer);
            let (replacement, status) = publication.flush(&path, retry_at).unwrap();
            assert_eq!(status.confidence(), ConfigReload::Confirmed);
            assert_eq!(
                replacement.unwrap().configured_limits.per_directory,
                Some(save * 100)
            );
            assert_eq!(publication.deadline(), None);
        }
    }

    #[test]
    fn due_reload_keeps_its_place_in_a_busy_event_queue() {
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
            receive(&wait);
            ScriptWatchPaths::default()
        });
        receive(&start);
        scan.requested = true;
        scan.start(scripts, &events, |_| panic!("scan should still be running"));
        assert!(scan.requested);

        let config = PathBuf::from("config.toml");
        let event = Event::new(EventKind::Any).add_path(config.clone());
        sender.send(WatchMessage::Event(Ok(event), None)).unwrap();
        assert!(matches!(
            receive(&events.receiver),
            WatchMessage::Event(Ok(event), _) if event.paths == [config],
        ));

        release.send(()).unwrap();
        assert!(matches!(
            receive(&events.receiver),
            WatchMessage::ScriptPaths(_)
        ));
    }

    #[test]
    fn script_path_scan_keeps_pending_work_during_spawn_backoff() {
        let mut scan = ScriptPathScan {
            requested: true,
            ..Default::default()
        };
        let mut now = Instant::now();
        for delay_ms in [100, 200, 400, 800, 1000, 1000] {
            assert!(scan.ready(now));
            scan.defer_start(now);
            let deadline = now + Duration::from_millis(delay_ms);
            assert!(scan.requested);
            assert!(!scan.ready(now));
            assert_eq!(scan.retry_at, Some(deadline));
            now = deadline;
        }
        assert!(scan.ready(now));
    }

    #[test]
    fn native_watcher_reads_the_completed_split_save() {
        with_watched_config("split-save", |path, current, changes| {
            std::fs::write(path, "scrollback_lines = 50000\n").unwrap();
            receive(changes);
            assert_eq!(
                current.lock().as_ref().unwrap().config.scrollback_lines,
                50_000
            );
            let mut draft = std::fs::File::create(path).unwrap();
            writeln!(draft, "font_size = 23").unwrap();
            draft.flush().unwrap();
            let interim = changes.recv_timeout(QUIET_PERIOD);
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
            receive(changes);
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
            receive(changes);
            {
                let config = current.lock();
                let config = &config.as_ref().unwrap().config;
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
                        .config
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
                    .config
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
        with_watched_config("hard-link-writer", |path, current, changes| {
            std::fs::write(path, "font_size = 31").unwrap();
            receive(changes);
            let staged = path.parent().unwrap().with_file_name("staged");
            std::fs::create_dir(&staged).unwrap();
            let source = staged.join("draft.toml");
            let mut draft = std::fs::File::create(&source).unwrap();
            writeln!(draft, "opacity = 0.7").unwrap();
            std::fs::remove_file(path).unwrap();
            std::fs::hard_link(&source, path).unwrap();
            receive(changes);
            assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.7);

            // The remaining writes and close occur outside the watched
            // directories.
            writeln!(draft, "font_size = 25").unwrap();
            assert_eq!(
                changes.recv_timeout(QUIET_PERIOD),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            assert_eq!(current.lock().as_ref().unwrap().config.font_size, 31.0);
            drop(draft);

            receive(changes);
            let config = current.lock();
            let config = &config.as_ref().unwrap().config;
            assert_eq!(config.font_size, 25.0);
            assert_eq!(config.reload, ConfigReload::Confirmed);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_retries_a_renamed_config_while_its_alias_writer_is_open() {
        for unlink_alias in [false, true] {
            with_watched_config("renamed-config-alias-writer", |path, current, changes| {
                std::fs::write(path, "font_size = 31").unwrap();
                receive(changes);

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
                    changes.recv_timeout(QUIET_PERIOD),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );

                writeln!(writer, "font_size = 25").unwrap();
                assert_eq!(
                    changes.recv_timeout(QUIET_PERIOD),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                assert_eq!(current.lock().as_ref().unwrap().config.font_size, 31.0);
                drop(writer);

                receive(changes);
                let config = current.lock();
                let config = &config.as_ref().unwrap().config;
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
            receive(changes);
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
            receive(changes);
            let config = current.lock();
            let config = &config.as_ref().unwrap().config;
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
        for kind in ["hard link", "symlink", "renamed symlink"] {
            with_watched_config("publish-open-inode", |path, current, changes| {
                std::fs::write(path, "scrollback_lines = 50000\nfont_size = 31").unwrap();
                receive(changes);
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
                receive(changes);
                {
                    let config = current.lock();
                    let config = &config.as_ref().unwrap().config;
                    assert_eq!(config.scrollback_lines, 50_000);
                    assert_eq!(config.font_size, 31.0);
                }
                assert_eq!(
                    changes.recv_timeout(QUIET_PERIOD),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                drop(draft);
                receive(changes);
                let config = current.lock();
                let config = &config.as_ref().unwrap().config;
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
            receive(changes);
            assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.7);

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
                changes.recv_timeout(QUIET_PERIOD),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            drop(probe);
            receive(changes);
            assert_eq!(
                current.lock().as_ref().unwrap().config.opacity,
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
        startup: Option<ConfigObservation>,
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
                startup: None,
            }
        }

        fn start<'scope>(
            self,
            scope: &'scope std::thread::Scope<'scope, '_>,
            current: &'scope ConfigRuntime,
        ) -> (SyntheticEvents<'a>, mpsc::Receiver<ConfigChange>)
        where
            'a: 'scope,
        {
            self.start_with_script_resolver(scope, current, ScriptWatchPaths::resolve)
        }

        fn start_with_script_resolver<'scope>(
            self,
            scope: &'scope std::thread::Scope<'scope, '_>,
            current: &'scope ConfigRuntime,
            resolve: impl Fn(&Path) -> ScriptWatchPaths + Clone + Send + 'static,
        ) -> (SyntheticEvents<'a>, mpsc::Receiver<ConfigChange>)
        where
            'a: 'scope,
        {
            let Self {
                watcher,
                events,
                input,
                startup,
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
                    startup,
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
    fn watcher_catches_up_only_when_startup_config_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "opacity = 0.5").unwrap();
        for replace in [false, true] {
            let startup = load_startup_config(&path);
            let current = ConfigRuntime::with_snapshot(startup.config);
            let initial = current.published.load_full();
            assert_eq!(initial.opacity, 0.5);
            if replace {
                let staged = dir.path().join("staged.toml");
                std::fs::write(&staged, "opacity = 0.7").unwrap();
                std::fs::rename(staged, &path).unwrap();
            }
            let mut watcher = SyntheticWatcher::new(&path);
            watcher.startup = Some(startup.observed);
            std::thread::scope(|scope| {
                let (_input, changes) = watcher.start(scope, &current);
                assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
                if replace {
                    assert!(receive(&changes).settings_changed);
                    assert_eq!(current.published.load().opacity, 0.7);
                    assert_eq!(initial.opacity, 0.5);
                } else {
                    assert_eq!(
                        changes.recv_timeout(QUIET_PERIOD),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    );
                    assert!(Arc::ptr_eq(&initial, &current.published.load_full()));
                }
            });
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn config_inode_attachment_catches_a_save_after_the_startup_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/config.toml");
        let aliases = dir.path().join("aliases");
        let alias = aliases.join("draft");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::create_dir(aliases).unwrap();
        fs::write(&path, "font_size = 20").unwrap();
        fs::hard_link(&path, &alias).unwrap();
        let startup = load_startup_config(&path);
        let current = ConfigRuntime::with_snapshot(startup.config);

        std::thread::scope(|scope| {
            let (sender, events) = watch_event_channel();
            let weak = Arc::downgrade(&sender);
            let watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
                }
            })
            .unwrap();
            let (changed, changes) = mpsc::channel();
            let current = &current;
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    &path,
                    current,
                    WatchPaths::default(),
                    Some(startup.observed),
                    ScriptWatchPaths::resolve,
                    |change| {
                        if change == ConfigChange::SCRIPTS {
                            // The startup notification follows the generation
                            // check and precedes the first inode probe.
                            assert_eq!(current.published.load().font_size, 20.0);
                            fs::write(&alias, "font_size = 24\nopacity = 0.7").unwrap();
                        }
                        let _ = changed.send(change);
                    },
                );
            });
            assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
            assert!(receive(&changes).settings_changed);
            let config = current.published.load();
            assert_eq!(config.font_size, 24.0);
            assert_eq!(config.opacity, 0.7);
            assert_eq!(config.reload, ConfigReload::Confirmed);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replacement_config_inode_attachment_catches_a_hard_link_save() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config");
        let path = base.join("config.toml");
        let aliases = dir.path().join("aliases");
        let staged = aliases.join("staged.toml");
        let alias = aliases.join("alias.toml");
        fs::create_dir(&base).unwrap();
        fs::create_dir(&aliases).unwrap();
        fs::write(&path, "font_size = 20").unwrap();
        let startup = load_startup_config(&path);
        let current = ConfigRuntime::with_snapshot(startup.config);
        let watcher = watch_config_dir(&path, |_| {}).unwrap();
        let (_sender, events) = watch_event_channel();
        let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
        state.config_observation = Some(startup.observed);
        let finish_probe = |state: &mut WatcherState| {
            let WatchMessage::ConfigInodeProbed(revision, inode) = receive(&state.events.receiver)
            else {
                panic!("expected config inode probe");
            };
            finish_config_inode_probe(state, &path, revision, inode);
        };
        state.config_inode.start(&path, &state.events);
        finish_probe(&mut state);
        assert_eq!(state.publication.deadline(), None);

        fs::write(&staged, "font_size = 22").unwrap();
        fs::hard_link(&staged, &alias).unwrap();
        fs::rename(&staged, &path).unwrap();
        let renamed =
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To))).add_path(path.clone());
        handle_fs_event(
            &mut state,
            &path,
            &base,
            &base.join("scripts"),
            &current,
            renamed,
            ConfigGeneration::read(&path),
        );
        let due = state.publication.deadline().unwrap();
        assert_eq!(
            handle_flush(&mut state, &path, &current, due),
            Some(ConfigChange::SETTINGS)
        );
        assert_eq!(current.published.load().font_size, 22.0);

        // The replacement is already live. Only handling the probe attaches
        // its inode watch, so the alias write produces no watched save event.
        state.config_inode.start(&path, &state.events);
        fs::write(&alias, "font_size = 24\nopacity = 0.7").unwrap();
        finish_probe(&mut state);
        let due = state
            .publication
            .deadline()
            .expect("catch up on the alias save");
        assert_eq!(
            handle_flush(&mut state, &path, &current, due),
            Some(ConfigChange::SETTINGS)
        );
        let config = current.published.load();
        assert_eq!(config.font_size, 24.0);
        assert_eq!(config.opacity, 0.7);
        assert_eq!(config.reload, ConfigReload::Confirmed);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chmod_between_rename_and_inode_attachment_defers_history_pruning() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let path = base.join("config.toml");
        let staged = base.join("staged.toml");
        let current = ConfigRuntime::with_config(Config {
            command_editor: crate::CommandEditorConfig {
                max_persistent_history_per_dir: 2_000,
                ..Default::default()
            },
            ..Config::default()
        });
        let watcher = watch_config_dir(&path, |_| {}).unwrap();
        let (_sender, events) = watch_event_channel();
        let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
        state.config_observation = Some(ConfigObservation::before_read(&path));

        fs::write(
            &staged,
            "opacity = 0.5\n[command_editor]\nmax_persistent_history_per_dir = 20",
        )
        .unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&staged, &path).unwrap();
        let renamed =
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To))).add_path(path.clone());
        handle_fs_event(
            &mut state,
            &path,
            base,
            &base.join("scripts"),
            &current,
            renamed,
            ConfigGeneration::read(&path),
        );
        state.config_inode.start(&path, &state.events);
        let WatchMessage::ConfigInodeProbed(revision, inode) = receive(&state.events.receiver)
        else {
            panic!("expected config inode probe");
        };

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        finish_config_inode_probe(&mut state, &path, revision, inode);
        let due = state.publication.deadline().unwrap();
        let change = handle_flush(&mut state, &path, &current, due).unwrap();
        assert_eq!(change.persistent_history_trim, None);
        let config = current.published.load();
        assert_eq!(config.reload, ConfigReload::Unconfirmed);
        assert_eq!(config.opacity, 0.5);
        assert_eq!(config.command_editor.max_persistent_history_per_dir, 2_000);
    }

    #[cfg(target_os = "linux")]
    fn config_history_attachment_test(
        path: &Path
    ) -> (SyntheticEvents<'_>, WatcherState, ConfigRuntime) {
        let current = ConfigRuntime::with_config(Config {
            command_editor: crate::CommandEditorConfig {
                max_persistent_history_per_dir: 2_000,
                ..Default::default()
            },
            ..Config::default()
        });
        let SyntheticWatcher {
            watcher,
            events,
            input,
            ..
        } = SyntheticWatcher::new(path);
        let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
        state.config_observation = Some(ConfigObservation::before_read(path));
        (input, state, current)
    }

    #[cfg(target_os = "linux")]
    fn write_config_history_reduction(path: &Path) {
        use std::os::unix::fs::PermissionsExt as _;

        fs::write(
            path,
            "opacity = 0.5\n[command_editor]\nmax_persistent_history_per_dir = 20",
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn chmod_before_config_inode_attachment(
        state: &mut WatcherState,
        path: &Path,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        state.config_inode.start(path, &state.events);
        let WatchMessage::ConfigInodeProbed(revision, inode) = receive(&state.events.receiver)
        else {
            panic!("expected config inode probe");
        };
        assert!(inode.is_some());
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        finish_config_inode_probe(state, path, revision, inode);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chmod_before_inode_attachment_preserves_unconfirmed_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let (_input, mut state, current) = config_history_attachment_test(&path);
        write_config_history_reduction(&path);
        handle_rescan(&mut state, &path, dir.path(), &current);

        chmod_before_config_inode_attachment(&mut state, &path);
        let due = state.publication.deadline().unwrap();
        let change = handle_flush(&mut state, &path, &current, due).unwrap();
        assert_eq!(change.persistent_history_trim, None);
        let config = current.published.load();
        assert_eq!(config.reload, ConfigReload::Unconfirmed);
        assert_eq!(config.opacity, 0.5);
        assert_eq!(config.command_editor.max_persistent_history_per_dir, 2_000);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inaccessible_config_path_during_inode_attachment_preserves_unconfirmed_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config");
        let hidden = dir.path().join("hidden");
        let path = base.join("config.toml");
        let (_input, mut state, current) = config_history_attachment_test(&path);
        write_config_history_reduction(&path);
        handle_rescan(&mut state, &path, &base, &current);
        let due = state.publication.deadline().unwrap();
        let change = handle_flush(&mut state, &path, &current, due).unwrap();
        assert_eq!(change.persistent_history_trim, None);
        assert_eq!(current.published.load().reload, ConfigReload::Unconfirmed);

        state.config_inode.start(&path, &state.events);
        let WatchMessage::ConfigInodeProbed(revision, inode) = receive(&state.events.receiver)
        else {
            panic!("expected config inode probe");
        };
        // Moving the directory blocks lookup even for users who can bypass
        // file permissions. The probe already holds the file open.
        fs::rename(&base, &hidden).unwrap();
        finish_config_inode_probe(&mut state, &path, revision, inode);
        fs::rename(&hidden, &base).unwrap();
        let generation = ConfigGeneration::read(&path).unwrap();
        assert!(state.config_inode.matches_watch(revision, &generation));

        let change = state
            .publication
            .deadline()
            .and_then(|due| handle_flush(&mut state, &path, &current, due));
        assert_eq!(
            change.and_then(|change| change.persistent_history_trim),
            None
        );
        let config = current.published.load();
        assert_eq!(config.reload, ConfigReload::Unconfirmed);
        assert_eq!(config.opacity, 0.5);
        assert_eq!(config.command_editor.max_persistent_history_per_dir, 2_000);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chmod_before_inode_attachment_does_not_confirm_a_failed_flush() {
        for visible_during_flush in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let staged = dir.path().join("staged.toml");
            fs::write(&path, "opacity = 0.7").unwrap();
            let (_input, mut state, current) = config_history_attachment_test(&path);
            let due = Instant::now();
            state.publication.saved(
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                ConfigGeneration::read(&path),
                due,
            );
            write_config_history_reduction(&staged);
            if visible_during_flush {
                // The queued close belongs to the previous inode.
                fs::rename(&staged, &path).unwrap();
            } else {
                // The path cannot supply a stamp when the rescan read fails.
                fs::remove_file(&path).unwrap();
                state.publication.rescan(due);
            }
            assert_eq!(handle_flush(&mut state, &path, &current, due), None);
            assert_eq!(state.publication.deadline(), None);
            if !visible_during_flush {
                fs::rename(&staged, &path).unwrap();
            }

            chmod_before_config_inode_attachment(&mut state, &path);
            let change = state
                .publication
                .deadline()
                .and_then(|due| handle_flush(&mut state, &path, &current, due));
            assert_eq!(
                change.and_then(|change| change.persistent_history_trim),
                None
            );
            assert_eq!(
                current
                    .published
                    .load()
                    .command_editor
                    .max_persistent_history_per_dir,
                2_000
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chmod_before_inode_attachment_does_not_confirm_an_unreadable_rename() {
        for rename_link in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("config");
            let hidden = dir.path().join("hidden");
            let path = base.join("config.toml");
            let staged = base.join("staged.toml");
            let target = base.join("target.toml");
            let (_input, mut state, current) = config_history_attachment_test(&path);
            write_config_history_reduction(&staged);
            if rename_link {
                let staged_link = base.join("staged-link");
                symlink(&target, &staged_link).unwrap();
                fs::rename(staged_link, &path).unwrap();
            } else {
                fs::rename(&staged, &path).unwrap();
                fs::rename(&base, &hidden).unwrap();
            }
            // Sample the event while its target cannot be resolved. The
            // rename can reach the watcher after the target is visible.
            let generation = ConfigGeneration::read(&path);
            assert!(generation.is_none());
            if rename_link {
                fs::rename(staged, target).unwrap();
            } else {
                fs::rename(hidden, &base).unwrap();
            }
            let renamed = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(path.clone());
            handle_fs_event(
                &mut state,
                &path,
                &base,
                &base.join("scripts"),
                &current,
                renamed,
                generation,
            );

            chmod_before_config_inode_attachment(&mut state, &path);
            let due = state.publication.deadline().unwrap();
            let change = handle_flush(&mut state, &path, &current, due);
            assert_eq!(
                change.and_then(|change| change.persistent_history_trim),
                None
            );
            assert_eq!(
                current
                    .published
                    .load()
                    .command_editor
                    .max_persistent_history_per_dir,
                2_000
            );
            if rename_link {
                assert!(change.unwrap().settings_changed);
                let config = current.published.load();
                assert_eq!(config.reload, ConfigReload::Unconfirmed);
                assert_eq!(config.opacity, 0.5);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn config_write_invalidates_a_queued_startup_catch_up() {
        let base = Path::new("config");
        let path = base.join("config.toml");
        let paths = WatchPaths::default();
        let event = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(path.clone());
        let impact = classify_watch_event(&event, &paths, &path, base, &base.join("scripts"));
        let due = Instant::now();
        let mut publication = ConfigPublication::default();
        publication.catch_up(due);

        record_config_publication(&mut publication, due, &event, None, &impact, &path, &paths);

        assert_eq!(publication.deadline(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_attaches_after_startup_and_waits_for_the_split_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/config.toml");
        let scripts = path.with_file_name("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let script = scripts.join("local.lua");
        std::fs::write(&script, "return 'startup'").unwrap();
        std::fs::write(&path, "opacity = 0.5").unwrap();

        let startup = load_startup_config(&path);
        let current = ConfigRuntime::with_snapshot(startup.config);
        let initial = current.published.load_full();

        // Lose both events in the gap between the startup load and attachment.
        let mut writer = std::fs::File::create(&path).unwrap();
        write!(writer, "opacity = 0.7").unwrap();
        std::fs::remove_file(&script).unwrap();

        std::thread::scope(|scope| {
            let (sender, events) = watch_event_channel();
            let weak = Arc::downgrade(&sender);
            let watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
                }
            })
            .unwrap();
            let watcher = SyntheticWatcher {
                watcher,
                events,
                input: SyntheticEvents {
                    config_path: &path,
                    sender,
                },
                startup: Some(startup.observed),
            };
            let (input, changes) = watcher.start(scope, &current);
            assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
            assert!(
                utils41::lua_scripts::list_lua_scripts(&scripts)
                    .unwrap()
                    .files
                    .is_empty()
            );

            // The script event gives the forced flush a notification even if
            // the catch-up read correctly declines to publish.
            input.report(
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                &script,
            );
            input.flush();
            assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
            assert!(Arc::ptr_eq(&initial, &current.published.load_full()));

            write!(writer, "\nfont_size = 29").unwrap();
            drop(writer);
            let change = receive(&changes);
            assert!(change.settings_changed);
            let updated = current.published.load();
            assert_eq!(updated.opacity, 0.7);
            assert_eq!(updated.font_size, 29.0);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_combines_settings_and_script_changes_but_identifies_catalog_results() {
        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let script = base.path().join("scripts/command.lua");
        let catalog = base.path().join("catalog.json");
        let current = ConfigRuntime::with_config(Config::default());
        let watcher = SyntheticWatcher::new(&path);
        std::fs::write(&catalog, r#"{"command":"example"}"#).unwrap();
        std::fs::write(
            &path,
            format!(
                "[command_editor]\ncompletion_files = [{}]",
                toml::Value::try_from(&catalog).unwrap()
            ),
        )
        .unwrap();
        let saved = EventKind::Access(AccessKind::Close(AccessMode::Write));
        watcher.input.report(saved, &path);
        watcher.input.report(saved, &script);
        watcher.input.flush();

        std::thread::scope(|scope| {
            let (_input, changes) = watcher.start(scope, &current);
            assert_eq!(
                receive(&changes),
                ConfigChange {
                    scripts_changed: true,
                    ..ConfigChange::SETTINGS
                }
            );
            assert_eq!(receive(&changes), ConfigChange::CATALOGS);
            let config = current.lock();
            let entries = &config
                .as_ref()
                .unwrap()
                .config
                .command_editor
                .command_completions;
            assert_eq!(entries[0].command, "example");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn script_edits_and_deletions_notify_while_watch_path_resolution_is_stalled() {
        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let script = base.path().join("scripts").join("script.lua");
        let current = ConfigRuntime::with_config(Config::default());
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
            receive(&start);

            for kind in [
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                EventKind::Remove(RemoveKind::File),
            ] {
                input.report(kind, &script);
                input.flush();
                assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
            }
            drop(release);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn config_reloads_while_an_external_directory_update_is_pending() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let base = root.join("config");
        let path = base.join("config.toml");
        let scripts = base.join("scripts");
        let external = root.join("external");
        let catalog = external.join("commands.json");
        let script = external.join("example.lua");
        fs::create_dir_all(&scripts).unwrap();
        fs::create_dir(&external).unwrap();
        fs::write(&script, "return true").unwrap();
        symlink(&script, scripts.join("example.lua")).unwrap();
        let original = format!(
            "opacity = 0.5\n[command_editor]\ncompletion_files = ['{}']",
            catalog.display(),
        );
        fs::write(&path, original).unwrap();
        let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
        let watcher = watch_config_dir(&path, |_| {}).unwrap();
        let (_sender, events) = watch_event_channel();
        let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
        refresh_watches(&mut state.paths, &mut state.watcher, &path, &current);
        state
            .paths
            .completions
            .insert(catalog.clone(), completion_watch_paths(&catalog));
        state.script_scan.requested = false;
        assert!(apply_script_paths(
            &mut state,
            &path,
            &scripts,
            &current,
            ScriptWatchPaths::resolve(&scripts)
        ));

        let receive_update = |events: &WatchEvents| loop {
            if let WatchMessage::ExternalDirectoriesUpdated(result) = receive(&events.receiver) {
                break result;
            }
        };
        state.external_watches.start_pending(&state.events);
        let directories = BTreeSet::from([external.clone()]);
        assert!(state.external_watches.awaiting(&directories));

        fs::write(&path, "opacity = 0.7").unwrap();
        let saved = Event::new(EventKind::Access(AccessKind::Close(AccessMode::Write)))
            .add_path(path.clone());
        handle_fs_event(
            &mut state,
            &path,
            &base,
            &scripts,
            &current,
            saved,
            ConfigGeneration::read(&path),
        );
        let due = state.publication.deadline().unwrap();
        assert_eq!(
            handle_flush(&mut state, &path, &current, due),
            Some(ConfigChange::SETTINGS)
        );
        assert_eq!(current.published.load().opacity, 0.7);
        assert!(!state.paths.completions.contains_key(&catalog));

        let pending = receive_update(&state.events);
        fs::rename(&external, root.join("retired")).unwrap();
        fs::create_dir(&external).unwrap();
        let replaced = Event::new(EventKind::Create(CreateKind::Folder)).add_path(external);
        handle_fs_event(&mut state, &path, &base, &scripts, &current, replaced, None);
        finish_external_directory_update(&mut state, &current, pending);
        assert!(state.external_watches.awaiting(&directories));

        state.external_watches.start_pending(&state.events);
        let replacement = receive_update(&state.events);
        finish_external_directory_update(&mut state, &current, replacement);
        assert!(!state.external_watches.awaiting(&directories));
        fs::write(&script, "return false").unwrap();
        loop {
            if let WatchMessage::ExternalDirectoryEvent(Ok(event)) = receive(&state.events.receiver)
                && event.paths == [script.clone()]
            {
                break;
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn catalog_saves_reload_across_directory_watch_handoffs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let base = root.join("config");
        let path = base.join("config.toml");
        let scripts = base.join("scripts");
        let external = root.join("external");
        let target = external.join("config.toml");
        let catalog = external.join("commands.json");
        let staged = base.join("staged.toml");
        fs::create_dir(&external).unwrap();
        fs::write(&target, "").unwrap();
        fs::write(&catalog, r#"{"command":"initial"}"#).unwrap();

        let current = ConfigRuntime::with_config(Config {
            command_editor: crate::CommandEditorConfig {
                completion_files: vec![catalog.clone()],
                ..Default::default()
            },
            ..Config::default()
        });
        let watcher = watch_config_dir(&path, |_| {}).unwrap();
        fs::write(&path, "").unwrap();
        let (_sender, events) = watch_event_channel();
        let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
        refresh_watches(&mut state.paths, &mut state.watcher, &path, &current);
        state
            .paths
            .completions
            .insert(catalog.clone(), completion_watch_paths(&catalog));
        update_external_watches(&mut state, &path, &current);

        let update_directories = |state: &mut WatcherState| {
            state.external_watches.start_pending(&state.events);
            loop {
                if let WatchMessage::ExternalDirectoriesUpdated(result) =
                    receive(&state.events.receiver)
                {
                    finish_external_directory_update(state, &current, result);
                    break;
                }
            }
        };
        let check_catalog = |state: &mut WatcherState, command: &str| {
            while has_work(&state.loads) {
                state.loads.start_pending(
                    &state.paths.completions,
                    Instant::now() + TEST_TIMEOUT,
                    read_catalog,
                );
                loop {
                    if let WatchMessage::CatalogLoaded(result) = receive(&state.events.receiver) {
                        handle_catalog_result(state, &path, &current, result);
                        break;
                    }
                }
            }
            assert_eq!(
                current.published.load().command_editor.command_completions[0].command,
                command
            );
        };
        let report_config_rename = |state: &mut WatcherState| {
            let renamed = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(path.clone());
            handle_fs_event(
                state,
                &path,
                &base,
                &scripts,
                &current,
                renamed,
                ConfigGeneration::read(&path),
            );
        };
        update_directories(&mut state);
        check_catalog(&mut state, "initial");

        // Hold the external save notification until the config watch takes
        // over.
        symlink(&target, &staged).unwrap();
        fs::rename(&staged, &path).unwrap();
        fs::write(&catalog, r#"{"command":"main"}"#).unwrap();
        let queued_save = loop {
            if let WatchMessage::ExternalDirectoryEvent(Ok(event)) = receive(&state.events.receiver)
                && event.kind == EventKind::Access(AccessKind::Close(AccessMode::Write))
                && event.paths == [catalog.clone()]
            {
                break event;
            }
        };
        report_config_rename(&mut state);
        assert!(state.paths.external_config_dirs.contains(&external));
        handle_external_directory_event(&mut state, &path, &base, &scripts, queued_save);
        assert_eq!(state.catalog_events.deadline(), None);
        update_directories(&mut state);
        check_catalog(&mut state, "main");

        // Save after the config watch detaches and before the worker attaches.
        fs::write(&staged, "").unwrap();
        fs::rename(&staged, &path).unwrap();
        report_config_rename(&mut state);
        assert!(!state.paths.external_config_dirs.contains(&external));
        fs::write(&catalog, r#"{"command":"worker"}"#).unwrap();
        update_directories(&mut state);
        check_catalog(&mut state, "worker");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn late_close_on_replaced_catalog_preserves_the_directory_handoff_reload() {
        for load_started in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("config");
            let path = base.join("config.toml");
            let external = dir.path().join("external");
            let target = external.join("config.toml");
            let catalog = external.join("commands.json");
            fs::create_dir(&external).unwrap();
            fs::write(&target, "").unwrap();
            fs::write(&catalog, r#"{"command":"old"}"#).unwrap();
            let watcher = watch_config_dir(&path, |_| {}).unwrap();
            symlink(&target, &path).unwrap();
            let current = ConfigRuntime::with_config(Config {
                command_editor: crate::CommandEditorConfig {
                    completion_files: vec![catalog.clone()],
                    ..Default::default()
                },
                ..Config::default()
            });
            let (_sender, events) = watch_event_channel();
            let mut state =
                initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
            refresh_watches(&mut state.paths, &mut state.watcher, &path, &current);
            state
                .paths
                .completions
                .insert(catalog.clone(), completion_watch_paths(&catalog));
            update_external_watches(&mut state, &path, &current);
            assert!(state.paths.external_config_dirs.contains(&external));

            let writer = fs::OpenOptions::new().write(true).open(&catalog).unwrap();
            let listener = InodeListener::Catalog(catalog.clone());
            state
                .paths
                .inodes
                .request(listener.clone(), InodeFile::open(&catalog));
            finish_inode_watch_jobs(&mut state);

            let staged_config = base.join("staged.toml");
            fs::write(&staged_config, "").unwrap();
            fs::rename(staged_config, &path).unwrap();
            let renamed = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(path.clone());
            handle_fs_event(
                &mut state,
                &path,
                &base,
                &base.join("scripts"),
                &current,
                renamed,
                ConfigGeneration::read(&path),
            );
            let directories = BTreeSet::from([external.clone()]);
            assert!(!state.paths.external_config_dirs.contains(&external));
            assert!(state.external_watches.awaiting(&directories));
            let staged_catalog = external.join("staged.json");
            fs::write(&staged_catalog, r#"{"command":"replacement"}"#).unwrap();
            fs::rename(staged_catalog, &catalog).unwrap();
            drop(writer);
            let late_close = loop {
                if let WatchMessage::BusyInodeEvent(Ok(event)) = receive(&state.events.receiver)
                    && event.kind == EventKind::Access(AccessKind::Close(AccessMode::Write))
                {
                    break event;
                }
            };
            let listeners = state
                .paths
                .inodes
                .listeners(Some(late_close.user_data().unwrap()));
            let [(watched, identity)] = listeners.as_slice() else {
                panic!("expected a close for the old catalog inode");
            };
            assert_eq!(watched, &listener);
            assert!(!identity.matches_path(&catalog));

            state.external_watches.start_pending(&state.events);
            let WatchMessage::ExternalDirectoriesUpdated(result) = receive(&state.events.receiver)
            else {
                panic!("expected the catalog directory handoff");
            };
            finish_external_directory_update(&mut state, &current, result);
            assert!(!state.external_watches.awaiting(&directories));
            if load_started {
                state
                    .loads
                    .start_pending(&state.paths.completions, Instant::now(), read_catalog);
                let WatchMessage::CatalogLoaded(result) = receive(&state.events.receiver) else {
                    panic!("expected the handoff to resolve the catalog path");
                };
                assert!(!handle_catalog_result(&mut state, &path, &current, result));
                // Leave the read result queued until after handling the close.
                state
                    .loads
                    .start_pending(&state.paths.completions, Instant::now(), read_catalog);
            }
            handle_busy_inode_event(&mut state, Ok(late_close));
            while has_work(&state.loads) {
                state.loads.start_pending(
                    &state.paths.completions,
                    Instant::now() + TEST_TIMEOUT,
                    read_catalog,
                );
                if let WatchMessage::CatalogLoaded(result) = receive(&state.events.receiver) {
                    handle_catalog_result(&mut state, &path, &current, result);
                }
            }
            let config = current.published.load();
            let command = config
                .command_editor
                .command_completions
                .first()
                .map(|entry| entry.command.as_str());
            assert_eq!(command, Some("replacement"), "load started: {load_started}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn current_inode_close_during_unconditional_catalog_retry_publishes_the_catalog() {
        use super::catalog_loads::CatalogLoad;

        fn load_at_deadline(state: &mut WatcherState) -> CatalogResult {
            let due = state
                .loads
                .next_check_at()
                .expect("expected a catalog read");
            state
                .loads
                .start_pending(&state.paths.completions, due, read_catalog);
            loop {
                if let WatchMessage::CatalogLoaded(result) = receive(&state.events.receiver) {
                    return result;
                }
            }
        }

        // Eight retries exhaust the backoff. Also cover a retry that would
        // otherwise defer the read beyond the close's debounce deadline.
        for retries in [8, 1] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config/config.toml");
            let catalog = path.with_file_name("commands.json");
            let alias = dir.path().join("draft.json");
            let watcher = watch_config_dir(&path, |_| {}).unwrap();
            let mut writer = fs::File::create(&alias).unwrap();
            write!(writer, r#"{{"command":"completed"}}"#).unwrap();
            fs::hard_link(&alias, &catalog).unwrap();

            let mut config = Config::default();
            config.command_editor.completion_files.push(catalog.clone());
            let current = ConfigRuntime::with_config(config);
            let (_sender, events) = watch_event_channel();
            let mut state =
                initialize_watcher(watcher, events, WatchPaths::default(), &current, false);

            let resolved = load_at_deadline(&mut state);
            assert!(matches!(&resolved.2, CatalogLoad::Resolved(_)));
            assert!(!handle_catalog_result(
                &mut state, &path, &current, resolved
            ));
            for attempt in 0..retries {
                let busy = load_at_deadline(&mut state);
                assert!(matches!(&busy.2, CatalogLoad::Busy(Some(_))));
                assert!(!handle_catalog_result(&mut state, &path, &current, busy));
                if attempt == 0 {
                    finish_inode_watch_jobs(&mut state);
                }
            }

            // Handle the close while the busy result is still in flight.
            let busy = load_at_deadline(&mut state);
            assert!(matches!(&busy.2, CatalogLoad::Busy(Some(_))));
            drop(writer);
            let closed = loop {
                if let WatchMessage::BusyInodeEvent(Ok(event)) = receive(&state.events.receiver)
                    && event.kind == EventKind::Access(AccessKind::Close(AccessMode::Write))
                {
                    break event;
                }
            };
            handle_busy_inode_event(&mut state, Ok(closed));
            let latest_close_deadline = Instant::now() + WATCH_DEBOUNCE;
            assert_eq!(state.loads.next_check_at(), None);
            assert!(!handle_catalog_result(&mut state, &path, &current, busy));
            let due = state
                .loads
                .next_check_at()
                .expect("close must leave a follow-up read");
            assert!(due <= latest_close_deadline);

            let ready = load_at_deadline(&mut state);
            assert!(handle_catalog_result(&mut state, &path, &current, ready));
            assert_eq!(
                current.published.load().command_editor.command_completions[0].command,
                "completed"
            );
            assert!(!has_work(&state.loads));
        }
    }

    #[test]
    fn script_edits_and_deletions_settle_independently_of_continuous_saves() {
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
        let WatchMessage::ScriptCreationChecked(path, result) = receive(&channel.receiver) else {
            panic!("expected script creation result");
        };
        assert!(matches!(
            events.finish_creation_check(&path, result),
            CreationCheck::Ready
        ));
        assert_eq!(events.deadline(), Some(deadline + WATCH_DEBOUNCE));
    }

    #[cfg(target_os = "linux")]
    fn finish_inode_watch_jobs(state: &mut WatcherState) {
        while state.paths.inodes.start_pending(&state.events) {
            if let WatchMessage::BusyInodeWatchFinished(result) = receive(&state.events.receiver) {
                finish_busy_inode_watch(state, result);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn removing_a_busy_script_symlink_retires_its_target_watch() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config");
        let config = base.join("config.toml");
        let scripts = base.join("scripts");
        let link = scripts.join("example.lua");
        let external = dir.path().join("external");
        let target = external.join("target.lua");
        let drafts = dir.path().join("drafts");
        let draft = drafts.join("writer");
        fs::create_dir_all(&scripts).unwrap();
        fs::create_dir(&external).unwrap();
        fs::create_dir(&drafts).unwrap();
        symlink(&target, &link).unwrap();

        let current = ConfigRuntime::default();
        let (sender, events) = watch_event_channel();
        let watch_sender = Arc::downgrade(&sender);
        let watcher = watch_config_dir(&config, move |message| {
            if let Some(sender) = watch_sender.upgrade() {
                let _ = sender.send(message);
            }
        })
        .unwrap();
        let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
        let apply_scan = |state: &mut WatcherState| {
            state.script_scan.requested = false;
            apply_script_paths(
                state,
                &config,
                &scripts,
                &current,
                ScriptWatchPaths::resolve(&scripts),
            )
        };
        assert!(apply_scan(&mut state));

        let mut writer = fs::File::create(&draft).unwrap();
        writeln!(writer, "return true").unwrap();
        fs::hard_link(draft, &target).unwrap();
        let creation = Event::new(EventKind::Create(CreateKind::File)).add_path(target.clone());
        handle_fs_event(
            &mut state, &config, &base, &scripts, &current, creation, None,
        );
        let due = Instant::now() + Duration::from_secs(60);
        let receive_check = |events: &WatchEvents| {
            loop {
                if let WatchMessage::ScriptCreationChecked(path, result) = receive(&events.receiver)
                {
                    break (path, result);
                }
            }
        };
        state
            .script_events
            .start_creation_checks(due, &state.events, confirm_creation);
        let (path, result) = receive_check(&state.events);
        assert_eq!(path, target);
        assert!(!handle_script_check_result(&mut state, path, result));
        finish_inode_watch_jobs(&mut state);
        let [(watched, _)] = state.paths.inodes.script_paths().try_into().unwrap();
        assert_eq!(watched, target);
        state
            .script_events
            .start_creation_checks(due, &state.events, confirm_creation);
        // Hold a completed check until the scan has retired this target.
        let (checked_path, checked_result) = receive_check(&state.events);

        fs::remove_file(&link).unwrap();
        let removal = loop {
            if let WatchMessage::Event(Ok(event), _) = receive(&state.events.receiver)
                && matches!(event.kind, EventKind::Remove(_))
                && event.paths == [link.clone()]
            {
                break event;
            }
        };
        handle_fs_event(
            &mut state, &config, &base, &scripts, &current, removal, None,
        );
        assert!(!apply_scan(&mut state));
        assert!(state.paths.inodes.script_paths().is_empty());
        finish_inode_watch_jobs(&mut state);
        assert_eq!(
            handle_flush(&mut state, &config, &current, due),
            Some(ConfigChange::SCRIPTS)
        );

        drop(writer);
        assert!(!handle_script_check_result(
            &mut state,
            checked_path,
            checked_result
        ));
        assert!(state.paths.inodes.script_paths().is_empty());
        let deadline = Instant::now() + QUIET_PERIOD;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Ok(message) = state.events.receiver.recv_timeout(remaining) else {
                break;
            };
            match message {
                WatchMessage::Event(Ok(event), generation) => {
                    handle_fs_event(
                        &mut state, &config, &base, &scripts, &current, event, generation,
                    );
                }
                WatchMessage::BusyInodeEvent(Ok(event)) => {
                    assert_ne!(
                        event.kind,
                        EventKind::Access(AccessKind::Close(AccessMode::Write))
                    );
                }
                WatchMessage::ScriptCreationChecked(path, result) => {
                    assert!(!handle_script_check_result(&mut state, path, result));
                }
                _ => {}
            }
        }
        assert_eq!(handle_flush(&mut state, &config, &current, due), None);
        assert_eq!(state.script_events.deadline(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn alias_closes_wake_busy_catalogs_and_scripts_after_timed_retries_end() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config");
        let path = base.join("config.toml");
        let scripts = base.join("scripts");
        let script = scripts.join("busy.lua");
        let catalog = base.join("busy.json");
        let aliases = dir.path().join("aliases");
        let script_alias = aliases.join("script-draft");
        let catalog_alias = aliases.join("catalog-draft");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::create_dir(&aliases).unwrap();
        let mut script_writer = std::fs::File::create(&script_alias).unwrap();
        let mut catalog_writer = std::fs::File::create(&catalog_alias).unwrap();
        std::fs::hard_link(&script_alias, &script).unwrap();
        std::fs::hard_link(&catalog_alias, &catalog).unwrap();

        let mut config = Config::default();
        config.command_editor.completion_files.push(catalog.clone());
        let current = ConfigRuntime::with_config(config);
        let (sender, events) = watch_event_channel();
        let weak = Arc::downgrade(&sender);
        let watcher = watch_config_dir(&path, move |message| {
            if let Some(sender) = weak.upgrade() {
                let _ = sender.send(message);
            }
        })
        .unwrap();
        let mut state = initialize_watcher(watcher, events, WatchPaths::default(), &current, false);
        let creation = Event::new(EventKind::Create(CreateKind::File)).add_path(script);
        handle_fs_event(&mut state, &path, &base, &scripts, &current, creation, None);

        // Advance through the actual retry decisions without sleeping.
        let due = Instant::now() + Duration::from_secs(60);
        for _ in 0..16 {
            let catalog_due = state.loads.next_check_at().is_some();
            let script_due = state.script_events.deadline().is_some();
            if !catalog_due && !script_due {
                break;
            }
            state
                .loads
                .start_pending(&state.paths.completions, due, read_catalog);
            state
                .script_events
                .start_creation_checks(due, &state.events, confirm_creation);
            let mut received_catalog = !catalog_due;
            let mut received_script = !script_due;
            while !received_catalog || !received_script {
                match receive(&state.events.receiver) {
                    WatchMessage::CatalogLoaded(result) => {
                        assert!(!handle_catalog_result(&mut state, &path, &current, result));
                        received_catalog = true;
                    }
                    WatchMessage::ScriptCreationChecked(path, result) => {
                        assert!(!handle_script_check_result(&mut state, path, result));
                        received_script = true;
                    }
                    _ => {}
                }
            }
            finish_inode_watch_jobs(&mut state);
        }
        assert!(!has_work(&state.loads));
        assert_eq!(state.script_events.deadline(), None);

        write!(script_writer, "return 'ready'").unwrap();
        write!(catalog_writer, r#"{{"command":"completed"}}"#).unwrap();
        drop(script_writer);
        drop(catalog_writer);

        let mut close_ids = BTreeSet::new();
        while close_ids.len() < 2 {
            let WatchMessage::BusyInodeEvent(Ok(event)) = receive(&state.events.receiver) else {
                continue;
            };
            if event.kind == EventKind::Access(AccessKind::Close(AccessMode::Write))
                && let Some(id) = event.user_data()
            {
                close_ids.insert(id);
                handle_busy_inode_event(&mut state, Ok(event));
            }
        }
        state
            .loads
            .start_pending(&state.paths.completions, due, read_catalog);
        state
            .script_events
            .start_creation_checks(due, &state.events, confirm_creation);
        let mut catalog_published = false;
        let mut script_changed = false;
        while !catalog_published || !script_changed {
            match receive(&state.events.receiver) {
                WatchMessage::CatalogLoaded(result) => {
                    catalog_published = handle_catalog_result(&mut state, &path, &current, result);
                }
                WatchMessage::ScriptCreationChecked(path, result) => {
                    script_changed = handle_script_check_result(&mut state, path, result);
                }
                _ => {}
            }
        }
        assert_eq!(
            current.published.load().command_editor.command_completions[0].command,
            "completed"
        );
        for id in close_ids {
            assert!(state.paths.inodes.listeners(Some(id)).is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stalled_script_creation_check_leaves_other_checks_and_saves_ready() {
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
            let WatchMessage::ScriptCreationChecked(path, result) = receive(&channel.receiver)
            else {
                panic!("expected script creation result");
            };
            (path, result)
        };
        let (path, result) = next_result();
        assert_eq!(path, ready);
        assert!(matches!(
            events.finish_creation_check(&path, result),
            CreationCheck::Ready
        ));
        record(&mut events, &blocked, EventKind::Remove(RemoveKind::File));
        assert!(events.flush(deadline));
        record(&mut events, &blocked, EventKind::Create(CreateKind::File));
        assert!(events.deadline().is_none());

        drop(release);
        let (path, result) = next_result();
        assert_eq!(path, blocked);
        assert!(matches!(
            events.finish_creation_check(&path, result),
            CreationCheck::Stale
        ));
        assert_eq!(events.deadline(), Some(deadline));
        events.start_creation_checks(deadline, &channel, |_| Ok(()));
        let (path, result) = next_result();
        assert_eq!(path, blocked);
        assert!(matches!(
            events.finish_creation_check(&path, result),
            CreationCheck::Ready
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn config_publishes_before_continuous_script_changes_settle() {
        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let script = base.path().join("scripts").join("command.lua");
        let current = ConfigRuntime::with_config(Config::default());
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
            assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.5);
            assert_eq!(receive(&changes), ConfigChange::SCRIPTS);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn coalesced_opens_cannot_reduce_retention_before_a_confirmed_save() {
        use crate::CommandEditorConfig;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let current = ConfigRuntime::with_config(Config {
            opacity: 0.7,
            font_size: 31.0,
            scrollback_lines: 50_000,
            command_editor: CommandEditorConfig {
                max_history: 1_000,
                max_persistent_history_per_dir: 2_000,
                ..Default::default()
            },
            ..Config::default()
        });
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
            assert_eq!(receive(&changes).persistent_history_trim, None,);
            {
                let config = current.lock();
                let config = &config.as_ref().unwrap().config;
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
            assert_eq!(receive(&changes).persistent_history_trim, Some(90),);
            {
                let config = current.lock();
                let config = &config.as_ref().unwrap().config;
                assert_eq!(config.scrollback_lines, 15_000);
                assert_eq!(config.font_size, 26.0);
                assert_eq!(config.command_editor.max_history, 80);
                assert_eq!(config.command_editor.max_persistent_history_per_dir, 90);
            }

            let staged = base.path().join("staged.toml");
            std::fs::write(&staged, "scrollback_lines = 12000").unwrap();
            std::fs::rename(staged, &path).unwrap();
            report(EventKind::Modify(ModifyKind::Name(RenameMode::To)));
            assert_eq!(receive(&changes).persistent_history_trim, None,);
            assert_eq!(
                current.lock().as_ref().unwrap().config.scrollback_lines,
                12_000
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn queued_save_does_not_confirm_a_later_in_place_write() {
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
                let current = ConfigRuntime::with_config(load_from(&path).unwrap().resolve(None));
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
                    receive(&changes);
                    {
                        let config = current.lock();
                        let config = &config.as_ref().unwrap().config;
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
                    receive(&changes);
                    let config = current.lock();
                    let config = &config.as_ref().unwrap().config;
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

        use notify::event::MetadataKind;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let watcher = SyntheticWatcher::new(&path);
        let current = ConfigRuntime::with_config(Config {
            opacity: 0.7,
            scrollback_lines: 50_000,
            command_editor: crate::CommandEditorConfig {
                max_persistent_history_per_dir: 2_000,
                ..Default::default()
            },
            ..Config::default()
        });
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
            assert_eq!(receive(&changes).persistent_history_trim, None);
            assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.7);
            drop(writer);
            assert_eq!(receive(&changes).persistent_history_trim, None);
            {
                let config = current.lock();
                let config = &config.as_ref().unwrap().config;
                assert_eq!(config.reload, ConfigReload::Unconfirmed);
                assert_eq!(config.opacity, 0.5);
                assert_eq!(config.scrollback_lines, 50_000);
                assert_eq!(config.command_editor.max_persistent_history_per_dir, 2_000);
            }

            input.report(save, &path);
            assert_eq!(receive(&changes).persistent_history_trim, Some(20));
            let config = current.lock();
            let config = &config.as_ref().unwrap().config;
            assert_eq!(config.reload, ConfigReload::Confirmed);
            assert_eq!(config.scrollback_lines, 1_000);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rescan_invalidates_queued_save_confirmation() {
        use notify::event::Flag;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        let current = ConfigRuntime::with_config(Config {
            scrollback_lines: 50_000,
            ..Config::default()
        });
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
            receive(&changes);
            {
                let config = current.lock();
                let config = &config.as_ref().unwrap().config;
                assert_eq!(config.background_opacity, 0.7);
                assert_eq!(config.scrollback_lines, 50_000);
            }

            drop(draft);
            input.report(save, &path);
            receive(&changes);
            assert_eq!(
                current.lock().as_ref().unwrap().config.scrollback_lines,
                1_000
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_recovers_after_config_is_replaced_with_a_fifo() {
        with_watched_config("fifo-replacement", |path, current, changes| {
            std::fs::write(path, "font_size = 31").unwrap();
            receive(changes);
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
                changes.recv_timeout(QUIET_PERIOD),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            assert_eq!(current.lock().as_ref().unwrap().config.font_size, 31.0);

            let replacement = path.with_file_name("staged-config");
            std::fs::write(&replacement, "font_size = 32").unwrap();
            std::fs::rename(replacement, path).unwrap();
            receive(changes);
            assert_eq!(current.lock().as_ref().unwrap().config.font_size, 32.0);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_config_inode_watch_waits_for_alias_writers_and_follows_replacements() {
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
                    changes.recv_timeout(QUIET_PERIOD),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                drop(fs::OpenOptions::new().write(true).open(&alias).unwrap());
                assert_eq!(
                    changes.recv_timeout(QUIET_PERIOD),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                assert_eq!(current.lock().as_ref().unwrap().config.font_size, 23.0);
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
                    changes.recv_timeout(QUIET_PERIOD),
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
        with_watched_config("replace-directory", |path, current, changes| {
            let mut draft = std::fs::File::create(path).unwrap();
            assert_eq!(
                changes.recv_timeout(QUIET_PERIOD),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            writeln!(draft, "font_size = 23").unwrap();
            assert_eq!(
                changes.recv_timeout(QUIET_PERIOD),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            writeln!(draft, "opacity = 0.7").unwrap();
            drop(draft);
            receive(changes);
            assert_eq!(current.lock().as_ref().unwrap().config.font_size, 23.0);
            assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.7);

            let base = path.parent().unwrap();
            let staged = base.with_file_name("staged");
            std::fs::create_dir(&staged).unwrap();
            std::fs::write(staged.join("config.toml"), "font_size = 28").unwrap();
            std::fs::rename(base, base.with_file_name("retired")).unwrap();
            std::fs::rename(staged, base).unwrap();
            receive(changes);
            assert_eq!(current.lock().as_ref().unwrap().config.font_size, 28.0);
            for size in [33, 34] {
                std::fs::write(path, format!("font_size = {size}")).unwrap();
                receive(changes);
                assert_eq!(
                    current.lock().as_ref().unwrap().config.font_size,
                    size as f32
                );
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replacing_the_config_ancestor_preserves_config_and_script_watches() {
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
                receive(changes);
                while changes.recv_timeout(QUIET_PERIOD).is_ok() {}
                {
                    let current = current.lock();
                    let config = &current.as_ref().unwrap().config;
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
                    receive(changes);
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
            if commands(&current.lock().as_ref().unwrap().config) != ["old-a", "old-b"] {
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
            receive(changes);
            assert_eq!(
                commands(&current.lock().as_ref().unwrap().config),
                ["old-a", "new-b"]
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_waits_for_a_new_script_to_finish_writing() {
        with_watched_config_setup(
            "script-split-save",
            |path| std::fs::create_dir_all(path.with_file_name("scripts")).unwrap(),
            |path, _, changes, _| {
                let script = path.with_file_name("scripts").join("example.lua");
                let mut draft = std::fs::File::create(&script).unwrap();
                writeln!(draft, "local value = 'first'").unwrap();
                assert_eq!(
                    changes.recv_timeout(QUIET_PERIOD),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                writeln!(draft, "return value").unwrap();
                drop(draft);
                receive(changes);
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

                receive(changes);
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_watcher_notifies_about_completed_script_links_independently() {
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
                    changes.recv_timeout(QUIET_PERIOD),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                let ready = staged.join("ready.lua");
                std::fs::write(&ready, "return 'ready'").unwrap();
                std::fs::hard_link(ready, path.with_file_name("scripts").join("ready.lua"))
                    .unwrap();
                receive(changes);

                writeln!(draft, "return value").unwrap();
                drop(draft);
                receive(changes);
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
                receive(changes);
                let external = external_dir(path);
                let target = external.join("example.lua");
                for text in ["return 'first'", "return 'second'"] {
                    let replacement = external.join("replacement");
                    std::fs::write(&replacement, text).unwrap();
                    std::fs::rename(&replacement, &target).unwrap();
                    receive(changes);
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
                receive(changes);
                let root = path.parent().unwrap().parent().unwrap();
                let routing = root.join("routing");
                std::fs::rename(&routing, root.join("retired")).unwrap();
                std::fs::rename(root.join("next"), routing).unwrap();
                receive(changes);

                // Let any notifications from the replacement settle before
                // checking that the new external target is watched.
                while changes.recv_timeout(QUIET_PERIOD).is_ok() {}
                std::fs::write(root.join("new/example.lua"), "return false").unwrap();
                receive(changes);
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
                receive(changes);
                let workspace = workspace(path);
                let project = workspace.join("project");
                std::fs::rename(&project, workspace.join("retired")).unwrap();
                std::fs::rename(workspace.join("staged"), &project).unwrap();
                receive(changes);

                while changes.recv_timeout(QUIET_PERIOD).is_ok() {}
                let script = project.join("settings/local/scripts/example.lua");
                std::fs::write(script, "return 42").unwrap();
                receive(changes);
            },
        );
    }

    fn with_watched_config(
        name: &str,
        exercise: impl FnOnce(&Path, &ConfigRuntime, &mpsc::Receiver<()>),
    ) {
        with_watched_config_events(name, |path, current, changes, _| {
            exercise(path, current, changes);
        });
    }

    fn with_watched_config_events(
        name: &str,
        exercise: impl FnOnce(&Path, &ConfigRuntime, &mpsc::Receiver<()>, &Mutex<()>),
    ) {
        with_watched_config_setup(name, |_| {}, exercise);
    }

    fn with_watched_config_setup(
        name: &str,
        setup: impl FnOnce(&Path),
        exercise: impl FnOnce(&Path, &ConfigRuntime, &mpsc::Receiver<()>, &Mutex<()>),
    ) {
        let root = tempfile::Builder::new()
            .prefix(&format!("term41-{name}-"))
            .tempdir()
            .unwrap();
        let base = root.path().join("config");
        let path = base.join("config.toml");
        setup(&path);
        let current = ConfigRuntime::default();
        with_native_watcher(
            &path,
            &current,
            |paths, watcher| {
                paths.refresh(watcher, &path, None);
                current.publish(
                    &mut current.lock(),
                    LiveConfig::new(load_startup_config(&path).config),
                );
            },
            |changes, delivery| exercise(&path, &current, &changes, delivery),
        );
    }

    fn with_native_watcher(
        path: &Path,
        current: &ConfigRuntime,
        setup: impl FnOnce(&mut WatchPaths, &mut RecommendedWatcher),
        exercise: impl FnOnce(mpsc::Receiver<()>, &Mutex<()>),
    ) {
        let delivery = Arc::new(Mutex::new(()));
        std::thread::scope(|scope| {
            // Dropping the sender must stop the worker even when a test panics.
            let (sender, events) = watch_event_channel();
            let weak = Arc::downgrade(&sender);
            let event_delivery = delivery.clone();
            let mut watcher = watch_config_dir(path, move |message| {
                let _delivery = event_delivery.lock();
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
                }
            })
            .unwrap();
            let mut paths = WatchPaths::default();
            setup(&mut paths, &mut watcher);
            let (changed, changes) = mpsc::channel();
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    path,
                    current,
                    paths,
                    None,
                    ScriptWatchPaths::resolve,
                    |_| {
                        let _ = changed.send(());
                    },
                );
            });
            exercise(changes, &delivery);
        });
    }

    #[track_caller]
    fn wait_for_config(
        current: &ConfigRuntime,
        changes: &mpsc::Receiver<()>,
        expected: &str,
        matches: impl Fn(&ConfigSnapshot) -> bool,
    ) {
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for {expected}");
            };
            if let Err(error) = changes.recv_timeout(remaining) {
                panic!("waiting for {expected}: {error}");
            }
            if matches(&current.lock().as_ref().unwrap().config) {
                return;
            }
        }
    }

    #[cfg(unix)]
    #[track_caller]
    fn wait_for_catalog_command(
        current: &ConfigRuntime,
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
        current: &ConfigRuntime,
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
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
        let key = KeySpec::Char('w');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let binding = || {
            current
                .lock()
                .as_ref()
                .unwrap()
                .config
                .keybindings
                .lookup_key(&key, mods)
        };
        assert_eq!(binding(), Some(crate::keybindings::Action::CloseActiveTab));

        std::fs::write(
            &path,
            r#"keybindings = [{ keys = "Ctrl+Shift+W", action = "typo" }]"#,
        )
        .unwrap();

        assert_eq!(
            publish_config(
                &current,
                &path,
                &mut CompletionCatalogs::default(),
                load_from(&path),
                ReloadStatus::Confidence(ConfigReload::Confirmed),
            ),
            Some(ConfigChange::SETTINGS)
        );
        assert_eq!(binding(), None);
    }

    #[test]
    fn reloading_merge_keybindings_merges_and_unbinds_defaults() {
        use crate::keybindings::Action;
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let lookup = |key: char, mods: KeyModifiers| {
            current
                .lock()
                .as_ref()
                .unwrap()
                .config
                .keybindings
                .lookup_key(&KeySpec::Char(key), mods)
        };

        std::fs::write(
            &path,
            r#"
merge_keybindings = true
keybindings = [
    { keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" },
    { keys = "Ctrl+Shift+W", action = "None" },
]
"#,
        )
        .unwrap();
        assert_eq!(
            publish_config(
                &current,
                &path,
                &mut CompletionCatalogs::default(),
                load_from(&path),
                ReloadStatus::Confidence(ConfigReload::Confirmed),
            ),
            Some(ConfigChange::SETTINGS)
        );
        assert_eq!(lookup('f', ctrl_alt), Some(Action::JumpToPreviousFailed));
        assert_eq!(lookup('w', ctrl_shift), None);
        assert_eq!(lookup('c', ctrl_shift), Some(Action::Copy));

        std::fs::write(
            &path,
            r#"
merge_keybindings = false
keybindings = [{ keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" }]
"#,
        )
        .unwrap();
        assert_eq!(
            publish_config(
                &current,
                &path,
                &mut CompletionCatalogs::default(),
                load_from(&path),
                ReloadStatus::Confidence(ConfigReload::Confirmed),
            ),
            Some(ConfigChange::SETTINGS)
        );
        assert_eq!(lookup('f', ctrl_alt), Some(Action::JumpToPreviousFailed));
        assert_eq!(lookup('c', ctrl_shift), None);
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
        let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
        assert_eq!(current.lock().as_ref().unwrap().config.font_size, 12.0);
        with_native_watcher(
            &path,
            &current,
            |paths, watcher| refresh_watches(paths, watcher, &path, &current),
            |changes, _| {
                let replacement = routing.join("replacement");
                std::os::unix::fs::symlink(external.join("new"), &replacement).unwrap();
                std::fs::rename(replacement, routing.join("current")).unwrap();
                receive(&changes);
                assert_eq!(current.lock().as_ref().unwrap().config.font_size, 22.0);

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
            },
        );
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
                changes.recv_timeout(QUIET_PERIOD),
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
        let current = ConfigRuntime::with_snapshot(load_startup_config(&path).config);
        with_native_watcher(
            &path,
            &current,
            |paths, watcher| {
                refresh_watches(paths, watcher, &path, &current);
                assert_eq!(
                    replace,
                    !paths
                        .external_config_dirs
                        .contains(&external.canonicalize().unwrap())
                );
            },
            |changes, _| {
                if replace {
                    let replacement = base.join("replacement");
                    std::os::unix::fs::symlink(&target, &replacement).unwrap();
                    std::fs::rename(replacement, &path).unwrap();
                    assert!(changes.recv_timeout(QUIET_PERIOD).is_err());
                    assert_eq!(current.lock().as_ref().unwrap().config.font_size, 19.0);
                }
                std::fs::create_dir(target.parent().unwrap()).unwrap();
                std::fs::write(&target, "background_opacity = 0.7").unwrap();
                receive(&changes);
                assert_eq!(
                    current.lock().as_ref().unwrap().config.background_opacity,
                    0.7
                );

                // The initial load may only have seen the directory appear.
                // Once watched, a complete save can also change the live grid.
                std::fs::write(&target, "font_size = 33").unwrap();
                if current.lock().as_ref().unwrap().config.font_size != 33.0 {
                    wait_for_config(
                        &current,
                        &changes,
                        "font size 33 after editing the target",
                        |config| config.font_size == 33.0,
                    );
                }
            },
        );
    }

    #[test]
    fn reloads_config_created_after_startup_without_a_config_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("term41");
        assert!(!dir.exists());
        let path = dir.join("config.toml");
        let current = ConfigRuntime::with_config(Config::default());

        with_native_watcher(
            &path,
            &current,
            |_, _| {},
            |changes, _| {
                assert!(!path.exists());
                std::fs::write(&path, "font_size = 37").unwrap();

                wait_for_config(
                    &current,
                    &changes,
                    "font size 37 from the new config",
                    |config| config.font_size == 37.0,
                );
            },
        );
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
        let current = ConfigRuntime::default();
        with_native_watcher(
            &path,
            &current,
            |paths, watcher| {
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
                current.publish(
                    &mut current.lock(),
                    LiveConfig::new(load_startup_config(&path).config),
                );
                assert!(
                    current
                        .lock()
                        .as_ref()
                        .unwrap()
                        .config
                        .command_editor
                        .command_completions
                        .is_empty()
                );
                paths.completions.insert(
                    configured_path.clone(),
                    completion_watch_paths(&configured_path),
                );
                refresh_watches(paths, watcher, &path, &current);
                assert!(
                    paths
                        .external_file_directories(&path)
                        .contains(&parent.canonicalize().unwrap())
                );
            },
            |changes, _| {
                std::fs::create_dir_all(completion.parent().unwrap()).unwrap();
                std::fs::write(
                    &completion,
                    r#"[{"command":"example","subcommands":{"run":["--fast"]}}]"#,
                )
                .unwrap();
                wait_for_first_catalog_command(&current, &changes, "example");
            },
        );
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
        let current = ConfigRuntime::with_config(Config {
            font_size: 37.0,
            gutter: false,
            command_editor: previous_editor.clone(),
            ..Config::default()
        });

        let mut publish = |replacement| {
            publish_config(
                &current,
                &path,
                &mut catalogs,
                replacement,
                ReloadStatus::Confidence(ConfigReload::Confirmed),
            )
        };
        let assert_unchanged = || {
            let current = current.lock();
            let config = &current.as_ref().unwrap().config;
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
                persistent_history_trim: Some(10),
                ..ConfigChange::SETTINGS
            })
        );
        let current = current.lock();
        let config = &current.as_ref().unwrap().config;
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
        let result = receive.recv_timeout(TEST_TIMEOUT);
        assert!(matches!(
            result.unwrap(),
            Err(ConfigLoadError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::InvalidData
        ));
    }
}

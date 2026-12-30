//! Runtime configuration loading and live filesystem watching.
//!
//! Design note (Unix debounced watching): Linux intentionally uses the same
//! path-based, directory-watched debounced reload model
//! (`ConfigReload::Debounced`) as macOS instead of Linux `F_SETLEASE` read
//! leases or `O_PATH` inode watches. Keeping one Unix watch pipeline avoids
//! ~2,000 lines of Linux-only lease and inode-attachment machinery while still
//! protecting destructive history reductions behind explicit
//! `Apply history limits` approval. As an accepted tradeoff matching macOS,
//! writes made through a separate hard-link alias (whether inside or outside
//! the watched directories, rather than through the watched config, script, or
//! catalog path itself) are not observed automatically, and Linux startup or
//! rescan reads do not take a kernel read lease against concurrent writers.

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
mod installation;
pub(super) mod publication;
mod script_events;
#[cfg(test)]
mod tests;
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
pub use installation::ConfigChange;
use installation::ConfigLoadError;
use installation::ConfigObservation;
pub use installation::ConfigReload;
use installation::install_config;
use installation::load_startup_config;
use publication::ConfigPublication;
use script_events::ScriptEvents;
use watch_event::WatchEventImpact;
use watch_event::classify_watch_event;
use watch_event::record_config_publication;
use watch_paths::ScriptWatchPaths;
use watch_paths::WatchPaths;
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
    confirmed_scrollback: u32,
    confirmed_history_limit: usize,
}

impl LiveConfig {
    fn new(config: ConfigSnapshot) -> Self {
        let confirmed_scrollback = config.scrollback_lines;
        let confirmed_history_limit = config.command_editor.max_persistent_history_per_dir;
        Self {
            config: Arc::new(config),
            confirmed_scrollback,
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
        live.confirmed_scrollback = lines;
    }
    if let Some(count) = reviewed.commands {
        config.command_editor.max_history = count;
    }
    if let Some(count) = reviewed.per_directory {
        config.command_editor.max_persistent_history_per_dir = count;
        live.confirmed_history_limit = count;
    }
    let preserved_scrollback = snapshot
        .approved_limits
        .scrollback
        .filter(|&lines| lines == config.scrollback_lines);
    snapshot.pending_limits = Default::default();
    snapshot.approved_limits = crate::HistoryLimits {
        scrollback: reviewed.scrollback.or(preserved_scrollback),
        ..reviewed
    };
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
    let mut watcher =
        match RecommendedWatcher::new(move |event| handler(WatchMessage::Event(event)), options) {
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
    Event(notify::Result<Event>),
    ExternalDirectoryEvent(notify::Result<Event>),
    ExternalDirectoriesUpdated(DirectoryUpdateResult),
    Flush(Instant),
    ScriptPaths(ScriptWatchPaths),
    CatalogLoaded(CatalogResult),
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
    config_path: &Path,
    catalogs: &mut CompletionCatalogs,
    replacement: Result<ParsedConfig, ConfigLoadError>,
    reload: ConfigReload,
) -> Option<ConfigChange> {
    let mut replacement = match replacement {
        Ok(replacement) => replacement,
        Err(error) => {
            warn!("{error}; keeping the last valid configuration");
            return None;
        }
    };

    catalogs.update_editor(&mut replacement.config.command_editor);
    let installed = install_config(current, replacement, reload);
    if let Some(warning) =
        publication::deferred_settings_warning(reload, config_path, &installed.deferred)
    {
        warn!("{}", warning.log);
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        tracing::warn!(target: "term41::user_notification", "{}", warning.notification);
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        let _ = warning.notification;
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
        let due = [
            state.publication.deadline(),
            state.catalog_events.deadline(),
            state.script_events.deadline(),
        ]
        .into_iter()
        .flatten()
        .min();
        let wait_until = due
            .into_iter()
            .chain(state.loads.next_check_at())
            .chain(state.script_scan.retry_at)
            .min();
        match state.events.recv(Instant::now(), due, wait_until) {
            Ok(WatchMessage::Event(Ok(event))) => {
                handle_fs_event(&mut state, config_path, base, &scripts_dir, current, event)
            }
            Ok(WatchMessage::Event(Err(error))) => warn!("config watcher error: {error}"),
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
    let deadline = Instant::now() + WATCH_DEBOUNCE;
    let config = current.published.load();
    for path in &config.command_editor.completion_files {
        if state
            .paths
            .completions
            .get(path)
            .is_some_and(|watched| !directories.is_disjoint(&watched.directories))
        {
            state
                .catalog_events
                .handoff(&mut state.loads, path, deadline);
        }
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
            state.catalogs.apply(path, entries);
            publish_catalogs(current, &mut state.catalogs);
            return true;
        }
        CatalogOutcome::Ignored | CatalogOutcome::RetryScheduled => {}
    }
    false
}

fn handle_flush(
    state: &mut WatcherState,
    config_path: &Path,
    current: &ConfigRuntime,
    queued_at: Instant,
) -> Option<ConfigChange> {
    let change =
        state
            .publication
            .flush(config_path, queued_at)
            .and_then(|(replacement, reload)| {
                publish_config(
                    current,
                    config_path,
                    &mut state.catalogs,
                    replacement,
                    reload,
                )
            });
    let config_changed = change.is_some();
    let scripts_changed = state.script_events.flush(queued_at);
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
    state.catalog_events.rescan(&mut state.loads, deadline);
    state.script_events.rescan(deadline);
    state.script_scan.requested = true;
}

fn handle_fs_event(
    state: &mut WatcherState,
    config_path: &Path,
    base: &Path,
    scripts_dir: &Path,
    current: &ConfigRuntime,
    event: Event,
) {
    if event.need_rescan() {
        handle_rescan(state, config_path, base, current);
        return;
    }
    let deadline = Instant::now() + WATCH_DEBOUNCE;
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
        refresh_watches(&mut state.paths, &mut state.watcher, config_path, current);
        update_external_watches(state, config_path, current);
    }

    record_config_publication(&mut state.publication, deadline, &event, &impact);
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
    state.catalog_events.record(
        &mut state.loads,
        event,
        &state.paths.completions,
        impact.path_tree_changed,
        impact.data_write,
        deadline,
    );
    state.script_events.record(event, impact, deadline);
}

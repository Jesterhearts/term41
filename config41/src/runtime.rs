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
use notify::EventKind;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;
use parking_lot::Mutex;

use crate::Config;
use crate::command_editor::CommandCompletionConfig;
use crate::command_editor::CompletionCatalogs;
use crate::command_editor::read_catalog;
use crate::schema::ParsedConfig;
use crate::schema::parse_config;

static CONFIG: Mutex<Option<Config>> = Mutex::new(None);
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;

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
    replacement: ParsedConfig,
    reload: ConfigReload,
) -> InstalledConfig {
    let mut current = current.lock();
    let mut replacement = replacement.resolve(current.as_ref());
    let mut deferred = Vec::new();
    let mut change = ConfigChange::default();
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
    } else if let Some(previous) = current.as_ref() {
        let limit = replacement.command_editor.max_persistent_history_per_dir;
        if limit < previous.command_editor.max_persistent_history_per_dir {
            match reload {
                ConfigReload::Confirmed => change.persistent_history_trim = Some(limit),
                ConfigReload::Debounced => {
                    replacement.command_editor.max_persistent_history_per_dir =
                        previous.command_editor.max_persistent_history_per_dir;
                    deferred.push("command_editor.max_persistent_history_per_dir");
                }
                ConfigReload::Unconfirmed => {}
            }
        }
    }
    replacement.reload = reload;
    *current = Some(replacement);
    InstalledConfig { deferred, change }
}

#[cfg(test)]
fn reload_from_with_catalogs(
    current: &Mutex<Option<Config>>,
    path: &Path,
    catalogs: &mut CompletionCatalogs,
    reload_catalog: impl Fn(&Path) -> bool,
    reload: ConfigReload,
) -> Result<(), ConfigLoadError> {
    let mut replacement = load_from(path)?;
    catalogs.refresh(&mut replacement.config.command_editor, reload_catalog);
    install_config(current, replacement, reload);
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
        ConfigReload::Confirmed,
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
    let (config, startup_change) = load_startup_config(&config_path);
    *current = Some(config.clone());
    drop(current);

    if let Some(watcher) = watcher {
        spawn_config_watcher(
            watcher,
            events,
            config_path,
            paths,
            CompletionCatalogs::default(),
            on_change,
        );
    } else if !config.command_editor.completion_files.is_empty() {
        let mut editor = config.command_editor.clone();
        let _ = std::thread::Builder::new()
            .name("completion-catalogs".into())
            .spawn(move || {
                let mut catalogs = CompletionCatalogs::default();
                for path in &editor.completion_files {
                    catalogs.apply(path.clone(), read_catalog(path));
                }
                catalogs.update_editor(&mut editor);
                if let Some(config) = CONFIG.lock().as_mut() {
                    config.command_editor = editor;
                }
                on_change(ConfigChange::default());
            });
    }
    (config, startup_change)
}

fn load_startup_config(path: &Path) -> (Config, ConfigChange) {
    match load_from(path) {
        Ok(parsed) => {
            let change = ConfigChange {
                persistent_history_trim: parsed.configured_persistent_history_limit,
            };
            (parsed.resolve(None), change)
        }
        Err(error) => {
            if !matches!(&error, ConfigLoadError::Read { source, .. }
                if source.kind() == std::io::ErrorKind::NotFound)
            {
                warn!("{error}; using startup defaults");
            }
            (Config::default(), ConfigChange::default())
        }
    }
}

pub fn config() -> Config {
    CONFIG.lock().clone().unwrap_or_default()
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

    let options = notify::Config::default();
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
    catalogs: CompletionCatalogs,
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
                catalogs,
                on_change,
            );
        })
        .expect("spawn config watcher");
}

type CatalogResult = (PathBuf, u64, CatalogLoad);

enum CatalogLoad {
    Resolved(CompletionWatchPaths),
    Loaded(Option<Vec<CommandCompletionConfig>>),
    NotSymlink,
}

enum CatalogWork {
    Resolve,
    ResolveSymlink,
    Read,
}

struct CatalogLoads {
    pending: BTreeMap<PathBuf, (u64, CatalogWork)>,
    configured: BTreeMap<PathBuf, u64>,
    next_revision: u64,
    running: usize,
    sender: mpsc::Sender<CatalogResult>,
    results: mpsc::Receiver<CatalogResult>,
}

impl CatalogLoads {
    fn new() -> Self {
        let (sender, results) = mpsc::channel();
        Self {
            pending: BTreeMap::new(),
            configured: BTreeMap::new(),
            next_revision: 0,
            running: 0,
            sender,
            results,
        }
    }

    fn request(
        &mut self,
        paths: &[PathBuf],
        reload: impl Fn(&Path) -> bool,
        created: impl Fn(&Path) -> bool,
    ) {
        self.configured.retain(|path, _| paths.contains(path));
        self.pending.retain(|path, _| paths.contains(path));
        for path in paths {
            let work = if reload(path) || !self.configured.contains_key(path) {
                Some(CatalogWork::Resolve)
            } else if created(path) {
                Some(CatalogWork::ResolveSymlink)
            } else {
                None
            };
            if let Some(work) = work {
                self.next_revision += 1;
                self.configured.insert(path.clone(), self.next_revision);
                self.pending
                    .insert(path.clone(), (self.next_revision, work));
            }
        }
    }

    fn start_pending(
        &mut self,
        read: impl Fn(&Path) -> Option<Vec<CommandCompletionConfig>> + Clone + Send + 'static,
    ) {
        // Separate reads so one blocked path does not hold other catalogs
        // or the watcher. Bound the number of threads if storage never
        // responds.
        while self.running < 8 {
            let Some((path, (revision, work))) = self.pending.pop_first() else {
                break;
            };
            let sender = self.sender.clone();
            let read = read.clone();
            match std::thread::Builder::new()
                .name("completion-catalog".into())
                .spawn(move || {
                    let result = match work {
                        CatalogWork::Resolve => {
                            CatalogLoad::Resolved(completion_watch_paths(&path))
                        }
                        CatalogWork::ResolveSymlink => {
                            if path.symlink_metadata().is_ok_and(|meta| meta.is_symlink()) {
                                CatalogLoad::Resolved(completion_watch_paths(&path))
                            } else {
                                CatalogLoad::NotSymlink
                            }
                        }
                        CatalogWork::Read => CatalogLoad::Loaded(read(&path)),
                    };
                    let _ = sender.send((path, revision, result));
                }) {
                Ok(_) => self.running += 1,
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
        self.running -= 1;
        if self.configured.get(&path) != Some(&revision) {
            return (false, false);
        }
        match result {
            CatalogLoad::Resolved(watched) => {
                paths.completions.insert(path.clone(), watched);
                self.pending.insert(path, (revision, CatalogWork::Read));
                (true, false)
            }
            CatalogLoad::Loaded(entries) => {
                catalogs.apply(path, entries);
                (false, true)
            }
            CatalogLoad::NotSymlink => (false, false),
        }
    }
}

fn refresh_watches(
    paths: &mut WatchPaths,
    watcher: &mut RecommendedWatcher,
    config_path: &Path,
    current: &Mutex<Option<Config>>,
) {
    let config = current.lock().clone();
    paths.refresh(watcher, config_path, config.as_ref());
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

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
enum ConfigGeneration {}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
struct ConfigGeneration {
    target: PathBuf,
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    links: u64,
    mode: u32,
}

impl ConfigGeneration {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            let target = path.canonicalize().ok()?;
            let metadata = path.metadata().ok()?;
            metadata
                .is_file()
                .then(|| Self::from_metadata(target, &metadata))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            None
        }
    }

    #[cfg(target_os = "linux")]
    fn from_metadata(
        target: PathBuf,
        metadata: &std::fs::Metadata,
    ) -> Self {
        use std::os::unix::fs::MetadataExt as _;

        Self {
            target,
            device: metadata.dev(),
            inode: metadata.ino(),
            len: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            links: metadata.nlink(),
            mode: metadata.mode(),
        }
    }

    #[cfg(target_os = "linux")]
    fn same_file_and_mtime(
        &self,
        other: &Self,
    ) -> bool {
        self.target == other.target
            && self.device == other.device
            && self.inode == other.inode
            && self.len == other.len
            && self.modified == other.modified
    }

    #[cfg(target_os = "linux")]
    fn changed_while_loading(
        &self,
        observed: Option<Self>,
    ) -> Option<PublicationLoad> {
        match observed {
            Some(observed) if *self == observed => None,
            Some(observed) if self.same_file_and_mtime(&observed) => Some(PublicationLoad::Retry),
            _ => Some(PublicationLoad::Superseded),
        }
    }

    fn load(
        &self,
        path: &Path,
        read_busy: bool,
    ) -> PublicationLoad {
        #[cfg(target_os = "linux")]
        {
            self.load_with_lease(path, read_busy, read_lease::acquire)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (path, read_busy);
            match *self {}
        }
    }

    #[cfg(target_os = "linux")]
    fn load_with_lease(
        &self,
        path: &Path,
        read_busy: bool,
        acquire_lease: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
    ) -> PublicationLoad {
        let Some(snapshot) = Self::read(path).filter(|snapshot| self.same_file_and_mtime(snapshot))
        else {
            return PublicationLoad::Superseded;
        };
        let metadata_changed = *self != snapshot;
        let read_error = |source| ConfigLoadError::Read {
            path: path.to_owned(),
            source,
        };
        let file = match crate::open_regular_file(path) {
            Ok(file) => file,
            Err(source) => {
                return PublicationLoad::Ready((
                    Err(read_error(source)),
                    if metadata_changed {
                        ReloadStatus::MetadataChanged
                    } else {
                        ReloadStatus::Confidence(ConfigReload::Unconfirmed)
                    },
                ));
            }
        };
        let lease = acquire_lease(&file);
        let busy = lease
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock);
        if let Some(change) = snapshot.changed_while_loading(
            file.metadata()
                .ok()
                .map(|metadata| Self::from_metadata(snapshot.target.clone(), &metadata)),
        ) {
            return change;
        }
        if busy && (!read_busy || metadata_changed) {
            return PublicationLoad::Retry;
        }
        if metadata_changed && let Err(error) = &lease {
            let source = std::io::Error::new(
                error.kind(),
                format!(
                    "file metadata changed after saving and Linux read lease is unavailable \
                     ({error}); save again to retry"
                ),
            );
            return PublicationLoad::Ready((
                Err(read_error(source)),
                ReloadStatus::MetadataChanged,
            ));
        }
        let contents = crate::read_regular_file(&file, MAX_CONFIG_BYTES);
        if let Some(change) = snapshot.changed_while_loading(Self::read(path)) {
            return change;
        }
        drop(file);
        let contents = contents.map_err(read_error);
        if busy {
            return PublicationLoad::Busy(contents);
        }
        let status = match lease {
            Ok(()) if metadata_changed => ReloadStatus::MetadataChanged,
            Ok(()) => ReloadStatus::Confidence(ConfigReload::Confirmed),
            Err(error) => ReloadStatus::LeaseUnavailable(error),
        };
        PublicationLoad::Ready((contents, status))
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod read_lease {
    use std::fs::File;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd as _;

    use linux_raw_sys::general as linux;

    pub(super) fn acquire(file: &File) -> io::Result<()> {
        let mut signals = MaybeUninit::<libc::sigset_t>::uninit();
        unsafe {
            if libc::sigemptyset(signals.as_mut_ptr()) != 0
                || libc::sigaddset(signals.as_mut_ptr(), libc::SIGIO) != 0
            {
                return Err(io::Error::last_os_error());
            }
            let error =
                libc::pthread_sigmask(libc::SIG_BLOCK, signals.as_ptr(), std::ptr::null_mut());
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            let owner = linux::f_owner_ex {
                type_: linux::F_OWNER_TID as libc::c_int,
                pid: libc::gettid(),
            };
            let fd = file.as_raw_fd();
            if libc::fcntl(fd, linux::F_SETOWN_EX as libc::c_int, &raw const owner) == -1
                || libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK as libc::c_int) == -1
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

enum PublicationLoad {
    #[cfg(target_os = "linux")]
    Ready((Result<String, ConfigLoadError>, ReloadStatus)),
    #[cfg(target_os = "linux")]
    Busy(Result<String, ConfigLoadError>),
    #[cfg(target_os = "linux")]
    Retry,
    #[cfg(target_os = "linux")]
    Superseded,
}

enum PendingConfig {
    Confirmed(Option<ConfigGeneration>),
    Reload(ConfigReload),
}

enum ReloadStatus {
    Confidence(ConfigReload),
    #[cfg(target_os = "linux")]
    LeaseUnavailable(std::io::Error),
    #[cfg(target_os = "linux")]
    MetadataChanged,
}

impl ReloadStatus {
    fn confidence(&self) -> ConfigReload {
        match self {
            Self::Confidence(confidence) => *confidence,
            #[cfg(target_os = "linux")]
            Self::LeaseUnavailable(_) | Self::MetadataChanged => ConfigReload::Unconfirmed,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn deferred_settings_warning(
        &self,
        path: &Path,
        deferred: &[&str],
    ) -> Option<String> {
        if deferred.is_empty() {
            return None;
        }
        let settings = deferred.join(", ");
        let path = path.display();
        let reason: String = match self {
            #[cfg(target_os = "macos")]
            Self::Confidence(ConfigReload::Debounced | ConfigReload::Unconfirmed) => {
                "the macOS file watcher cannot distinguish a completed save from an ongoing write. \
                 Restart term41 after the save finishes to apply these settings."
                    .into()
            }
            #[cfg(target_os = "windows")]
            Self::Confidence(ConfigReload::Debounced | ConfigReload::Unconfirmed) => {
                "the Windows file watcher cannot distinguish a completed save from an ongoing write. \
                 Restart term41 after the save finishes to apply these settings."
                    .into()
            }
            Self::Confidence(_) => return None,
            #[cfg(target_os = "linux")]
            Self::LeaseUnavailable(error) => format!(
                "Linux read lease unavailable ({error}). Restart term41 after saving to apply \
                 these settings."
            ),
            #[cfg(target_os = "linux")]
            Self::MetadataChanged => {
                "file metadata changed after saving. Save again to apply these settings.".into()
            }
        };
        Some(format!(
            "Deferred config settings: {settings}. Could not confirm the save of {path}: {reason}"
        ))
    }
}

type ConfigReplacement = (Result<ParsedConfig, ConfigLoadError>, ReloadStatus);

struct ConfigRetry;

impl PendingConfig {
    fn load(
        &self,
        path: &Path,
    ) -> Result<Option<ConfigReplacement>, ConfigRetry> {
        match self {
            Self::Confirmed(Some(generation)) => match generation.load(path, false) {
                #[cfg(target_os = "linux")]
                PublicationLoad::Ready((text, status)) => Ok(Some((
                    text.and_then(|text| parse_loaded_config(path, &text)),
                    status,
                ))),
                #[cfg(target_os = "linux")]
                PublicationLoad::Busy(_) | PublicationLoad::Retry => Err(ConfigRetry),
                #[cfg(target_os = "linux")]
                PublicationLoad::Superseded => Ok(None),
            },
            Self::Confirmed(None) => Ok(None),
            Self::Reload(reload) => Ok(Some((load_from(path), ReloadStatus::Confidence(*reload)))),
        }
    }
}

struct PendingConfigCreate {
    access: PendingCreate,
    generation: Option<ConfigGeneration>,
    applied_tentatively: bool,
}

fn watch_config_events(
    mut watcher: RecommendedWatcher,
    mut events: WatchEvents,
    config_path: &Path,
    current: &Mutex<Option<Config>>,
    mut paths: WatchPaths,
    mut catalogs: CompletionCatalogs,
    on_change: impl Fn(ConfigChange),
) {
    const DEBOUNCE: Duration = Duration::from_millis(100);
    let scripts_dir = config_path.with_file_name("scripts");
    let base = config_path
        .parent()
        .expect("configuration file has a parent");
    let mut loads = CatalogLoads::new();
    if let Some(config) = current.lock().as_ref() {
        loads.request(
            &config.command_editor.completion_files,
            |_| false,
            |_| false,
        );
    }
    refresh_watches(&mut paths, &mut watcher, config_path, current);
    let mut pending_config: Option<PendingConfig> = None;
    let mut pending_config_create: Option<PendingConfigCreate> = None;
    let mut publication_retry: Option<Instant> = None;
    let mut pending_rescan = false;
    let mut pending_completion = BTreeSet::new();
    let mut pending_completion_create: BTreeMap<PathBuf, PendingCreate> = BTreeMap::new();
    let mut pending_completion_link = BTreeSet::new();
    let mut pending_scripts = false;
    let mut deadline: Option<Instant> = None;
    loop {
        let (watches_updated, entries_updated) = loads.collect(&mut catalogs, &mut paths);
        if watches_updated {
            refresh_watches(&mut paths, &mut watcher, config_path, current);
        }
        if entries_updated {
            if let Some(config) = current.lock().as_mut() {
                catalogs.update_editor(&mut config.command_editor);
            }
            on_change(ConfigChange::default());
        }
        loads.start_pending(read_catalog);
        let due = deadline.into_iter().chain(publication_retry).min();
        let wait_until = if loads.running != 0 {
            let check_results = Instant::now() + Duration::from_millis(25);
            Some(due.map_or(check_results, |at| at.min(check_results)))
        } else {
            due
        };
        let (event, event_generation) = match events.recv(Instant::now(), due, wait_until) {
            Ok(WatchMessage::Event(Ok(event), generation)) => (event, generation),
            Ok(WatchMessage::Event(Err(e), _)) => {
                warn!("config watcher error: {e}");
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Ok(WatchMessage::Flush(queued_at)) => {
                let flush = deadline.is_some_and(|at| at <= queued_at);
                let retry = publication_retry.is_some_and(|at| at <= queued_at);
                if !flush && !retry {
                    continue;
                }
                if retry {
                    publication_retry = None;
                }
                let create = pending_config_create.take_if(|create| {
                    create.access.ready() && (retry || (flush && !create.applied_tentatively))
                });
                let from_rescan = flush && std::mem::take(&mut pending_rescan);
                let pending = if flush || retry {
                    pending_config.take()
                } else {
                    None
                }
                .or((create.is_some() || from_rescan)
                    .then_some(PendingConfig::Reload(ConfigReload::Unconfirmed)));
                let replacement = pending.and_then(|pending| {
                    if let Some(create) = create
                        && let Some(generation) = &create.generation
                    {
                        match generation.load(config_path, !create.applied_tentatively) {
                            #[cfg(target_os = "linux")]
                            PublicationLoad::Ready((text, status)) => Some((
                                text.and_then(|text| parse_loaded_config(config_path, &text)),
                                status,
                            )),
                            #[cfg(target_os = "linux")]
                            PublicationLoad::Superseded => None,
                            #[cfg(target_os = "linux")]
                            PublicationLoad::Busy(text) => {
                                pending_config_create = Some(PendingConfigCreate {
                                    applied_tentatively: true,
                                    ..create
                                });
                                publication_retry = Some(Instant::now() + DEBOUNCE);
                                Some((
                                    text.and_then(|text| parse_loaded_config(config_path, &text)),
                                    ReloadStatus::Confidence(ConfigReload::Unconfirmed),
                                ))
                            }
                            #[cfg(target_os = "linux")]
                            PublicationLoad::Retry => {
                                pending_config_create = Some(create);
                                publication_retry = Some(Instant::now() + DEBOUNCE);
                                None
                            }
                        }
                    } else {
                        match pending.load(config_path) {
                            Ok(replacement) => replacement,
                            Err(ConfigRetry) => {
                                pending_config = Some(pending);
                                publication_retry = Some(Instant::now() + DEBOUNCE);
                                None
                            }
                        }
                    }
                });
                let (completions_changed, completion_links) = if flush {
                    let mut completions_changed = std::mem::take(&mut pending_completion);
                    pending_completion_create.retain(|path, create| {
                        if create.ready() {
                            completions_changed.insert(path.clone());
                            false
                        } else {
                            true
                        }
                    });
                    (
                        completions_changed,
                        std::mem::take(&mut pending_completion_link),
                    )
                } else {
                    (BTreeSet::new(), BTreeSet::new())
                };
                let mut change = ConfigChange::default();
                let changed = match replacement {
                    Some((Ok(mut replacement), status)) => {
                        catalogs.update_editor(&mut replacement.config.command_editor);
                        let installed = install_config(current, replacement, status.confidence());
                        change = installed.change;
                        #[cfg(any(
                            target_os = "linux",
                            target_os = "macos",
                            target_os = "windows"
                        ))]
                        if let Some(warning) =
                            status.deferred_settings_warning(config_path, &installed.deferred)
                        {
                            warn!("{warning}");
                            let advice = match status {
                                #[cfg(target_os = "linux")]
                                ReloadStatus::MetadataChanged => "save the config again.",
                                _ => "restart term41 after saving.",
                            };
                            tracing::warn!(target: "term41::user_notification", "Config settings deferred; {advice}");
                        }
                        refresh_watches(&mut paths, &mut watcher, config_path, current);
                        true
                    }
                    Some((Err(error), _status)) => {
                        warn!("{error}; keeping the last valid configuration");
                        #[cfg(target_os = "linux")]
                        if matches!(_status, ReloadStatus::MetadataChanged) {
                            tracing::warn!(
                                target: "term41::user_notification",
                                "Config changed after saving and could not be reloaded; check its permissions and save again."
                            );
                        }
                        false
                    }
                    None => false,
                };
                if let Some(config) = current.lock().as_ref() {
                    pending_completion_create
                        .retain(|path, _| config.command_editor.completion_files.contains(path));
                    loads.request(
                        &config.command_editor.completion_files,
                        |path| from_rescan || completions_changed.contains(path),
                        |path| completion_links.contains(path),
                    );
                }
                let scripts_changed = flush && std::mem::take(&mut pending_scripts);
                if scripts_changed && !changed {
                    refresh_watches(&mut paths, &mut watcher, config_path, current);
                }
                if scripts_changed || changed {
                    on_change(change);
                }
                if flush {
                    deadline = None;
                }
                continue;
            }
        };
        if event.need_rescan() {
            // Missed events may include a new write. Earlier events can no
            // longer confirm the contents we will read after the rescan.
            pending_config = None;
            pending_config_create = None;
            publication_retry = None;
            pending_completion.clear();
            pending_completion_create.clear();
            pending_completion_link.clear();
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
            refresh_watches(&mut paths, &mut watcher, config_path, current);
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
        let config_file =
            |path: &PathBuf| path == config_path || paths.config_target.as_ref() == Some(path);
        let config_parent = |path: &PathBuf| {
            path != config_path
                && (paths.config_links.contains(path)
                    || paths
                        .config_target
                        .as_ref()
                        .is_some_and(|file| file != path && file.starts_with(path)))
        };
        let touches_target_parent = path_tree_changed && event.paths.iter().any(config_parent);
        let touches_config = touches_target_parent || event.paths.iter().any(config_file);
        let rename_pair = matches!(
            event.kind,
            EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::Both
            ))
        );
        let config_moved_away = rename_pair
            && event
                .paths
                .last()
                .is_some_and(|path| path != base && !config_file(path) && !config_parent(path));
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
        let link = (touches_config || touches_script || script_target_changed)
            && event
                .paths
                .iter()
                .any(|path| path.symlink_metadata().is_ok_and(|meta| meta.is_symlink()));
        // Linux reports a hard-link publication as Create, with no open
        // or close-write under the new name. An ordinary create may still
        // have an open writer, even if no bytes have been written yet.
        let linux_create = cfg!(target_os = "linux") && matches!(event.kind, EventKind::Create(_));
        let linux_open = cfg!(target_os = "linux")
            && matches!(
                event.kind,
                EventKind::Access(notify::event::AccessKind::Open(_))
            );
        let linux_modify = cfg!(target_os = "linux")
            && matches!(
                event.kind,
                EventKind::Modify(notify::event::ModifyKind::Data(_))
            );
        let linux_close_read = cfg!(target_os = "linux")
            && matches!(
                event.kind,
                EventKind::Access(notify::event::AccessKind::Close(
                    notify::event::AccessMode::Read
                ))
            );
        // IN_OPEN has no access-mode information. An empty new file might
        // still be waiting for its first write. A nonempty split save will
        // have a Modify event, so opening a populated published file for
        // reading does not have to cancel its reload.
        let is_empty = |path: &Path| !path.metadata().is_ok_and(|metadata| metadata.len() != 0);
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
            let catalog_linked = matches!(event.kind, EventKind::Create(_))
                && event.paths.iter().any(|path| {
                    watched.links.contains(path)
                        && path.symlink_metadata().is_ok_and(|meta| meta.is_symlink())
                });
            if (touches_file && (write_complete(event.kind, catalog_linked) || removed))
                || (touches_parent && !touches_file)
            {
                pending_completion_create.remove(catalog);
                pending_completion.insert(catalog.clone());
                deadline = Some(Instant::now() + DEBOUNCE);
            } else if touches_file {
                if linux_create {
                    pending_completion.remove(catalog);
                    pending_completion_create.insert(catalog.clone(), PendingCreate::default());
                    pending_completion_link.insert(catalog.clone());
                    deadline = Some(Instant::now() + DEBOUNCE);
                } else if linux_modify {
                    pending_completion_create.remove(catalog);
                    pending_completion.remove(catalog);
                } else if let Some(create) = pending_completion_create.get_mut(catalog) {
                    if linux_open {
                        create.opened(
                            event
                                .paths
                                .iter()
                                .any(|path| watched.files.contains(path) && is_empty(path)),
                        );
                    } else if linux_close_read && create.closed_read() {
                        deadline = Some(Instant::now() + DEBOUNCE);
                    }
                }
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
            refresh_watches(&mut paths, &mut watcher, config_path, current);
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
            let is_config_file =
                |path: &PathBuf| path == config_path || paths.config_target.as_ref() == Some(path);
            let is_config_link = |path: &PathBuf| {
                (is_config_file(path) || paths.config_links.contains(path))
                    && path.symlink_metadata().is_ok_and(|meta| meta.is_symlink())
            };
            let renamed_link = cfg!(target_os = "linux")
                && matches!(
                    event.kind,
                    EventKind::Modify(notify::event::ModifyKind::Name(
                        notify::event::RenameMode::To | notify::event::RenameMode::Both
                    ))
                )
                && event.paths.last().is_some_and(is_config_link);
            if removed || linux_modify || config_moved_away {
                publication_retry = None;
                pending_config_create = None;
                pending_config = None;
            } else if (linux_create && !appeared_in_directory) || renamed_link {
                publication_retry = None;
                pending_config = None;
                let publication = event
                    .paths
                    .iter()
                    .any(|path| is_config_file(path) || is_config_link(path));
                pending_config_create = Some(PendingConfigCreate {
                    access: PendingCreate::default(),
                    generation: if renamed_link {
                        event_generation
                    } else if publication {
                        ConfigGeneration::read(config_path)
                    } else {
                        None
                    },
                    applied_tentatively: false,
                });
                deadline = Some(Instant::now() + DEBOUNCE);
            } else if write_complete(event.kind, link) || appeared_in_directory {
                publication_retry = None;
                let reload = save_confidence(event.kind);
                pending_config = Some(
                    if cfg!(target_os = "linux") && reload == ConfigReload::Confirmed {
                        PendingConfig::Confirmed(event_generation)
                    } else {
                        PendingConfig::Reload(reload)
                    },
                );
                pending_config_create = None;
                deadline = Some(Instant::now() + DEBOUNCE);
            } else if let Some(create) = &mut pending_config_create {
                if linux_open && event.paths.iter().any(is_config_file) {
                    create.access.opened(
                        event
                            .paths
                            .iter()
                            .any(|path| is_config_file(path) && is_empty(path)),
                    );
                } else if linux_close_read && create.access.closed_read() {
                    if create.applied_tentatively {
                        publication_retry = Some(Instant::now() + DEBOUNCE);
                    } else {
                        deadline = Some(Instant::now() + DEBOUNCE);
                    }
                }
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
    linked_file: bool,
) -> bool {
    confirmed_save(kind)
        || match kind {
            EventKind::Create(_) if linked_file => true,
            EventKind::Modify(_) | EventKind::Create(_) => !cfg!(target_os = "linux"),
            _ => false,
        }
}

fn save_confidence(kind: EventKind) -> ConfigReload {
    if confirmed_save(kind) {
        ConfigReload::Confirmed
    } else if cfg!(target_os = "linux") {
        ConfigReload::Unconfirmed
    } else {
        ConfigReload::Debounced
    }
}

fn confirmed_save(kind: EventKind) -> bool {
    use notify::event::AccessKind;
    use notify::event::AccessMode;
    use notify::event::ModifyKind;
    use notify::event::RenameMode;

    matches!(
        kind,
        EventKind::Access(AccessKind::Close(AccessMode::Write))
            | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
    )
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

#[derive(Default)]
struct CompletionWatchPaths {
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

fn completion_watch_paths(path: &Path) -> CompletionWatchPaths {
    let mut links = BTreeSet::new();
    collect_link_paths(path, &mut links);
    let normalized = path.parent().and_then(|parent| {
        let ancestor = parent.ancestors().find(|dir| dir.is_dir())?;
        let suffix = path.strip_prefix(ancestor).ok()?;
        Some(ancestor.canonicalize().ok()?.join(suffix))
    });
    let files: BTreeSet<_> = [Some(path.to_owned()), normalized, watched_file_target(path)]
        .into_iter()
        .flatten()
        .collect();
    let directories =
        watch_directories(files.iter().chain(&links).filter_map(|path| path.parent())).collect();
    CompletionWatchPaths {
        files,
        links,
        directories,
    }
}

fn watch_directories<'a>(parents: impl Iterator<Item = &'a Path>) -> impl Iterator<Item = PathBuf> {
    parents
        .filter_map(|parent| parent.ancestors().find(|dir| dir.is_dir()))
        .filter_map(|dir| dir.canonicalize().ok())
        .flat_map(|dir| {
            let parent = dir.parent().map(Path::to_path_buf);
            std::iter::once(dir).chain(parent)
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
        self.completions.retain(|path, _| files.contains(path));
        for path in files {
            self.completions
                .entry(path.clone())
                .or_insert_with(|| CompletionWatchPaths {
                    files: BTreeSet::from([path.clone()]),
                    ..Default::default()
                });
        }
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
        let dirs: BTreeSet<_> = watch_directories(
            self.config_target
                .iter()
                .chain(&self.config_links)
                .chain(&self.scripts)
                .chain(&self.script_links)
                .filter_map(|path| path.parent())
                .chain(self.script_directory.as_deref()),
        )
        .chain(
            self.completions
                .values()
                .flat_map(|watched| watched.directories.iter().cloned()),
        )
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
    fn config_snapshot_keeps_the_confidence_of_its_save_event() {
        use notify::event::DataChange;
        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        let current = Mutex::new(Some(Config::default()));
        let replacement =
            || parse_loaded_config(Path::new("config.toml"), "scrollback_lines = 5").unwrap();
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        install_config(&current, replacement(), save_confidence(data));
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
        install_config(&current, replacement(), save_confidence(rename));
        let current = current.lock();
        let config = current.as_ref().unwrap();
        assert_eq!(config.reload, ConfigReload::Confirmed);
        assert_eq!(config.scrollback_lines, 5);
    }

    #[test]
    fn startup_trims_only_for_an_explicit_valid_persistent_history_limit() {
        let stamp = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "term41-startup-config-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.toml");
        let default_limit = Config::default()
            .command_editor
            .max_persistent_history_per_dir;
        let check = |limit, trim| {
            let (config, change) = load_startup_config(&path);
            assert_eq!(config.command_editor.max_persistent_history_per_dir, limit);
            assert_eq!(change.persistent_history_trim, trim);
        };

        check(default_limit, None);
        std::fs::create_dir(&path).unwrap();
        check(default_limit, None);
        std::fs::remove_dir(&path).unwrap();
        for (text, limit, trim) in [
            (
                "[command_editor]\nmax_persistent_history_per_dir = 1\n[invalid",
                default_limit,
                None,
            ),
            ("[command_editor]\nenabled = true", default_limit, None),
            (
                "[command_editor]\nmax_persistent_history_per_dir = -1",
                default_limit,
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
            check(limit, trim);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_confirmed_reduction_requests_persistent_history_trim() {
        let previous_limit = Config::default()
            .command_editor
            .max_persistent_history_per_dir;
        let current = Mutex::new(Some(Config::default()));
        let reload = |value, confidence| {
            let text = format!("[command_editor]\nmax_persistent_history_per_dir = {value}");
            let parsed = parse_loaded_config(Path::new("config.toml"), &text).unwrap();
            install_config(&current, parsed, confidence)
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
        let trim = |value| {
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
            assert!(write_complete(kind, false));
            assert!(!confirmed_save(kind));
            let status = ReloadStatus::Confidence(save_confidence(kind));
            assert_eq!(status.confidence(), ConfigReload::Debounced);
            for value in ["5", "0", "'5'", "-1", "[5]", "true", "2.5", "500"] {
                let current = Mutex::new(Some(previous.clone()));
                let text = format!(
                    "opacity = 0.7\n[command_editor]\nmax_persistent_history_per_dir = {value}"
                );
                let parsed = parse_loaded_config(path, &text).unwrap();
                let installed = install_config(&current, parsed, status.confidence());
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
        for value in ["", "[command_editor]\nenabled = true"] {
            let parsed = parse_loaded_config(path, value).unwrap();
            let installed = install_config(&current, parsed, ConfigReload::Debounced);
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
        let installed = install_config(&current, parsed, status.confidence());
        assert_eq!(installed.change.persistent_history_trim, Some(5));
        assert!(installed.deferred.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_ambiguous_rename_reports_deferred_history_reduction() {
        let path = Path::new("config.toml");
        let kind = EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Any,
        ));
        let status = ReloadStatus::Confidence(save_confidence(kind));
        assert_eq!(status.confidence(), ConfigReload::Debounced);
        let current = Mutex::new(Some(Config::default()));
        let install = |contents| {
            let parsed = parse_loaded_config(path, contents).unwrap();
            install_config(&current, parsed, status.confidence())
        };
        let installed = install("[command_editor]\nmax_persistent_history_per_dir = 5");
        let warning = status
            .deferred_settings_warning(path, &installed.deferred)
            .unwrap();
        assert!(warning.contains("command_editor.max_persistent_history_per_dir"));
        assert!(warning.contains("Restart term41"));
        assert_eq!(installed.change.persistent_history_trim, None);

        let installed = install("[command_editor]\nmax_persistent_history_per_dir = 500");
        assert!(
            status
                .deferred_settings_warning(path, &installed.deferred)
                .is_none()
        );
    }

    #[test]
    fn invalid_history_limits_use_defaults_at_startup() {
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
            defaults.command_editor.max_persistent_history_per_dir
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
        let reload = |contents| {
            let parsed = parse_loaded_config(path, contents).unwrap();
            assert!(
                install_config(&current, parsed, ConfigReload::Confirmed)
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

    #[cfg(target_os = "linux")]
    #[test]
    fn unavailable_lease_reports_only_settings_that_were_deferred() {
        use std::io;

        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "term41-config-lease-{}-{stamp}",
            std::process::id()
        ));
        let path = base.join("config.toml");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(
            &path,
            "opacity = 0.5\nfonts = 'monospace'\nfont_size = 28\nfont_supersampling = 2\ngutter = \
             false\nstatus_line = 'indicator'\nscrollback_lines = \
             1000\n[command_editor]\nmax_history = 250\nmax_persistent_history_per_dir = 50",
        )
        .unwrap();
        let writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let current = Mutex::new(Some(Config::default()));
        let generation = ConfigGeneration::read(&path).unwrap();
        let deny_lease = |_: &std::fs::File| Err(io::Error::from_raw_os_error(libc::EACCES));
        let PublicationLoad::Ready((Ok(text), status)) =
            generation.load_with_lease(&path, false, deny_lease)
        else {
            panic!("expected a readable snapshot despite the denied lease");
        };
        assert_eq!(status.confidence(), ConfigReload::Unconfirmed);
        let replacement = parse_loaded_config(&path, &text).unwrap();
        let deferred = install_config(&current, replacement, status.confidence()).deferred;
        assert_eq!(
            deferred,
            [
                "scrollback_lines",
                "command_editor.max_persistent_history_per_dir",
                "fonts",
                "font_size",
                "font_supersampling",
                "gutter",
                "status_line"
            ]
        );
        let warning = status.deferred_settings_warning(&path, &deferred).unwrap();
        assert!(warning.contains(&deferred.join(", ")));
        assert!(warning.contains(&path.display().to_string()));
        assert!(warning.contains("Linux read lease unavailable"));
        assert!(warning.contains(&io::Error::from_raw_os_error(libc::EACCES).to_string()));
        assert!(warning.contains("Restart term41"));
        assert!(status.deferred_settings_warning(&path, &[]).is_none());
        {
            let current = current.lock();
            let config = current.as_ref().unwrap();
            assert_eq!(config.opacity, 0.5);
            assert_eq!(config.command_editor.max_history, 250);
            assert_eq!(config.scrollback_lines, crate::DEFAULT_SCROLLBACK);
            assert_eq!(config.font_size, Config::default().font_size);
            assert_eq!(
                config.command_editor.max_persistent_history_per_dir,
                crate::CommandEditorConfig::default().max_persistent_history_per_dir
            );
        }
        drop(writer);
        let PublicationLoad::Ready((Ok(text), status)) = generation.load(&path, false) else {
            panic!("expected a confirmed snapshot after the writer closed");
        };
        assert_eq!(status.confidence(), ConfigReload::Confirmed);
        let replacement = parse_loaded_config(&path, &text).unwrap();
        assert!(
            install_config(&current, replacement, status.confidence())
                .deferred
                .is_empty()
        );
        assert_eq!(current.lock().as_ref().unwrap().scrollback_lines, 1000);
        std::fs::remove_dir_all(base).unwrap();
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
    fn a_blocked_catalog_read_does_not_hold_or_replace_its_successor() {
        let path = PathBuf::from("catalog.json");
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
        loads.request(std::slice::from_ref(&path), |_| true, |_| false);
        loads.start_pending(|_| panic!("must register watches before reading"));
        let resolved = next(&loads);
        assert_eq!(
            loads.apply_result(resolved, &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(move |_| {
            wait.lock().recv_timeout(Duration::from_secs(5)).unwrap();
            Some(vec![config("old")])
        });
        loads.request(std::slice::from_ref(&path), |_| true, |_| false);
        loads.start_pending(|_| panic!("must register watches before reading"));
        let resolved = next(&loads);
        assert_eq!(
            loads.apply_result(resolved, &mut catalogs, &mut watches),
            (true, false)
        );
        loads.start_pending(move |_| Some(vec![config("new")]));

        let newer = next(&loads);
        assert_eq!(
            loads.apply_result(newer, &mut catalogs, &mut watches),
            (false, true)
        );
        release.send(()).unwrap();
        let older = next(&loads);
        assert_eq!(
            loads.apply_result(older, &mut catalogs, &mut watches),
            (false, false)
        );

        let mut editor = crate::CommandEditorConfig {
            completion_files: vec![path],
            ..Default::default()
        };
        catalogs.update_editor(&mut editor);
        assert_eq!(editor.command_completions[0].command, "new");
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
                    .iter()
                    .any(|entry| entry.command == "hardlinked")
                {
                    break;
                }
            }
        });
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
    fn publication_rejects_a_modified_or_replaced_generation() {
        with_watched_config("publication-generation", |path, _, _| {
            let target = path.parent().unwrap().with_file_name("target.toml");
            std::fs::write(&target, "font_size = 18").unwrap();
            std::os::unix::fs::symlink(&target, path).unwrap();
            let original = ConfigGeneration::read(path).unwrap();
            std::fs::write(&target, "font_size = 24\ngutter = false").unwrap();
            assert!(matches!(
                original.load(path, false),
                PublicationLoad::Superseded
            ));

            let original = ConfigGeneration::read(path).unwrap();
            let replacement = target.with_file_name("replacement");
            std::fs::write(&replacement, "font_size = 24\ngutter = false").unwrap();
            std::fs::rename(replacement, &target).unwrap();
            assert!(matches!(
                original.load(path, false),
                PublicationLoad::Superseded
            ));
        });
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
    #[test]
    fn coalesced_opens_cannot_reduce_retention_before_a_confirmed_save() {
        use std::io::Write;

        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::CreateKind;
        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        use crate::CommandEditorConfig;

        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "term41-config-coalesced-opens-{}-{stamp}",
            std::process::id()
        ));
        let path = base.join("config.toml");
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
            let watcher = watch_config_dir(&path, |_| {}).unwrap();
            let (send, events) = watch_event_channel();
            let (changed, changes) = mpsc::channel();
            let watched = &path;
            let shared = &current;
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    watched,
                    shared,
                    WatchPaths::default(),
                    CompletionCatalogs::default(),
                    |change| changed.send(change).unwrap(),
                );
            });
            let report = |kind| {
                send.send(WatchMessage::event(
                    Ok(Event::new(kind).add_path(path.clone())),
                    &path,
                ))
                .unwrap()
            };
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

            let staged = base.join("staged.toml");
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
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn queued_save_does_not_confirm_a_later_in_place_write() {
        use std::io::Write as _;

        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::CreateKind;
        use notify::event::ModifyKind;
        use notify::event::RenameMode;

        for save in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        ] {
            for writer_open in [false, true] {
                let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
                let base = std::env::temp_dir().join(format!(
                    "term41-config-queued-save-{}-{stamp}",
                    std::process::id()
                ));
                let path = base.join("config.toml");
                let watcher = watch_config_dir(&path, |_| {}).unwrap();
                std::fs::write(
                    &path,
                    "scrollback_lines = 50000\nfont_size = 31\n[command_editor]\nmax_history = \
                     1000\nmax_persistent_history_per_dir = 2000",
                )
                .unwrap();
                let current = Mutex::new(Some(load_from(&path).unwrap().resolve(None)));
                std::thread::scope(|scope| {
                    let (send, events) = watch_event_channel();
                    let (changed, changes) = mpsc::channel();
                    let report = |kind, touched: &Path| {
                        send.send(WatchMessage::event(
                            Ok(Event::new(kind).add_path(touched.to_owned())),
                            &path,
                        ))
                        .unwrap();
                    };
                    if !writer_open {
                        report(save, &path);
                    }
                    let mut draft = std::fs::File::create(&path).unwrap();
                    write!(
                        draft,
                        "scrollback_lines = 1000\nfont_size = 25\n[command_editor]\nmax_history = \
                         10\nmax_persistent_history_per_dir = 20"
                    )
                    .unwrap();
                    let draft = if writer_open {
                        report(save, &path);
                        Some(draft)
                    } else {
                        drop(draft);
                        None
                    };
                    report(EventKind::Create(CreateKind::Folder), &base.join("scripts"));
                    send.send(WatchMessage::Flush(
                        Instant::now() + Duration::from_secs(30),
                    ))
                    .unwrap();
                    let watched = &path;
                    let shared = &current;
                    scope.spawn(move || {
                        watch_config_events(
                            watcher,
                            events,
                            watched,
                            shared,
                            WatchPaths::default(),
                            CompletionCatalogs::default(),
                            |_| changed.send(()).unwrap(),
                        );
                    });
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
                        report(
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
                std::fs::remove_dir_all(base).unwrap();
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

        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "term41-config-chmod-after-save-{}-{stamp}",
            std::process::id()
        ));
        let path = base.join("config.toml");
        let watcher = watch_config_dir(&path, |_| {}).unwrap();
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
            let (send, events) = watch_event_channel();
            let (changed, changes) = mpsc::channel();
            let report = |kind, touched: &Path| {
                send.send(WatchMessage::event(
                    Ok(Event::new(kind).add_path(touched.to_owned())),
                    &path,
                ))
                .unwrap();
            };
            let save = EventKind::Access(AccessKind::Close(AccessMode::Write));
            std::fs::write(
                &path,
                "opacity = 0.5\nscrollback_lines = \
                 1000\n[command_editor]\nmax_persistent_history_per_dir = 20",
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            report(save, &path);
            let writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            report(
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                &path,
            );
            report(EventKind::Create(CreateKind::Folder), &base.join("scripts"));
            send.send(WatchMessage::Flush(
                Instant::now() + Duration::from_secs(30),
            ))
            .unwrap();
            let watched = &path;
            let shared = &current;
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    watched,
                    shared,
                    WatchPaths::default(),
                    CompletionCatalogs::default(),
                    |change| changed.send(change).unwrap(),
                );
            });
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

            report(save, &path);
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
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rescan_invalidates_queued_save_confirmation() {
        use std::io::Write;

        use notify::event::AccessKind;
        use notify::event::AccessMode;
        use notify::event::Flag;

        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "term41-config-rescan-{}-{stamp}",
            std::process::id()
        ));
        let path = base.join("config.toml");
        let current = Mutex::new(Some(Config {
            scrollback_lines: 50_000,
            ..Config::default()
        }));
        let watcher = watch_config_dir(&path, |_| {}).unwrap();
        std::thread::scope(|scope| {
            let (send, events) = watch_event_channel();
            let (changed, changes) = mpsc::channel();
            let save = || {
                Event::new(EventKind::Access(AccessKind::Close(AccessMode::Write)))
                    .add_path(path.clone())
            };

            // Queue events before starting the consumer. The write that
            // truncated the saved file is among the events lost before rescan.
            std::fs::write(&path, "scrollback_lines = 50000").unwrap();
            send.send(WatchMessage::event(Ok(save()), &path)).unwrap();
            let mut draft = std::fs::File::create(&path).unwrap();
            writeln!(draft, "scrollback_lines = 1000\nbackground_opacity = 0.7").unwrap();
            send.send(WatchMessage::event(
                Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)),
                &path,
            ))
            .unwrap();

            let watched = &path;
            let shared = &current;
            scope.spawn(move || {
                watch_config_events(
                    watcher,
                    events,
                    watched,
                    shared,
                    WatchPaths::default(),
                    CompletionCatalogs::default(),
                    |_| changed.send(()).unwrap(),
                );
            });
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            {
                let config = current.lock();
                let config = config.as_ref().unwrap();
                assert_eq!(config.background_opacity, 0.7);
                assert_eq!(config.scrollback_lines, 50_000);
            }

            drop(draft);
            send.send(WatchMessage::event(Ok(save()), &path)).unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().scrollback_lines, 1_000);
        });
        std::fs::remove_dir_all(base).unwrap();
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
            let deadline = Instant::now() + Duration::from_secs(5);
            while commands() != ["old-a", "old-b"] {
                changes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }

            let mut draft = std::fs::File::create(&first).unwrap();
            draft.write_all(b"[]").unwrap();
            std::fs::write(&second, r#"{"command":"new-b"}"#).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                changes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                let loaded = commands();
                assert_eq!(loaded.first().map(String::as_str), Some("old-a"));
                if loaded == ["old-a", "new-b"] {
                    break;
                }
            }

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
        with_watched_config_events(name, |path, current, changes, _| {
            exercise(path, current, changes);
        });
    }

    fn with_watched_config_events(
        name: &str,
        exercise: impl FnOnce(&Path, &Mutex<Option<Config>>, &mpsc::Receiver<()>, &Mutex<()>),
    ) {
        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let root =
            std::env::temp_dir().join(format!("term41-{name}-{}-{stamp}", std::process::id()));
        let base = root.join("config");
        let path = base.join("config.toml");
        let current = Mutex::new(Some(Config::default()));
        let delivery = std::sync::Arc::new(Mutex::new(()));
        std::thread::scope(|scope| {
            let (sender, events) = watch_event_channel();
            let weak = std::sync::Arc::downgrade(&sender);
            let event_delivery = delivery.clone();
            let watcher = watch_config_dir(&path, move |message| {
                let _delivery = event_delivery.lock();
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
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
                    |_| {
                        let _ = changed.send(());
                    },
                );
            });
            exercise(&path, &current, &changes, &delivery);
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
            let (sender, events) = watch_event_channel();
            let weak = std::sync::Arc::downgrade(&sender);
            let mut watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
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
                    move |_| {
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
            let (keep_events_open, events) = watch_event_channel();
            let event_sender = std::sync::Arc::downgrade(&keep_events_open);
            let mut watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = event_sender.upgrade() {
                    let _ = sender.send(message);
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
                    move |_| {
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
            std::fs::write(&target, "background_opacity = 0.7").unwrap();
            changes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(current.lock().as_ref().unwrap().background_opacity, 0.7);

            // The initial load may only have seen the directory appear.
            // Once watched, a complete save can also change the live grid.
            std::fs::write(&target, "font_size = 33").unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while current.lock().as_ref().unwrap().font_size != 33.0 {
                changes
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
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
                    CompletionCatalogs::default(),
                    |_| {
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
            let (sender, events) = watch_event_channel();
            let weak = std::sync::Arc::downgrade(&sender);
            let mut watcher = watch_config_dir(&path, move |message| {
                if let Some(sender) = weak.upgrade() {
                    let _ = sender.send(message);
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
                    move |_| {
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
            paths.completions.insert(
                configured_path.clone(),
                completion_watch_paths(&configured_path),
            );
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

        std::fs::File::create_new(&path)
            .unwrap()
            .set_len(MAX_CONFIG_BYTES + 1)
            .unwrap();
        assert!(matches!(
            reload_from(&current, &path),
            Err(ConfigLoadError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::InvalidData
        ));
        assert_eq!(current.lock().as_ref().unwrap().font_size, 37.0);

        std::fs::write(&path, "font_size = 19\ngutter = true").unwrap();
        reload_from(&current, &path).unwrap();
        assert_eq!(current.lock().as_ref().unwrap().font_size, 19.0);
        assert!(current.lock().as_ref().unwrap().gutter);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn config_fifo_is_rejected_without_a_writer() {
        let path = std::env::temp_dir().join(format!("term41-config-fifo-{}", std::process::id()));
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (send, receive) = mpsc::channel();
        let fifo = path.clone();
        std::thread::spawn(move || send.send(load_from(&fifo)).unwrap());
        let result = receive.recv_timeout(Duration::from_secs(5));
        std::fs::remove_file(path).unwrap();
        assert!(matches!(
            result.unwrap(),
            Err(ConfigLoadError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::InvalidData
        ));
    }
}

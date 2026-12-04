use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use notify::Event;
use notify::EventKind;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;
use parking_lot::Mutex;

use crate::Config;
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

/// Read the user's configuration without starting a file watcher.
pub fn load_config() -> std::io::Result<Config> {
    let Some(path) = config_path() else {
        return Ok(Config::default());
    };
    match load_from(&path) {
        Ok(config) => Ok(config),
        Err(ConfigLoadError::Read { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(Config::default())
        }
        Err(error) => Err(std::io::Error::other(error)),
    }
}

fn reload_from(
    current: &Mutex<Option<Config>>,
    path: &Path,
) -> Result<(), ConfigLoadError> {
    let replacement = load_from(path)?;
    *current.lock() = Some(replacement);
    Ok(())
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

pub fn init_config(
    config_reload: Arc<AtomicBool>,
    render_thread_handle: Arc<OnceLock<std::thread::Thread>>,
) -> Config {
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
    let watcher = config_path
        .parent()
        .and_then(|dir| watch_config_dir(dir, sender));
    let config = match load_from(&config_path) {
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
    *current = Some(config.clone());
    drop(current);

    if let Some(watcher) = watcher {
        spawn_config_watcher(
            watcher,
            events,
            config_path,
            config_reload,
            render_thread_handle,
        );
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
    sender: mpsc::Sender<notify::Result<Event>>,
) -> Option<RecommendedWatcher> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        warn!("failed to create config dir {}: {e}", dir.display());
        return None;
    }

    let mut watcher = match notify::recommended_watcher(sender) {
        Ok(watcher) => watcher,
        Err(e) => {
            warn!("failed to create config watcher: {e}");
            return None;
        }
    };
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
    config_reload: Arc<AtomicBool>,
    render_thread_handle: Arc<OnceLock<std::thread::Thread>>,
) {
    std::thread::Builder::new()
        .name("config-watcher".into())
        .spawn(move || {
            // Keep the watch registered until the event loop exits.
            let _watcher = watcher;
            watch_config_events(
                events,
                &config_path,
                &CONFIG,
                &config_reload,
                &render_thread_handle,
            );
        })
        .expect("spawn config watcher");
}

fn watch_config_events(
    events: mpsc::Receiver<notify::Result<Event>>,
    config_path: &Path,
    current: &Mutex<Option<Config>>,
    config_reload: &AtomicBool,
    render_thread_handle: &OnceLock<std::thread::Thread>,
) {
    let scripts_dir = config_path.with_file_name("scripts");
    for result in events {
        let event = match result {
            Ok(e) => e,
            Err(e) => {
                warn!("config watcher error: {e}");
                continue;
            }
        };
        if !matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
            continue;
        }
        let touches_config = event.paths.iter().any(|path| path == config_path);
        let touches_script = event
            .paths
            .iter()
            .any(|path| path.starts_with(&scripts_dir));
        if !touches_config && !touches_script {
            continue;
        }

        if touches_config && let Err(error) = reload_from(current, config_path) {
            warn!("{error}; keeping the last valid configuration");
            continue;
        }

        config_reload.store(true, Ordering::Release);
        if let Some(thread) = render_thread_handle.get() {
            thread.unpark();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let config_reload = AtomicBool::new(false);
        let render_thread = OnceLock::from(thread::current());

        thread::scope(|scope| {
            let (sender, events) = mpsc::channel();
            let _watcher = watch_config_dir(&dir, sender).expect("watch missing config directory");
            scope.spawn(|| {
                watch_config_events(events, &path, &current, &config_reload, &render_thread)
            });

            assert!(!path.exists());
            std::fs::write(&path, "font_size = 37").unwrap();

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if config_reload.swap(false, Ordering::Acquire)
                    && current.lock().as_ref().unwrap().font_size == 37.0
                {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "config reload timed out");
                thread::park_timeout(remaining);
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

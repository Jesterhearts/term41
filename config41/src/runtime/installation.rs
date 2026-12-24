use std::fs::File;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::io::{
    self,
};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use utils41::regular_file::open_regular_file_with_metadata;
use utils41::regular_file::read_regular_file_with_len;
use utils41::regular_file::read_regular_text;

use super::ConfigRuntime;
use super::ConfigSnapshot;
use super::LiveConfig;
use crate::Config;
use crate::command_editor::KEEP_ALL_PERSISTENT_HISTORY;
use crate::schema::ParsedConfig;
use crate::schema::parse_config;

pub(super) const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub(super) enum ConfigLoadError {
    #[error("failed to read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse {}: {source}", path.display())]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
}

pub(super) fn load_from(path: &Path) -> Result<ParsedConfig, ConfigLoadError> {
    let contents =
        read_regular_text(path, MAX_CONFIG_BYTES).map_err(|source| ConfigLoadError::Read {
            path: path.to_owned(),
            source,
        })?;
    parse_loaded_config(path, &contents)
}

pub(super) fn parse_loaded_config(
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

/// A live publication can contain changes in more than one category.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigChange {
    pub settings_changed: bool,
    pub scripts_changed: bool,
    pub catalogs_changed: bool,
    /// Only report edits to this setting so other saves preserve a palette
    /// override.
    pub log_level: Option<log::LevelFilter>,
    pub persistent_history_trim: Option<usize>,
}

impl ConfigChange {
    pub(super) const CATALOGS: Self = Self {
        catalogs_changed: true,
        ..Self::NONE
    };
    const NONE: Self = Self {
        settings_changed: false,
        scripts_changed: false,
        catalogs_changed: false,
        log_level: None,
        persistent_history_trim: None,
    };
    pub(super) const SCRIPTS: Self = Self {
        scripts_changed: true,
        ..Self::NONE
    };
    pub const SETTINGS: Self = Self {
        settings_changed: true,
        ..Self::NONE
    };
}

pub(super) struct InstalledConfig {
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", target_os = "windows", test)),
        allow(dead_code)
    )]
    pub(super) deferred: Vec<&'static str>,
    pub(super) change: ConfigChange,
}

pub(super) fn install_config(
    runtime: &ConfigRuntime,
    replacement: ParsedConfig,
    reload: ConfigReload,
) -> InstalledConfig {
    let mut current = runtime.lock();
    let mut confirmed_history_limit = current
        .as_ref()
        .map_or(KEEP_ALL_PERSISTENT_HISTORY, |live| {
            live.confirmed_history_limit
        });
    let previous = current.as_ref().map(|live| live.config.as_ref());
    let configured_limits = replacement.configured_limits;
    let valid_history_limit = replacement.valid_persistent_history_limit();
    let mut replacement = replacement.resolve(previous.map(|old| old.settings.as_ref()));
    let mut deferred = Vec::new();
    let mut change = ConfigChange::SETTINGS;
    if previous.is_some_and(|old| old.log_level != replacement.log_level) {
        change.log_level = Some(replacement.log_level);
    }
    if reload == ConfigReload::Unconfirmed
        && let Some(previous) = previous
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
        && let Some(previous) = previous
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
        if limit < confirmed_history_limit
            && (confirmed_history_limit != KEEP_ALL_PERSISTENT_HISTORY
                || configured_limits.per_directory.is_some())
        {
            change.persistent_history_trim = Some(limit);
        }
        confirmed_history_limit = limit;
    }
    let pending_limits = if reload == ConfigReload::Confirmed {
        crate::HistoryLimits::default()
    } else {
        let editor = &replacement.command_editor;
        crate::HistoryLimits {
            // Existing tabs keep their rows after a debounced save. Keep the
            // reduction reviewable through repeated watcher events.
            scrollback: configured_limits.scrollback.filter(|&lines| {
                previous.is_some_and(|old| {
                    lines < old.scrollback_lines
                        || (lines == old.scrollback_lines
                            && old.pending_limits.scrollback == Some(lines))
                })
            }),
            commands: configured_limits
                .commands
                .filter(|&count| count < editor.max_history),
            per_directory: configured_limits
                .per_directory
                .filter(|&count| count < editor.max_persistent_history_per_dir),
        }
    };
    runtime.publish(
        &mut current,
        LiveConfig {
            config: Arc::new(ConfigSnapshot {
                settings: Arc::new(replacement),
                pending_limits,
                approved_limits: crate::HistoryLimits::default(),
                reload,
            }),
            confirmed_history_limit,
        },
    );
    InstalledConfig { deferred, change }
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    identity: (u32, u64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

impl FileStamp {
    #[cfg(target_os = "linux")]
    fn content_stamp(&self) -> ((u64, u64), u64, Option<SystemTime>) {
        (self.identity, self.len, self.modified)
    }

    fn from_file(
        _file: &File,
        metadata: &Metadata,
    ) -> io::Result<Self> {
        Ok(Self::from_metadata(
            metadata,
            #[cfg(windows)]
            windows_file_identity(_file)?,
        ))
    }

    fn from_metadata(
        metadata: &Metadata,
        #[cfg(windows)] identity: (u32, u64),
    ) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;

        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            #[cfg(windows)]
            identity,
            #[cfg(not(unix))]
            created: metadata.created().ok(),
        }
    }
}

#[cfg(not(windows))]
fn config_stamp(path: &Path) -> Option<FileStamp> {
    path.metadata()
        .ok()
        .filter(Metadata::is_file)
        .as_ref()
        .map(FileStamp::from_metadata)
}

#[cfg(windows)]
fn config_stamp(path: &Path) -> Option<FileStamp> {
    use std::os::windows::fs::OpenOptionsExt as _;

    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

    // Observation must also work while a writer holds the file open.
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok().filter(Metadata::is_file)?;
    FileStamp::from_file(&file, &metadata).ok()
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_file_identity(file: &File) -> io::Result<(u32, u64)> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;

    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // The file keeps the handle live, and info has space for the structure
    // that the call initializes on success.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return Err(io::Error::last_os_error());
        }
        info.assume_init()
    };
    Ok((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

pub(super) fn load_stable_config(path: &Path) -> Result<ParsedConfig, ConfigLoadError> {
    let text = read_stable_config(path).map_err(|source| ConfigLoadError::Read {
        path: path.to_owned(),
        source,
    })?;
    parse_loaded_config(path, &text)
}

fn read_stable_config(path: &Path) -> io::Result<String> {
    let (file, metadata) = open_regular_file_with_metadata(path)?;
    #[cfg(target_os = "linux")]
    utils41::regular_file::read_lease::acquire(&file)?;

    // A replacement can leave the opened file readable. Compare both the
    // handle and the current path while the writer exclusion is still held.
    let before = FileStamp::from_file(&file, &metadata)?;
    let text = read_regular_file_with_len(&file, metadata.len(), MAX_CONFIG_BYTES);
    if before != FileStamp::from_file(&file, &file.metadata()?)?
        || Some(before) != config_stamp(path)
    {
        return Err(ErrorKind::WouldBlock.into());
    }
    text
}

pub(super) struct ConfigObservation {
    stamp: Option<FileStamp>,
    pub(super) retry: bool,
}

impl ConfigObservation {
    #[cfg(target_os = "linux")]
    pub(super) fn before_read(path: &Path) -> Self {
        Self {
            stamp: config_stamp(path),
            retry: false,
        }
    }

    pub(super) fn file_changed(
        &self,
        path: &Path,
    ) -> bool {
        self.stamp != config_stamp(path)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn content_changed(
        &self,
        path: &Path,
    ) -> bool {
        // Losing or regaining access to the path can leave one stamp missing.
        let (Some(before), Some(after)) = (&self.stamp, config_stamp(path)) else {
            return false;
        };
        before.content_stamp() != after.content_stamp()
    }
}

pub(super) struct StartupConfig {
    pub(super) config: ConfigSnapshot,
    pub(super) change: ConfigChange,
    pub(super) observed: ConfigObservation,
}

struct StartupRead {
    parsed: Result<ParsedConfig, ConfigLoadError>,
    confirmation: io::Result<()>,
    stamp: Option<FileStamp>,
}

fn read_startup_file(path: &Path) -> StartupRead {
    let read_error = |source| ConfigLoadError::Read {
        path: path.to_owned(),
        source,
    };
    let (file, metadata) = match open_regular_file_with_metadata(path) {
        Ok(opened) => opened,
        Err(error) => {
            // Keep a stamp even if an exclusive writer denied the open.
            // For other failures, treat a file that becomes readable as new.
            let kind = error.kind();
            let stamp = (kind == ErrorKind::WouldBlock)
                .then(|| config_stamp(path))
                .flatten();
            return StartupRead {
                parsed: Err(read_error(error)),
                confirmation: Err(kind.into()),
                stamp,
            };
        }
    };
    let (stamp, confirmation) = match FileStamp::from_file(&file, &metadata) {
        Ok(stamp) => (Some(stamp), confirm_startup_file(&file)),
        Err(error) => (None, Err(error)),
    };
    let text = read_regular_file_with_len(&file, metadata.len(), MAX_CONFIG_BYTES);
    // On Linux the lease only needs to cover the read.
    drop(file);
    let parsed = text
        .map_err(read_error)
        .and_then(|text| parse_loaded_config(path, &text));
    StartupRead {
        parsed,
        confirmation,
        stamp,
    }
}

fn confirm_startup_file(_file: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return utils41::regular_file::read_lease::acquire(_file);
    #[cfg(target_os = "windows")]
    return Ok(());
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "cannot exclude an active config writer on this platform",
    ))
}

pub(super) fn load_startup_config(path: &Path) -> StartupConfig {
    resolve_startup_config(path, read_startup_file(path))
}

fn resolve_startup_config(
    path: &Path,
    read: StartupRead,
) -> StartupConfig {
    let StartupRead {
        parsed,
        confirmation,
        stamp,
    } = read;
    let retry = confirmation
        .as_ref()
        .is_err_and(|error| error.kind() == ErrorKind::WouldBlock);
    let confirmed = confirmation.is_ok();
    let missing = matches!(&parsed, Err(ConfigLoadError::Read { source, .. })
        if source.kind() == ErrorKind::NotFound);
    let unreadable = parsed.is_err() && !missing;
    let configured_limit = parsed
        .as_ref()
        .ok()
        .and_then(|parsed| parsed.configured_limits.per_directory);
    let (mut config, change) = match parsed {
        Ok(parsed) => {
            let change = ConfigChange {
                persistent_history_trim: configured_limit.filter(|_| confirmed),
                ..ConfigChange::default()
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
    let mut pending_limits = crate::HistoryLimits::default();
    if unreadable || (!confirmed && (!missing || retry)) {
        // Command writes enforce the live limit too, including against history
        // saved under a higher limit in an earlier session.
        config.command_editor.max_persistent_history_per_dir = KEEP_ALL_PERSISTENT_HISTORY;
        pending_limits.per_directory =
            configured_limit.filter(|&limit| limit < KEEP_ALL_PERSISTENT_HISTORY);
        if let Err(error) = confirmation
            && configured_limit.is_some()
            && !retry
        {
            warn!(
                "Persistent history pruning deferred: cannot confirm {}: {error}",
                path.display()
            );
        }
    }
    StartupConfig {
        config: ConfigSnapshot {
            settings: Arc::new(config),
            pending_limits,
            approved_limits: crate::HistoryLimits::default(),
            reload: ConfigReload::default(),
        },
        change,
        observed: ConfigObservation { stamp, retry },
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    use std::io::Write as _;
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    use std::time::Instant;

    use notify::EventKind;
    #[cfg(target_os = "windows")]
    use notify::event::CreateKind;
    use notify::event::DataChange;
    use notify::event::ModifyKind;
    use notify::event::RenameMode;

    use super::*;
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    use crate::runtime::ConfigPublication;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    use crate::runtime::WATCH_DEBOUNCE;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    use crate::runtime::publication::ReloadStatus;
    #[cfg(target_os = "windows")]
    use crate::runtime::publication::confirmed_save;
    use crate::runtime::publication::save_confidence;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    use crate::runtime::tests::TEST_TIMEOUT;
    #[cfg(target_os = "windows")]
    use crate::runtime::watch_event::write_complete;

    #[test]
    fn config_snapshot_keeps_the_confidence_of_its_save_event() {
        let current = ConfigRuntime::with_config(Config::default());
        let replacement =
            || parse_loaded_config(Path::new("config.toml"), "scrollback_lines = 5").unwrap();
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));

        install_config(&current, replacement(), save_confidence(data));
        {
            let current = current.lock();
            let config = &current.as_ref().unwrap().config;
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
        let config = &current.as_ref().unwrap().config;
        assert_eq!(config.reload, save_confidence(rename));
        assert_eq!(config.scrollback_lines, 5);
    }

    #[test]
    fn repeated_saves_keep_only_pending_scrollback_reductions() {
        let current = ConfigRuntime::with_config(Config {
            scrollback_lines: 100,
            ..Default::default()
        });

        for (lines, pending) in [(100, None), (150, None), (50, Some(50)), (50, Some(50))] {
            let parsed = parse_loaded_config(
                Path::new("config.toml"),
                &format!("scrollback_lines = {lines}"),
            )
            .unwrap();
            install_config(&current, parsed, ConfigReload::Debounced);
            assert_eq!(
                current
                    .lock()
                    .as_ref()
                    .unwrap()
                    .config
                    .pending_limits
                    .scrollback,
                pending
            );
        }
    }

    #[test]
    fn manual_review_applies_only_explicit_limits_once() {
        use crate::runtime::approve_limits;
        let current = ConfigRuntime::with_config(Config::default());

        let parsed = parse_loaded_config(
            Path::new("config.toml"),
            "scrollback_lines = 10\n[command_editor]\nmax_history = \
             4\nmax_persistent_history_per_dir = 2",
        )
        .unwrap();
        install_config(&current, parsed, ConfigReload::Unconfirmed);
        let mut guard = current.lock();
        let cfg = guard.as_mut().unwrap();
        let limits = cfg.config.pending_limits;
        assert_eq!(
            limits,
            crate::HistoryLimits {
                scrollback: Some(10),
                commands: Some(4),
                per_directory: Some(2)
            }
        );
        assert!(
            approve_limits(
                cfg,
                crate::HistoryLimits {
                    scrollback: Some(1),
                    ..limits
                }
            )
            .is_none()
        );
        assert_ne!(cfg.config.scrollback_lines, 10);
        assert_eq!(
            approve_limits(cfg, limits).unwrap().persistent_history_trim,
            Some(2)
        );
        assert_eq!(cfg.config.scrollback_lines, 10);
        assert_eq!(cfg.config.command_editor.max_history, 4);
        assert_eq!(cfg.config.command_editor.max_persistent_history_per_dir, 2);
        assert!(approve_limits(cfg, limits).is_none());
        drop(guard);
        let parsed = parse_loaded_config(
            Path::new("config.toml"),
            "[command_editor]\nmax_persistent_history_per_dir = 5",
        )
        .unwrap();
        let installed = install_config(&current, parsed, ConfigReload::Confirmed);
        assert_eq!(installed.change.persistent_history_trim, None);
    }

    #[test]
    fn startup_trims_only_for_a_confirmed_explicit_valid_persistent_history_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let default_limit = Config::default()
            .command_editor
            .max_persistent_history_per_dir;
        let check = |limit, trim| {
            let StartupConfig {
                config,
                change,
                observed,
            } = load_startup_config(&path);
            let retry = observed.retry;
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
        let StartupConfig {
            config,
            change,
            observed,
        } = resolve_startup_config(
            &path,
            StartupRead {
                parsed: load_from(&path),
                confirmation: unavailable,
                stamp: None,
            },
        );
        let retry = observed.retry;

        assert_eq!(config.opacity, 0.5);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
        assert_eq!(change.persistent_history_trim, None);
        assert!(!retry);
        let reviewed = config.pending_limits;
        assert_eq!(
            reviewed,
            crate::HistoryLimits {
                per_directory: Some(1),
                ..Default::default()
            }
        );
        let mut live = LiveConfig::new(config);
        let change = super::super::approve_limits(&mut live, reviewed).unwrap();
        assert_eq!(change.persistent_history_trim, Some(1));
        assert_eq!(live.confirmed_history_limit, 1);
    }

    #[test]
    fn invalid_startup_retention_waits_for_a_valid_confirmed_reload() {
        let path = Path::new("config.toml");
        let invalid = "[command_editor]\nmax_persistent_history_per_dir = '5'";
        let valid = "[command_editor]\nmax_persistent_history_per_dir = 5";
        let StartupConfig {
            config,
            change: startup,
            ..
        } = resolve_startup_config(
            path,
            StartupRead {
                parsed: parse_loaded_config(path, invalid),
                confirmation: Ok(()),
                stamp: None,
            },
        );
        assert_eq!(startup.persistent_history_trim, None);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );

        let current = ConfigRuntime::with_snapshot(config);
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
            let installed = install_config(&current, replacement, confidence);
            assert_eq!(installed.change.persistent_history_trim, expected_trim);
            let current = current.lock();
            assert_eq!(
                current
                    .as_ref()
                    .unwrap()
                    .config
                    .command_editor
                    .max_persistent_history_per_dir,
                expected_limit
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn startup_keeps_history_until_a_split_save_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut writer = std::fs::File::create(&path).unwrap();
        write!(
            writer,
            "opacity = 0.5\n[command_editor]\nmax_persistent_history_per_dir = 1"
        )
        .unwrap();
        let StartupConfig {
            config,
            change,
            observed,
        } = load_startup_config(&path);
        let retry = observed.retry;
        assert!(retry);
        #[cfg(target_os = "linux")]
        assert_eq!(config.opacity, 0.5);
        #[cfg(target_os = "windows")]
        assert_eq!(config.opacity, Config::default().opacity);
        assert_eq!(change.persistent_history_trim, None);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            usize::MAX
        );

        let current = ConfigRuntime::with_snapshot(config);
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

        let installed = install_config(&current, replacement.unwrap(), status.confidence());
        assert_eq!(installed.change.persistent_history_trim, Some(1000));
        assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.5);
        assert_eq!(
            current
                .lock()
                .as_ref()
                .unwrap()
                .config
                .command_editor
                .max_persistent_history_per_dir,
            1000
        );
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_completed_startup_save_without_a_limit_does_not_trim_all_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut writer = std::fs::File::create(&path).unwrap();
        let StartupConfig {
            config,
            change,
            observed,
        } = load_startup_config(&path);
        let retry = observed.retry;
        assert!(retry);
        assert_eq!(change.persistent_history_trim, None);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
        let current = ConfigRuntime::with_snapshot(config);
        writeln!(writer, "opacity = 0.5").unwrap();
        drop(writer);

        let mut publication = ConfigPublication::new(retry);
        let timeout = Instant::now() + TEST_TIMEOUT;
        let (replacement, status) = loop {
            if let Some(replacement) = publication.flush(&path, publication.deadline().unwrap()) {
                break replacement;
            }
            assert!(Instant::now() < timeout, "startup save was not confirmed");
            std::thread::sleep(WATCH_DEBOUNCE);
        };
        assert_eq!(status.confidence(), ConfigReload::Confirmed);

        let installed = install_config(&current, replacement.unwrap(), status.confidence());
        assert_eq!(installed.change.persistent_history_trim, None);
        let config = current.lock();
        let config = &config.as_ref().unwrap().config;
        assert_eq!(config.opacity, 0.5);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            Config::default()
                .command_editor
                .max_persistent_history_per_dir,
        );
    }

    #[test]
    fn log_level_reload_reports_edits_and_removal_only() {
        let current = ConfigRuntime::with_config(Config::default());

        let reload = |text| {
            let parsed = parse_loaded_config(Path::new("config.toml"), text).unwrap();
            install_config(&current, parsed, ConfigReload::Confirmed)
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
        let current = ConfigRuntime::with_config(Config::default());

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
                .config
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

    #[test]
    fn tentative_history_increases_do_not_raise_the_baseline_for_pruning() {
        for tentative in [ConfigReload::Unconfirmed, ConfigReload::Debounced] {
            let initial = Config::default();
            let default_limit = initial.command_editor.max_persistent_history_per_dir;

            let current = ConfigRuntime::with_config(initial);
            let expect_reload = |setting: &str, confidence, live_limit, trim| {
                let parsed = parse_loaded_config(Path::new("config.toml"), setting).unwrap();
                let installed = install_config(&current, parsed, confidence);
                assert_eq!(installed.change.persistent_history_trim, trim);
                assert_eq!(
                    current
                        .lock()
                        .as_ref()
                        .unwrap()
                        .config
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
    fn windows_detects_config_replacement_with_unchanged_size_and_times() {
        use std::fs::FileTimes;
        use std::os::windows::fs::FileTimesExt as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let replacement = directory.path().join("replacement.toml");
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        for (name, contents) in [(&path, "font_size = 20"), (&replacement, "font_size = 21")] {
            std::fs::write(name, contents).unwrap();
            File::options()
                .write(true)
                .open(name)
                .unwrap()
                .set_times(FileTimes::new().set_created(time).set_modified(time))
                .unwrap();
        }
        let startup = load_startup_config(&path);
        let (file, metadata) = open_regular_file_with_metadata(&path).unwrap();
        let before = FileStamp::from_file(&file, &metadata).unwrap();
        assert!(!startup.observed.file_changed(&path));

        std::fs::rename(&path, directory.path().join("old.toml")).unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let after = config_stamp(&path).unwrap();
        assert_eq!(before.len, after.len);
        assert_eq!(before.modified, after.modified);
        assert_eq!(before.created, after.created);
        assert_ne!(before.identity, after.identity);
        assert!(startup.observed.file_changed(&path));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_keeps_the_active_config_while_shared_or_exclusive_writers_are_open() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let mut shared_writer = std::fs::OpenOptions::new();
        shared_writer.write(true).truncate(true);
        let mut exclusive_writer = shared_writer.clone();
        exclusive_writer.share_mode(0);
        for options in [shared_writer, exclusive_writer] {
            for event in [
                EventKind::Modify(ModifyKind::Data(DataChange::Any)),
                EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(&path, "opacity = 0.5").unwrap();
                let StartupConfig {
                    config,
                    change: _,
                    observed,
                } = load_startup_config(&path);
                let retry = observed.retry;
                assert_eq!(config.opacity, 0.5);
                assert!(!retry);
                let current = ConfigRuntime::with_snapshot(config);
                let mut writer = options.open(&path).unwrap();
                write!(writer, "opacity = 0.7").unwrap();
                let mut publication = ConfigPublication::default();
                let deadline = Instant::now();
                publication.saved(event, None, deadline);
                assert!(publication.flush(&path, deadline).is_none());
                assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.5);

                write!(writer, "5").unwrap();
                drop(writer);
                let (replacement, status) = publication
                    .flush(&path, publication.deadline().unwrap())
                    .unwrap();
                assert_eq!(status.confidence(), save_confidence(event));

                install_config(&current, replacement.unwrap(), status.confidence());
                assert_eq!(current.lock().as_ref().unwrap().config.opacity, 0.75);
                assert_eq!(publication.deadline(), None);
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_in_place_save_reports_only_deferred_history_reductions() {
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
                let current = ConfigRuntime::with_config(previous.clone());
                let text = format!(
                    "opacity = 0.7\n[command_editor]\nmax_persistent_history_per_dir = {value}"
                );
                let parsed = parse_loaded_config(path, &text).unwrap();

                let installed = install_config(&current, parsed, status.confidence());
                assert_eq!(installed.change.persistent_history_trim, None);
                let warning = status.deferred_settings_warning(path, &installed.deferred);
                let config = current.lock().as_ref().unwrap().config.clone();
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
                    let warning = warning.unwrap().log;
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

        let current = ConfigRuntime::with_config(previous);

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
                .log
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
    fn macos_catch_up_applies_layout_without_pruning_persistent_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let current = ConfigRuntime::with_config(Config::default());
        let text = "fonts = 'monospace'\nfont_size = 28\nfont_supersampling = 2\ngutter = \
                    false\nstatus_line = \
                    'indicator'\n[command_editor]\nmax_persistent_history_per_dir = 1";
        let expected = parse_loaded_config(&path, text).unwrap().resolve(None);
        std::fs::write(&path, text).unwrap();

        let mut publication = ConfigPublication::default();
        let due = Instant::now();
        publication.catch_up(due);
        let (replacement, status) = publication.flush(&path, due).unwrap();
        assert_eq!(status.confidence(), ConfigReload::Debounced);
        let installed = install_config(&current, replacement.unwrap(), status.confidence());
        assert_eq!(
            installed.deferred,
            ["command_editor.max_persistent_history_per_dir"]
        );
        assert_eq!(installed.change.persistent_history_trim, None);

        let config = current.published.load();
        assert_eq!(config.fonts, expected.fonts);
        assert_eq!(config.font_size, expected.font_size);
        assert_eq!(config.font_supersampling, expected.font_supersampling);
        assert_eq!(config.gutter, expected.gutter);
        assert_eq!(config.status_line, expected.status_line);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            Config::default()
                .command_editor
                .max_persistent_history_per_dir
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_rename_does_not_confirm_persistent_history_reductions() {
        let path = Path::new("config.toml");

        let initial = Config::default();

        let current = ConfigRuntime::with_config(initial);
        let install = |contents, confidence| {
            let parsed = parse_loaded_config(path, contents).unwrap();
            install_config(&current, parsed, confidence)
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
                .unwrap()
                .log;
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
        let current = ConfigRuntime::with_config(original.resolve(None));

        let reload = |contents| {
            let parsed = parse_loaded_config(path, contents).unwrap();
            assert!(
                install_config(&current, parsed, ConfigReload::Confirmed,)
                    .deferred
                    .is_empty()
            );
            current.lock().as_ref().unwrap().config.clone()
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
}

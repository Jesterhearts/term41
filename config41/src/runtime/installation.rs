use std::path::Path;
use std::path::PathBuf;

use parking_lot::Mutex;

use super::publication::read_config_excluding_writers;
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
    let contents = crate::read_regular_text(path, MAX_CONFIG_BYTES).map_err(|source| {
        ConfigLoadError::Read {
            path: path.to_owned(),
            source,
        }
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
    current: &Mutex<Option<Config>>,
    confirmed_history_limit: &mut usize,
    replacement: ParsedConfig,
    reload: ConfigReload,
) -> InstalledConfig {
    let mut current = current.lock();
    if let Some(limit) = current
        .as_ref()
        .and_then(|config| config.approved_limits.per_directory)
    {
        // Manual approval can change the baseline between watcher events.
        *confirmed_history_limit = limit;
    }
    let has_configured_history_limit = replacement.configured_persistent_history_limit.is_some();
    let valid_history_limit = replacement.valid_persistent_history_limit();
    let mut replacement = replacement.resolve(current.as_ref());
    let mut deferred = Vec::new();
    let mut change = ConfigChange::SETTINGS;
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
    if reload == ConfigReload::Confirmed {
        replacement.pending_limits = Default::default();
    } else {
        let editor = &replacement.command_editor;
        let limits = &mut replacement.pending_limits;
        // A debounced save may update the default for new tabs while
        // existing tabs keep their rows. Keep that reduction reviewable
        // through repeated watcher events.
        limits.scrollback = limits.scrollback.filter(|&lines| {
            current.as_ref().is_some_and(|old| {
                lines < old.scrollback_lines
                    || (lines == old.scrollback_lines
                        && old.pending_limits.scrollback == Some(lines))
            })
        });
        limits.commands = limits.commands.filter(|&n| n < editor.max_history);
        limits.per_directory = limits
            .per_directory
            .filter(|&n| n < editor.max_persistent_history_per_dir);
    }
    replacement.reload = reload;
    *current = Some(replacement);
    InstalledConfig { deferred, change }
}

pub(super) fn load_startup_config(path: &Path) -> (Config, ConfigChange, bool) {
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
                persistent_history_trim: parsed
                    .configured_persistent_history_limit
                    .filter(|_| confirmed),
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
    config.pending_limits.scrollback = None;
    config.pending_limits.commands = None;
    if confirmed {
        config.pending_limits.per_directory = None;
    }
    (config, change, retry)
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    use std::io::Write as _;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    use std::time::Instant;

    use notify::EventKind;
    #[cfg(target_os = "windows")]
    use notify::event::CreateKind;
    use notify::event::DataChange;
    use notify::event::ModifyKind;
    use notify::event::RenameMode;

    use super::*;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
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
    fn repeated_saves_keep_only_pending_scrollback_reductions() {
        let current = Mutex::new(Some(Config {
            scrollback_lines: 100,
            ..Default::default()
        }));
        let mut baseline = 200;
        for (lines, pending) in [(100, None), (150, None), (50, Some(50)), (50, Some(50))] {
            let parsed = parse_loaded_config(
                Path::new("config.toml"),
                &format!("scrollback_lines = {lines}"),
            )
            .unwrap();
            install_config(&current, &mut baseline, parsed, ConfigReload::Debounced);
            assert_eq!(
                current.lock().as_ref().unwrap().pending_limits.scrollback,
                pending
            );
        }
    }

    #[test]
    fn manual_review_applies_only_explicit_limits_once() {
        use crate::runtime::approve_limits;
        let current = Mutex::new(Some(Config::default()));
        let mut baseline = 200;
        let parsed = parse_loaded_config(
            Path::new("config.toml"),
            "scrollback_lines = 10\n[command_editor]\nmax_history = \
             4\nmax_persistent_history_per_dir = 2",
        )
        .unwrap();
        install_config(&current, &mut baseline, parsed, ConfigReload::Unconfirmed);
        let mut guard = current.lock();
        let cfg = guard.as_mut().unwrap();
        let limits = cfg.pending_limits;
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
        assert_ne!(cfg.scrollback_lines, 10);
        assert_eq!(
            approve_limits(cfg, limits).unwrap().persistent_history_trim,
            Some(2)
        );
        assert_eq!(cfg.scrollback_lines, 10);
        assert_eq!(cfg.command_editor.max_history, 4);
        assert_eq!(cfg.command_editor.max_persistent_history_per_dir, 2);
        assert!(approve_limits(cfg, limits).is_none());
        drop(guard);
        let parsed = parse_loaded_config(
            Path::new("config.toml"),
            "[command_editor]\nmax_persistent_history_per_dir = 5",
        )
        .unwrap();
        let installed = install_config(&current, &mut baseline, parsed, ConfigReload::Confirmed);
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
        #[cfg(target_os = "linux")]
        assert_eq!(config.opacity, 0.5);
        #[cfg(target_os = "windows")]
        assert_eq!(config.opacity, Config::default().opacity);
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
        assert_eq!(current.lock().as_ref().unwrap().opacity, 0.5);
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
        let timeout = Instant::now() + TEST_TIMEOUT;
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
                let (config, _, retry) = load_startup_config(&path);
                assert_eq!(config.opacity, 0.5);
                assert!(!retry);
                let current = Mutex::new(Some(config));
                let mut writer = options.open(&path).unwrap();
                write!(writer, "opacity = 0.7").unwrap();
                let mut publication = ConfigPublication::default();
                let deadline = Instant::now();
                publication.saved(event, None, deadline);
                assert!(publication.flush(&path, deadline).is_none());
                assert_eq!(current.lock().as_ref().unwrap().opacity, 0.5);

                write!(writer, "5").unwrap();
                drop(writer);
                let (replacement, status) = publication
                    .flush(&path, publication.deadline().unwrap())
                    .unwrap();
                assert_eq!(status.confidence(), save_confidence(event));
                let mut limit =
                    crate::CommandEditorConfig::default().max_persistent_history_per_dir;
                install_config(
                    &current,
                    &mut limit,
                    replacement.unwrap(),
                    status.confidence(),
                );
                assert_eq!(current.lock().as_ref().unwrap().opacity, 0.75);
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
}

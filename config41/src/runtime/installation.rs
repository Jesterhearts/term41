#[cfg(windows)]
use std::fs::File;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::io::{
    self,
};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use utils41::FileStamp;
use utils41::regular_file::open_regular_file_with_metadata;
#[cfg(test)]
use utils41::regular_file::read_completed_text;
use utils41::regular_file::read_regular_file_with_len;

use super::ConfigRuntime;
use super::ConfigSnapshot;
use super::LiveConfig;
use super::publication::ReloadOrigin;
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

#[cfg(test)]
pub(super) fn load_from(path: &Path) -> Result<ParsedConfig, ConfigLoadError> {
    let contents =
        read_completed_text(path, MAX_CONFIG_BYTES).map_err(|source| ConfigLoadError::Read {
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
    /// All settings in this snapshot were applied directly.
    #[default]
    Applied,
    /// Non-destructive settings were applied; destructive history or
    /// scrollback reductions stay deferred until approved via
    /// `apply_history_limits`.
    PendingLimitApproval,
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
    pub(super) deferred_limits: Vec<&'static str>,
    pub(super) deferred_layout: Vec<&'static str>,
    pub(super) has_pending_limits: bool,
    pub(super) change: ConfigChange,
}

fn retain_layout_settings(
    replacement: &mut Config,
    previous: &Config,
    deferred_layout: &mut Vec<&'static str>,
) {
    if replacement.fonts != previous.fonts {
        replacement.fonts = previous.fonts.clone();
        deferred_layout.push("fonts");
    }
    if replacement.font_size != previous.font_size {
        replacement.font_size = previous.font_size;
        deferred_layout.push("font_size");
    }
    if replacement.font_supersampling != previous.font_supersampling {
        replacement.font_supersampling = previous.font_supersampling;
        deferred_layout.push("font_supersampling");
    }
    if replacement.gutter != previous.gutter {
        replacement.gutter = previous.gutter;
        deferred_layout.push("gutter");
    }
    if replacement.status_line != previous.status_line {
        replacement.status_line = previous.status_line;
        deferred_layout.push("status_line");
    }
}

pub(super) fn install_config(
    runtime: &ConfigRuntime,
    replacement: ParsedConfig,
    origin: ReloadOrigin,
) -> InstalledConfig {
    let mut current = runtime.lock();
    let mut confirmed_scrollback = current
        .as_ref()
        .map_or(crate::DEFAULT_SCROLLBACK, |live| live.confirmed_scrollback);
    let previous = current.as_ref().map(|live| live.config.as_ref());
    let configured_limits = replacement.configured_limits;
    let mut replacement = replacement.resolve(previous.map(|old| old.settings.as_ref()));
    let mut deferred_limits = Vec::new();
    let mut deferred_layout = Vec::new();
    let mut change = ConfigChange::SETTINGS;
    if previous.is_some_and(|old| old.log_level != replacement.log_level) {
        change.log_level = Some(replacement.log_level);
    }
    let mut commands_deferred = false;
    let mut per_dir_deferred = false;
    if let Some(previous) = previous {
        if origin == ReloadOrigin::Rescan {
            // A watcher overflow rescan cannot rule out an active partial save
            // that temporarily changes font or chrome geometry and reflows a
            // full grid, evicting scrollback rows.
            retain_layout_settings(&mut replacement, previous, &mut deferred_layout);
        }
        if replacement.command_editor.max_history < previous.command_editor.max_history {
            replacement.command_editor.max_history = previous.command_editor.max_history;
            commands_deferred = true;
            deferred_limits.push("command_editor.max_history");
        }
        let previous_limit = previous.command_editor.max_persistent_history_per_dir;
        if replacement.command_editor.max_persistent_history_per_dir < previous_limit {
            replacement.command_editor.max_persistent_history_per_dir = previous_limit;
            if configured_limits.per_directory.is_some()
                || previous_limit != KEEP_ALL_PERSISTENT_HISTORY
            {
                per_dir_deferred = true;
                deferred_limits.push("command_editor.max_persistent_history_per_dir");
            }
        }
    }
    // Track the highest live scrollback limit seen by any tab so a split save
    // or post-increase reduction keeps the lower limit reviewable.
    confirmed_scrollback = confirmed_scrollback.max(replacement.scrollback_lines);
    let editor = &replacement.command_editor;
    let pending_limits = crate::HistoryLimits {
        // Existing tabs keep their rows after a debounced save. Compare
        // against the last confirmed/applied baseline so a split save (for
        // example 10000 -> 5 -> 5000) keeps the final reduction reviewable.
        scrollback: configured_limits
            .scrollback
            .filter(|&lines| previous.is_some() && lines < confirmed_scrollback),
        commands: configured_limits
            .commands
            .filter(|&count| count < editor.max_history),
        per_directory: configured_limits
            .per_directory
            .filter(|&count| count < editor.max_persistent_history_per_dir),
    };
    let omitted_editor_limit_deferred = (commands_deferred && pending_limits.commands.is_none())
        || (per_dir_deferred && pending_limits.per_directory.is_none());
    // Protect existing scrollback even when `scrollback_lines` was omitted
    // (falling back to default below `confirmed_scrollback`).
    let allow_scrollback_trim =
        !(previous.is_some() && replacement.scrollback_lines < confirmed_scrollback);
    if !allow_scrollback_trim {
        deferred_limits.push("scrollback_lines");
    }
    let has_pending_limits = pending_limits != crate::HistoryLimits::default();
    let reload = if !deferred_limits.is_empty() || has_pending_limits {
        ConfigReload::PendingLimitApproval
    } else {
        ConfigReload::Applied
    };
    runtime.publish(
        &mut current,
        LiveConfig {
            config: Arc::new(ConfigSnapshot {
                settings: Arc::new(replacement),
                pending_limits,
                reload,
                allow_scrollback_trim,
            }),
            confirmed_scrollback,
            omitted_editor_limit_deferred,
        },
    );
    InstalledConfig {
        deferred_limits,
        deferred_layout,
        has_pending_limits,
        change,
    }
}

#[cfg(not(windows))]
fn config_stamp(path: &Path) -> Option<FileStamp> {
    path.metadata()
        .ok()
        .filter(Metadata::is_file)
        .as_ref()
        .and_then(|metadata| FileStamp::from_metadata(metadata).ok())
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

pub(super) fn load_stable_config(path: &Path) -> Result<ParsedConfig, ConfigLoadError> {
    let text = read_stable_config(path).map_err(|source| ConfigLoadError::Read {
        path: path.to_owned(),
        source,
    })?;
    parse_loaded_config(path, &text)
}

fn read_stable_config(path: &Path) -> io::Result<String> {
    let (file, metadata) = open_regular_file_with_metadata(path)?;

    // A replacement can leave the opened file readable. Compare both the
    // handle and the current path while the handle is still open.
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
    pub(super) fn file_changed(
        &self,
        path: &Path,
    ) -> bool {
        self.stamp != config_stamp(path)
    }
}

pub(super) struct StartupConfig {
    pub(super) config: ConfigSnapshot,
    pub(super) change: ConfigChange,
    pub(super) observed: ConfigObservation,
}

struct StartupRead {
    parsed: Result<ParsedConfig, ConfigLoadError>,
    retry: bool,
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
            let retry = error.kind() == ErrorKind::WouldBlock;
            let stamp = retry.then(|| config_stamp(path)).flatten();
            return StartupRead {
                parsed: Err(read_error(error)),
                retry,
                stamp,
            };
        }
    };
    let stamp = FileStamp::from_file(&file, &metadata).ok();
    let text = read_regular_file_with_len(&file, metadata.len(), MAX_CONFIG_BYTES);
    drop(file);
    let parsed = text
        .map_err(read_error)
        .and_then(|text| parse_loaded_config(path, &text));
    StartupRead {
        parsed,
        retry: false,
        stamp,
    }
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
        retry,
        stamp,
    } = read;
    let missing = matches!(&parsed, Err(ConfigLoadError::Read { source, .. })
        if source.kind() == ErrorKind::NotFound);
    let configured_limit = parsed
        .as_ref()
        .ok()
        .and_then(|parsed| parsed.configured_limits.per_directory);
    let mut config = match parsed {
        Ok(parsed) => parsed.resolve(None),
        Err(error) => {
            if !missing {
                warn!("{error}; using startup defaults");
            }
            Config::default()
        }
    };
    let mut pending_limits = crate::HistoryLimits::default();
    if !missing || retry {
        // Defer destructive persistent-history pruning across all platforms
        // until confirmed via `apply_history_limits`, so an active writer at
        // startup cannot trigger accidental history deletion.
        config.command_editor.max_persistent_history_per_dir = KEEP_ALL_PERSISTENT_HISTORY;
        pending_limits.per_directory =
            configured_limit.filter(|&limit| limit < KEEP_ALL_PERSISTENT_HISTORY);
        if pending_limits.per_directory.is_some() {
            warn!(
                "Persistent history pruning deferred for {}: confirm via 'Apply history limits' \
                 to prune existing history.",
                path.display()
            );
        }
    }
    let reload = if pending_limits == crate::HistoryLimits::default() {
        ConfigReload::Applied
    } else {
        ConfigReload::PendingLimitApproval
    };
    StartupConfig {
        config: ConfigSnapshot {
            settings: Arc::new(config),
            pending_limits,
            reload,
            allow_scrollback_trim: true,
        },
        change: ConfigChange::default(),
        observed: ConfigObservation { stamp, retry },
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "windows")]
    use std::io::Write as _;
    use std::time::Instant;

    use super::*;
    use crate::runtime::ConfigPublication;
    #[cfg(target_os = "windows")]
    use crate::runtime::WATCH_DEBOUNCE;
    use crate::runtime::publication::deferred_settings_warning;
    #[cfg(target_os = "windows")]
    use crate::runtime::tests::TEST_TIMEOUT;

    #[test]
    fn reload_sets_pending_limit_approval_only_for_reductions() {
        let current = ConfigRuntime::with_config(Config::default());
        let reload = |contents| {
            let parsed = parse_loaded_config(Path::new("config.toml"), contents).unwrap();
            install_config(&current, parsed, ReloadOrigin::Save);
            current.published.load_full()
        };

        let raised = reload("opacity = 0.8\nscrollback_lines = 20000");
        assert_eq!(raised.reload, ConfigReload::Applied);
        assert!(raised.allows_scrollback_trim());
        assert_eq!(raised.pending_limits, crate::HistoryLimits::default());

        let reduced = reload("scrollback_lines = 5");
        assert_eq!(reduced.reload, ConfigReload::PendingLimitApproval);
        assert!(!reduced.allows_scrollback_trim());
        assert_eq!(reduced.scrollback_lines, 5);
        assert_eq!(reduced.pending_limits.scrollback, Some(5));
        let scrollback_only =
            parse_loaded_config(Path::new("config.toml"), "scrollback_lines = 5").unwrap();
        let installed = install_config(&current, scrollback_only, ReloadOrigin::Save);
        assert_eq!(installed.deferred_limits, ["scrollback_lines"]);
        assert!(installed.deferred_layout.is_empty());
        assert!(installed.has_pending_limits);
        assert!(
            deferred_settings_warning(
                Path::new("config.toml"),
                &installed.deferred_limits,
                &installed.deferred_layout,
                installed.has_pending_limits,
            )
            .is_some()
        );

        // Omitting `scrollback_lines` falls back to default (10000 < 20000):
        // existing tabs still keep their rows without a reviewable limit, even
        // if an unrelated command history reduction is approved.
        let omitted = reload("opacity = 0.7\n[command_editor]\nmax_history = 10");
        assert_eq!(omitted.reload, ConfigReload::PendingLimitApproval);
        assert!(!omitted.allows_scrollback_trim());
        assert_eq!(omitted.pending_limits.scrollback, None);
        assert_eq!(omitted.pending_limits.commands, Some(10));
        {
            let mut guard = current.lock();
            let live = guard.as_mut().unwrap();
            assert!(crate::runtime::approve_limits(live, omitted.pending_limits).is_some());
            current.published.store(Arc::clone(&live.config));
        }
        let after_cmd_approval = current.published.load();
        assert_eq!(after_cmd_approval.command_editor.max_history, 10);
        assert_eq!(
            after_cmd_approval.reload,
            ConfigReload::PendingLimitApproval
        );
        assert!(!after_cmd_approval.allows_scrollback_trim());
    }

    #[test]
    fn approving_scrollback_preserves_pending_state_for_omitted_editor_limit() {
        let current = ConfigRuntime::with_config(Config::default());
        let reload = |contents| {
            let parsed = parse_loaded_config(Path::new("config.toml"), contents).unwrap();
            install_config(&current, parsed, ReloadOrigin::Save);
            current.published.load_full()
        };

        let raised = reload("[command_editor]\nmax_history = 5000");
        assert_eq!(raised.reload, ConfigReload::Applied);
        assert_eq!(raised.command_editor.max_history, 5000);

        // Omit `max_history` (falls back below 5000) while explicitly lowering
        // `scrollback_lines`: only scrollback is reviewable.
        let lowered = reload("scrollback_lines = 50");
        assert_eq!(lowered.reload, ConfigReload::PendingLimitApproval);
        assert_eq!(lowered.command_editor.max_history, 5000);
        assert_eq!(
            lowered.pending_limits,
            crate::HistoryLimits {
                scrollback: Some(50),
                commands: None,
                per_directory: None,
            }
        );

        {
            let mut guard = current.lock();
            let live = guard.as_mut().unwrap();
            assert!(crate::runtime::approve_limits(live, lowered.pending_limits).is_some());
            current.published.store(Arc::clone(&live.config));
        }
        let after_scrollback_approval = current.published.load();
        assert!(after_scrollback_approval.allows_scrollback_trim());
        assert_eq!(after_scrollback_approval.scrollback_lines, 50);
        assert_eq!(after_scrollback_approval.command_editor.max_history, 5000);
        assert_eq!(
            after_scrollback_approval.reload,
            ConfigReload::PendingLimitApproval
        );
    }

    #[test]
    fn repeated_saves_keep_only_pending_scrollback_reductions() {
        let current = ConfigRuntime::with_config(Config {
            scrollback_lines: 100,
            ..Default::default()
        });

        for (lines, pending) in [
            (100, None),
            (150, None),
            (5, Some(5)),
            (50, Some(50)),
            (50, Some(50)),
        ] {
            let parsed = parse_loaded_config(
                Path::new("config.toml"),
                &format!("scrollback_lines = {lines}"),
            )
            .unwrap();
            install_config(&current, parsed, ReloadOrigin::Save);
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
    fn approved_scrollback_survives_equivalent_and_higher_reloads() {
        use crate::runtime::approve_limits;

        let current = ConfigRuntime::with_config(Config {
            scrollback_lines: 100,
            ..Default::default()
        });
        let reload = |contents| {
            let parsed = parse_loaded_config(Path::new("config.toml"), contents).unwrap();
            install_config(&current, parsed, ReloadOrigin::Save);
            current.published.load_full()
        };

        let reduced = reload("scrollback_lines = 50");
        assert_eq!(reduced.reload, ConfigReload::PendingLimitApproval);
        assert_eq!(reduced.pending_limits.scrollback, Some(50));
        assert!(!reduced.allows_scrollback_trim());

        {
            let mut guard = current.lock();
            let live = guard.as_mut().unwrap();
            assert!(approve_limits(live, reduced.pending_limits).is_some());
            current.published.store(Arc::clone(&live.config));
        }
        assert_eq!(current.published.load().reload, ConfigReload::Applied);
        assert!(current.published.load().allows_scrollback_trim());

        let same_limit = reload("opacity = 0.8\nscrollback_lines = 50");
        assert_eq!(same_limit.reload, ConfigReload::Applied);
        assert_eq!(same_limit.pending_limits.scrollback, None);
        assert!(same_limit.allows_scrollback_trim());

        // Raising scrollback alongside an unrelated history limit reduction
        // keeps scrollback trimming allowed while deferring the new limit.
        let higher_with_history =
            reload("scrollback_lines = 75\n[command_editor]\nmax_history = 10");
        assert_eq!(
            higher_with_history.reload,
            ConfigReload::PendingLimitApproval
        );
        assert_eq!(higher_with_history.pending_limits.scrollback, None);
        assert_eq!(higher_with_history.pending_limits.commands, Some(10));
        assert!(higher_with_history.allows_scrollback_trim());

        let lower_again = reload("opacity = 0.8\nscrollback_lines = 25");
        assert_eq!(lower_again.reload, ConfigReload::PendingLimitApproval);
        assert_eq!(lower_again.pending_limits.scrollback, Some(25));
        assert!(!lower_again.allows_scrollback_trim());
    }

    #[test]
    fn approving_other_limits_preserves_approved_scrollback() {
        use crate::runtime::approve_limits;

        let current = ConfigRuntime::with_config(Config {
            scrollback_lines: 100,
            ..Default::default()
        });
        let reload = |contents| {
            let parsed = parse_loaded_config(Path::new("config.toml"), contents).unwrap();
            install_config(&current, parsed, ReloadOrigin::Save);
            current.published.load_full()
        };

        let reduced = reload("scrollback_lines = 50");
        {
            let mut guard = current.lock();
            let live = guard.as_mut().unwrap();
            assert!(approve_limits(live, reduced.pending_limits).is_some());
            current.published.store(Arc::clone(&live.config));
        }

        let history_reduced = reload(
            "scrollback_lines = 50\n[command_editor]\nmax_history = \
             10\nmax_persistent_history_per_dir = 5",
        );
        assert_eq!(history_reduced.reload, ConfigReload::PendingLimitApproval);
        assert!(history_reduced.allows_scrollback_trim());
        assert_eq!(
            history_reduced.command_editor.max_history,
            Config::default().command_editor.max_history
        );
        assert_eq!(
            history_reduced.pending_limits,
            crate::HistoryLimits {
                scrollback: None,
                commands: Some(10),
                per_directory: Some(5),
            }
        );

        {
            let mut guard = current.lock();
            let live = guard.as_mut().unwrap();
            assert!(approve_limits(live, history_reduced.pending_limits).is_some());
            current.published.store(Arc::clone(&live.config));
        }
        let approved = current.published.load();
        assert_eq!(approved.reload, ConfigReload::Applied);
        assert!(approved.allows_scrollback_trim());
        assert_eq!(approved.command_editor.max_history, 10);
        assert_eq!(approved.command_editor.max_persistent_history_per_dir, 5);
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
        install_config(&current, parsed, ReloadOrigin::Save);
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
        assert_eq!(
            approve_limits(cfg, limits).unwrap().persistent_history_trim,
            Some(2)
        );
        assert_eq!(cfg.config.scrollback_lines, 10);
        assert_eq!(cfg.config.command_editor.max_history, 4);
        assert_eq!(cfg.config.command_editor.max_persistent_history_per_dir, 2);
        assert_eq!(cfg.config.reload, ConfigReload::Applied);
        assert!(approve_limits(cfg, limits).is_none());
        drop(guard);

        let parsed = parse_loaded_config(
            Path::new("config.toml"),
            "[command_editor]\nmax_persistent_history_per_dir = 5",
        )
        .unwrap();
        let installed = install_config(&current, parsed, ReloadOrigin::Save);
        assert_eq!(installed.change.persistent_history_trim, None);
        assert_eq!(
            current
                .published
                .load()
                .command_editor
                .max_persistent_history_per_dir,
            5
        );
    }

    #[test]
    fn startup_defers_explicit_persistent_history_limits_on_all_platforms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let default_limit = Config::default()
            .command_editor
            .max_persistent_history_per_dir;

        let StartupConfig {
            config,
            change,
            observed,
        } = load_startup_config(&path);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            default_limit
        );
        assert_eq!(config.pending_limits.per_directory, None);
        assert_eq!(config.reload, ConfigReload::Applied);
        assert_eq!(change.persistent_history_trim, None);
        assert!(!observed.retry);

        std::fs::create_dir(&path).unwrap();
        let unreadable = load_startup_config(&path);
        assert_eq!(
            unreadable
                .config
                .command_editor
                .max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
        assert_eq!(unreadable.config.pending_limits.per_directory, None);
        std::fs::remove_dir(&path).unwrap();

        for (text, pending, expected_reload) in [
            (
                "[command_editor]\nmax_persistent_history_per_dir = 1\n[invalid",
                None,
                ConfigReload::Applied,
            ),
            (
                "[command_editor]\nenabled = true",
                None,
                ConfigReload::Applied,
            ),
            (
                "[command_editor]\nmax_persistent_history_per_dir = -1",
                None,
                ConfigReload::Applied,
            ),
            (
                "[command_editor]\nmax_persistent_history_per_dir = 400",
                Some(400),
                ConfigReload::PendingLimitApproval,
            ),
            (
                "[command_editor]\nmax_persistent_history_per_dir = 0",
                Some(1),
                ConfigReload::PendingLimitApproval,
            ),
        ] {
            std::fs::write(&path, text).unwrap();
            let startup = load_startup_config(&path);
            assert_eq!(
                startup.config.command_editor.max_persistent_history_per_dir,
                KEEP_ALL_PERSISTENT_HISTORY
            );
            assert_eq!(startup.config.pending_limits.per_directory, pending);
            assert_eq!(startup.config.reload, expected_reload);
            assert_eq!(startup.change.persistent_history_trim, None);
            assert!(!startup.observed.retry);
        }
    }

    #[test]
    fn startup_approval_applies_deferred_persistent_history_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "opacity = 0.5\n[command_editor]\nmax_persistent_history_per_dir = 1",
        )
        .unwrap();
        let StartupConfig {
            config,
            change,
            observed,
        } = load_startup_config(&path);

        assert_eq!(config.opacity, 0.5);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
        assert_eq!(change.persistent_history_trim, None);
        assert!(!observed.retry);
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
        assert_eq!(live.config.command_editor.max_persistent_history_per_dir, 1);
        assert_eq!(live.config.reload, ConfigReload::Applied);
    }

    #[cfg(target_os = "windows")]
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

        let replacement = publication
            .flush(&path, publication.deadline().unwrap())
            .unwrap();

        let installed = install_config(&current, replacement.parsed.unwrap(), replacement.origin);
        assert_eq!(installed.change.persistent_history_trim, None);
        let published = current.published.load();
        assert_eq!(published.opacity, 0.5);
        assert_eq!(published.pending_limits.per_directory, Some(1000));
        assert_eq!(
            published.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
    }

    #[cfg(target_os = "windows")]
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
        let replacement = loop {
            if let Some(replacement) = publication.flush(&path, publication.deadline().unwrap()) {
                break replacement;
            }
            assert!(Instant::now() < timeout, "startup save was not readable");
            std::thread::sleep(WATCH_DEBOUNCE);
        };

        let installed = install_config(&current, replacement.parsed.unwrap(), replacement.origin);
        assert_eq!(installed.change.persistent_history_trim, None);
        let config = current.published.load();
        assert_eq!(config.opacity, 0.5);
        assert_eq!(
            config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
    }

    #[test]
    fn log_level_reload_reports_edits_and_removal_only() {
        let current = ConfigRuntime::with_config(Config::default());

        let reload = |text| {
            let parsed = parse_loaded_config(Path::new("config.toml"), text).unwrap();
            install_config(&current, parsed, ReloadOrigin::Save)
                .change
                .log_level
        };
        assert_eq!(reload("log_level = 'debug'"), Some(log::LevelFilter::Debug));
        assert_eq!(reload("log_level = 'debug'\ngutter = false"), None);
        assert_eq!(reload("gutter = false"), Some(log::LevelFilter::Warn));
    }

    #[test]
    fn persistent_history_reductions_are_deferred_while_increases_apply() {
        let previous_limit = Config::default()
            .command_editor
            .max_persistent_history_per_dir;
        let current = ConfigRuntime::with_config(Config::default());

        let reload = |value| {
            let text = format!("[command_editor]\nmax_persistent_history_per_dir = {value}");
            let parsed = parse_loaded_config(Path::new("config.toml"), &text).unwrap();
            install_config(&current, parsed, ReloadOrigin::Save)
        };
        let limit = || {
            current
                .published
                .load()
                .command_editor
                .max_persistent_history_per_dir
        };

        let installed = reload("5");
        assert_eq!(installed.change.persistent_history_trim, None);
        assert_eq!(
            installed.deferred_limits,
            ["command_editor.max_persistent_history_per_dir"]
        );
        assert_eq!(limit(), previous_limit);
        assert_eq!(
            current.published.load().pending_limits.per_directory,
            Some(5)
        );

        for invalid in ["'5'", "-1", "[5]"] {
            let installed = reload(invalid);
            assert!(installed.deferred_limits.is_empty());
            assert_eq!(installed.change.persistent_history_trim, None);
            assert_eq!(limit(), previous_limit);
        }

        let installed = reload("500");
        assert!(installed.deferred_limits.is_empty());
        assert_eq!(limit(), 500);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_detects_config_replacement_with_unchanged_size_and_times() {
        use std::fs::FileTimes;
        use std::os::windows::fs::FileTimesExt as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let replacement = directory.path().join("replacement.toml");
        let time =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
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
        let replacement_metadata = path.metadata().unwrap();
        assert_eq!(metadata.len(), replacement_metadata.len());
        assert_eq!(
            metadata.modified().unwrap(),
            replacement_metadata.modified().unwrap()
        );
        assert_eq!(
            metadata.created().unwrap(),
            replacement_metadata.created().unwrap()
        );
        assert_ne!(before, after);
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
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, "opacity = 0.5").unwrap();
            let StartupConfig {
                config,
                change: _,
                observed,
            } = load_startup_config(&path);
            assert_eq!(config.opacity, 0.5);
            assert!(!observed.retry);
            let current = ConfigRuntime::with_snapshot(config);
            let mut writer = options.open(&path).unwrap();
            write!(writer, "opacity = 0.7").unwrap();
            let mut publication = ConfigPublication::default();
            let deadline = Instant::now();
            publication.saved(deadline);
            assert!(publication.flush(&path, deadline).is_none());
            assert_eq!(current.published.load().opacity, 0.5);

            write!(writer, "5").unwrap();
            drop(writer);
            let replacement = publication
                .flush(&path, publication.deadline().unwrap())
                .unwrap();

            install_config(&current, replacement.parsed.unwrap(), replacement.origin);
            assert_eq!(current.published.load().opacity, 0.75);
            assert_eq!(publication.deadline(), None);
        }
    }

    #[test]
    fn debounced_catch_up_applies_layout_without_pruning_persistent_history() {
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
        let replacement = publication.flush(&path, due).unwrap();
        let installed = install_config(&current, replacement.parsed.unwrap(), replacement.origin);
        assert_eq!(
            installed.deferred_limits,
            ["command_editor.max_persistent_history_per_dir"]
        );
        assert!(installed.deferred_layout.is_empty());
        assert!(installed.has_pending_limits);
        assert_eq!(installed.change.persistent_history_trim, None);
        let warning = deferred_settings_warning(
            &path,
            &installed.deferred_limits,
            &installed.deferred_layout,
            true,
        )
        .unwrap();
        assert!(
            warning
                .log
                .contains("command_editor.max_persistent_history_per_dir")
        );
        assert!(warning.log.contains("Apply history limits"));
        let implicit_warning = deferred_settings_warning(
            &path,
            &installed.deferred_limits,
            &installed.deferred_layout,
            false,
        )
        .unwrap();
        assert!(implicit_warning.log.contains("set an explicit value"));
        assert!(!implicit_warning.log.contains("restart"));
        assert!(deferred_settings_warning(&path, &[], &[], true).is_none());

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

    #[test]
    fn watcher_overflow_rescan_defers_layout_until_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let defaults = Config::default();
        let current = ConfigRuntime::with_config(defaults.clone());
        let text = "opacity = 0.7\nfonts = 'monospace'\nfont_size = 28\nfont_supersampling = \
                    2\ngutter = false\nstatus_line = 'indicator'";
        let expected = parse_loaded_config(&path, text).unwrap().resolve(None);
        std::fs::write(&path, text).unwrap();

        let mut publication = ConfigPublication::default();
        let due = Instant::now();
        publication.rescan(due);
        let replacement = publication.flush(&path, due).unwrap();
        assert_eq!(replacement.origin, ReloadOrigin::Rescan);
        let installed = install_config(&current, replacement.parsed.unwrap(), replacement.origin);
        assert!(installed.deferred_limits.is_empty());
        assert_eq!(
            installed.deferred_layout,
            [
                "fonts",
                "font_size",
                "font_supersampling",
                "gutter",
                "status_line"
            ]
        );
        assert!(!installed.has_pending_limits);
        let warning = deferred_settings_warning(
            &path,
            &installed.deferred_limits,
            &installed.deferred_layout,
            installed.has_pending_limits,
        )
        .unwrap();
        assert!(warning.log.contains("font_size"));
        assert!(warning.log.contains("Re-save"));
        assert!(!warning.log.contains("Apply history limits"));

        let rescanned = current.published.load();
        assert_eq!(rescanned.reload, ConfigReload::Applied);
        assert!(rescanned.allows_scrollback_trim());
        assert_eq!(rescanned.opacity, 0.7);
        assert_eq!(rescanned.fonts, defaults.fonts);
        assert_eq!(rescanned.font_size, defaults.font_size);
        assert_eq!(rescanned.font_supersampling, defaults.font_supersampling);
        assert_eq!(rescanned.gutter, defaults.gutter);
        assert_eq!(rescanned.status_line, defaults.status_line);

        let combined = deferred_settings_warning(
            &path,
            &["scrollback_lines"],
            &installed.deferred_layout,
            true,
        )
        .unwrap();
        assert!(combined.log.contains("scrollback_lines"));
        assert!(combined.log.contains("font_size"));
        assert!(combined.log.contains("Apply history limits"));
        assert!(combined.log.contains("Re-save"));

        // A normal save afterwards applies the deferred layout settings.
        publication.saved(due);
        let replacement = publication.flush(&path, due).unwrap();
        assert_eq!(replacement.origin, ReloadOrigin::Save);
        let installed = install_config(&current, replacement.parsed.unwrap(), replacement.origin);
        assert!(installed.deferred_layout.is_empty());
        let saved = current.published.load();
        assert_eq!(saved.fonts, expected.fonts);
        assert_eq!(saved.font_size, expected.font_size);
        assert_eq!(saved.font_supersampling, expected.font_supersampling);
        assert_eq!(saved.gutter, expected.gutter);
        assert_eq!(saved.status_line, expected.status_line);
    }

    #[test]
    fn debounced_save_without_explicit_history_limit_does_not_warn_after_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "opacity = 0.8").unwrap();
        let startup = load_startup_config(&path);
        assert_eq!(
            startup.config.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
        assert_eq!(startup.config.pending_limits.per_directory, None);

        let current = ConfigRuntime::with_snapshot(startup.config);
        let parsed = parse_loaded_config(&path, "opacity = 0.9").unwrap();
        let installed = install_config(&current, parsed, ReloadOrigin::Save);
        assert!(installed.deferred_limits.is_empty());
        assert!(installed.deferred_layout.is_empty());
        assert!(
            deferred_settings_warning(
                &path,
                &installed.deferred_limits,
                &installed.deferred_layout,
                false,
            )
            .is_none()
        );
        let live = current.published.load();
        assert_eq!(live.opacity, 0.9);
        assert_eq!(
            live.command_editor.max_persistent_history_per_dir,
            KEEP_ALL_PERSISTENT_HISTORY
        );
    }

    #[test]
    fn invalid_history_limits_keep_previous_values_on_reload() {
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

        let original = parse_loaded_config(
            path,
            "scrollback_lines = 50000\n[command_editor]\nmax_history = \
             3000\nmax_persistent_history_per_dir = 4000",
        )
        .unwrap();
        let current = ConfigRuntime::with_config(original.resolve(None));
        let invalid = parse_loaded_config(
            path,
            "scrollback_lines = '50'\nopacity = 0.5\n[command_editor]\nmax_history = \
             2.5\nmax_persistent_history_per_dir = { limit = 2 }",
        )
        .unwrap();
        let installed = install_config(&current, invalid, ReloadOrigin::Save);
        assert!(installed.deferred_limits.is_empty());
        assert!(installed.deferred_layout.is_empty());
        let config = current.published.load();
        assert_eq!(config.reload, ConfigReload::Applied);
        assert_eq!(config.opacity, 0.5);
        assert_eq!(config.scrollback_lines, 50_000);
        assert_eq!(config.command_editor.max_history, 3000);
        assert_eq!(config.command_editor.max_persistent_history_per_dir, 4000);
    }
}

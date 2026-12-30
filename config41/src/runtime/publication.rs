use std::path::Path;
use std::time::Instant;

use super::RetryBackoff;
use super::installation::ConfigLoadError;
use super::installation::load_stable_config;
use crate::schema::ParsedConfig;

pub(super) struct DeferredWarning {
    pub log: String,
    pub notification: &'static str,
}

pub(super) fn deferred_settings_warning(
    path: &Path,
    deferred_limits: &[&str],
    deferred_layout: &[&str],
    has_pending_limits: bool,
) -> Option<DeferredWarning> {
    if deferred_limits.is_empty() && deferred_layout.is_empty() {
        return None;
    }
    let path = path.display();
    match (deferred_limits.is_empty(), deferred_layout.is_empty()) {
        (false, true) => {
            let limits = deferred_limits.join(", ");
            if has_pending_limits {
                Some(DeferredWarning {
                    log: format!(
                        "Deferred config settings: {limits}. Destructive history reductions in \
                         {path} require confirmation via 'Apply history limits' before taking \
                         effect. For omitted settings, set an explicit limit and then run 'Apply \
                         history limits'."
                    ),
                    notification: "History limit reductions deferred; run Apply history limits to \
                                   confirm.",
                })
            } else {
                Some(DeferredWarning {
                    log: format!(
                        "Deferred config settings: {limits}. Lower history limits from omitted \
                         settings in {path} are not applied automatically; set an explicit value \
                         and run 'Apply history limits' to apply them."
                    ),
                    notification: "History limit reductions deferred; set explicit limits and run \
                                   Apply history limits.",
                })
            }
        }
        (true, false) => {
            let layout = deferred_layout.join(", ");
            Some(DeferredWarning {
                log: format!(
                    "Deferred layout config settings after watcher overflow: {layout}. Re-save \
                     {path} or restart to apply layout changes."
                ),
                notification: "Layout config changes deferred after watcher overflow; re-save \
                               config to apply.",
            })
        }
        (false, false) => {
            let limits = deferred_limits.join(", ");
            let layout = deferred_layout.join(", ");
            let limits_advice = if has_pending_limits {
                "Confirm explicit history reductions via 'Apply history limits' (for omitted \
                 settings, set an explicit value first)."
            } else {
                "Set explicit history limits and run 'Apply history limits' to apply omitted \
                 reductions."
            };
            Some(DeferredWarning {
                log: format!(
                    "Deferred config settings in {path}: history limits ({limits}) and layout \
                     after watcher overflow ({layout}). {limits_advice} Re-save {path} or restart \
                     to apply layout changes."
                ),
                notification: "Config limit and layout changes deferred; re-save config or run \
                               Apply history limits.",
            })
        }
        (true, true) => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReloadOrigin {
    Save,
    Rescan,
}

pub(super) struct ConfigReplacement {
    pub(super) parsed: Result<ParsedConfig, ConfigLoadError>,
    pub(super) origin: ReloadOrigin,
}

#[cfg(test)]
impl ConfigReplacement {
    pub(super) fn save(parsed: Result<ParsedConfig, ConfigLoadError>) -> Self {
        Self {
            parsed,
            origin: ReloadOrigin::Save,
        }
    }
}

#[derive(Default)]
pub(super) struct ConfigPublication {
    deadline: Option<Instant>,
    rescan_only: bool,
    save_backoff: RetryBackoff,
}

impl ConfigPublication {
    pub(super) fn new(startup_retry: bool) -> Self {
        let mut publication = Self::default();
        if startup_retry {
            publication.catch_up(Instant::now() + super::WATCH_DEBOUNCE);
        }
        publication
    }

    pub(super) fn catch_up(
        &mut self,
        deadline: Instant,
    ) {
        self.schedule(deadline, false);
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(super) fn cancel(&mut self) {
        self.deadline = None;
        self.rescan_only = false;
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        self.schedule(deadline, true);
    }

    pub(super) fn saved(
        &mut self,
        deadline: Instant,
    ) {
        self.schedule(deadline, false);
    }

    fn schedule(
        &mut self,
        deadline: Instant,
        rescan_only: bool,
    ) {
        self.deadline = Some(deadline);
        self.rescan_only = rescan_only;
        self.save_backoff = RetryBackoff::default();
    }

    fn retry(&mut self) {
        self.deadline = self.save_backoff.retry_at(Instant::now());
    }

    pub(super) fn flush(
        &mut self,
        path: &Path,
        queued_at: Instant,
    ) -> Option<ConfigReplacement> {
        let deadline = self.deadline?;
        // Events ahead of the flush marker may have postponed publication.
        if deadline > queued_at {
            return None;
        }
        self.deadline = None;
        // A rename can publish a file whose writer is still open, and a file
        // can also be replaced mid-read. Retry when the handle cannot be read
        // stably.
        let parsed = load_stable_config(path);
        if read_would_block(&parsed) {
            self.retry();
            return None;
        }
        let origin = if self.rescan_only {
            ReloadOrigin::Rescan
        } else {
            ReloadOrigin::Save
        };
        self.rescan_only = false;
        self.save_backoff = RetryBackoff::default();
        Some(ConfigReplacement { parsed, origin })
    }
}

fn read_would_block(replacement: &Result<ParsedConfig, ConfigLoadError>) -> bool {
    matches!(replacement, Err(ConfigLoadError::Read { source, .. })
        if source.kind() == std::io::ErrorKind::WouldBlock)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn cancel_clears_pending_rescan_and_save_until_next_completion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "opacity = 0.7").unwrap();

        let now = Instant::now();
        let mut publication = ConfigPublication::default();
        publication.rescan(now);
        publication.saved(now + Duration::from_millis(50));
        publication.cancel();
        assert_eq!(publication.deadline(), None);
        assert!(
            publication
                .flush(&path, now + Duration::from_secs(1))
                .is_none()
        );
    }

    #[test]
    fn rescan_marks_origin_until_superseded_by_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "opacity = 0.7").unwrap();

        let now = Instant::now();
        let mut publication = ConfigPublication::default();
        publication.rescan(now);
        let rescanned = publication.flush(&path, now).unwrap();
        assert_eq!(rescanned.origin, ReloadOrigin::Rescan);

        publication.rescan(now);
        publication.saved(now + Duration::from_millis(10));
        let saved = publication
            .flush(&path, now + Duration::from_millis(10))
            .unwrap();
        assert_eq!(saved.origin, ReloadOrigin::Save);
    }
}

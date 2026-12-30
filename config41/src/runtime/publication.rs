use std::path::Path;
use std::time::Instant;

use notify::EventKind;

use super::ConfigReload;
use super::RetryBackoff;
use super::installation::ConfigLoadError;
use super::installation::load_stable_config;
use crate::schema::ParsedConfig;

pub(super) struct DeferredWarning {
    pub log: String,
    pub notification: &'static str,
}

pub(super) fn deferred_settings_warning(
    reload: ConfigReload,
    path: &Path,
    deferred: &[&str],
) -> Option<DeferredWarning> {
    if deferred.is_empty() || reload == ConfigReload::Confirmed {
        return None;
    }
    let settings = deferred.join(", ");
    let path = path.display();
    if cfg!(target_os = "windows") {
        return Some(DeferredWarning {
            log: format!(
                "Deferred config settings: {settings}. Could not confirm the save of {path}: the \
                 Windows file watcher cannot distinguish a completed save from an ongoing write. \
                 Restart term41 after the save finishes to apply these settings."
            ),
            notification: "Config settings deferred; restart term41 after saving.",
        });
    }
    let (watcher, notification) = if cfg!(target_os = "linux") {
        (
            "the Linux file watcher",
            "Config settings deferred; Linux could not confirm the save.",
        )
    } else if cfg!(target_os = "macos") {
        (
            "the macOS file watcher",
            "Config settings deferred; macOS could not confirm the save.",
        )
    } else {
        (
            "the file watcher",
            "Config settings deferred; could not confirm the save.",
        )
    };
    Some(DeferredWarning {
        log: format!(
            "Deferred config settings: {settings}. Could not confirm the save of {path}: \
             {watcher} cannot distinguish a completed save from an ongoing write. Persistent \
             history pruning stays deferred. Other settings can be applied by restarting after \
             the save finishes."
        ),
        notification,
    })
}

pub(super) type ConfigReplacement = (Result<ParsedConfig, ConfigLoadError>, ConfigReload);

#[derive(Default)]
enum PendingPublication {
    #[default]
    Idle,
    Scheduled {
        reload: ConfigReload,
        deadline: Instant,
    },
}

#[derive(Default)]
pub(super) struct ConfigPublication {
    state: PendingPublication,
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
        let reload = if cfg!(target_os = "windows") {
            ConfigReload::Confirmed
        } else {
            ConfigReload::Debounced
        };
        self.schedule(reload, deadline);
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.state {
            PendingPublication::Idle => None,
            PendingPublication::Scheduled { deadline, .. } => Some(deadline),
        }
    }

    pub(super) fn cancel(&mut self) {
        self.state = PendingPublication::Idle;
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        self.schedule(ConfigReload::Unconfirmed, deadline);
    }

    pub(super) fn saved(
        &mut self,
        kind: EventKind,
        deadline: Instant,
    ) {
        self.schedule(save_confidence(kind), deadline);
    }

    fn schedule(
        &mut self,
        reload: ConfigReload,
        deadline: Instant,
    ) {
        self.state = PendingPublication::Scheduled { reload, deadline };
        self.save_backoff = RetryBackoff::default();
    }

    fn retry(
        &mut self,
        reload: ConfigReload,
    ) {
        self.state = self
            .save_backoff
            .retry_at(Instant::now())
            .map_or(PendingPublication::Idle, |deadline| {
                PendingPublication::Scheduled { reload, deadline }
            });
    }

    pub(super) fn flush(
        &mut self,
        path: &Path,
        queued_at: Instant,
    ) -> Option<ConfigReplacement> {
        let PendingPublication::Scheduled { reload, deadline } = self.state else {
            return None;
        };
        // Events ahead of the flush marker may have postponed publication.
        if deadline > queued_at {
            return None;
        }
        self.state = PendingPublication::Idle;
        // A rename can publish a file whose writer is still open, and a file
        // can also be replaced mid-read. Retry when the handle cannot be read
        // stably.
        let replacement = load_stable_config(path);
        if read_would_block(&replacement) {
            self.retry(reload);
            return None;
        }
        self.save_backoff = RetryBackoff::default();
        Some((replacement, reload))
    }
}

fn read_would_block(replacement: &Result<ParsedConfig, ConfigLoadError>) -> bool {
    matches!(replacement, Err(ConfigLoadError::Read { source, .. })
        if source.kind() == std::io::ErrorKind::WouldBlock)
}

pub(super) fn save_confidence(kind: EventKind) -> ConfigReload {
    if confirmed_save(kind) {
        ConfigReload::Confirmed
    } else {
        ConfigReload::Debounced
    }
}

pub(super) fn confirmed_save(kind: EventKind) -> bool {
    use notify::event::AccessKind;
    use notify::event::AccessMode;

    // Even a rename or one writer closing cannot prove that every writer is
    // done. Windows validates these events by excluding writers with share
    // modes; Linux and macOS use debounced reloads and require manual approval
    // for destructive history reductions.
    cfg!(target_os = "windows")
        && (matches!(
            kind,
            EventKind::Access(AccessKind::Close(AccessMode::Write))
        ) || renamed_into_place(kind))
}

fn renamed_into_place(kind: EventKind) -> bool {
    use notify::event::ModifyKind;
    use notify::event::RenameMode;

    matches!(
        kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
    )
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
        publication.saved(EventKind::Any, now + Duration::from_millis(50));
        publication.cancel();
        assert_eq!(publication.deadline(), None);
        assert!(
            publication
                .flush(&path, now + Duration::from_secs(1))
                .is_none()
        );
    }
}

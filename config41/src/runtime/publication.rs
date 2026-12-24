use std::path::Path;
use std::time::Instant;

use notify::EventKind;

use super::ConfigReload;
use super::WATCH_DEBOUNCE;
use super::installation::ConfigLoadError;
use super::installation::MAX_CONFIG_BYTES;
use super::installation::load_from;
use super::installation::parse_loaded_config;
use crate::regular_file::read_strictly_completed_text;
use crate::schema::ParsedConfig;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(super) use linux::ConfigGeneration;
#[cfg(not(target_os = "linux"))]
pub(super) type ConfigGeneration = ();

enum PendingConfig {
    #[cfg(target_os = "linux")]
    Confirmed(Option<ConfigGeneration>, linux::PublicationSource),
    Reload(ConfigReload),
    #[cfg(target_os = "linux")]
    Create(linux::PendingConfigCreate),
}

pub(super) enum ReloadStatus {
    Confidence(ConfigReload),
    #[cfg(target_os = "linux")]
    LeaseUnavailable(std::io::Error),
    #[cfg(target_os = "linux")]
    MetadataChanged,
}

impl ReloadStatus {
    pub(super) fn confidence(&self) -> ConfigReload {
        match self {
            Self::Confidence(confidence) => *confidence,
            #[cfg(target_os = "linux")]
            Self::LeaseUnavailable(_) | Self::MetadataChanged => ConfigReload::Unconfirmed,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    pub(super) fn deferred_settings_warning(
        &self,
        path: &Path,
        deferred: &[&str],
    ) -> Option<DeferredWarning> {
        if deferred.is_empty() {
            return None;
        }
        let (reason, notification): (String, &str) = match self {
            #[cfg(target_os = "macos")]
            Self::Confidence(ConfigReload::Debounced | ConfigReload::Unconfirmed) => (
                "the macOS file watcher cannot distinguish a completed save from an ongoing \
                 write. Persistent history pruning stays deferred. Other settings can be applied \
                 by restarting after the save finishes."
                    .into(),
                "Config settings deferred; macOS could not confirm the save.",
            ),
            #[cfg(target_os = "windows")]
            Self::Confidence(ConfigReload::Debounced | ConfigReload::Unconfirmed) => (
                "the Windows file watcher cannot distinguish a completed save from an ongoing \
                 write. Restart term41 after the save finishes to apply these settings."
                    .into(),
                "Config settings deferred; restart term41 after saving.",
            ),
            Self::Confidence(_) => return None,
            #[cfg(target_os = "linux")]
            Self::LeaseUnavailable(error) => (
                format!(
                    "Linux read lease unavailable ({error}). Persistent history pruning stays \
                     deferred until a read lease is available. Other settings can be applied by \
                     restarting after saving."
                ),
                "Config settings deferred; a read lease was unavailable.",
            ),
            #[cfg(target_os = "linux")]
            Self::MetadataChanged => (
                "file metadata changed after saving. Save again to apply these settings.".into(),
                "Config settings deferred; save the config again.",
            ),
        };
        let settings = deferred.join(", ");
        let path = path.display();
        Some(DeferredWarning {
            log: format!(
                "Deferred config settings: {settings}. Could not confirm the save of {path}: \
                 {reason}"
            ),
            notification,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(super) struct DeferredWarning {
    pub log: String,
    pub notification: &'static str,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct PendingCreate {
    opens: usize,
}

#[cfg(target_os = "linux")]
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

pub(super) type ConfigReplacement = (Result<ParsedConfig, ConfigLoadError>, ReloadStatus);

#[derive(Default)]
pub(super) struct ConfigPublication {
    pending: Option<PendingConfig>,
    deadline: Option<Instant>,
    from_rescan: bool,
    confirmation_retry: Option<Instant>,
}

impl ConfigPublication {
    pub(super) fn new(startup_retry: bool) -> Self {
        Self {
            confirmation_retry: startup_retry.then(|| Instant::now() + WATCH_DEBOUNCE),
            ..Self::default()
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
            .into_iter()
            .chain(self.confirmation_retry)
            .min()
    }

    pub(super) fn cancel(&mut self) {
        self.pending = None;
        // An intervening write invalidates the save, but not the rescan.
        if !self.from_rescan {
            self.deadline = None;
        }
    }

    pub(super) fn rescan(
        &mut self,
        deadline: Instant,
    ) {
        *self = Self {
            pending: None,
            deadline: Some(deadline),
            from_rescan: true,
            confirmation_retry: self.confirmation_retry,
        };
    }

    pub(super) fn saved(
        &mut self,
        kind: EventKind,
        generation: Option<ConfigGeneration>,
        deadline: Instant,
    ) {
        let reload = save_confidence(kind);
        #[cfg(target_os = "linux")]
        if reload == ConfigReload::Confirmed {
            self.save_confirmed(kind, generation, deadline);
            return;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = generation;
        self.deadline = Some(deadline);
        self.pending = Some(PendingConfig::Reload(reload));
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn retry(
        &mut self,
        pending: PendingConfig,
    ) {
        self.pending = Some(pending);
        self.deadline = Some(Instant::now() + WATCH_DEBOUNCE);
    }

    pub(super) fn flush(
        &mut self,
        path: &Path,
        queued_at: Instant,
    ) -> Option<ConfigReplacement> {
        let replacement = self
            .take_pending(queued_at)
            .and_then(|pending| self.flush_save(path, pending));
        self.finish_flush(path, queued_at, replacement)
    }

    fn finish_flush(
        &mut self,
        path: &Path,
        queued_at: Instant,
        replacement: Option<ConfigReplacement>,
    ) -> Option<ConfigReplacement> {
        if let Some(replacement) = replacement {
            if replacement.1.confidence() == ConfigReload::Confirmed {
                self.confirmation_retry = None;
            }
            return Some(replacement);
        }
        self.confirmation_retry.take_if(|at| *at <= queued_at)?;
        self.confirm_current_file(path)
    }

    fn confirm_current_file(
        &mut self,
        path: &Path,
    ) -> Option<ConfigReplacement> {
        match read_strictly_completed_text(path, MAX_CONFIG_BYTES) {
            Ok(text) => Some((
                parse_loaded_config(path, &text),
                ReloadStatus::Confidence(ConfigReload::Confirmed),
            )),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                self.confirmation_retry = Some(Instant::now() + WATCH_DEBOUNCE);
                None
            }
            Err(source) => Some((
                Err(ConfigLoadError::Read {
                    path: path.to_owned(),
                    source,
                }),
                ReloadStatus::Confidence(ConfigReload::Unconfirmed),
            )),
        }
    }

    fn take_pending(
        &mut self,
        queued_at: Instant,
    ) -> Option<PendingConfig> {
        // Events ahead of the flush marker may have postponed publication.
        self.deadline.take_if(|at| *at <= queued_at)?;
        let from_rescan = std::mem::take(&mut self.from_rescan);
        let pending = self.pending.take_if(|pending| match pending {
            #[cfg(target_os = "linux")]
            PendingConfig::Create(create) => create.access.ready(),
            _ => true,
        });
        let pending =
            pending.or(from_rescan.then_some(PendingConfig::Reload(ConfigReload::Unconfirmed)))?;
        Some(pending)
    }

    fn flush_save(
        &mut self,
        path: &Path,
        pending: PendingConfig,
    ) -> Option<ConfigReplacement> {
        match pending {
            #[cfg(target_os = "linux")]
            PendingConfig::Confirmed(..) | PendingConfig::Create(_) => {
                self.flush_linux(path, pending)
            }
            #[cfg(target_os = "windows")]
            PendingConfig::Reload(ConfigReload::Confirmed) => {
                // The publisher can rename a file while its writer is still
                // open. Require the same writer exclusion as at startup.
                self.confirm_current_file(path)
            }
            PendingConfig::Reload(reload) => {
                let replacement = load_from(path);
                #[cfg(target_os = "windows")]
                if matches!(&replacement, Err(ConfigLoadError::Read { source, .. })
                    if source.kind() == std::io::ErrorKind::WouldBlock)
                {
                    self.retry(pending);
                    return None;
                }
                Some((replacement, ReloadStatus::Confidence(reload)))
            }
        }
    }
}

pub(super) fn save_confidence(kind: EventKind) -> ConfigReload {
    if confirmed_save(kind) {
        ConfigReload::Confirmed
    } else if cfg!(target_os = "linux") {
        ConfigReload::Unconfirmed
    } else {
        ConfigReload::Debounced
    }
}

pub(super) fn confirmed_save(kind: EventKind) -> bool {
    use notify::event::AccessKind;
    use notify::event::AccessMode;

    // Even a rename or one writer closing cannot prove that every writer
    // is done. Linux and Windows validate these events by excluding writers
    // before reading; macOS has no equivalent available to term41.
    cfg!(any(target_os = "linux", target_os = "windows"))
        && (matches!(
            kind,
            EventKind::Access(AccessKind::Close(AccessMode::Write))
        ) || renamed_into_place(kind))
}

pub(super) fn renamed_into_place(kind: EventKind) -> bool {
    use notify::event::ModifyKind;
    use notify::event::RenameMode;

    matches!(
        kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
    )
}

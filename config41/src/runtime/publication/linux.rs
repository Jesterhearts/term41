use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use notify::EventKind;
use utils41::regular_file::open_regular_file;
use utils41::regular_file::read_lease;
use utils41::regular_file::read_regular_file;

use super::super::installation::ConfigLoadError;
use super::super::installation::ConfigObservation;
use super::super::installation::MAX_CONFIG_BYTES;
use super::super::installation::load_from;
use super::super::installation::parse_loaded_config;
use super::ConfigPublication;
use super::ConfigReload;
use super::ConfigReplacement;
use super::PendingConfig;
use super::PendingCreate;
use super::ReloadStatus;
use super::renamed_into_place;

#[derive(Debug, PartialEq, Eq)]
pub(in crate::runtime) struct ConfigGeneration {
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
    pub(in crate::runtime) fn read(path: &Path) -> Option<Self> {
        let target = path.canonicalize().ok()?;
        let metadata = path.metadata().ok()?;
        metadata
            .is_file()
            .then(|| Self::from_metadata(target, &metadata))
    }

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

    pub(in crate::runtime) fn same_file(
        &self,
        other: &Self,
    ) -> bool {
        self.target == other.target && self.device == other.device && self.inode == other.inode
    }

    pub(in crate::runtime) fn matches_identity(
        &self,
        device: u64,
        inode: u64,
    ) -> bool {
        self.device == device && self.inode == inode
    }

    fn same_content_stamp(
        &self,
        other: &Self,
    ) -> bool {
        self.len == other.len && self.modified == other.modified
    }

    fn changed_while_loading(
        &self,
        observed: Option<Self>,
        source: PublicationSource,
    ) -> Option<PublicationLoad> {
        match observed {
            Some(observed) if *self == observed => None,
            Some(observed) if source.matches(self, &observed) => {
                Some(PublicationLoad::Retry(source))
            }
            _ => Some(PublicationLoad::Superseded),
        }
    }

    fn load(
        &self,
        path: &Path,
        source: PublicationSource,
    ) -> PublicationLoad {
        self.load_with_lease(path, source, read_lease::acquire)
    }

    fn metadata_changed(
        &self,
        snapshot: &Self,
        source: PublicationSource,
    ) -> bool {
        // A publisher may remove the staging name after linking the config.
        // Its link count and ctime change even if the contents are untouched.
        let staging_link_removed = !matches!(
            source,
            PublicationSource::Save | PublicationSource::InodeClose
        ) && snapshot.links < self.links;
        // A write through another name can advance ctime along with the
        // content stamp. A ctime change on its own is not evidence of a save.
        let metadata_stamp_changed =
            self.changed != snapshot.changed || self.links != snapshot.links;
        self.mode != snapshot.mode
            || (self.same_content_stamp(snapshot)
                && metadata_stamp_changed
                && !staging_link_removed)
    }

    fn load_with_lease(
        &self,
        path: &Path,
        source: PublicationSource,
        acquire_lease: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
    ) -> PublicationLoad {
        let Some(snapshot) = Self::read(path).filter(|snapshot| source.can_probe(self, snapshot))
        else {
            return PublicationLoad::Superseded;
        };
        let metadata_changed = self.metadata_changed(&snapshot, source);
        let read_error = |source| ConfigLoadError::Read {
            path: path.to_owned(),
            source,
        };
        let file = match open_regular_file(path) {
            Ok(file) => file,
            Err(_) if !source.matches(self, &snapshot) => return PublicationLoad::Superseded,
            Err(error) => {
                let status = if metadata_changed {
                    ReloadStatus::MetadataChanged
                } else {
                    ReloadStatus::Confidence(ConfigReload::Unconfirmed)
                };
                return PublicationLoad::Ready((Err(read_error(error)), status));
            }
        };
        let lease = acquire_lease(&file);
        let busy = lease
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock);
        if matches!(source, PublicationSource::InodeClose)
            && let Err(error) = &lease
        {
            if !busy {
                warn!(
                    "cannot confirm in-place config save at {}: {error}",
                    path.display()
                );
            }
            // The last writer's close will generate another inode event.
            return PublicationLoad::Superseded;
        }
        let source = if matches!(source, PublicationSource::Rename) && (busy || lease.is_ok()) {
            // An alias can change the published inode without notifying this
            // watch. Retry while a writer is present, or read the updated
            // inode under the lease if that writer has already closed.
            PublicationSource::RenameByInode
        } else {
            source
        };
        if !source.matches(self, &snapshot) {
            return PublicationLoad::Superseded;
        }
        if let Some(change) = snapshot.changed_while_loading(
            file.metadata()
                .ok()
                .map(|metadata| Self::from_metadata(snapshot.target.clone(), &metadata)),
            source,
        ) {
            return change;
        }
        if busy && (!matches!(source, PublicationSource::Create) || *self != snapshot) {
            return PublicationLoad::Retry(source);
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
        read_snapshot(path, file, &snapshot, source, lease, busy, metadata_changed)
    }
}

fn read_snapshot(
    path: &Path,
    file: fs::File,
    snapshot: &ConfigGeneration,
    source: PublicationSource,
    lease: io::Result<()>,
    busy: bool,
    metadata_changed: bool,
) -> PublicationLoad {
    let contents = read_regular_file(&file, MAX_CONFIG_BYTES);
    if let Some(change) = snapshot.changed_while_loading(ConfigGeneration::read(path), source) {
        return change;
    }
    drop(file);
    let contents = contents.map_err(|source| ConfigLoadError::Read {
        path: path.to_owned(),
        source,
    });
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

#[derive(Clone, Copy)]
pub(super) enum PublicationSource {
    Save,
    InodeClose,
    Rename,
    RenameByInode,
    Create,
    CreateAfterTentativeRead,
}

impl PublicationSource {
    fn can_probe(
        self,
        expected: &ConfigGeneration,
        observed: &ConfigGeneration,
    ) -> bool {
        // Probe the published inode even if an alias has changed its contents.
        matches!(self, Self::Rename) && expected.same_file(observed)
            || self.matches(expected, observed)
    }

    fn matches(
        self,
        expected: &ConfigGeneration,
        observed: &ConfigGeneration,
    ) -> bool {
        expected.same_file(observed)
            && (!matches!(self, Self::Save | Self::InodeClose | Self::Rename)
                || expected.same_content_stamp(observed))
    }
}

enum PublicationLoad {
    Ready((Result<String, ConfigLoadError>, ReloadStatus)),
    Busy(Result<String, ConfigLoadError>),
    Retry(PublicationSource),
    Superseded,
}

pub(super) struct PendingConfigCreate {
    pub(super) access: PendingCreate,
    generation: Option<ConfigGeneration>,
    read_tentatively: bool,
}

impl ConfigPublication {
    pub(in crate::runtime) fn catch_up_after_attachment(
        &mut self,
        path: &Path,
        observed: Option<&ConfigObservation>,
        deadline: Instant,
    ) {
        let saved = match &self.pending {
            Some(PendingConfig::Confirmed(Some(generation), source)) => Some((generation, *source)),
            Some(PendingConfig::Create(PendingConfigCreate {
                generation: Some(generation),
                ..
            })) => Some((generation, PublicationSource::Create)),
            // Attachment cannot supply a generation for an earlier event.
            Some(
                PendingConfig::CatchUp
                | PendingConfig::Reload(_)
                | PendingConfig::Confirmed(None, _)
                | PendingConfig::Create(PendingConfigCreate {
                    generation: None, ..
                }),
            ) => return,
            None if self.from_rescan => return,
            None => None,
        };
        // Keep the saved generation when it can validate the attached inode.
        // A fresh snapshot would lose evidence of intervening metadata changes.
        if let Some((saved, source)) = saved
            && ConfigGeneration::read(path).is_some_and(|snapshot| {
                source.can_probe(saved, &snapshot)
                    || (saved.same_file(&snapshot) && saved.metadata_changed(&snapshot, source))
            })
        {
            return;
        }
        // Once a reload has finished, a metadata change on that same file
        // cannot confirm settings that were deferred during the reload.
        if observed.is_none_or(|observed| observed.retry || observed.content_changed(path)) {
            self.catch_up(deadline);
        }
    }

    pub(in crate::runtime) fn created(
        &mut self,
        generation: Option<ConfigGeneration>,
        deadline: Instant,
    ) {
        self.save_backoff = Default::default();
        self.deadline = Some(deadline);
        self.pending = Some(PendingConfig::Create(PendingConfigCreate {
            access: PendingCreate::default(),
            generation,
            read_tentatively: false,
        }));
    }

    pub(in crate::runtime) fn saved_by_inode(
        &mut self,
        generation: ConfigGeneration,
        deadline: Instant,
    ) {
        // A close through the configured path can appear on both watches.
        // Keep the existing path-based handling when it observed this save.
        if matches!(
            &self.pending,
            Some(PendingConfig::Confirmed(Some(saved), PublicationSource::Save))
                if *saved == generation
        ) {
            return;
        }
        self.save_backoff = Default::default();
        self.deadline = Some(deadline);
        self.pending = Some(PendingConfig::Confirmed(
            Some(generation),
            PublicationSource::InodeClose,
        ));
    }

    pub(in crate::runtime) fn opened(
        &mut self,
        empty: impl FnOnce() -> bool,
    ) {
        if let Some(PendingConfig::Create(create)) = &mut self.pending {
            create.access.opened(empty());
        }
    }

    pub(in crate::runtime) fn closed_read(
        &mut self,
        deadline: Instant,
    ) {
        if let Some(PendingConfig::Create(create)) = &mut self.pending
            && create.access.closed_read()
        {
            self.deadline = Some(deadline);
        }
    }

    pub(in crate::runtime) fn save_confirmed(
        &mut self,
        kind: EventKind,
        generation: Option<ConfigGeneration>,
        deadline: Instant,
    ) {
        let source = if renamed_into_place(kind) {
            if generation.as_ref().is_some_and(|file| file.links > 1) {
                // Writes through another name can miss this watch.
                PublicationSource::RenameByInode
            } else {
                PublicationSource::Rename
            }
        } else {
            PublicationSource::Save
        };
        self.save_backoff = Default::default();
        self.deadline = Some(deadline);
        self.pending = Some(PendingConfig::Confirmed(generation, source));
    }

    pub(super) fn flush_linux(
        &mut self,
        path: &Path,
        pending: PendingConfig,
    ) -> Option<ConfigReplacement> {
        self.load_pending(path, pending, ConfigGeneration::load)
    }

    fn load_pending(
        &mut self,
        path: &Path,
        pending: PendingConfig,
        load: impl FnOnce(&ConfigGeneration, &Path, PublicationSource) -> PublicationLoad,
    ) -> Option<ConfigReplacement> {
        let (generation, source) = match &pending {
            PendingConfig::Confirmed(generation, source) => (generation.as_ref()?, *source),
            PendingConfig::Create(PendingConfigCreate {
                generation: Some(generation),
                read_tentatively,
                ..
            }) => (
                generation,
                if *read_tentatively {
                    PublicationSource::CreateAfterTentativeRead
                } else {
                    PublicationSource::Create
                },
            ),
            PendingConfig::Create(_) => {
                return Some((
                    load_from(path),
                    ReloadStatus::Confidence(ConfigReload::Unconfirmed),
                ));
            }
            PendingConfig::Reload(_) | PendingConfig::CatchUp => {
                unreachable!("reload handled by flush_save")
            }
        };
        match load(generation, path, source) {
            PublicationLoad::Ready((text, status)) => Some((
                text.and_then(|text| parse_loaded_config(path, &text)),
                status,
            )),
            PublicationLoad::Superseded => None,
            PublicationLoad::Retry(PublicationSource::InodeClose) => None,
            PublicationLoad::Retry(source) => {
                let pending = match pending {
                    PendingConfig::Confirmed(generation, _) => {
                        PendingConfig::Confirmed(generation, source)
                    }
                    pending => pending,
                };
                self.retry(pending);
                None
            }
            PublicationLoad::Busy(text) => {
                let PendingConfig::Create(mut create) = pending else {
                    self.retry(pending);
                    return None;
                };
                create.read_tentatively = true;
                self.retry(PendingConfig::Create(create));
                Some((
                    text.and_then(|text| parse_loaded_config(path, &text)),
                    ReloadStatus::Confidence(ConfigReload::Unconfirmed),
                ))
            }
        }
    }
}
#[cfg(test)]
impl ConfigPublication {
    fn flush_with_loader(
        &mut self,
        path: &Path,
        queued_at: Instant,
        load: impl FnOnce(&ConfigGeneration, &Path, PublicationSource) -> PublicationLoad,
    ) -> Option<ConfigReplacement> {
        self.take_pending(queued_at)
            .and_then(|pending| self.load_pending(path, pending, load))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use crate::runtime::ConfigRuntime;
    use crate::runtime::WATCH_DEBOUNCE;
    use crate::runtime::install_config;

    #[test]
    fn an_inode_close_requires_a_lease_and_does_not_poll_for_one() {
        with_config_path("inode-close-lease", |path| {
            std::fs::write(path, "opacity = 0.5").unwrap();
            for kind in [
                std::io::ErrorKind::WouldBlock,
                std::io::ErrorKind::PermissionDenied,
            ] {
                let now = Instant::now();
                let mut publication = ConfigPublication::default();
                publication.saved_by_inode(ConfigGeneration::read(path).unwrap(), now);
                let replacement =
                    publication.flush_with_loader(path, now, |generation, path, source| {
                        generation.load_with_lease(path, source, |_| Err(kind.into()))
                    });
                assert!(replacement.is_none());
                assert_eq!(publication.deadline(), None);
            }
        });
    }

    #[test]
    fn unavailable_lease_reports_only_settings_that_were_deferred() {
        use std::io;

        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("config.toml");
        std::fs::write(
            &path,
            "opacity = 0.5\nfonts = 'monospace'\nfont_size = 28\nfont_supersampling = 2\ngutter = \
             false\nstatus_line = 'indicator'\nscrollback_lines = \
             1000\n[command_editor]\nmax_history = 250\nmax_persistent_history_per_dir = 50",
        )
        .unwrap();
        let current = ConfigRuntime::with_config(Config::default());

        let generation = ConfigGeneration::read(&path).unwrap();
        let deny_lease = |_: &std::fs::File| Err(io::Error::from_raw_os_error(libc::EACCES));
        let PublicationLoad::Ready((Ok(text), status)) =
            generation.load_with_lease(&path, PublicationSource::Save, deny_lease)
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
        let warning = status
            .deferred_settings_warning(&path, &deferred)
            .unwrap()
            .log;
        assert!(warning.contains(&deferred.join(", ")));
        assert!(warning.contains(&path.display().to_string()));
        assert!(warning.contains("Linux read lease unavailable"));
        assert!(warning.contains(&io::Error::from_raw_os_error(libc::EACCES).to_string()));
        assert!(warning.contains("until a read lease is available"));
        assert!(status.deferred_settings_warning(&path, &[]).is_none());
        {
            let current = current.lock();
            let config = &current.as_ref().unwrap().config;
            assert_eq!(config.opacity, 0.5);
            assert_eq!(config.command_editor.max_history, 250);
            assert_eq!(config.scrollback_lines, crate::DEFAULT_SCROLLBACK);
            assert_eq!(config.font_size, Config::default().font_size);
            assert_eq!(
                config.command_editor.max_persistent_history_per_dir,
                crate::CommandEditorConfig::default().max_persistent_history_per_dir
            );
        }
        let PublicationLoad::Ready((Ok(text), status)) =
            generation.load_with_lease(&path, PublicationSource::Save, |_| Ok(()))
        else {
            panic!("expected a confirmed snapshot when a lease is available");
        };
        assert_eq!(status.confidence(), ConfigReload::Confirmed);
        let replacement = parse_loaded_config(&path, &text).unwrap();
        assert!(
            install_config(&current, replacement, status.confidence(),)
                .deferred
                .is_empty()
        );
        assert_eq!(
            current.lock().as_ref().unwrap().config.scrollback_lines,
            1000
        );
    }

    #[test]
    fn publication_rejects_a_modified_or_replaced_generation() {
        with_config_path("publication-generation", |path| {
            let target = path.parent().unwrap().with_file_name("target.toml");
            std::fs::write(&target, "font_size = 18").unwrap();
            std::os::unix::fs::symlink(&target, path).unwrap();
            let original = ConfigGeneration::read(path).unwrap();
            std::fs::write(&target, "font_size = 24\ngutter = false").unwrap();
            assert!(matches!(
                original.load(path, PublicationSource::Save),
                PublicationLoad::Superseded
            ));

            let original = ConfigGeneration::read(path).unwrap();
            let replacement = target.with_file_name("replacement");
            std::fs::write(&replacement, "font_size = 24\ngutter = false").unwrap();
            std::fs::rename(replacement, &target).unwrap();
            for source in [
                PublicationSource::Save,
                PublicationSource::Rename,
                PublicationSource::RenameByInode,
                PublicationSource::Create,
            ] {
                assert!(matches!(
                    original.load(path, source),
                    PublicationLoad::Superseded
                ));
            }
        });
    }

    #[test]
    fn creation_retries_if_the_same_inode_changes_during_loading() {
        with_config_path("creation-race", |path| {
            let target = path.with_file_name("draft.toml");
            std::fs::write(&target, "opacity = 0.5").unwrap();
            std::fs::hard_link(&target, path).unwrap();
            let generation = ConfigGeneration::read(path).unwrap();
            let result = generation.load_with_lease(path, PublicationSource::Create, |_| {
                std::fs::write(target, "opacity = 0.7\nfont_size = 25").unwrap();
                Err(std::io::ErrorKind::WouldBlock.into())
            });
            assert!(matches!(
                result,
                PublicationLoad::Retry(PublicationSource::Create)
            ));
        });
    }

    #[test]
    fn renamed_config_tracks_a_single_link_inode_when_it_changes_during_the_lease_probe() {
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt as _;

        with_config_path("rename-race", |path| {
            let alias = path.parent().unwrap().with_file_name("draft");
            let mut writer = std::fs::File::create(&alias).unwrap();
            writeln!(writer, "font_size = 25").unwrap();
            let staging = path.with_file_name("staging.toml");
            std::fs::hard_link(&alias, &staging).unwrap();
            std::fs::remove_file(alias).unwrap();
            std::fs::rename(staging, path).unwrap();
            assert_eq!(path.metadata().unwrap().nlink(), 1);

            let mut publication = ConfigPublication::default();
            let deadline = Instant::now();
            let rename = EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::To,
            ));
            publication.saved(rename, ConfigGeneration::read(path), deadline);
            let result =
                publication.flush_with_loader(path, deadline, |generation, path, source| {
                    generation.load_with_lease(path, source, |_| {
                        writeln!(writer, "scrollback_lines = 12000").unwrap();
                        Err(std::io::ErrorKind::WouldBlock.into())
                    })
                });
            assert!(result.is_none());

            let retry_at = publication.deadline().unwrap();
            assert!(retry_at >= deadline + WATCH_DEBOUNCE);
            drop(writer);
            let (replacement, status) = publication
                .flush_with_loader(path, retry_at, |generation, path, source| {
                    generation.load_with_lease(path, source, |_| Ok(()))
                })
                .unwrap();
            assert_eq!(replacement.unwrap().config.scrollback_lines, 12_000);
            assert_eq!(status.confidence(), ConfigReload::Confirmed);
            assert!(publication.deadline().is_none());
        });
    }

    #[test]
    fn renamed_config_confirms_after_the_unlinked_writer_finishes_before_the_first_probe() {
        use std::io::Write as _;

        with_config_path("rename-closed-writer", |path| {
            let alias = path.parent().unwrap().with_file_name("draft");
            let mut writer = std::fs::File::create(&alias).unwrap();
            writeln!(writer, "font_size = 25").unwrap();
            let staging = path.with_file_name("staging.toml");
            std::fs::hard_link(&alias, &staging).unwrap();
            std::fs::remove_file(alias).unwrap();
            std::fs::rename(staging, path).unwrap();

            let mut publication = ConfigPublication::default();
            let deadline = Instant::now();
            let rename = EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::To,
            ));
            publication.saved(rename, ConfigGeneration::read(path), deadline);

            // There is no watched name for these writes or the close.
            writeln!(writer, "scrollback_lines = 12000").unwrap();
            drop(writer);

            // Another test can fork and briefly inherit the writer before
            // exec. Inject lease success to test the first-probe path.
            let (replacement, status) = publication
                .flush_with_loader(path, deadline, |generation, path, source| {
                    generation.load_with_lease(path, source, |_| Ok(()))
                })
                .unwrap();
            let config = replacement.unwrap().config;
            assert_eq!(config.font_size, 25.0);
            assert_eq!(config.scrollback_lines, 12_000);
            assert_eq!(status.confidence(), ConfigReload::Confirmed);
            assert!(publication.deadline().is_none());
        });
    }

    #[test]
    fn hard_link_publication_can_confirm_after_the_staging_name_is_removed() {
        use std::io::ErrorKind;
        use std::os::unix::fs::PermissionsExt as _;

        for mode_changed in [false, true] {
            with_config_path("unlinked-staging-config", |path| {
                let staging = path.with_file_name("staging.toml");
                std::fs::write(&staging, "font_size = 25").unwrap();
                std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600)).unwrap();
                std::fs::hard_link(&staging, path).unwrap();
                let generation = ConfigGeneration::read(path).unwrap();
                let mut publication = ConfigPublication::default();
                let flush_at = Instant::now();
                publication.created(Some(generation), flush_at);
                std::fs::remove_file(staging).unwrap();
                if mode_changed {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
                }

                assert!(
                    publication
                        .flush_with_loader(path, flush_at, |generation, path, source| {
                            generation.load_with_lease(path, source, |_| {
                                Err(ErrorKind::WouldBlock.into())
                            })
                        })
                        .is_none()
                );
                let (replacement, status) = publication
                    .flush_with_loader(
                        path,
                        publication.deadline().unwrap(),
                        |generation, path, source| {
                            generation.load_with_lease(path, source, |_| Ok(()))
                        },
                    )
                    .unwrap();
                assert_eq!(replacement.unwrap().config.font_size, 25.0);
                if mode_changed {
                    assert!(matches!(status, ReloadStatus::MetadataChanged));
                } else {
                    assert_eq!(status.confidence(), ConfigReload::Confirmed);
                }
            });
        }
    }

    #[test]
    fn flush_waits_for_the_save_and_retry_deadlines() {
        use std::io::ErrorKind;
        use std::time::Duration;

        use notify::event::AccessKind;
        use notify::event::AccessMode;

        with_config_path("save-retry-deadline", |path| {
            std::fs::write(path, "opacity = 0.5").unwrap();
            let mut publication = ConfigPublication::default();
            let later_save_at = Instant::now();
            let first_save_at = later_save_at - WATCH_DEBOUNCE / 2;
            let save = EventKind::Access(AccessKind::Close(AccessMode::Write));
            publication.saved(save, ConfigGeneration::read(path), first_save_at);
            publication.saved(save, ConfigGeneration::read(path), later_save_at);
            let early_load = |_: &ConfigGeneration, _: &Path, _: PublicationSource| {
                panic!("must not load before the deadline")
            };
            assert!(
                publication
                    .flush_with_loader(path, first_save_at, early_load)
                    .is_none()
            );
            assert_eq!(publication.deadline(), Some(later_save_at));
            // A parallel test can fork and briefly inherit a real writer,
            // making the lease outcome depend on when that child execs.
            assert!(
                publication
                    .flush_with_loader(path, later_save_at, |generation, path, source| {
                        generation
                            .load_with_lease(path, source, |_| Err(ErrorKind::WouldBlock.into()))
                    })
                    .is_none()
            );
            let retry_at = publication.deadline().unwrap();

            for before_retry in [later_save_at, retry_at - Duration::from_nanos(1)] {
                assert!(
                    publication
                        .flush_with_loader(path, before_retry, early_load)
                        .is_none()
                );
                assert_eq!(publication.deadline(), Some(retry_at));
            }
            let (replacement, status) = publication
                .flush_with_loader(path, retry_at, |generation, path, source| {
                    generation.load_with_lease(path, source, |_| Ok(()))
                })
                .unwrap();
            assert_eq!(replacement.unwrap().config.opacity, 0.5);
            assert_eq!(status.confidence(), ConfigReload::Confirmed);
            assert!(publication.deadline().is_none());
        });
    }

    fn with_config_path(
        name: &str,
        exercise: impl FnOnce(&Path),
    ) {
        let root = tempfile::Builder::new()
            .prefix(&format!("term41-{name}-"))
            .tempdir()
            .unwrap();
        let base = root.path().join("config");
        std::fs::create_dir(&base).unwrap();
        exercise(&base.join("config.toml"));
    }
}

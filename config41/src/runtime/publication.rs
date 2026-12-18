use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::time::Instant;

use notify::EventKind;

use super::ConfigReload;
use super::PendingCreate;
use super::WATCH_DEBOUNCE;
use super::installation::ConfigLoadError;
#[cfg(target_os = "linux")]
use super::installation::MAX_CONFIG_BYTES;
use super::installation::load_from;
#[cfg(target_os = "linux")]
use super::installation::parse_loaded_config;
use crate::schema::ParsedConfig;

/// Read without waiting for an open writer. Debouncing or checking file
/// timestamps cannot tell a complete file from a paused in-place save.
pub(super) fn read_config_excluding_writers(path: &Path) -> std::io::Result<String> {
    #[cfg(target_os = "linux")]
    let file = {
        let file = crate::open_regular_file(path)?;
        read_lease::acquire(&file)?;
        file
    };
    #[cfg(target_os = "windows")]
    let file = {
        use std::os::windows::fs::OpenOptionsExt as _;

        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_DELETE: u32 = 4;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        let mut options = std::fs::OpenOptions::new();
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
        crate::open_regular_file_with(path, options).map_err(|error| {
            if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
                std::io::ErrorKind::WouldBlock.into()
            } else {
                error
            }
        })?
    };
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    return crate::read_regular_file(&file, super::installation::MAX_CONFIG_BYTES);
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        // On macOS, F_SETLEASE requires a private Apple entitlement.
        // F_GETLEASE reports leases, not writers, and kqueue's NOTE_WRITE
        // does not tell us when a writer closes the file.
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cannot exclude an active config writer on this platform",
        ))
    }
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub(super) enum ConfigGeneration {}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ConfigGeneration {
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
    pub(super) fn read(path: &Path) -> Option<Self> {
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
    pub(super) fn same_file(
        &self,
        other: &Self,
    ) -> bool {
        self.target == other.target && self.device == other.device && self.inode == other.inode
    }

    #[cfg(target_os = "linux")]
    pub(super) fn matches_file(
        &self,
        file: &std::fs::File,
    ) -> bool {
        use std::os::unix::fs::MetadataExt as _;

        file.metadata()
            .is_ok_and(|metadata| self.device == metadata.dev() && self.inode == metadata.ino())
    }

    #[cfg(target_os = "linux")]
    fn same_content_stamp(
        &self,
        other: &Self,
    ) -> bool {
        self.len == other.len && self.modified == other.modified
    }

    #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
        {
            self.load_with_lease(path, source, read_lease::acquire)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (path, source);
            match *self {}
        }
    }

    #[cfg(target_os = "linux")]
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
        // An alias writer can change the size and timestamps without causing
        // a new event at the config path.
        let contents_changed = !self.same_content_stamp(&snapshot);
        // A publisher may remove the staging name after linking the config.
        // Its link count and ctime change even if the contents are untouched.
        let staging_link_removed = !matches!(
            source,
            PublicationSource::Save | PublicationSource::InodeClose
        ) && snapshot.links < self.links;
        let metadata_changed = self.mode != snapshot.mode
            || (!contents_changed && *self != snapshot && !staging_link_removed);
        let read_error = |source| ConfigLoadError::Read {
            path: path.to_owned(),
            source,
        };
        let file = match crate::open_regular_file(path) {
            Ok(file) => file,
            Err(error) => {
                if !source.matches(self, &snapshot) {
                    return PublicationLoad::Superseded;
                }
                return PublicationLoad::Ready((
                    Err(read_error(error)),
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
        let contents = crate::read_regular_file(&file, MAX_CONFIG_BYTES);
        if let Some(change) = snapshot.changed_while_loading(Self::read(path), source) {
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

#[derive(Clone, Copy)]
enum PublicationSource {
    Save,
    #[cfg(target_os = "linux")]
    InodeClose,
    #[cfg(target_os = "linux")]
    Rename,
    #[cfg(target_os = "linux")]
    RenameByInode,
    Create,
    CreateAfterTentativeRead,
}

impl PublicationSource {
    #[cfg(target_os = "linux")]
    fn can_probe(
        self,
        expected: &ConfigGeneration,
        observed: &ConfigGeneration,
    ) -> bool {
        // Probe the published inode even if an alias has changed its contents.
        matches!(self, Self::Rename) && expected.same_file(observed)
            || self.matches(expected, observed)
    }

    #[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) mod read_lease {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd as _;

    use linux_raw_sys::general as linux;

    // The file must be freshly opened. Its read lease lasts until close.
    pub(crate) fn acquire(file: &File) -> io::Result<()> {
        let fd = file.as_raw_fd();
        let owner = linux::f_owner_ex {
            type_: linux::F_OWNER_TID as libc::c_int,
            // SAFETY: gettid has no inputs or caller requirements.
            pid: unsafe { libc::gettid() },
        };
        // F_SETLEASE installs an owner if there is none. Use a thread-directed,
        // default-ignored signal until we can clear the owner. SIGURG is a
        // standard signal, so a full signal queue does not fall back to SIGIO.

        // SAFETY: fd remains open, owner matches F_SETOWN_EX's kernel ABI, and
        // the other commands take integer arguments.
        unsafe {
            if libc::fcntl(fd, linux::F_SETOWN_EX as libc::c_int, &raw const owner) == -1
                || libc::fcntl(fd, linux::F_SETSIG as libc::c_int, libc::SIGURG) == -1
                || libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK as libc::c_int) == -1
            {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(fd, libc::F_SETOWN, 0) == -1 {
                let error = io::Error::last_os_error();
                libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK as libc::c_int);
                return Err(error);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use std::fs::OpenOptions;
        use std::mem::MaybeUninit;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::ptr;

        use super::*;

        #[test]
        fn failed_lease_preserves_the_mask_and_pending_signals() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let _writer = File::create(&path).unwrap();
            let file = File::open(&path).unwrap();

            for sigio_blocked in [false, true] {
                with_signal_state(sigio_blocked, || {
                    let error = acquire(&file).unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                    assert_signal_state(sigio_blocked);
                });
            }
        }

        #[test]
        fn held_lease_excludes_writers_without_leaving_a_break_signal() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, "opacity = 0.5").unwrap();
            let open_writer = || {
                OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path)
            };

            for sigio_blocked in [false, true] {
                with_signal_state(sigio_blocked, || {
                    let file = File::open(&path).unwrap();
                    acquire(&file).unwrap();
                    assert_signal_state(sigio_blocked);
                    assert_eq!(open_writer().unwrap_err().kind(), io::ErrorKind::WouldBlock);
                    drop(file);
                    assert_signal_state(sigio_blocked);
                    open_writer().unwrap();
                });
            }
        }

        fn with_signal_state(
            sigio_blocked: bool,
            exercise: impl FnOnce() + Send,
        ) {
            // Use a separate thread so its mask and thread-directed pending
            // signals are discarded on exit, even if the test panics.
            std::thread::scope(|scope| {
                scope
                    .spawn(move || {
                        let mut mask = MaybeUninit::<libc::sigset_t>::uninit();
                        unsafe {
                            assert_eq!(libc::sigemptyset(mask.as_mut_ptr()), 0);
                            for signal in [libc::SIGUSR1, libc::SIGURG] {
                                assert_eq!(libc::sigaddset(mask.as_mut_ptr(), signal), 0);
                            }
                            if sigio_blocked {
                                assert_eq!(libc::sigaddset(mask.as_mut_ptr(), libc::SIGIO), 0);
                            }
                            assert_eq!(
                                libc::pthread_sigmask(
                                    libc::SIG_SETMASK,
                                    mask.as_ptr(),
                                    ptr::null_mut()
                                ),
                                0
                            );
                            assert_eq!(libc::raise(libc::SIGUSR1), 0);
                            if sigio_blocked {
                                assert_eq!(libc::raise(libc::SIGIO), 0);
                            }
                        }
                        exercise();
                    })
                    .join()
                    .unwrap();
            });
        }

        fn assert_signal_state(sigio_blocked: bool) {
            let mut mask = MaybeUninit::<libc::sigset_t>::uninit();
            let mut pending = MaybeUninit::<libc::sigset_t>::uninit();
            unsafe {
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_SETMASK, ptr::null(), mask.as_mut_ptr()),
                    0
                );
                assert_eq!(libc::sigpending(pending.as_mut_ptr()), 0);
                for (signal, blocked, queued) in [
                    (libc::SIGIO, sigio_blocked, sigio_blocked),
                    (libc::SIGUSR1, true, true),
                    (libc::SIGURG, true, false),
                ] {
                    assert_eq!(libc::sigismember(mask.as_ptr(), signal), i32::from(blocked));
                    assert_eq!(
                        libc::sigismember(pending.as_ptr(), signal),
                        i32::from(queued)
                    );
                }
            }
        }
    }
}

enum PublicationLoad {
    #[cfg(target_os = "linux")]
    Ready((Result<String, ConfigLoadError>, ReloadStatus)),
    #[cfg(target_os = "linux")]
    Busy(Result<String, ConfigLoadError>),
    #[cfg(target_os = "linux")]
    Retry(PublicationSource),
    #[cfg(target_os = "linux")]
    Superseded,
}

enum PendingConfig {
    Confirmed(Option<ConfigGeneration>, PublicationSource),
    Reload(ConfigReload),
    Create(PendingConfigCreate),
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
                 Persistent history pruning stays deferred. Other settings can be applied by \
                 restarting after the save finishes."
                    .into()
            }
            #[cfg(target_os = "windows")]
            Self::Confidence(ConfigReload::Debounced | ConfigReload::Unconfirmed) => {
                "the Windows file watcher cannot distinguish a completed save from an ongoing \
                 write. Restart term41 after the save finishes to apply these settings."
                    .into()
            }
            Self::Confidence(_) => return None,
            #[cfg(target_os = "linux")]
            Self::LeaseUnavailable(error) => format!(
                "Linux read lease unavailable ({error}). Persistent history pruning stays \
                 deferred until a read lease is available. Other settings can be applied by \
                 restarting after saving."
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

pub(super) type ConfigReplacement = (Result<ParsedConfig, ConfigLoadError>, ReloadStatus);

struct PendingConfigCreate {
    access: PendingCreate,
    generation: Option<ConfigGeneration>,
    read_tentatively: bool,
}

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

    pub(super) fn created(
        &mut self,
        generation: Option<ConfigGeneration>,
        deadline: Instant,
    ) {
        self.deadline = Some(deadline);
        self.pending = Some(PendingConfig::Create(PendingConfigCreate {
            access: PendingCreate::default(),
            generation,
            read_tentatively: false,
        }));
    }

    pub(super) fn saved(
        &mut self,
        kind: EventKind,
        generation: Option<ConfigGeneration>,
        deadline: Instant,
    ) {
        let reload = save_confidence(kind);
        self.deadline = Some(deadline);
        self.pending = Some(
            if cfg!(target_os = "linux") && reload == ConfigReload::Confirmed {
                let source = PublicationSource::Save;
                #[cfg(target_os = "linux")]
                let source = if renamed_into_place(kind) {
                    if generation.as_ref().is_some_and(|file| file.links > 1) {
                        // Writes through another name can miss this watch.
                        PublicationSource::RenameByInode
                    } else {
                        PublicationSource::Rename
                    }
                } else {
                    source
                };
                PendingConfig::Confirmed(generation, source)
            } else {
                PendingConfig::Reload(reload)
            },
        );
    }

    #[cfg(target_os = "linux")]
    pub(super) fn saved_by_inode(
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
        self.deadline = Some(deadline);
        self.pending = Some(PendingConfig::Confirmed(
            Some(generation),
            PublicationSource::InodeClose,
        ));
    }

    pub(super) fn opened(
        &mut self,
        empty: impl FnOnce() -> bool,
    ) {
        if let Some(PendingConfig::Create(create)) = &mut self.pending {
            create.access.opened(empty());
        }
    }

    pub(super) fn closed_read(
        &mut self,
        deadline: Instant,
    ) {
        if let Some(PendingConfig::Create(create)) = &mut self.pending
            && create.access.closed_read()
        {
            self.deadline = Some(deadline);
        }
    }

    #[cfg(target_os = "linux")]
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
        self.flush_with_loader(path, queued_at, ConfigGeneration::load)
    }

    fn flush_with_loader(
        &mut self,
        path: &Path,
        queued_at: Instant,
        load: impl FnOnce(&ConfigGeneration, &Path, PublicationSource) -> PublicationLoad,
    ) -> Option<ConfigReplacement> {
        if let Some(replacement) = self.flush_save(path, queued_at, load) {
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
        match read_config_excluding_writers(path) {
            Ok(text) => Some((
                super::installation::parse_loaded_config(path, &text),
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

    fn flush_save(
        &mut self,
        path: &Path,
        queued_at: Instant,
        load: impl FnOnce(&ConfigGeneration, &Path, PublicationSource) -> PublicationLoad,
    ) -> Option<ConfigReplacement> {
        // Events ahead of the flush marker may have postponed publication.
        self.deadline.take_if(|at| *at <= queued_at)?;
        let from_rescan = std::mem::take(&mut self.from_rescan);
        let pending = self.pending.take_if(|pending| match pending {
            PendingConfig::Create(create) => create.access.ready(),
            _ => true,
        });
        let pending =
            pending.or(from_rescan.then_some(PendingConfig::Reload(ConfigReload::Unconfirmed)))?;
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
            #[cfg(target_os = "windows")]
            PendingConfig::Reload(ConfigReload::Confirmed) => {
                // The publisher can rename a file while its writer is still
                // open. Require the same writer exclusion as at startup.
                return self.confirm_current_file(path);
            }
            PendingConfig::Reload(reload) => {
                return Some((load_from(path), ReloadStatus::Confidence(*reload)));
            }
        };
        match load(generation, path, source) {
            #[cfg(target_os = "linux")]
            PublicationLoad::Ready((text, status)) => Some((
                text.and_then(|text| parse_loaded_config(path, &text)),
                status,
            )),
            #[cfg(target_os = "linux")]
            PublicationLoad::Superseded => None,
            #[cfg(target_os = "linux")]
            PublicationLoad::Retry(PublicationSource::InodeClose) => None,
            #[cfg(target_os = "linux")]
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
            #[cfg(target_os = "linux")]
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use parking_lot::Mutex;

    use super::*;
    use crate::Config;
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
        let current = Mutex::new(Some(Config::default()));
        let mut confirmed_history_limit =
            crate::CommandEditorConfig::default().max_persistent_history_per_dir;
        let generation = ConfigGeneration::read(&path).unwrap();
        let deny_lease = |_: &std::fs::File| Err(io::Error::from_raw_os_error(libc::EACCES));
        let PublicationLoad::Ready((Ok(text), status)) =
            generation.load_with_lease(&path, PublicationSource::Save, deny_lease)
        else {
            panic!("expected a readable snapshot despite the denied lease");
        };
        assert_eq!(status.confidence(), ConfigReload::Unconfirmed);
        let replacement = parse_loaded_config(&path, &text).unwrap();
        let deferred = install_config(
            &current,
            &mut confirmed_history_limit,
            replacement,
            status.confidence(),
        )
        .deferred;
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
        assert!(warning.contains("until a read lease is available"));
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
        let PublicationLoad::Ready((Ok(text), status)) =
            generation.load_with_lease(&path, PublicationSource::Save, |_| Ok(()))
        else {
            panic!("expected a confirmed snapshot when a lease is available");
        };
        assert_eq!(status.confidence(), ConfigReload::Confirmed);
        let replacement = parse_loaded_config(&path, &text).unwrap();
        assert!(
            install_config(
                &current,
                &mut confirmed_history_limit,
                replacement,
                status.confidence(),
            )
            .deferred
            .is_empty()
        );
        assert_eq!(current.lock().as_ref().unwrap().scrollback_lines, 1000);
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

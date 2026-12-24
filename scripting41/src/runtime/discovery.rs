use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(all(test, unix))]
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
#[cfg(test)]
use std::thread;
use std::time::Duration;
use std::time::SystemTime;

use config41::ScriptPermissions;

use super::ScriptFile;
use super::ScriptHandle;
use super::spawn_script;
use crate::MAX_SCRIPT_SOURCE_BYTES;

// Keep independent capacity for directory listings and file reads. A blocked
// filesystem call keeps its slot even after the scan that started it is gone.
const MAX_LISTINGS: usize = 2;
const MAX_READS: usize = 4;
pub(super) const MAX_ACTIVE_SCRIPTS: usize = 8;
const BUSY_READ_RETRY: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct Discovery {
    current: Option<Scan>,
    next_id: u64,
    listings: Vec<Listing>,
    reads: Vec<SourceRead>,
    retry_ready: Option<mpsc::Receiver<()>>,
}

struct Scan {
    id: u64,
    directory: PathBuf,
    revision: Arc<AtomicU64>,
    listed_revision: Option<u64>,
    listing_requested: bool,
    unread: VecDeque<ScriptFile>,
    busy: VecDeque<ScriptFile>,
    permissions: BTreeMap<String, ScriptPermissions>,
    render_thread: Arc<dyn crate::ScriptWake>,
}

struct Listing {
    scan_id: u64,
    revision: u64,
    entries: mpsc::Receiver<io::Result<ListedScripts>>,
}

#[derive(Default)]
struct ListedScripts {
    files: Vec<ScriptFile>,
    skipped: usize,
}

struct SourceRead {
    scan_id: Option<u64>,
    revision: u64,
    first_check_revision: Option<u64>,
    checked_after_newer_listing: bool,
    file: ScriptFile,
    result: mpsc::Receiver<SourceResult>,
}

struct SourceResult {
    generation: Option<SourceGeneration>,
    source: io::Result<Option<String>>,
    committed: Option<CommittedSource>,
}

struct CommittedSource {
    permissions: ScriptPermissions,
    worker: Option<ScriptHandle>,
}

#[derive(PartialEq, Eq)]
struct SourceGeneration {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    identity: (u32, u64),
}

#[derive(Default)]
pub(super) struct DiscoveryUpdate {
    pub files: Option<Vec<ScriptFile>>,
    pub sources: Vec<ScriptSource>,
    pub started: Vec<ScriptHandle>,
}

pub(super) struct ScriptSource {
    pub file: ScriptFile,
    pub source: io::Result<Option<String>>,
    pub permissions: ScriptPermissions,
    pub render_thread: Arc<dyn crate::ScriptWake>,
}

impl Discovery {
    pub fn request(
        &mut self,
        directory: Option<PathBuf>,
        permissions: &BTreeMap<String, ScriptPermissions>,
        render_thread: Arc<dyn crate::ScriptWake>,
    ) {
        if let Some(scan) = &self.current {
            scan.revision.fetch_add(1, Ordering::AcqRel);
        }
        let Some(directory) = directory else {
            self.current = None;
            return;
        };
        if let Some(scan) = &mut self.current
            && scan.directory == directory
        {
            scan.listing_requested = true;
            scan.permissions.clone_from(permissions);
            scan.render_thread = render_thread;
        } else {
            self.next_id = self.next_id.wrapping_add(1);
            self.current = Some(Scan {
                id: self.next_id,
                directory,
                revision: Arc::default(),
                listed_revision: None,
                listing_requested: true,
                unread: VecDeque::new(),
                busy: VecDeque::new(),
                permissions: permissions.clone(),
                render_thread,
            });
        }
        self.start_listing();
    }

    pub fn is_pending(&self) -> bool {
        self.current.is_some()
    }

    fn start_listing(&mut self) {
        if self.listings.len() >= MAX_LISTINGS {
            return;
        }
        let Some(scan) = &mut self.current else {
            return;
        };
        if !scan.listing_requested {
            return;
        }
        scan.listing_requested = false;
        let directory = scan.directory.clone();
        // Listing only needs names. Following even one symlink here could
        // prevent subsequent listings from reaching any other script.
        match spawn_io(scan.render_thread.clone(), move || {
            list_script_files(&directory)
        }) {
            Ok(entries) => self.listings.push(Listing {
                scan_id: scan.id,
                revision: scan.revision(),
                entries,
            }),
            Err(error) => log::warn!("could not start Lua script discovery: {error}"),
        }
    }

    pub fn poll_with_scripts(
        &mut self,
        read_source: impl Fn(&Path) -> io::Result<Option<String>> + Clone + Send + 'static,
        scripts: &[ScriptHandle],
    ) -> DiscoveryUpdate {
        let mut update = DiscoveryUpdate::default();
        self.poll_listings(&mut update);
        self.poll_reads(&read_source, scripts, &mut update);
        self.retry_busy_reads();
        self.start_listing();
        self.start_reads(read_source, &mut update);
        if let Some(scan) = &self.current
            && !scan.listing_requested
            && scan.unread.is_empty()
            && scan.busy.is_empty()
            && !self
                .listings
                .iter()
                .any(|listing| scan.needs_listing(listing))
            && !self.reads.iter().any(|read| read.scan_id == Some(scan.id))
        {
            self.current = None;
        }
        update
    }

    #[cfg(test)]
    fn poll(
        &mut self,
        read_source: impl Fn(&Path) -> io::Result<Option<String>> + Clone + Send + 'static,
    ) -> DiscoveryUpdate {
        self.poll_with_scripts(read_source, &[])
    }

    fn poll_listings(
        &mut self,
        update: &mut DiscoveryUpdate,
    ) {
        let scan = self.current.as_mut();
        let mut newest = None;
        self.listings.retain(|listing| {
            let result = match listing.entries.try_recv() {
                Ok(result) => result,
                Err(error) => return error == mpsc::TryRecvError::Empty,
            };
            if !scan
                .as_ref()
                .is_some_and(|scan| scan.needs_listing(listing))
            {
                return false;
            }
            match result {
                Ok(listed) => {
                    if newest
                        .as_ref()
                        .is_none_or(|(revision, _)| listing.revision > *revision)
                    {
                        newest = Some((listing.revision, listed));
                    }
                }
                Err(error) => log::warn!("could not scan Lua script directory: {error}"),
            }
            false
        });
        // Pending reloads do not invalidate a listing. Once a newer listing
        // has been applied, an older one cannot restore its directory view.
        if let Some(scan) = scan
            && let Some((revision, listed)) = newest
        {
            if listed.skipped != 0 {
                log::warn!(
                    "skipped {} Lua script entries in {}: only the first {MAX_ACTIVE_SCRIPTS} in \
                     script name order are selected",
                    listed.skipped,
                    scan.directory.display(),
                );
            }
            scan.accept_listing(&listed.files, revision, &mut self.reads);
            update.files = Some(listed.files);
        }
    }

    fn poll_reads(
        &mut self,
        read_source: &(impl Fn(&Path) -> io::Result<Option<String>> + Clone + Send + 'static),
        scripts: &[ScriptHandle],
        update: &mut DiscoveryUpdate,
    ) {
        self.reads.retain_mut(|read| {
            let mut result = match read.result.try_recv() {
                Ok(result) => result,
                Err(error) => return error == mpsc::TryRecvError::Empty,
            };
            let Some(scan) = &mut self.current else {
                return false;
            };
            if read.scan_id != Some(scan.id) {
                return false;
            }
            if is_busy(&result.source) {
                scan.finish_read(&read.file, result.source, update);
                return false;
            }
            let permissions = scan.permissions_for(&read.file);
            let committed = result
                .committed
                .take()
                .filter(|started| started.permissions == permissions);
            if read.revision == scan.revision() || committed.is_some() {
                // A later listing still needs to check for changes after an
                // asynchronous startup committed.
                if scan
                    .listed_revision
                    .is_none_or(|listed| listed <= read.revision)
                {
                    scan.unread.retain(|file| file.path != read.file.path);
                }
                if let Some(started) = committed
                    && result.source.as_ref().is_ok_and(Option::is_some)
                {
                    update.started.extend(started.worker);
                } else {
                    scan.finish_read(&read.file, result.source, update);
                }
                return false;
            }
            // A newer reload may have replaced the path even after a recheck.
            // Keep the bytes and the read slot so another check needs only
            // metadata for an unchanged file and can run ahead of its listing.
            scan.unread.retain(|file| file.path != read.file.path);
            match scan.start_source_check(read, result, read_source.clone(), scripts) {
                Ok(result) => {
                    read.revision = scan.revision();
                    let first_check = *read.first_check_revision.get_or_insert(read.revision);
                    // Once a later listing still includes this path, a check
                    // started after that listing can make progress even when
                    // further reloads keep overtaking it.
                    read.checked_after_newer_listing = scan
                        .listed_revision
                        .is_some_and(|listed| listed > first_check);
                    read.result = result;
                    true
                }
                Err(error) => {
                    scan.finish_read(&read.file, Err(error), update);
                    false
                }
            }
        });
    }

    fn retry_busy_reads(&mut self) {
        let retry_ready = self
            .retry_ready
            .take_if(|timer| timer.try_recv() != Err(mpsc::TryRecvError::Empty))
            .is_some();
        let Some(scan) = &mut self.current else {
            return;
        };
        if retry_ready {
            scan.unread.append(&mut scan.busy);
        } else if self.retry_ready.is_none() && !scan.busy.is_empty() {
            // One wakeup for all busy paths, without using a source read slot.
            match retry_timer(scan.render_thread.clone()) {
                Ok(timer) => self.retry_ready = Some(timer),
                Err(error) => {
                    log::warn!("could not schedule Lua source retry: {error}");
                    scan.busy.clear();
                }
            }
        }
    }

    fn start_reads(
        &mut self,
        read_source: impl Fn(&Path) -> io::Result<Option<String>> + Clone + Send + 'static,
        update: &mut DiscoveryUpdate,
    ) {
        let Some(scan) = &mut self.current else {
            return;
        };
        for _ in 0..scan.unread.len() {
            if self.reads.len() >= MAX_READS {
                break;
            }
            let Some(file) = scan.unread.pop_front() else {
                break;
            };
            // Keep one slot per path, even when a reload overtakes a read.
            if self.reads.iter().any(|read| read.file.path == file.path) {
                scan.unread.push_back(file);
                continue;
            }
            let path = file.path.clone();
            let read_source = read_source.clone();
            match spawn_io(scan.render_thread.clone(), move || {
                read_script_source(&path, read_source)
            }) {
                Ok(result) => self.reads.push(SourceRead {
                    scan_id: Some(scan.id),
                    revision: scan.revision(),
                    first_check_revision: None,
                    checked_after_newer_listing: false,
                    file,
                    result,
                }),
                Err(error) => update.sources.push(scan.source_result(file, Err(error))),
            }
        }
    }
}

impl Scan {
    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn start_source_check(
        &self,
        read: &SourceRead,
        result: SourceResult,
        read_source: impl FnOnce(&Path) -> io::Result<Option<String>> + Send + 'static,
        scripts: &[ScriptHandle],
    ) -> io::Result<mpsc::Receiver<SourceResult>> {
        let can_commit = read.checked_after_newer_listing && result.generation.is_some();
        let file = read.file.clone();
        let revision = self.revision();
        let scan_revision = self.revision.clone();
        let render_thread = self.render_thread.clone();
        let permissions = self.permissions_for(&file);
        let reuse = match &result.source {
            Ok(Some(source)) if can_commit => scripts
                .binary_search_by(|handle| handle.script.name.cmp(&file.name))
                .ok()
                .map(|index| &scripts[index])
                .filter(|handle| handle.reuses_source(&file, source, permissions))
                .map(|handle| handle.live.clone()),
            _ => None,
        };
        spawn_io(render_thread.clone(), move || {
            let mut result = if result.generation.is_some() {
                result.check(&file.path)
            } else {
                read_script_source(&file.path, read_source)
            };
            // A matching revision commits startup on this thread, next to
            // the generation check. Waiting for another render poll would
            // let reloads repeatedly overtake the check.
            if can_commit
                && result.generation.is_some()
                && scan_revision.load(Ordering::Acquire) == revision
            {
                let still_live = reuse.is_some_and(|live| live.load(Ordering::Acquire));
                let worker = match &result.source {
                    Ok(Some(source)) if !still_live => Some(spawn_script(
                        file,
                        Ok(source.clone()),
                        permissions,
                        render_thread,
                    )),
                    _ => None,
                };
                result.committed = Some(CommittedSource {
                    permissions,
                    worker,
                });
            }
            result
        })
    }

    fn needs_listing(
        &self,
        listing: &Listing,
    ) -> bool {
        listing.scan_id == self.id
            && self
                .listed_revision
                .is_none_or(|revision| listing.revision > revision)
    }

    fn accept_listing(
        &mut self,
        files: &[ScriptFile],
        revision: u64,
        reads: &mut [SourceRead],
    ) {
        self.listed_revision = Some(revision);
        let paths: BTreeSet<_> = files.iter().map(|file| &file.path).collect();
        self.unread.retain(|file| paths.contains(&file.path));
        self.busy.retain(|file| paths.contains(&file.path));
        // Keep the place of unprocessed paths so frequent listings cannot
        // put an already processed path ahead of them.
        let mut covered: BTreeSet<_> = self
            .unread
            .iter()
            .chain(&self.busy)
            .map(|file| &file.path)
            .collect();
        for read in reads {
            if read.scan_id == Some(self.id) {
                if !paths.contains(&read.file.path) {
                    read.scan_id = None;
                } else if read.revision >= revision {
                    covered.insert(&read.file.path);
                }
            }
        }
        let newly_unread: Vec<_> = files
            .iter()
            .filter(|file| !covered.contains(&file.path))
            .cloned()
            .collect();
        self.unread.extend(newly_unread);
    }

    fn finish_read(
        &mut self,
        file: &ScriptFile,
        source: io::Result<Option<String>>,
        update: &mut DiscoveryUpdate,
    ) {
        if is_busy(&source) {
            self.unread.retain(|queued| queued.path != file.path);
            self.busy.push_back(file.clone());
        } else {
            update
                .sources
                .push(self.source_result(file.clone(), source));
        }
    }

    fn source_result(
        &self,
        file: ScriptFile,
        source: io::Result<Option<String>>,
    ) -> ScriptSource {
        let permissions = self.permissions_for(&file);
        ScriptSource {
            file,
            source,
            permissions,
            render_thread: self.render_thread.clone(),
        }
    }

    fn permissions_for(
        &self,
        file: &ScriptFile,
    ) -> ScriptPermissions {
        self.permissions
            .get(&file.name)
            .copied()
            .unwrap_or_default()
    }
}

impl SourceResult {
    fn check(
        self,
        path: &Path,
    ) -> Self {
        if self.generation == source_generation(path) {
            return self;
        }
        Self {
            generation: None,
            source: Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "script changed during discovery",
            )),
            committed: None,
        }
    }
}

fn is_busy(source: &io::Result<Option<String>>) -> bool {
    source
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
}

fn read_script_source(
    path: &Path,
    read_source: impl FnOnce(&Path) -> io::Result<Option<String>>,
) -> SourceResult {
    let generation = source_generation(path);
    let source = read_source(path);
    SourceResult {
        generation,
        source,
        committed: None,
    }
    .check(path)
}

#[cfg(unix)]
fn source_generation(path: &Path) -> Option<SourceGeneration> {
    use std::os::unix::fs::MetadataExt as _;

    #[cfg(test)]
    tests::wait_for_metadata_gate(path);
    let metadata = fs::metadata(path).ok()?;
    Some(SourceGeneration {
        len: metadata.len(),
        modified: metadata.modified().ok()?,
        identity: (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
    })
}

#[cfg(windows)]
fn source_generation(path: &Path) -> Option<SourceGeneration> {
    use std::mem::MaybeUninit;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;

    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)
        .ok()?;
    let mut info = MaybeUninit::uninit();
    // The file handle remains open, and the function initializes info on
    // success.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return None;
        }
        info.assume_init()
    };
    Some(SourceGeneration {
        len: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        modified: file.metadata().ok()?.modified().ok()?,
        identity: (
            info.dwVolumeSerialNumber,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        ),
    })
}

fn retry_timer(render_thread: Arc<dyn crate::ScriptWake>) -> io::Result<mpsc::Receiver<()>> {
    let (ready, receiver) = mpsc::channel();
    runtime41::io_runtime()?.spawn(async move {
        tokio::time::sleep(BUSY_READ_RETRY).await;
        let _ = ready.send(());
        render_thread.notify();
    });
    Ok(receiver)
}

fn spawn_io<T: Send + 'static>(
    render_thread: Arc<dyn crate::ScriptWake>,
    job: impl FnOnce() -> T + Send + 'static,
) -> io::Result<mpsc::Receiver<T>> {
    let (ready, receiver) = mpsc::channel();
    runtime41::spawn_blocking(move || {
        let _ = ready.send(job());
        render_thread.notify();
    })?;
    Ok(receiver)
}

fn list_script_files(directory: &Path) -> io::Result<ListedScripts> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(ListedScripts::default());
        }
        Err(error) => return Err(error),
    };
    // Directory iteration order is unspecified. Keep only the earliest names
    // while scanning so even a large directory uses bounded listing storage.
    let mut selected = BTreeMap::new();
    let mut skipped = 0;
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("lua")
            && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
        {
            selected.insert(name.to_owned(), path);
            if selected.len() > MAX_ACTIVE_SCRIPTS {
                selected.pop_last();
                skipped += 1;
            }
        }
    }
    let files = selected
        .into_iter()
        .map(|(name, path)| ScriptFile { name, path })
        .collect();
    Ok(ListedScripts { files, skipped })
}

pub(super) fn read_source(path: &Path) -> io::Result<Option<String>> {
    use config41::CompletedTextError;

    match config41::read_completed_text_if_regular(path, MAX_SCRIPT_SOURCE_BYTES as u64) {
        Ok(source) => Ok(source),
        Err(CompletedTextError::Inspect(error)) if error.kind() != io::ErrorKind::WouldBlock => {
            log::warn!("could not inspect Lua script {}: {error}", path.display());
            Ok(None)
        }
        Err(CompletedTextError::Inspect(error) | CompletedTextError::Read(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::runtime::NoopWake;

    #[test]
    fn source_read_ignores_missing_and_nonregular_paths() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        assert_eq!(read_source(&path).unwrap(), None);

        fs::create_dir(&path).unwrap();
        assert_eq!(read_source(&path).unwrap(), None);
    }

    #[test]
    fn source_read_enforces_the_byte_limit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        let source = " ".repeat(MAX_SCRIPT_SOURCE_BYTES);
        fs::write(&path, &source).unwrap();
        assert_eq!(
            read_source_when_ready(&path).unwrap().as_deref(),
            Some(source.as_str())
        );

        fs::write(&path, format!("{source} ")).unwrap();
        assert_eq!(
            read_source_when_ready(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn source_read_rejects_invalid_utf8_as_an_error() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        fs::write(&path, [0xff]).unwrap();

        assert_eq!(
            read_source_when_ready(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn source_read_returns_busy_until_the_writer_closes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        let writer = fs::File::create(&path).unwrap();
        assert_eq!(
            read_source(&path).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        drop(writer);
        assert_eq!(read_source_when_ready(&path).unwrap().as_deref(), Some(""));
    }

    fn read_source_when_ready(path: &Path) -> io::Result<Option<String>> {
        // A parallel test can fork while a writer is open. The child retains
        // the descriptor until it execs, so a read lease can briefly be busy.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let source = read_source(path);
            if !is_busy(&source) || Instant::now() >= deadline {
                return source;
            }
            thread::park_timeout(BUSY_READ_RETRY);
        }
    }

    #[cfg(unix)]
    struct MetadataGate {
        path: PathBuf,
        started: mpsc::Sender<()>,
        blocked: parking_lot::Mutex<mpsc::Receiver<()>>,
    }

    #[cfg(unix)]
    static METADATA_GATE: OnceLock<MetadataGate> = OnceLock::new();

    #[cfg(unix)]
    pub(super) fn wait_for_metadata_gate(path: &Path) {
        if let Some(gate) = METADATA_GATE.get()
            && path == gate.path
        {
            let _ = gate.started.send(());
            let _ = gate.blocked.lock().recv();
        }
    }

    fn hold_listing(
        discovery: &mut Discovery
    ) -> (mpsc::Sender<io::Result<ListedScripts>>, ListedScripts) {
        let listing = discovery.listings.last_mut().unwrap();
        let listed = listing
            .entries
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let (complete, entries) = mpsc::channel();
        listing.entries = entries;
        (complete, listed)
    }

    fn hold_read(discovery: &mut Discovery) -> (mpsc::Sender<SourceResult>, SourceResult) {
        let [read] = &mut discovery.reads[..] else {
            panic!("expected one source read");
        };
        let source = read.result.recv_timeout(Duration::from_secs(5)).unwrap();
        let (complete, result) = mpsc::channel();
        read.result = result;
        (complete, source)
    }

    #[test]
    fn repeated_reloads_leave_a_listing_and_its_reads_room_to_finish() {
        check_repeated_reload_startup(StartupReload::Unchanged);
    }

    #[test]
    fn repeated_reloads_revalidate_a_replacement_after_the_last_check() {
        check_repeated_reload_startup(StartupReload::Replace);
    }

    #[test]
    fn a_reload_revoking_permissions_discards_an_uncollected_startup() {
        check_repeated_reload_startup(StartupReload::Revoke);
    }

    enum StartupReload {
        Unchanged,
        Replace,
        Revoke,
    }

    fn check_repeated_reload_startup(reload: StartupReload) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        let mut discovery = Discovery::default();
        let mut permissions = BTreeMap::new();
        let directory = Some(root.path().to_owned());
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (older, stale_files) = hold_listing(&mut discovery);
        fs::write(&path, "return 1").unwrap();
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (complete, files) = hold_listing(&mut discovery);

        for _ in 0..5 {
            discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
            assert!(discovery.poll(read_source).files.is_none());
        }
        complete.send(Ok(files)).unwrap();
        assert_eq!(discovery.poll(read_source).files.unwrap()[0].path, path);

        let (follow_up, files) = hold_listing(&mut discovery);
        let (complete, source) = hold_read(&mut discovery);
        let latest_permissions = ScriptPermissions {
            filesystem: true,
            ..ScriptPermissions::default()
        };
        permissions.insert("script".into(), latest_permissions);
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        complete.send(source).unwrap();
        assert!(discovery.poll(read_source).sources.is_empty());

        let (mut complete, mut result) = hold_read(&mut discovery);
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        follow_up.send(Ok(files)).unwrap();
        assert!(discovery.poll(read_source).files.is_some());
        let (newest, files) = hold_listing(&mut discovery);
        let unexpected_read = |_: &Path| panic!("unchanged source was read again");
        for _ in 0..5 {
            discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
            complete.send(result).unwrap();
            let update = discovery.poll(unexpected_read);
            assert!(update.files.is_none());
            assert!(update.sources.is_empty());
            (complete, result) = hold_read(&mut discovery);
        }
        // A check started after the newer listing reaches the startup path
        // even if another request overtakes it.
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        older.send(Ok(stale_files)).unwrap();
        newest.send(Ok(files)).unwrap();
        complete.send(result).unwrap();
        let update = discovery.poll(unexpected_read);
        assert_eq!(update.files.unwrap()[0].path, path);
        assert!(update.sources.is_empty());
        let (_later, _) = hold_listing(&mut discovery);
        let (complete, checked) = hold_read(&mut discovery);
        if matches!(reload, StartupReload::Replace) {
            let replacement = root.path().join("replacement");
            fs::write(&replacement, "return 2").unwrap();
            fs::rename(replacement, &path).unwrap();
        }
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (_latest, _) = hold_listing(&mut discovery);
        complete.send(checked).unwrap();
        let update = discovery.poll(unexpected_read);
        assert!(update.sources.is_empty());
        assert!(update.started.is_empty());

        let (complete, checked) = hold_read(&mut discovery);
        if matches!(reload, StartupReload::Replace) {
            assert!(checked.committed.is_none());
            complete.send(checked).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let update = discovery.poll(read_source);
                assert!(update.started.is_empty());
                if let [script] = &update.sources[..] {
                    assert_eq!(script.source.as_ref().unwrap().as_deref(), Some("return 2"));
                    assert_eq!(script.permissions, latest_permissions);
                    break;
                }
                assert!(Instant::now() < deadline, "Lua discovery stalled");
                thread::park_timeout(Duration::from_millis(1));
            }
        } else {
            if matches!(reload, StartupReload::Revoke) {
                permissions.clear();
            }
            // A reload with the same permissions can collect a startup
            // that committed with the source check.
            discovery.request(directory, &permissions, Arc::new(NoopWake));
            complete.send(checked).unwrap();
            let mut update = discovery.poll(unexpected_read);
            let mut expected_permissions = latest_permissions;
            if matches!(reload, StartupReload::Revoke) {
                // Collection must still respect the permissions on reload.
                assert!(update.started.is_empty());
                assert!(update.sources.is_empty());
                let (complete, checked) = hold_read(&mut discovery);
                complete.send(checked).unwrap();
                update = discovery.poll(unexpected_read);
                expected_permissions = ScriptPermissions::default();
            }
            let [script] = &update.started[..] else {
                panic!("startup stalled behind a pending listing");
            };
            assert_eq!(script.source.as_deref(), Some("return 1"));
            assert_eq!(script.permissions, expected_permissions);
        }
    }

    #[cfg(unix)]
    #[test]
    fn listings_keep_progressing_with_a_symlink_generation_check_pending() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let scripts = root.path().join("scripts");
        fs::create_dir(&scripts).unwrap();
        let target = root.path().join("target");
        fs::write(&target, "return 1").unwrap();
        let stalled = scripts.join("a-stalled.lua");
        symlink(&target, &stalled).unwrap();
        let directory = Some(scripts.clone());
        let mut discovery = Discovery::default();
        let permissions = BTreeMap::new();
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (listed, files) = hold_listing(&mut discovery);
        listed.send(Ok(files)).unwrap();
        assert!(discovery.poll(read_source).files.is_some());
        let (complete, source) = hold_read(&mut discovery);

        let (started, checking) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        assert!(
            METADATA_GATE
                .set(MetadataGate {
                    path: stalled.clone(),
                    started,
                    blocked: parking_lot::Mutex::new(blocked),
                })
                .is_ok()
        );
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (listed, files) = hold_listing(&mut discovery);
        listed.send(Ok(files)).unwrap();
        complete.send(source).unwrap();
        assert!(discovery.poll(read_source).sources.is_empty());
        checking.recv_timeout(Duration::from_secs(5)).unwrap();

        let healthy = scripts.join("b-healthy.lua");
        fs::write(&healthy, "return 2").unwrap();
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        fs::write(scripts.join("c-healthy.lua"), "return 3").unwrap();
        discovery.request(directory, &permissions, Arc::new(NoopWake));
        assert_eq!(discovery.listings.len(), MAX_LISTINGS);
        let older_files = discovery.listings[0]
            .entries
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert!(older_files.files.iter().any(|file| file.path == healthy));
        let (newest, files) = hold_listing(&mut discovery);
        newest.send(Ok(files)).unwrap();
        assert_eq!(discovery.poll(read_source).files.unwrap().len(), 3);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let update = discovery.poll(read_source);
            assert!(
                update
                    .sources
                    .iter()
                    .all(|source| source.file.path != stalled)
            );
            if let Some(script) = update
                .sources
                .iter()
                .find(|source| source.file.path == healthy)
            {
                assert_eq!(script.source.as_ref().unwrap().as_deref(), Some("return 2"));
                break;
            }
            assert!(Instant::now() < deadline, "Lua discovery stalled");
            thread::park_timeout(Duration::from_millis(1));
        }
        drop(release);
    }

    #[test]
    fn a_completed_read_is_rechecked_after_a_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        fs::write(&path, "return 1").unwrap();
        let mut discovery = Discovery::default();
        let directory = Some(root.path().to_owned());
        let permissions = BTreeMap::new();
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (complete, files) = hold_listing(&mut discovery);
        complete.send(Ok(files)).unwrap();
        assert!(discovery.poll(read_source).files.is_some());
        let (complete, source) = hold_read(&mut discovery);

        let replacement = root.path().join("replacement");
        fs::write(&replacement, "return 2").unwrap();
        fs::rename(replacement, &path).unwrap();
        discovery.request(directory, &permissions, Arc::new(NoopWake));
        complete.send(source).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while discovery.is_pending() {
            if let [update] = &discovery.poll(read_source).sources[..] {
                assert_eq!(update.source.as_ref().unwrap().as_deref(), Some("return 2"));
                return;
            }
            assert!(Instant::now() < deadline, "Lua discovery stalled");
            thread::park_timeout(Duration::from_millis(1));
        }
        panic!("Lua discovery did not publish the replacement");
    }

    #[test]
    fn a_reload_during_revalidation_cannot_publish_the_replaced_source() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        fs::write(&path, "return 1").unwrap();
        let mut discovery = Discovery::default();
        let directory = Some(root.path().to_owned());
        let permissions = BTreeMap::new();
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (listed, files) = hold_listing(&mut discovery);
        listed.send(Ok(files)).unwrap();
        assert!(discovery.poll(read_source).files.is_some());
        let (complete, source) = hold_read(&mut discovery);

        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (listed, files) = hold_listing(&mut discovery);
        listed.send(Ok(files)).unwrap();
        complete.send(source).unwrap();
        assert!(discovery.poll(read_source).sources.is_empty());
        let (mut complete, mut checked) = hold_read(&mut discovery);

        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (older, _) = hold_listing(&mut discovery);
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (held, _) = hold_listing(&mut discovery);
        for _ in 0..3 {
            discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
            complete.send(checked).unwrap();
            assert!(discovery.poll(read_source).sources.is_empty());
            (complete, checked) = hold_read(&mut discovery);
        }

        let replacement = root.path().join("replacement");
        fs::write(&replacement, "return 2").unwrap();
        fs::rename(replacement, &path).unwrap();
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        // Neither older snapshot can prove the replacement was seen.
        drop(older);
        drop(held);
        assert!(discovery.poll(read_source).sources.is_empty());
        let (listed, files) = hold_listing(&mut discovery);
        discovery.request(directory, &permissions, Arc::new(NoopWake));
        let (_later, _) = hold_listing(&mut discovery);
        listed.send(Ok(files)).unwrap();
        complete.send(checked).unwrap();
        assert!(discovery.poll(read_source).sources.is_empty());

        let deadline = Instant::now() + Duration::from_secs(5);
        while discovery.is_pending() {
            if let [script] = &discovery.poll(read_source).sources[..] {
                assert_eq!(script.source.as_ref().unwrap().as_deref(), Some("return 2"));
                return;
            }
            assert!(Instant::now() < deadline, "Lua discovery stalled");
            thread::park_timeout(Duration::from_millis(1));
        }
        panic!("Lua discovery did not publish the replacement");
    }

    #[test]
    fn a_new_listing_can_remove_a_path_while_its_recheck_is_pending() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        fs::write(&path, "return 1").unwrap();
        let mut discovery = Discovery::default();
        let directory = Some(root.path().to_owned());
        let permissions = BTreeMap::new();
        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (complete, files) = hold_listing(&mut discovery);
        complete.send(Ok(files)).unwrap();
        assert!(discovery.poll(read_source).files.is_some());
        let (complete, source) = hold_read(&mut discovery);

        discovery.request(directory.clone(), &permissions, Arc::new(NoopWake));
        let (listed, files) = hold_listing(&mut discovery);
        listed.send(Ok(files)).unwrap();
        complete.send(source).unwrap();
        assert!(discovery.poll(read_source).sources.is_empty());
        let (complete, checked) = hold_read(&mut discovery);

        fs::remove_file(path).unwrap();
        discovery.request(directory, &permissions, Arc::new(NoopWake));
        let (listed, files) = hold_listing(&mut discovery);
        listed.send(Ok(files)).unwrap();
        complete.send(checked).unwrap();
        let update = discovery.poll(read_source);
        assert!(update.files.unwrap().is_empty());
        assert!(update.sources.is_empty());
        assert!(!discovery.is_pending());
    }
}

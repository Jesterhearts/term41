use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::thread;
use std::thread::Thread;
use std::time::Duration;
use std::time::SystemTime;

use config41::ScriptPermissions;

use super::MAX_SCRIPT_SOURCE_BYTES;
use super::ScriptFile;

// Keep independent capacity for directory listings and file reads. A blocked
// filesystem call keeps its slot even after the scan that started it is gone.
const MAX_LISTINGS: usize = 2;
const MAX_READS: usize = 4;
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
    directory_to_list: Option<PathBuf>,
    listed: bool,
    unread: VecDeque<ScriptFile>,
    busy: VecDeque<ScriptFile>,
    permissions: BTreeMap<String, ScriptPermissions>,
    render_thread: Arc<OnceLock<Thread>>,
}

struct Listing {
    scan_id: u64,
    entries: mpsc::Receiver<io::Result<Vec<ScriptFile>>>,
}

struct SourceRead {
    scan_id: u64,
    file: ScriptFile,
    result: mpsc::Receiver<SourceResult>,
}

struct SourceResult {
    generation: Option<SourceGeneration>,
    source: io::Result<Option<String>>,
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
}

pub(super) struct ScriptSource {
    pub file: ScriptFile,
    pub source: io::Result<Option<String>>,
    pub permissions: ScriptPermissions,
    pub render_thread: Arc<OnceLock<Thread>>,
}

impl Discovery {
    pub fn request(
        &mut self,
        directory: Option<PathBuf>,
        permissions: &BTreeMap<String, ScriptPermissions>,
        render_thread: Arc<OnceLock<Thread>>,
    ) {
        self.next_id = self.next_id.wrapping_add(1);
        self.current = directory.map(|directory| Scan {
            id: self.next_id,
            directory_to_list: Some(directory),
            listed: false,
            unread: VecDeque::new(),
            busy: VecDeque::new(),
            permissions: permissions.clone(),
            render_thread,
        });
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
        let Some(directory) = scan.directory_to_list.take() else {
            return;
        };
        match spawn_io("lua-discovery", scan.render_thread.clone(), move || {
            list_script_files(&directory)
        }) {
            Ok(entries) => self.listings.push(Listing {
                scan_id: scan.id,
                entries,
            }),
            Err(error) => log::warn!("could not start Lua script discovery: {error}"),
        }
    }

    pub fn poll(
        &mut self,
        read_source: impl Fn(&Path) -> io::Result<Option<String>> + Clone + Send + 'static,
    ) -> DiscoveryUpdate {
        let mut update = DiscoveryUpdate::default();
        self.listings
            .retain(|listing| match listing.entries.try_recv() {
                Ok(result) => {
                    if let Some(scan) = &mut self.current
                        && scan.id == listing.scan_id
                    {
                        match result {
                            Ok(files) => {
                                scan.listed = true;
                                scan.unread = files.iter().cloned().collect();
                                update.files = Some(files);
                            }
                            Err(error) => {
                                log::warn!("could not scan Lua script directory: {error}")
                            }
                        }
                    }
                    false
                }
                Err(error) => error == mpsc::TryRecvError::Empty,
            });
        self.poll_reads(&mut update);
        self.retry_busy_reads();
        self.start_listing();
        self.start_reads(read_source, &mut update);
        if let Some(scan) = &self.current
            && scan.directory_to_list.is_none()
            && scan.unread.is_empty()
            && scan.busy.is_empty()
            && !self
                .listings
                .iter()
                .any(|listing| listing.scan_id == scan.id)
            && !self.reads.iter().any(|read| read.scan_id == scan.id)
        {
            self.current = None;
        }
        update
    }

    fn poll_reads(
        &mut self,
        update: &mut DiscoveryUpdate,
    ) {
        if self.current.as_ref().is_some_and(|scan| !scan.listed) {
            // Wait for the newest listing before using a completed read.
            return;
        }
        self.reads.retain_mut(|read| {
            let result = match read.result.try_recv() {
                Ok(result) => result,
                Err(error) => return error == mpsc::TryRecvError::Empty,
            };
            let Some(scan) = &mut self.current else {
                return false;
            };
            if read.scan_id == scan.id {
                scan.finish_read(&read.file, result.source, update);
                return false;
            }
            if result.generation.is_none() {
                return false;
            }
            let Some(index) = scan
                .unread
                .iter()
                .position(|file| file.path == read.file.path)
            else {
                return false;
            };
            scan.unread.remove(index);
            // Check only metadata on rescans. Restarting the source read here
            // could starve an unchanged file when reads are slower than
            // rescans.
            let path = read.file.path.clone();
            match spawn_io("lua-source-check", scan.render_thread.clone(), move || {
                result.check(&path)
            }) {
                Ok(result) => {
                    read.scan_id = scan.id;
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
            match spawn_io("lua-source-retry", scan.render_thread.clone(), || {
                thread::sleep(BUSY_READ_RETRY);
            }) {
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
            match spawn_io("lua-source", scan.render_thread.clone(), move || {
                let generation = source_generation(&path);
                let source = read_source(&path);
                SourceResult { generation, source }.check(&path)
            }) {
                Ok(result) => self.reads.push(SourceRead {
                    scan_id: scan.id,
                    file,
                    result,
                }),
                Err(error) => update.sources.push(scan.source_result(file, Err(error))),
            }
        }
    }
}

impl Scan {
    fn finish_read(
        &mut self,
        file: &ScriptFile,
        source: io::Result<Option<String>>,
        update: &mut DiscoveryUpdate,
    ) {
        if source
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        {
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
        let permissions = self
            .permissions
            .get(&file.name)
            .copied()
            .unwrap_or_default();
        ScriptSource {
            file,
            source,
            permissions,
            render_thread: self.render_thread.clone(),
        }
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
        }
    }
}

#[cfg(unix)]
fn source_generation(path: &Path) -> Option<SourceGeneration> {
    use std::os::unix::fs::MetadataExt as _;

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

fn spawn_io<T: Send + 'static>(
    name: &str,
    render_thread: Arc<OnceLock<Thread>>,
    job: impl FnOnce() -> T + Send + 'static,
) -> io::Result<mpsc::Receiver<T>> {
    let (ready, receiver) = mpsc::channel();
    thread::Builder::new().name(name.into()).spawn(move || {
        let _ = ready.send(job());
        if let Some(thread) = render_thread.get() {
            thread.unpark();
        }
    })?;
    Ok(receiver)
}

fn list_script_files(directory: &Path) -> io::Result<Vec<ScriptFile>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("lua")
            && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
        {
            files.push(ScriptFile {
                name: name.to_owned(),
                path,
            });
        }
    }
    files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

pub(super) fn read_source(path: &Path) -> io::Result<Option<String>> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            config41::read_completed_text(path, MAX_SCRIPT_SOURCE_BYTES as u64).map(Some)
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            log::warn!("could not inspect Lua script {}: {error}", path.display());
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_completed_read_is_rechecked_after_a_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        fs::write(&path, "return 1").unwrap();
        let (complete, result) = mpsc::channel();
        complete
            .send(SourceResult {
                generation: Some(source_generation(&path).unwrap()),
                source: read_source(&path),
            })
            .unwrap();
        let mut discovery = Discovery {
            reads: vec![SourceRead {
                scan_id: 0,
                file: ScriptFile {
                    name: "script".into(),
                    path: path.clone(),
                },
                result,
            }],
            ..Discovery::default()
        };

        let replacement = root.path().join("replacement");
        fs::write(&replacement, "return 2").unwrap();
        fs::rename(replacement, &path).unwrap();
        discovery.request(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );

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
}

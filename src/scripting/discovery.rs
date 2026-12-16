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
    source: mpsc::Receiver<io::Result<Option<String>>>,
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
        self.reads.retain(|read| match read.source.try_recv() {
            Ok(source) => {
                if let Some(scan) = &mut self.current
                    && scan.id == read.scan_id
                {
                    if source
                        .as_ref()
                        .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
                    {
                        scan.busy.push_back(read.file.clone());
                    } else {
                        update
                            .sources
                            .push(scan.source_result(read.file.clone(), source));
                    }
                }
                false
            }
            Err(error) => error == mpsc::TryRecvError::Empty,
        });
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
            // Repeated reloads must not let the same stalled path take all
            // slots. Retry it once the older read releases its slot.
            if self.reads.iter().any(|read| read.file.path == file.path) {
                scan.unread.push_back(file);
                continue;
            }
            let path = file.path.clone();
            let read_source = read_source.clone();
            match spawn_io("lua-source", scan.render_thread.clone(), move || {
                read_source(&path)
            }) {
                Ok(source) => self.reads.push(SourceRead {
                    scan_id: scan.id,
                    file,
                    source,
                }),
                Err(error) => update.sources.push(scan.source_result(file, Err(error))),
            }
        }
    }
}

impl Scan {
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

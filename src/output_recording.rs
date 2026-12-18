use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;
use tokio::sync::mpsc as chunks;
use tokio::sync::oneshot;

static RECORDING_FILENAME_FORMAT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]-[minute]-[second].[subsecond digits:3]");
const MAX_RECORDING_BYTES: usize = 128 * 1024 * 1024;
const MAX_RECORDINGS_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_RECORDINGS: usize = 64;
static NEXT_RECORDING: AtomicU64 = AtomicU64::new(0);
static PENDING_RECORDINGS: AtomicUsize = AtomicUsize::new(0);
const RECORDING_QUEUE_CHUNKS: usize = 16;
const QUOTA_LOCK_TIMEOUT: Duration = Duration::from_secs(1);
const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const PENDING_RECORDING_FILE: &str = ".preparing";
const STAGED_EVICTIONS: &str = ".evicting";
const LEGACY_EVICTIONS: &str = ".evicted";
const COMMITTED_EVICTIONS: &str = ".evicted-published";

#[derive(Clone)]
pub(crate) struct RecorderControl {
    state: Arc<Mutex<RecorderState>>,
}

#[derive(Clone)]
pub(crate) struct ClosingRecording {
    recorder: RecorderControl,
    activity: RecordingActivity,
}

impl ClosingRecording {
    pub(crate) fn drain(
        &self,
        worker: Option<&terminal41::TerminalThread>,
    ) {
        {
            let mut state = self.recorder.state.lock();
            let Some(active) = state.active.as_mut().filter(|active| {
                Arc::ptr_eq(&active.activity.0, &self.activity.0)
                    && active.sender.is_some()
                    && !active.draining
            }) else {
                return;
            };
            active.draining = true;
        }
        if let Some(worker) = worker {
            let closing = self.clone();
            worker.drain_output_prefix(CLOSE_DRAIN_TIMEOUT, move |result| {
                closing.finish(match result {
                    Ok(()) => RecordingEnd::Complete,
                    Err(end) => RecordingEnd::from(terminal41::TerminalOutputEnd::Pty(end)),
                });
            });
        } else {
            self.finish(RecordingEnd::TerminalClosed);
        }
    }

    fn finish(
        &self,
        end: RecordingEnd,
    ) {
        if let Some(active) = self.recorder.state.lock().active.as_mut()
            && Arc::ptr_eq(&active.activity.0, &self.activity.0)
        {
            close_queue(active, end);
        }
    }

    pub(crate) fn owns_result(
        &self,
        result: &RecordingResult,
    ) -> bool {
        Arc::ptr_eq(&self.activity.0, &result.pending.activity.0)
    }

    #[cfg(test)]
    pub(crate) fn is_busy(&self) -> bool {
        self.recorder
            .state
            .lock()
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(&active.activity.0, &self.activity.0))
    }

    pub(crate) fn abandon(&self) {
        if let Some(active) = self.recorder.state.lock().active.as_mut()
            && Arc::ptr_eq(&active.activity.0, &self.activity.0)
        {
            abandon_queue(active);
        }
    }
}

#[derive(Default)]
struct RecorderState {
    active: Option<RecordingQueue>,
    pending_results: Vec<RecordingActivity>,
    closed: bool,
}

struct RecordingQueue {
    sender: Option<chunks::Sender<Box<[u8]>>>,
    end: Arc<Mutex<RecordingEnd>>,
    remaining: usize,
    draining: bool,
    activity: RecordingActivity,
}

struct RecordingJob {
    receiver: chunks::Receiver<Box<[u8]>>,
    end: Arc<Mutex<RecordingEnd>>,
    finished: Box<dyn FnOnce(RecordingResult) + Send>,
    activity: RecordingActivity,
    recorder: Weak<Mutex<RecorderState>>,
}

pub(crate) struct PreparedRecording {
    activate: oneshot::Sender<RecordingJob>,
    #[cfg(test)]
    worker: tokio::task::JoinHandle<()>,
}

#[derive(Debug)]
pub(crate) enum RecordingEnd {
    Complete,
    Abandoned,
    SizeLimit,
    WriterBehind,
    DrainTimeout,
    PtyReadFailed,
    TerminalClosed,
    TerminalWorkerFailed,
    StartFailed(io::Error),
    Io(io::Error),
}

impl From<terminal41::TerminalOutputEnd> for RecordingEnd {
    fn from(end: terminal41::TerminalOutputEnd) -> Self {
        use pty_pipe41::PtyOutputEnd;
        use terminal41::TerminalOutputEnd;

        match end {
            TerminalOutputEnd::Pty(PtyOutputEnd::Eof) => Self::Complete,
            TerminalOutputEnd::Pty(PtyOutputEnd::DrainTimeout) => Self::DrainTimeout,
            TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed) => Self::PtyReadFailed,
            TerminalOutputEnd::Closed => Self::TerminalClosed,
            TerminalOutputEnd::WorkerFailed => Self::TerminalWorkerFailed,
        }
    }
}

pub(crate) struct RecordingResult {
    pub(crate) path: PathBuf,
    pub(crate) end: RecordingEnd,
    pending: PendingRecordingResult,
}

struct PendingRecordingResult {
    recorder: Weak<Mutex<RecorderState>>,
    activity: RecordingActivity,
}

impl Drop for PendingRecordingResult {
    fn drop(&mut self) {
        if let Some(recorder) = self.recorder.upgrade() {
            recorder
                .lock()
                .pending_results
                .retain(|activity| !Arc::ptr_eq(&activity.0, &self.activity.0));
        }
    }
}

#[derive(Clone)]
pub(crate) struct RecordingActivity(Arc<ActiveRecording>);

struct ActiveRecording(AtomicBool);

impl RecordingActivity {
    pub(crate) fn new() -> Self {
        PENDING_RECORDINGS.fetch_add(1, Ordering::AcqRel);
        Self(Arc::new(ActiveRecording(AtomicBool::new(true))))
    }

    fn finish(&self) {
        self.0.finish();
    }
}

impl ActiveRecording {
    fn finish(&self) {
        if self.0.swap(false, Ordering::AcqRel) {
            PENDING_RECORDINGS.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for ActiveRecording {
    fn drop(&mut self) {
        self.finish();
    }
}

pub(crate) fn recordings_in_progress() -> bool {
    PENDING_RECORDINGS.load(Ordering::Acquire) != 0
}

struct RecordingQuota {
    lock: File,
    directory: PathBuf,
}

impl Drop for RecordingQuota {
    fn drop(&mut self) {
        // A concurrent PTY spawn can briefly inherit the descriptor before
        // exec.
        let _ = self.lock.unlock();
    }
}

struct RecordingReservation {
    // Remove an unused reservation before releasing the quota lock.
    pending: tempfile::TempPath,
    quota: RecordingQuota,
}

impl PreparedRecording {
    #[cfg(test)]
    pub(crate) fn with_test_writer(
        path: PathBuf,
        writer: impl Write + Send + 'static,
    ) -> io::Result<Self> {
        Self::new(path, writer, None)
    }

    fn new(
        path: PathBuf,
        writer: impl Write + Send + 'static,
        reservation: Option<RecordingReservation>,
    ) -> io::Result<Self> {
        let (activate, ready) = oneshot::channel::<RecordingJob>();
        let preparation = RecordingActivity::new();
        let _worker = runtime41::io_runtime()?.spawn(async move {
            let Ok(job) = ready.await else {
                // A tab can close before the window receives the prepared
                // recording. The worker owns both the file and cleanup.
                let _ =
                    tokio::task::spawn_blocking(move || drop((writer, reservation, preparation)))
                        .await;
                return;
            };
            drop(preparation);
            // The session accepted this recording. Keep the quota lock
            // through eviction, on the worker so filesystem work cannot
            // block either the window or the terminal's output thread.
            let destination = path.clone();
            let activation = tokio::task::spawn_blocking(move || {
                if let Some(RecordingReservation { pending, quota }) = reservation {
                    prune_recordings(&quota.directory, &destination, pending)?;
                }
                Ok::<_, io::Error>(writer)
            })
            .await;
            let end = match activation {
                Ok(Ok(writer)) => write_recording(writer, job.receiver, job.end).await,
                Ok(Err(error)) => RecordingEnd::StartFailed(error),
                Err(error) => RecordingEnd::StartFailed(error.into()),
            };
            if let Some(recorder) = job.recorder.upgrade() {
                let mut state = recorder.lock();
                // A close request can arrive before the completion event.
                state.pending_results.push(job.activity.clone());
                state.active.take();
            }
            (job.finished)(RecordingResult {
                path,
                end,
                // Keep the event loop alive until it receives the result,
                // even when the window closed during the final flush.
                pending: PendingRecordingResult {
                    recorder: job.recorder,
                    activity: job.activity,
                },
            });
        });
        Ok(Self {
            activate,
            #[cfg(test)]
            worker: _worker,
        })
    }

    #[cfg(test)]
    fn cancel_and_wait(self) {
        drop(self.activate);
        runtime41::io_runtime()
            .unwrap()
            .block_on(self.worker)
            .unwrap();
    }
}

impl RecorderControl {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_busy(&self) -> bool {
        self.state.lock().active.is_some()
    }

    pub(crate) fn prepare(path: PathBuf) -> io::Result<PreparedRecording> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("recording path has no parent"))?;
        let mut directory = std::fs::DirBuilder::new();
        directory.recursive(true);
        let mut file = File::options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            use std::os::unix::fs::OpenOptionsExt;
            use std::os::unix::fs::PermissionsExt;
            directory.mode(0o700);
            file.mode(0o600);
            directory.create(parent)?;
            let mode = parent.symlink_metadata()?.permissions().mode();
            if mode & 0o077 != 0 || !parent.symlink_metadata()?.is_dir() {
                return Err(io::Error::other("recordings directory must be private"));
            }
        }
        #[cfg(not(unix))]
        directory.create(parent)?;
        let quota_lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(parent.join(".quota.lock"))?;
        lock_recording_quota(&quota_lock, QUOTA_LOCK_TIMEOUT)?;
        let quota = RecordingQuota {
            lock: quota_lock,
            directory: parent.to_owned(),
        };
        require_unused_recording_path(&path)?;
        // Only admitted recordings have a .rec name. If this process died
        // during preparation, the next quota lock owner can reuse this slot.
        let pending = quota.directory.join(PENDING_RECORDING_FILE);
        match std::fs::remove_file(&pending) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let pending = tempfile::TempPath::try_from_path(pending)?;
        let file = file
            .create_new(true)
            .read(true)
            .write(true)
            .open(&pending)?;
        file.lock()?;
        let reservation = RecordingReservation { pending, quota };
        PreparedRecording::new(path, BufWriter::new(file), Some(reservation))
    }

    pub(crate) fn start(
        &self,
        prepared: PreparedRecording,
        finished: impl FnOnce(RecordingResult) + Send + 'static,
    ) -> io::Result<()> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(io::Error::other("terminal output has closed"));
        }
        if state.active.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "already recording",
            ));
        }
        let (sender, receiver) = chunks::channel(RECORDING_QUEUE_CHUNKS);
        let end = Arc::new(Mutex::new(RecordingEnd::TerminalWorkerFailed));
        let activity = RecordingActivity::new();
        let job = RecordingJob {
            receiver,
            end: end.clone(),
            activity: activity.clone(),
            finished: Box::new(finished),
            recorder: Arc::downgrade(&self.state),
        };
        if prepared.activate.send(job).is_err() {
            return Err(io::Error::other(
                "recording worker stopped before activation",
            ));
        }
        state.active = Some(RecordingQueue {
            sender: Some(sender),
            end,
            remaining: MAX_RECORDING_BYTES,
            draining: false,
            activity,
        });
        Ok(())
    }

    /// Close the queue. The worker writes the accepted prefix and flushes it.
    #[cfg(test)]
    pub(crate) fn stop(&self) {
        if let Some(active) = self.state.lock().active.as_mut() {
            close_queue(active, RecordingEnd::Complete);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_capturing(&self) -> bool {
        self.state
            .lock()
            .active
            .as_ref()
            .is_some_and(|active| active.sender.is_some())
    }

    /// A drain still accepts buffered output, but cannot be canceled.
    pub(crate) fn can_keep_recording(&self) -> bool {
        self.state
            .lock()
            .active
            .as_ref()
            .is_some_and(|active| active.sender.is_some() && !active.draining)
    }

    pub(crate) fn begin_finish(&self) -> Option<ClosingRecording> {
        let state = self.state.lock();
        let active = state.active.as_ref()?;
        Some(ClosingRecording {
            recorder: self.clone(),
            activity: active.activity.clone(),
        })
    }

    /// Snapshot active recordings and recordings with a pending completion
    /// event.
    pub(crate) fn recordings_to_close(&self) -> Vec<ClosingRecording> {
        let state = self.state.lock();
        state
            .pending_results
            .iter()
            .chain(state.active.as_ref().map(|active| &active.activity))
            .map(|activity| ClosingRecording {
                recorder: self.clone(),
                activity: activity.clone(),
            })
            .collect()
    }

    pub(crate) fn owns_result(
        &self,
        result: &RecordingResult,
    ) -> bool {
        result.pending.recorder.ptr_eq(&Arc::downgrade(&self.state))
    }

    pub(crate) fn finish_session(
        &self,
        end: RecordingEnd,
    ) {
        let mut state = self.state.lock();
        state.closed = true;
        if let Some(active) = state.active.as_mut() {
            close_queue(active, end);
        }
    }

    pub(crate) fn write_chunk(
        &self,
        bytes: &[u8],
    ) {
        let mut state = self.state.lock();
        let Some(active) = state.active.as_mut() else {
            return;
        };
        for chunk in bytes.chunks(pty_pipe41::MAX_READ_CHUNK) {
            let Some(sender) = &active.sender else {
                break;
            };
            let len = chunk.len().min(active.remaining);
            if sender.try_send(chunk[..len].into()).is_err() {
                close_queue(active, RecordingEnd::WriterBehind);
                break;
            }
            active.remaining -= len;
            if active.remaining == 0 {
                close_queue(active, RecordingEnd::SizeLimit);
                break;
            }
        }
    }
}

fn abandon_queue(active: &mut RecordingQueue) {
    *active.end.lock() = RecordingEnd::Abandoned;
    active.sender.take();
    active.activity.finish();
}

fn close_queue(
    queue: &mut RecordingQueue,
    end: RecordingEnd,
) {
    if let Some(sender) = queue.sender.take() {
        *queue.end.lock() = end;
        drop(sender);
    }
}

async fn write_recording(
    mut writer: impl Write + Send + 'static,
    mut receiver: chunks::Receiver<Box<[u8]>>,
    end: Arc<Mutex<RecordingEnd>>,
) -> RecordingEnd {
    while let Some(first) = receiver.recv().await {
        let state = end.clone();
        // Drain ready chunks in the same blocking call. A quiet session
        // releases the blocking worker until its next chunk arrives.
        let result = tokio::task::spawn_blocking(move || {
            let mut chunk = first;
            loop {
                if matches!(*state.lock(), RecordingEnd::Abandoned) {
                    break;
                }
                writer.write_all(&chunk)?;
                let Ok(next) = receiver.try_recv() else { break };
                chunk = next;
            }
            Ok::<_, io::Error>((writer, receiver))
        })
        .await;
        (writer, receiver) = match result {
            Ok(Ok(pair)) => pair,
            Ok(Err(error)) => return RecordingEnd::Io(error),
            Err(error) => return RecordingEnd::Io(error.into()),
        };
        if matches!(*end.lock(), RecordingEnd::Abandoned) {
            break;
        }
    }
    // Abandoning drops queued chunks and releases the shutdown wait. The
    // worker can still flush bytes it already accepted if storage responds.
    let flushed = tokio::task::spawn_blocking(move || writer.flush())
        .await
        .unwrap_or_else(|error| Err(error.into()));
    let end = std::mem::replace(&mut *end.lock(), RecordingEnd::Complete);
    match (end, flushed) {
        (RecordingEnd::Abandoned, _) => RecordingEnd::Abandoned,
        (end, Ok(())) => end,
        (_, Err(error)) => RecordingEnd::Io(error),
    }
}

fn lock_recording_quota(
    lock: &File,
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error),
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "recording quota is busy; try again",
                    ));
                }
                thread::sleep(remaining.min(Duration::from_millis(20)));
            }
        }
    }
}

fn require_unused_recording_path(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn prune_recordings(
    directory: &Path,
    destination: &Path,
    pending: tempfile::TempPath,
) -> io::Result<()> {
    let staging = directory.join(STAGED_EVICTIONS);
    let committed = directory.join(COMMITTED_EVICTIONS);
    restore_recordings(&staging, directory)?;
    // Older versions moved files here before publishing. There is no reliable
    // way to tell whether the replacement was published, so keep these files.
    restore_recordings(&directory.join(LEGACY_EVICTIONS), directory)?;
    require_unused_recording_path(destination)?;
    let cleanup = remove_evicted_recordings(&committed);
    let publish = || {
        pending
            .persist_noclobber(destination)
            .map_err(|error| error.error)
    };

    let mut total = MAX_RECORDING_BYTES as u64;
    let mut count = 1;
    if let Err(error) = &cleanup {
        warn!(
            "could not clean up evicted recordings {}: {error}",
            committed.display()
        );
        for entry in committed.read_dir()? {
            total = total.saturating_add(entry?.metadata()?.len());
            count += 1;
        }
    }
    let mut reserved = total;
    let mut completed = Vec::new();
    for entry in directory.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        if path == destination {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        if path.extension().is_none_or(|ext| ext != "rec") || !entry.file_type()?.is_file() {
            continue;
        }
        count += 1;
        match completed_recording(&path) {
            Ok(Some((modified, size))) => {
                total = total.saturating_add(size);
                completed.push((modified, path, size));
                continue;
            }
            Ok(None) => {}
            Err(error) => warn!("could not inspect recording {}: {error}", path.display()),
        }
        let bytes = entry
            .metadata()
            .map_or(0, |metadata| metadata.len())
            .max(MAX_RECORDING_BYTES as u64);
        total = total.saturating_add(bytes);
        reserved = reserved.saturating_add(bytes);
    }
    if total <= MAX_RECORDINGS_BYTES && count <= MAX_RECORDINGS {
        return publish();
    }
    if let Err(error) = cleanup {
        return Err(io::Error::other(format!(
            "could not clean up evicted recordings in {}: {error}",
            committed.display(),
        )));
    }
    if reserved > MAX_RECORDINGS_BYTES || count - completed.len() > MAX_RECORDINGS {
        return Err(io::Error::other(
            "active recordings exhaust the recording quota",
        ));
    }
    completed.sort_unstable();
    std::fs::create_dir(&staging)?;
    let reservation = stage_evictions(completed, total, count, &staging).and_then(|()| publish());
    if let Err(error) = reservation {
        restore_recordings(&staging, directory).map_err(|restore| {
            io::Error::other(format!(
                "{error}; restoring {}: {restore}",
                staging.display()
            ))
        })?;
        return Err(error);
    }

    // Only mark the staged files safe to delete once the replacement exists.
    // If interrupted before the rename, the next start restores the old files
    // and counts both them and the published recording towards the quota.
    if let Err(error) =
        std::fs::rename(&staging, &committed).and_then(|()| remove_evicted_recordings(&committed))
    {
        warn!(
            "could not commit or clean up evictions in {}: {error}",
            directory.display()
        );
    }
    Ok(())
}

fn stage_evictions(
    completed: Vec<(std::time::SystemTime, PathBuf, u64)>,
    mut total: u64,
    mut count: usize,
    staging: &Path,
) -> io::Result<()> {
    for (_, path, size) in completed {
        if total <= MAX_RECORDINGS_BYTES && count <= MAX_RECORDINGS {
            return Ok(());
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        // Windows can rename a read-only file but cannot remove it.
        if cfg!(windows)
            && path
                .metadata()
                .is_ok_and(|metadata| metadata.permissions().readonly())
        {
            continue;
        }
        match std::fs::rename(&path, staging.join(name)) {
            Ok(()) => {
                total -= size;
                count -= 1;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                total -= size;
                count -= 1;
            }
            Err(error) => warn!(
                "could not stage recording {} for removal: {error}",
                path.display()
            ),
        }
    }
    if total > MAX_RECORDINGS_BYTES || count > MAX_RECORDINGS {
        return Err(io::Error::other(
            "could not free enough space for a new recording",
        ));
    }
    Ok(())
}

fn remove_evicted_recordings(directory: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn restore_recordings(
    staging: &Path,
    directory: &Path,
) -> io::Result<()> {
    let entries = match staging.read_dir() {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let original = directory.join(entry.file_name());
        let mut saved = tempfile::TempPath::try_from_path(entry.path())?;
        // If recovery fails, leave the original in staging for the next try.
        saved.disable_cleanup(true);
        let mut destination = original.clone();
        loop {
            match saved.persist_noclobber(&destination) {
                Ok(()) => break,
                Err(error)
                    if error.error.kind() == io::ErrorKind::AlreadyExists
                        || destination.symlink_metadata().is_ok() =>
                {
                    saved = error.path;
                    let id = NEXT_RECORDING.fetch_add(1, Ordering::Relaxed);
                    let pid = std::process::id();
                    destination = original.with_file_name(format!("recovered-{pid}-{id}.rec"));
                }
                Err(error) => return Err(error.error),
            }
        }
    }
    std::fs::remove_dir(staging)
}

fn completed_recording(path: &Path) -> io::Result<Option<(std::time::SystemTime, u64)>> {
    let file = File::open(path)?;
    // A shared lock also conflicts with the recorder's exclusive lock, and
    // works for completed recordings whose write permission has been removed.
    match file.try_lock_shared() {
        Ok(()) => {
            let metadata = file.metadata()?;
            Ok(Some((
                metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                metadata.len(),
            )))
        }
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

pub(crate) fn next_recording_path() -> Option<PathBuf> {
    let ts = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let stamp = ts
        .format(RECORDING_FILENAME_FORMAT)
        .expect("static recording timestamp format must be valid");
    let id = NEXT_RECORDING.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    Some(
        dirs::cache_dir()?
            .join("term41")
            .join("recordings")
            .join(format!("{stamp}-{pid}-{id}.rec")),
    )
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use pty_pipe41::LaunchCommand;
    #[cfg(unix)]
    use pty_pipe41::PtyLaunchOptions;
    #[cfg(unix)]
    use pty_pipe41::test_support::TEST_GEOMETRY;

    use super::*;

    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    #[test]
    fn preparing_a_recording_times_out_while_the_quota_has_another_owner() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let prepared = RecorderControl::prepare(directory.join("held.rec")).unwrap();
        let destination = directory.join("blocked.rec");
        let Err(error) = RecorderControl::prepare(destination.clone()) else {
            panic!("preparation acquired a held lock");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(!destination.exists());
        prepared.cancel_and_wait();
    }

    #[cfg(windows)]
    #[test]
    fn incomplete_eviction_restores_a_completed_recording() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let destination = directory.join("new.rec");
        let prepared = RecorderControl::prepare(destination.clone()).unwrap();
        let old = directory.join("old.rec");
        std::fs::write(&old, b"keep").unwrap();
        let protected = directory.join("protected.rec");
        let file = File::create_new(&protected).unwrap();
        file.set_len(MAX_RECORDINGS_BYTES).unwrap();
        let original_permissions = file.metadata().unwrap().permissions();
        let mut read_only = original_permissions.clone();
        read_only.set_readonly(true);
        file.set_permissions(read_only).unwrap();
        drop(file);

        let recorder = RecorderControl::new();
        let (finished, result) = mpsc::channel();
        recorder
            .start(prepared, move |result| finished.send(result).unwrap())
            .unwrap();
        assert!(matches!(
            result.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::StartFailed(_)
        ));
        assert!(!destination.exists());
        assert_eq!(std::fs::read(old).unwrap(), b"keep");
        assert_eq!(protected.metadata().unwrap().len(), MAX_RECORDINGS_BYTES);
        std::fs::set_permissions(protected, original_permissions).unwrap();
    }

    #[test]
    fn a_recording_start_recovers_evictions_interrupted_before_commit() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let prepared = RecorderControl::prepare(directory.join("new.rec")).unwrap();
        let staging = directory.join(STAGED_EVICTIONS);
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("old.rec"), b"saved").unwrap();
        std::fs::write(staging.join("conflict.rec"), b"original").unwrap();
        std::fs::write(directory.join("conflict.rec"), b"replacement").unwrap();
        std::fs::write(
            directory.join("published.rec"),
            b"published before the crash",
        )
        .unwrap();

        let recorder = RecorderControl::new();
        let (finished, result) = mpsc::channel();
        recorder
            .start(prepared, move |result| finished.send(result).unwrap())
            .unwrap();
        recorder.stop();
        assert!(matches!(
            result.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
        assert_eq!(std::fs::read(directory.join("old.rec")).unwrap(), b"saved");
        assert_eq!(
            std::fs::read(directory.join("conflict.rec")).unwrap(),
            b"replacement"
        );
        assert_eq!(
            std::fs::read(directory.join("published.rec")).unwrap(),
            b"published before the crash"
        );
        assert!(!staging.exists());
        let recovered = directory
            .read_dir()
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("recovered-")
            })
            .unwrap();
        assert_eq!(std::fs::read(recovered.path()).unwrap(), b"original");
    }

    #[test]
    fn activation_recovers_legacy_evictions_and_cleans_up_published_evictions() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let prepared = RecorderControl::prepare(directory.join("new.rec")).unwrap();
        let legacy = directory.join(LEGACY_EVICTIONS);
        let committed = directory.join(COMMITTED_EVICTIONS);
        std::fs::create_dir(&legacy).unwrap();
        std::fs::create_dir(&committed).unwrap();
        std::fs::write(legacy.join("legacy.rec"), b"possibly still needed").unwrap();
        std::fs::write(committed.join("evicted.rec"), b"safe to remove").unwrap();
        std::fs::write(directory.join("published.rec"), b"published").unwrap();

        let recorder = RecorderControl::new();
        let (finished, result) = mpsc::channel();
        recorder
            .start(prepared, move |result| finished.send(result).unwrap())
            .unwrap();
        recorder.stop();
        assert!(matches!(
            result.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
        assert_eq!(
            std::fs::read(directory.join("legacy.rec")).unwrap(),
            b"possibly still needed"
        );
        assert_eq!(
            std::fs::read(directory.join("published.rec")).unwrap(),
            b"published"
        );
        assert!(!legacy.exists());
        assert!(!committed.exists());
        assert!(!directory.join("evicted.rec").exists());
    }

    fn recording_with_writer(
        writer: impl Write + Send + 'static
    ) -> (RecorderControl, mpsc::Receiver<RecordingResult>) {
        let recorder = RecorderControl::new();
        let (finished, completed) = mpsc::channel();
        recorder
            .start(
                PreparedRecording::new(PathBuf::new(), writer, None).unwrap(),
                move |result| finished.send(result).unwrap(),
            )
            .unwrap();
        (recorder, completed)
    }

    #[cfg(unix)]
    #[test]
    fn manual_close_records_the_tail_already_buffered_in_the_pty() {
        let terminal_worker = terminal41::TerminalThread::new();
        let (_pty, _input, mut output) = pty_pipe41::Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf tail; read line".into(),
                ])),
                ..PtyLaunchOptions::default()
            },
            terminal_worker.wake.clone(),
            |_, _| {},
        )
        .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while output.buffered_output_len() < 4 {
            assert!(Instant::now() < deadline, "PTY did not buffer the tail");
            thread::sleep(Duration::from_millis(1));
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tail.rec");
        let (recorder, completed) = recording_with_writer(File::create_new(&path).unwrap());
        let closing = recorder.begin_finish().unwrap();
        closing.drain(Some(&terminal_worker));
        let mut terminal = terminal41::test_support::TestTerm::new_80x24().inner;
        let (publisher, _) = terminal41::terminal_snapshot_buffer(&mut terminal);
        let record_output = recorder.clone();
        terminal_worker
            .spawn_with_shutdown(
                "recording-test".into(),
                Arc::new(Mutex::new(terminal)),
                output,
                publisher,
                Box::new(|| {}),
                Box::new(move |bytes| record_output.write_chunk(bytes)),
                Box::new(|_| {}),
                Box::new(move |end| recorder.finish_session(end.into())),
            )
            .unwrap();
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"tail");
    }

    struct BlockedWriter {
        started: mpsc::SyncSender<()>,
        release: mpsc::Receiver<()>,
        bytes: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for BlockedWriter {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> io::Result<usize> {
            if self.bytes.lock().is_empty() {
                self.started.send(()).unwrap();
                self.release.recv_timeout(TIMEOUT).unwrap();
            }
            self.bytes.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn slow_writer_never_blocks_output_or_stop() {
        for full in [false, true] {
            let (started, writing) = mpsc::sync_channel(0);
            let (release, wait) = mpsc::channel();
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let (recorder, completed) = recording_with_writer(BlockedWriter {
                started,
                release: wait,
                bytes: bytes.clone(),
            });
            recorder.write_chunk(b"first");
            writing.recv_timeout(TIMEOUT).unwrap();
            if full {
                for _ in 0..=RECORDING_QUEUE_CHUNKS {
                    recorder.write_chunk(b"+");
                }
            } else {
                recorder.write_chunk(b"last");
            }
            recorder.stop();
            assert!(completed.try_recv().is_err());
            release.send(()).unwrap();
            let end = completed.recv_timeout(TIMEOUT).unwrap().end;
            if full {
                assert!(matches!(end, RecordingEnd::WriterBehind));
                assert_eq!(
                    *bytes.lock(),
                    format!("first{}", "+".repeat(RECORDING_QUEUE_CHUNKS)).as_bytes()
                );
            } else {
                assert!(matches!(end, RecordingEnd::Complete));
                assert_eq!(*bytes.lock(), b"firstlast");
            }
        }
    }

    #[test]
    fn flush_failure_can_be_acknowledged_in_a_small_window() {
        use winit::keyboard::Key;
        use winit::keyboard::NamedKey;

        struct FailingFlush(String);
        impl Write for FailingFlush {
            fn write(
                &mut self,
                bytes: &[u8],
            ) -> io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other(self.0.clone()))
            }
        }
        let error = "test flush failure ".repeat(100);
        let (recorder, completed) = recording_with_writer(FailingFlush(error.clone()));
        recorder.write_chunk(b"recorded");
        let closing = recorder.begin_finish().unwrap();
        closing.finish(RecordingEnd::Complete);
        let (mut host, _) = crate::window_host::headless_host();
        let (send, render_events) = mpsc::channel();
        host.render.event_tx = send;
        host.modals.recording_popup =
            Some(crate::window_host::RecordingPopupState::FinishingWindow {
                tabs: Vec::new(),
                recordings: vec![closing],
                confirmed_failures: 0,
            });
        let result = completed.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(
            &result.end, RecordingEnd::Io(actual) if actual.to_string() == error
        ));
        host.metrics.window_size = (176, 48);
        let geometry = renderer41::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (176.0, 48.0),
            tab_bar_h: 0.0,
        };
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            let finishing = renderer41::RecordingPopup::new(vec!["Finishing recordings".into()]);
            finishing.acknowledge_if_readable(geometry, 0.0, Instant::now());
            state.recording_popup = Some(finishing);
        }
        crate::window_host::settle_close_recording(&mut host, &result);
        let enter = Key::Named(NamedKey::Enter);
        assert!(crate::window_host::input::handle_recording_popup_key(
            &mut host, &enter,
        ));
        assert!(render_events.try_recv().is_err());
        {
            let state = host.render.input_state.lock();
            let view = state.recording_popup.as_ref().unwrap();
            view.acknowledge_if_readable(geometry, 0.0, Instant::now());
        }
        assert!(crate::window_host::input::handle_recording_popup_key(
            &mut host,
            &Key::Named(NamedKey::Escape),
        ));
        assert!(render_events.try_recv().is_err());
        assert!(crate::window_host::input::handle_recording_popup_key(
            &mut host, &enter,
        ));
        assert!(matches!(
            render_events.try_recv(),
            Ok(crate::renderer::RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs.is_empty()
        ));
    }

    #[test]
    fn abandoning_during_a_blocked_flush_reports_a_partial_recording() {
        struct GatedFlush(mpsc::Sender<()>, mpsc::Receiver<()>);
        impl Write for GatedFlush {
            fn write(
                &mut self,
                bytes: &[u8],
            ) -> io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.0.send(()).unwrap();
                self.1.recv_timeout(TIMEOUT).unwrap();
                Ok(())
            }
        }
        let (flushing, started) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (recorder, completed) = recording_with_writer(GatedFlush(flushing, blocked));
        let (newcomer, newcomer_completed) = recording_with_writer(Vec::<u8>::new());
        recorder.write_chunk(b"prefix");
        let closing = recorder.begin_finish().unwrap();
        closing.finish(RecordingEnd::Complete);
        started.recv_timeout(TIMEOUT).unwrap();
        assert!(closing.is_busy());
        closing.abandon();
        assert!(newcomer.is_busy());
        assert!(
            !recorder
                .state
                .lock()
                .active
                .as_ref()
                .unwrap()
                .activity
                .0
                .0
                .load(Ordering::Acquire)
        );
        release.send(()).unwrap();
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Abandoned
        ));
        assert!(!closing.is_busy());
        newcomer.write_chunk(b"still recording");
        newcomer.stop();
        assert!(matches!(
            newcomer_completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
    }

    #[test]
    fn abandoning_flushes_accepted_bytes_without_writing_queued_chunks() {
        let writer = tempfile::NamedTempFile::new().unwrap();
        let mut buffered = BufWriter::new(writer.reopen().unwrap());
        buffered.write_all(b"accepted").unwrap();
        let (send, queued) = chunks::channel(1);
        send.try_send(b"queued".to_vec().into_boxed_slice())
            .unwrap();
        drop(send);
        assert!(matches!(
            runtime41::io_runtime().unwrap().block_on(write_recording(
                buffered,
                queued,
                Arc::new(Mutex::new(RecordingEnd::Abandoned))
            )),
            RecordingEnd::Abandoned
        ));
        assert_eq!(std::fs::read(writer.path()).unwrap(), b"accepted");
    }

    #[test]
    fn size_limit_is_reported_separately_from_manual_stop() {
        let (recorder, completed) = recording_with_writer(io::sink());
        recorder.state.lock().active.as_mut().unwrap().remaining = 3;
        recorder.write_chunk(b"limited");
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::SizeLimit
        ));
    }

    #[cfg(unix)]
    #[test]
    fn closing_a_terminal_saves_buffered_output_and_reports_partial_output() {
        let expected = vec![b'x'; pty_pipe41::MAX_READ_CHUNK + 8];
        use terminal41::test_support::TestTerm;

        let worker = terminal41::TerminalThread::new();
        let (_pty, _writer, reader) = pty_pipe41::Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("head -c {} /dev/zero | tr '\\000' x", expected.len()).into(),
                ])),
                ..PtyLaunchOptions::default()
            },
            worker.wake.clone(),
            |_, _| {},
        )
        .unwrap();
        let deadline = std::time::Instant::now() + TIMEOUT;
        while !reader.output_ended() {
            assert!(
                std::time::Instant::now() < deadline,
                "PTY output did not reach the buffer"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (writing, wait_for_write) = mpsc::sync_channel(0);
        let (allow_write, writer_gate) = mpsc::channel();
        let (recorder, completed) = recording_with_writer(BlockedWriter {
            started: writing,
            release: writer_gate,
            bytes: bytes.clone(),
        });
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = terminal41::terminal_snapshot_buffer(&mut terminal);
        let (captured, wait) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(Some(resume));
        let tee = recorder.clone();
        worker
            .spawn_with_shutdown(
                "recording-close-test".into(),
                Arc::new(Mutex::new(terminal)),
                reader,
                publisher,
                Box::new(|| {}),
                Box::new(move |chunk| {
                    tee.write_chunk(chunk);
                    if let Some(resume) = resume.lock().take() {
                        captured.send(()).unwrap();
                        resume.recv_timeout(TIMEOUT).unwrap();
                    }
                }),
                Box::new(|_| {}),
                Box::new(move |end| recorder.finish_session(end.into())),
            )
            .unwrap();
        wait.recv_timeout(TIMEOUT).unwrap();
        wait_for_write.recv_timeout(TIMEOUT).unwrap();
        drop(worker);
        release.send(()).unwrap();
        allow_write.send(()).unwrap();
        let result = completed.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(result.end, RecordingEnd::TerminalClosed));
        assert_eq!(*bytes.lock(), expected);
        assert!(
            crate::window_host::recording_result_message(&result).contains("Partial recording")
        );
    }

    #[cfg(unix)]
    #[test]
    fn interactive_child_drains_all_recorded_output_before_finishing() {
        use std::os::unix::fs::PermissionsExt;

        use terminal41::test_support::TestTerm;

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let path = directory.join("shell.rec");
        let recorder = RecorderControl::new();
        let (finished, completed) = mpsc::channel();
        recorder
            .start(
                RecorderControl::prepare(path.clone()).unwrap(),
                move |result| {
                    finished.send(result).unwrap();
                },
            )
            .unwrap();
        let worker = terminal41::TerminalThread::new();
        // Start an interactive shell without reading the test machine's login
        // profiles.
        let shell = directory.join("test-shell");
        std::fs::write(&shell, b"#!/bin/sh\nexec /bin/sh\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
        let env = [
            ("SHELL".into(), shell.into_os_string()),
            ("HOME".into(), directory.clone().into_os_string()),
            ("TERM".into(), "dumb".into()),
        ];
        let (exited, status) = mpsc::channel();
        let (_pty, mut writer, reader) = pty_pipe41::Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                environment: Some(&env),
                cwd: Some(directory.clone()),
                ..PtyLaunchOptions::default()
            },
            worker.wake.clone(),
            move |_, status| exited.send(status.unwrap()).unwrap(),
        )
        .unwrap();
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = terminal41::terminal_snapshot_buffer(&mut terminal);
        let tee = recorder.clone();
        worker.spawn_with_drain(
            "recording-drain-test".into(),
            Arc::new(Mutex::new(terminal)),
            reader,
            publisher,
            Box::new(|| {}),
            Box::new(move |bytes| tee.write_chunk(bytes)),
            Box::new(|_| {}),
            Box::new(move |timed_out| {
                recorder.finish_session(if timed_out {
                    RecordingEnd::DrainTimeout
                } else {
                    RecordingEnd::Complete
                })
            }),
        );
        writer.write(
            b"printf '\\n%s\\n' 'recording-start'; i=0; while [ \"$i\" -lt 4 ]; do /usr/bin/yes line | /usr/bin/head -c 45000; i=$((i+1)); done; printf '%s\\n' 'recording-end'; exit\n",
        ).unwrap();
        assert!(status.recv_timeout(TIMEOUT).unwrap().success());
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
        let recorded = std::fs::read(path).unwrap();
        let expected = format!(
            "\r\nrecording-start\r\n{}recording-end\r\n",
            "line\r\n".repeat(36_000)
        );
        let start = recorded
            .windows(b"\r\nrecording-start\r\n".len())
            .position(|bytes| bytes == b"\r\nrecording-start\r\n")
            .expect("recorded start marker");
        assert!(recorded[start..].starts_with(expected.as_bytes()));
    }

    #[test]
    fn starting_a_recording_prunes_completed_files_and_preserves_active_files() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let active = directory.join("active.rec");
        let recorder = RecorderControl::new();
        let (finished, completed) = mpsc::channel();
        let first_finished = finished.clone();
        recorder
            .start(
                RecorderControl::prepare(active.clone()).unwrap(),
                move |result| first_finished.send(result).unwrap(),
            )
            .unwrap();

        let old = directory.join("old.rec");
        let recent = directory.join("recent.rec");
        let file = File::create_new(&old).unwrap();
        file.set_len(MAX_RECORDINGS_BYTES - MAX_RECORDING_BYTES as u64 * 2)
            .unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .unwrap();
        drop(file);
        std::fs::write(&recent, b"keep").unwrap();

        let next = RecorderControl::new();
        next.start(
            RecorderControl::prepare(directory.join("next.rec")).unwrap(),
            move |result| finished.send(result).unwrap(),
        )
        .unwrap();
        next.stop();
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
        let remaining = (old.exists(), recent.exists(), active.exists());
        recorder.stop();
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
        let canceled = directory.join("canceled.rec");
        let prepared = RecorderControl::prepare(canceled.clone()).unwrap();
        assert!(!canceled.exists());
        assert!(directory.join(PENDING_RECORDING_FILE).exists());
        prepared.cancel_and_wait();
        assert!(!directory.join(PENDING_RECORDING_FILE).exists());
        assert_eq!(remaining, (false, true, true));
    }

    #[test]
    fn canceling_preparation_at_quota_preserves_completed_recordings() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let canceled = directory.join("canceled.rec");
        RecorderControl::prepare(canceled.clone())
            .unwrap()
            .cancel_and_wait();
        let completed: Vec<_> = (0..MAX_RECORDINGS)
            .map(|index| directory.join(format!("{index}.rec")))
            .collect();
        for path in &completed {
            std::fs::write(path, b"complete").unwrap();
        }
        let prepared = RecorderControl::prepare(canceled.clone()).unwrap();
        assert!(completed.iter().all(|path| path.exists()));
        prepared.cancel_and_wait();
        assert!(!canceled.exists());
        assert!(completed.iter().all(|path| path.exists()));

        let recorder = RecorderControl::new();
        let prepared = RecorderControl::prepare(canceled.clone()).unwrap();
        recorder.finish_session(RecordingEnd::Complete);
        assert!(
            recorder
                .start(prepared, |_| panic!("closed session started recording"))
                .is_err()
        );
        // Acquiring the next reservation also waits for the canceled
        // worker to remove the unused reservation.
        RecorderControl::prepare(canceled.clone())
            .unwrap()
            .cancel_and_wait();
        assert!(!canceled.exists());
        assert!(completed.iter().all(|path| path.exists()));
    }

    #[test]
    fn an_interrupted_preparation_does_not_evict_an_extra_recording() {
        const CHILD_DESTINATION: &str = "TERM41_TEST_RECORDING_RESERVATION";
        const INTERRUPTED: i32 = 42;
        if let Some(destination) = std::env::var_os(CHILD_DESTINATION) {
            let _prepared = RecorderControl::prepare(destination.into()).unwrap();
            std::process::exit(INTERRUPTED);
        }

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let destination = directory.join("new.rec");
        RecorderControl::prepare(destination.clone())
            .unwrap()
            .cancel_and_wait();
        let completed: Vec<_> = (0..MAX_RECORDINGS)
            .map(|index| directory.join(format!("{index}.rec")))
            .collect();
        for (index, path) in completed.iter().enumerate() {
            let mut file = File::create_new(path).unwrap();
            // A deliberately empty completed recording must count too.
            if index != 1 {
                file.write_all(b"complete").unwrap();
            }
            file.set_times(std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(index as u64 + 1),
            ))
            .unwrap();
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "output_recording::tests::an_interrupted_preparation_does_not_evict_an_extra_recording",
            ])
            .env(CHILD_DESTINATION, directory.join("interrupted.rec"))
            .output()
            .unwrap()
            .status;
        assert_eq!(status.code(), Some(INTERRUPTED));

        let recorder = RecorderControl::new();
        let (finished, result) = mpsc::channel();
        recorder
            .start(
                RecorderControl::prepare(destination.clone()).unwrap(),
                move |result| finished.send(result).unwrap(),
            )
            .unwrap();
        recorder.write_chunk(b"new");
        recorder.stop();
        assert!(matches!(
            result.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
        assert!(!directory.join(PENDING_RECORDING_FILE).exists());
        assert!(!completed[0].exists());
        assert!(completed[1..].iter().all(|path| path.exists()));
        assert_eq!(std::fs::read(destination).unwrap(), b"new");
    }

    #[test]
    fn a_destination_created_after_preparation_does_not_lose_completed_recordings() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let destination = directory.join("new.rec");
        let prepared = RecorderControl::prepare(destination.clone()).unwrap();
        let completed: Vec<_> = (1..MAX_RECORDINGS)
            .map(|index| directory.join(format!("{index}.rec")))
            .collect();
        for path in &completed {
            std::fs::write(path, b"keep").unwrap();
        }
        std::fs::write(&destination, b"other").unwrap();

        let recorder = RecorderControl::new();
        let (finished, result) = mpsc::channel();
        recorder
            .start(prepared, move |result| finished.send(result).unwrap())
            .unwrap();
        assert!(matches!(
            result.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::StartFailed(error) if error.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(std::fs::read(destination).unwrap(), b"other");
        assert!(completed.iter().all(|path| path.exists()));
    }

    #[test]
    fn activation_failure_at_quota_releases_the_reservation() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let path = directory.join("new.rec");
        RecorderControl::prepare(path.clone())
            .unwrap()
            .cancel_and_wait();
        let completed = directory.join("completed.rec");
        std::fs::write(&completed, b"keep").unwrap();
        let _active: Vec<_> = (0..MAX_RECORDINGS_BYTES / MAX_RECORDING_BYTES as u64)
            .map(|index| {
                let file = File::create_new(directory.join(format!("active-{index}.rec"))).unwrap();
                file.lock().unwrap();
                file
            })
            .collect();

        let recorder = RecorderControl::new();
        let (finished, result) = mpsc::channel();
        recorder
            .start(
                RecorderControl::prepare(path.clone()).unwrap(),
                move |result| {
                    finished.send(result).unwrap();
                },
            )
            .unwrap();
        let result = result.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(result.end, RecordingEnd::StartFailed(_)));
        assert!(
            crate::window_host::recording_result_message(&result)
                .starts_with("Could not start output recording")
        );
        assert!(!recorder.is_busy());
        assert!(!path.exists());
        assert_eq!(std::fs::read(completed).unwrap(), b"keep");

        let quota = File::options()
            .read(true)
            .write(true)
            .open(directory.join(".quota.lock"))
            .unwrap();
        quota.try_lock().unwrap();
    }

    #[test]
    fn read_only_recordings_use_their_actual_size() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("recordings");
        let active = RecorderControl::prepare(directory.join("active.rec")).unwrap();
        let mut read_only = Vec::new();
        for index in 0..8 {
            let path = directory.join(format!("{index}.rec"));
            std::fs::write(&path, b"old").unwrap();
            let mut permissions = path.metadata().unwrap().permissions();
            read_only.push((path.clone(), permissions.clone()));
            permissions.set_readonly(true);
            std::fs::set_permissions(&path, permissions).unwrap();
            assert_eq!(completed_recording(&path).unwrap().unwrap().1, 3);
        }
        assert!(
            completed_recording(&directory.join(PENDING_RECORDING_FILE))
                .unwrap()
                .is_none()
        );
        active.cancel_and_wait();
        for (path, permissions) in read_only {
            std::fs::set_permissions(path, permissions).unwrap();
        }
    }
}

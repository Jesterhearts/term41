mod quota;
mod retention;

use std::io;
use std::io::BufWriter;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc;
use std::time::Duration;

use parking_lot::Mutex;
use pty_pipe41::PtyOutputEnd;
use terminal41::TerminalOutputEnd;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;
use tokio::sync::mpsc as chunks;
use tokio::sync::oneshot;

use self::quota::RecordingReservation;
use self::quota::reserve_recording;
use self::retention::Publication;

static RECORDING_FILENAME_FORMAT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]-[minute]-[second].[subsecond digits:3]");
const MAX_RECORDING_BYTES: usize = 128 * 1024 * 1024;
static NEXT_RECORDING: AtomicU64 = AtomicU64::new(0);
static PENDING_RECORDINGS: AtomicUsize = AtomicUsize::new(0);
const RECORDING_QUEUE_CHUNKS: usize = 16;
const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct RecorderControl {
    shared: Arc<RecorderShared>,
}

#[derive(Default)]
struct RecorderShared {
    capturing: AtomicBool,
    state: Mutex<RecorderState>,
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
            let mut state = self.recorder.shared.state.lock();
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
                    Err(end) => RecordingEnd::TerminalOutput(TerminalOutputEnd::Pty(end)),
                });
            });
        } else {
            self.finish(RecordingEnd::TerminalOutput(TerminalOutputEnd::Closed));
        }
    }

    fn finish(
        &self,
        end: RecordingEnd,
    ) {
        if let Some(active) = self.recorder.shared.state.lock().active.as_mut()
            && Arc::ptr_eq(&active.activity.0, &self.activity.0)
        {
            close_queue(active, end, &self.recorder.shared.capturing);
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
            .shared
            .state
            .lock()
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(&active.activity.0, &self.activity.0))
    }

    pub(crate) fn abandon(&self) {
        if let Some(active) = self.recorder.shared.state.lock().active.as_mut()
            && Arc::ptr_eq(&active.activity.0, &self.activity.0)
        {
            abandon_queue(active, &self.recorder.shared.capturing);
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
    recorder: Weak<RecorderShared>,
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
    AbandonedBeforePublication,
    SizeLimit,
    WriterBehind,
    TerminalOutput(TerminalOutputEnd),
    StartFailed(io::Error),
    Io(io::Error),
}

impl RecordingEnd {
    pub(crate) fn is_complete(&self) -> bool {
        matches!(
            self,
            Self::Complete | Self::TerminalOutput(TerminalOutputEnd::Pty(PtyOutputEnd::Eof))
        )
    }
}

pub(crate) struct RecordingResult {
    pub(crate) path: PathBuf,
    pub(crate) end: RecordingEnd,
    pending: PendingRecordingResult,
}

impl RecordingResult {
    pub(crate) fn summary_message(&self) -> String {
        let path = self.path.display();
        match &self.end {
            RecordingEnd::Complete
            | RecordingEnd::TerminalOutput(TerminalOutputEnd::Pty(PtyOutputEnd::Eof)) => {
                format!("Recorded to {path}.")
            }
            RecordingEnd::Abandoned => format!("Recording abandoned. Partial recording: {path}."),
            RecordingEnd::AbandonedBeforePublication => "Recording abandoned before saving.".into(),
            RecordingEnd::SizeLimit => {
                format!("Recording reached its size limit. Saved to {path}.")
            }
            RecordingEnd::WriterBehind => {
                format!("Storage could not keep up. Partial recording: {path}.")
            }
            RecordingEnd::TerminalOutput(TerminalOutputEnd::Pty(PtyOutputEnd::DrainTimeout)) => {
                format!("PTY output did not close in time. Partial recording: {path}.")
            }
            RecordingEnd::TerminalOutput(TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed)) => {
                format!("PTY output read failed. Partial recording: {path}.")
            }
            RecordingEnd::TerminalOutput(TerminalOutputEnd::Closed) => {
                format!("Terminal was closed. Partial recording: {path}.")
            }
            RecordingEnd::TerminalOutput(TerminalOutputEnd::WorkerFailed) => {
                format!("Terminal worker stopped unexpectedly. Partial recording: {path}.")
            }
            RecordingEnd::StartFailed(error) => {
                format!("Could not start output recording: {error}")
            }
            RecordingEnd::Io(error) => {
                format!("Recording I/O failed: {error}. Partial recording: {path}.")
            }
        }
    }
}

struct PendingRecordingResult {
    recorder: Weak<RecorderShared>,
    activity: RecordingActivity,
}

impl Drop for PendingRecordingResult {
    fn drop(&mut self) {
        if let Some(recorder) = self.recorder.upgrade() {
            recorder
                .state
                .lock()
                .pending_results
                .retain(|activity| !Arc::ptr_eq(&activity.0, &self.activity.0));
        }
    }
}

#[derive(Clone)]
struct RecordingActivity(Arc<ActiveRecording>);

struct ActiveRecording(AtomicBool);

impl RecordingActivity {
    fn new() -> Self {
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

pub(crate) fn spawn_prepare(
    path: PathBuf,
    proxy: crate::app_events::WindowProxy,
    id: view41::ViewId,
) -> io::Result<()> {
    let preparation = RecordingActivity::new();
    runtime41::spawn_blocking(move || {
        let prepared = RecorderControl::prepare(path);
        proxy.send_tab_event(id, crate::window_host::TabMessage::RecordingReady(prepared));
        drop(preparation);
    })?;
    Ok(())
}

pub(crate) fn recordings_in_progress() -> bool {
    PENDING_RECORDINGS.load(Ordering::Acquire) != 0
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
            let end = job.end.clone();
            let activation = tokio::task::spawn_blocking(move || {
                if let Some(reservation) = reservation
                    && matches!(
                        reservation.publish(&destination, &end)?,
                        Publication::Abandoned
                    )
                {
                    return Ok(None);
                }
                Ok::<_, io::Error>(Some(writer))
            })
            .await;
            let end = match activation {
                Ok(Ok(Some(writer))) => write_recording(writer, job.receiver, job.end).await,
                Ok(Ok(None)) => RecordingEnd::AbandonedBeforePublication,
                Ok(Err(error)) => RecordingEnd::StartFailed(error),
                Err(error) => RecordingEnd::StartFailed(error.into()),
            };
            if let Some(recorder) = job.recorder.upgrade() {
                let mut state = recorder.state.lock();
                // A close request can arrive before the completion event.
                state.pending_results.push(job.activity.clone());
                state.active.take();
                recorder.capturing.store(false, Ordering::Release);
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
            shared: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_busy(&self) -> bool {
        self.shared.state.lock().active.is_some()
    }

    pub(crate) fn prepare(path: PathBuf) -> io::Result<PreparedRecording> {
        let (file, reservation) = reserve_recording(&path)?;
        PreparedRecording::new(path, BufWriter::new(file), Some(reservation))
    }

    pub(crate) fn start(
        &self,
        prepared: PreparedRecording,
        finished: impl FnOnce(RecordingResult) + Send + 'static,
    ) -> io::Result<()> {
        let mut state = self.shared.state.lock();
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
        let end = Arc::new(Mutex::new(RecordingEnd::TerminalOutput(
            TerminalOutputEnd::WorkerFailed,
        )));
        let activity = RecordingActivity::new();
        let job = RecordingJob {
            receiver,
            end: end.clone(),
            activity: activity.clone(),
            finished: Box::new(finished),
            recorder: Arc::downgrade(&self.shared),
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
        self.shared.capturing.store(true, Ordering::Release);
        Ok(())
    }

    /// Close the queue. The worker writes the accepted prefix and flushes it.
    #[cfg(test)]
    pub(crate) fn stop(&self) {
        if let Some(active) = self.shared.state.lock().active.as_mut() {
            close_queue(active, RecordingEnd::Complete, &self.shared.capturing);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_capturing(&self) -> bool {
        self.shared
            .state
            .lock()
            .active
            .as_ref()
            .is_some_and(|active| active.sender.is_some())
    }

    /// A drain still accepts buffered output, but cannot be canceled.
    pub(crate) fn can_keep_recording(&self) -> bool {
        self.shared
            .state
            .lock()
            .active
            .as_ref()
            .is_some_and(|active| active.sender.is_some() && !active.draining)
    }

    pub(crate) fn begin_finish(&self) -> Option<ClosingRecording> {
        let state = self.shared.state.lock();
        let active = state.active.as_ref()?;
        Some(ClosingRecording {
            recorder: self.clone(),
            activity: active.activity.clone(),
        })
    }

    /// Snapshot active recordings and recordings with a pending completion
    /// event.
    pub(crate) fn recordings_to_close(&self) -> Vec<ClosingRecording> {
        let state = self.shared.state.lock();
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
        result
            .pending
            .recorder
            .ptr_eq(&Arc::downgrade(&self.shared))
    }

    pub(crate) fn finish_session(
        &self,
        end: TerminalOutputEnd,
    ) {
        let mut state = self.shared.state.lock();
        state.closed = true;
        if let Some(active) = state.active.as_mut() {
            close_queue(
                active,
                RecordingEnd::TerminalOutput(end),
                &self.shared.capturing,
            );
        }
    }

    pub(crate) fn write_chunk(
        &self,
        bytes: &[u8],
    ) {
        if !self.shared.capturing.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.shared.state.lock();
        let Some(active) = state.active.as_mut() else {
            return;
        };
        for chunk in bytes.chunks(pty_pipe41::MAX_READ_CHUNK) {
            let Some(sender) = &active.sender else {
                break;
            };
            let len = chunk.len().min(active.remaining);
            if sender.try_send(chunk[..len].into()).is_err() {
                close_queue(active, RecordingEnd::WriterBehind, &self.shared.capturing);
                break;
            }
            active.remaining -= len;
            if active.remaining == 0 {
                close_queue(active, RecordingEnd::SizeLimit, &self.shared.capturing);
                break;
            }
        }
    }
}

fn abandon_queue(
    active: &mut RecordingQueue,
    capturing: &AtomicBool,
) {
    capturing.store(false, Ordering::Release);
    *active.end.lock() = RecordingEnd::Abandoned;
    active.sender.take();
    active.activity.finish();
}

fn close_queue(
    queue: &mut RecordingQueue,
    end: RecordingEnd,
    capturing: &AtomicBool,
) {
    capturing.store(false, Ordering::Release);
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

pub(crate) fn next_recording_path() -> Option<PathBuf> {
    let directory = config41::recordings_dir_path()?;
    let ts = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let stamp = ts
        .format(RECORDING_FILENAME_FORMAT)
        .expect("static recording timestamp format must be valid");
    let id = NEXT_RECORDING.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    Some(directory.join(format!("{stamp}-{pid}-{id}.rec")))
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests {
    use std::fs::File;
    #[cfg(unix)]
    use std::thread;
    use std::time::Instant;

    #[cfg(unix)]
    use pty_pipe41::LaunchCommand;
    #[cfg(unix)]
    use pty_pipe41::PtyLaunchOptions;
    #[cfg(unix)]
    use pty_pipe41::test_support::TEST_GEOMETRY;

    use super::quota::PENDING_RECORDING_FILE;
    use super::retention::COMMITTED_EVICTIONS;
    use super::retention::LEGACY_EVICTIONS;
    use super::retention::MAX_RECORDINGS;
    use super::retention::MAX_RECORDINGS_BYTES;
    use super::retention::STAGED_EVICTIONS;
    use super::test_support::blocked_flush;
    use super::test_support::failing_flush;
    use super::*;

    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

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

    #[cfg(unix)]
    #[test]
    fn activation_rejects_linked_eviction_directories_without_touching_targets() {
        use std::os::unix::fs::symlink;

        for name in [STAGED_EVICTIONS, LEGACY_EVICTIONS, COMMITTED_EVICTIONS] {
            let temp = tempfile::tempdir().unwrap();
            let directory = temp.path().join("recordings");
            let destination = directory.join("new.rec");
            let prepared = RecorderControl::prepare(destination.clone()).unwrap();
            let target = temp.path().join("unrelated");
            std::fs::create_dir(&target).unwrap();
            std::fs::write(target.join("outside.rec"), b"external").unwrap();
            let staging = directory.join(name);
            symlink(&target, &staging).unwrap();

            let recorder = RecorderControl::new();
            let (finished, result) = mpsc::channel();
            recorder
                .start(prepared, move |result| finished.send(result).unwrap())
                .unwrap();
            assert!(matches!(
                result.recv_timeout(TIMEOUT).unwrap().end,
                RecordingEnd::StartFailed(error) if error.kind() == io::ErrorKind::InvalidData
            ));
            assert_eq!(std::fs::read_link(staging).unwrap(), target);
            assert_eq!(
                std::fs::read(target.join("outside.rec")).unwrap(),
                b"external"
            );
            assert!(!directory.join("outside.rec").exists());
            assert!(!destination.exists());
        }
    }

    #[test]
    fn explicit_profiles_keep_separate_recording_quotas() {
        use std::path::Path;
        use std::process::Command;

        const CHILD: &str = "TERM41_TEST_PROFILE_RECORDING";
        const PROFILE: &str = "TERM41_PROFILE_DIR";
        if std::env::var_os(CHILD).is_some() {
            let path = next_recording_path();
            let Some(profile) = config41::profile_dir() else {
                let legacy = dirs::cache_dir().map(|dir| dir.join("term41/recordings"));
                assert_eq!(path.as_deref().and_then(Path::parent), legacy.as_deref());
                return;
            };
            let path = path.unwrap();
            assert_eq!(path.parent().unwrap(), profile.join("data/recordings"));
            let recorder = RecorderControl::new();
            let (finished, result) = mpsc::channel();
            recorder
                .start(
                    RecorderControl::prepare(path.clone()).unwrap(),
                    move |result| finished.send(result).unwrap(),
                )
                .unwrap();
            recorder.write_chunk(b"recorded");
            recorder.stop();
            assert!(matches!(
                result.recv_timeout(TIMEOUT).unwrap().end,
                RecordingEnd::Complete
            ));
            assert_eq!(std::fs::read(path).unwrap(), b"recorded");
            return;
        }

        let run = |profile: Option<&Path>| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "output_recording::tests::explicit_profiles_keep_separate_recording_quotas",
                ])
                .env(CHILD, "1");
            if let Some(profile) = profile {
                command.env(PROFILE, profile);
            } else {
                command.env_remove(PROFILE);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        run(Some(&first));
        let full = first.join("data/recordings");
        for index in 1..MAX_RECORDINGS {
            std::fs::write(full.join(format!("{index}.rec")), b"keep").unwrap();
        }
        let count = || full.read_dir().unwrap().count();
        assert_eq!(count(), MAX_RECORDINGS + 1); // Includes the quota lock.
        let second = temp.path().join("second");
        run(Some(&second));
        assert_eq!(count(), MAX_RECORDINGS + 1);
        for index in 1..MAX_RECORDINGS {
            assert_eq!(
                std::fs::read(full.join(format!("{index}.rec"))).unwrap(),
                b"keep"
            );
        }
        run(None);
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
        let (input_mirror_publisher, _) = terminal41::input_mirror_channel(&terminal);
        let record_output = recorder.clone();
        terminal_worker
            .spawn(terminal41::TerminalTaskSpec {
                name: "recording-test".into(),
                terminal: Arc::new(Mutex::new(terminal)),
                pty_reader: output,
                pty_resize: None,
                snapshot_publisher: publisher,
                input_mirror_publisher,
                snapshot_ready: Box::new(|| {}),
                tee_read: Box::new(move |bytes| record_output.write_chunk(bytes)),
                deliver_effects: Box::new(|_| {}),
                output_drained: Box::new(move |end| recorder.finish_session(end)),
            })
            .unwrap();
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::Complete
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"tail");
    }

    #[derive(Clone, Default)]
    struct CapturedBytes(Arc<Mutex<Vec<u8>>>);

    impl CapturedBytes {
        fn snapshot(&self) -> Vec<u8> {
            self.0.lock().clone()
        }
    }

    impl Write for CapturedBytes {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct BlockedWriter {
        started: Option<mpsc::Sender<()>>,
        release: mpsc::Receiver<()>,
        bytes: CapturedBytes,
    }

    struct WriteGate {
        started: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
        bytes: CapturedBytes,
    }

    fn blocked_writer() -> (BlockedWriter, WriteGate) {
        let (started, writing) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let bytes = CapturedBytes::default();
        let writer = BlockedWriter {
            started: Some(started),
            release: wait,
            bytes: bytes.clone(),
        };
        (
            writer,
            WriteGate {
                started: writing,
                release,
                bytes,
            },
        )
    }

    impl Write for BlockedWriter {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> io::Result<usize> {
            if let Some(started) = self.started.take() {
                started.send(()).unwrap();
                self.release.recv_timeout(TIMEOUT).unwrap();
            }
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn slow_writer_never_blocks_output_or_stop() {
        for full in [false, true] {
            let (writer, gate) = blocked_writer();
            let (recorder, completed) = recording_with_writer(writer);
            recorder.write_chunk(b"first");
            gate.started.recv_timeout(TIMEOUT).unwrap();
            if full {
                for _ in 0..=RECORDING_QUEUE_CHUNKS {
                    recorder.write_chunk(b"+");
                }
            } else {
                recorder.write_chunk(b"last");
            }
            recorder.stop();
            assert!(completed.try_recv().is_err());
            gate.release.send(()).unwrap();
            let end = completed.recv_timeout(TIMEOUT).unwrap().end;
            if full {
                assert!(matches!(end, RecordingEnd::WriterBehind));
                assert_eq!(
                    gate.bytes.snapshot(),
                    format!("first{}", "+".repeat(RECORDING_QUEUE_CHUNKS)).as_bytes()
                );
            } else {
                assert!(matches!(end, RecordingEnd::Complete));
                assert_eq!(gate.bytes.snapshot(), b"firstlast");
            }
        }
    }

    #[test]
    fn flush_failure_can_be_acknowledged_in_a_small_window() {
        use winit::keyboard::Key;
        use winit::keyboard::NamedKey;

        let error = "test flush failure ".repeat(100);
        let (recorder, completed) = recording_with_writer(failing_flush(error.clone()));
        recorder.write_chunk(b"recorded");
        let closing = recorder.begin_finish().unwrap();
        closing.finish(RecordingEnd::Complete);
        let (mut host, events) = crate::window_host::headless_host();
        crate::window_host::set_test_finishing_recordings(&mut host, Vec::new(), vec![closing]);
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
        host.set_test_cell_metrics(8, 16, 0);
        {
            let mut state = host.render.input_state.lock();
            let finishing = renderer41::RecordingPopup::new(vec!["Finishing recordings".into()]);
            finishing.acknowledge_if_readable(geometry, 0.0, Instant::now());
            state.modals.recording = Some(crate::window_host::RecordingPopupSlot::Close(finishing));
        }
        crate::window_host::settle_close_recording(&mut host, &result, &result.summary_message());
        let enter = Key::Named(NamedKey::Enter);
        assert!(crate::window_host::handle_recording_popup_key(
            &mut host, &enter,
        ));
        assert!(!host.session.should_exit);
        {
            let state = host.render.input_state.lock();
            let view = state.modals.recording.as_ref().unwrap().view();
            view.acknowledge_if_readable(geometry, 0.0, Instant::now());
        }
        assert!(crate::window_host::handle_recording_popup_key(
            &mut host,
            &Key::Named(NamedKey::Escape),
        ));
        assert!(!host.session.should_exit);
        assert!(crate::window_host::handle_recording_popup_key(
            &mut host, &enter,
        ));
        assert!(host.session.should_exit);
        assert!(events.try_iter().any(|event| matches!(
            event,
            crate::app_events::AppEvent::WindowLifecycle(
                _,
                crate::app_events::WindowLifecycleEvent::CloseWindow(Ok(()))
            )
        )));
    }

    #[test]
    fn abandoning_during_a_blocked_flush_reports_a_partial_recording() {
        let (writer, gate) = blocked_flush();
        let (recorder, completed) = recording_with_writer(writer);
        let (newcomer, newcomer_completed) = recording_with_writer(Vec::<u8>::new());
        recorder.write_chunk(b"prefix");
        let closing = recorder.begin_finish().unwrap();
        closing.finish(RecordingEnd::Complete);
        gate.started.recv_timeout(TIMEOUT).unwrap();
        assert!(closing.is_busy());
        closing.abandon();
        assert!(newcomer.is_busy());
        assert!(
            !recorder
                .shared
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
        gate.release.send(Ok(())).unwrap();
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
        let bytes = CapturedBytes::default();
        let (recorder, completed) = recording_with_writer(bytes.clone());
        recorder
            .shared
            .state
            .lock()
            .active
            .as_mut()
            .unwrap()
            .remaining = 3;
        recorder.write_chunk(b"limited");
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::SizeLimit
        ));
        assert_eq!(bytes.snapshot(), b"lim");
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
        let (writer, gate) = blocked_writer();
        let (recorder, completed) = recording_with_writer(writer);
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = terminal41::terminal_snapshot_buffer(&mut terminal);
        let (input_mirror_publisher, _) = terminal41::input_mirror_channel(&terminal);
        let (captured, wait) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(Some(resume));
        let tee = recorder.clone();
        worker
            .spawn(terminal41::TerminalTaskSpec {
                name: "recording-close-test".into(),
                terminal: Arc::new(Mutex::new(terminal)),
                pty_reader: reader,
                pty_resize: None,
                snapshot_publisher: publisher,
                input_mirror_publisher,
                snapshot_ready: Box::new(|| {}),
                tee_read: Box::new(move |chunk| {
                    tee.write_chunk(chunk);
                    if let Some(resume) = resume.lock().take() {
                        captured.send(()).unwrap();
                        resume.recv_timeout(TIMEOUT).unwrap();
                    }
                }),
                deliver_effects: Box::new(|_| {}),
                output_drained: Box::new(move |end| recorder.finish_session(end)),
            })
            .unwrap();
        wait.recv_timeout(TIMEOUT).unwrap();
        gate.started.recv_timeout(TIMEOUT).unwrap();
        drop(worker);
        release.send(()).unwrap();
        gate.release.send(()).unwrap();
        let result = completed.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(
            result.end,
            RecordingEnd::TerminalOutput(TerminalOutputEnd::Closed)
        ));
        assert_eq!(gate.bytes.snapshot(), expected);
        assert!(result.summary_message().contains("Partial recording"));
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
        let (input_mirror_publisher, _) = terminal41::input_mirror_channel(&terminal);
        let tee = recorder.clone();
        worker
            .spawn(terminal41::TerminalTaskSpec {
                name: "recording-drain-test".into(),
                terminal: Arc::new(Mutex::new(terminal)),
                pty_reader: reader,
                pty_resize: None,
                snapshot_publisher: publisher,
                input_mirror_publisher,
                snapshot_ready: Box::new(|| {}),
                tee_read: Box::new(move |bytes| tee.write_chunk(bytes)),
                deliver_effects: Box::new(|_| {}),
                output_drained: Box::new(move |end| recorder.finish_session(end)),
            })
            .unwrap();
        writer.write(
            b"printf '\\n%s\\n' 'recording-start'; i=0; while [ \"$i\" -lt 4 ]; do /usr/bin/yes line | /usr/bin/head -c 45000; i=$((i+1)); done; printf '%s\\n' 'recording-end'; exit\n",
        ).unwrap();
        assert!(status.recv_timeout(TIMEOUT).unwrap().success());
        assert!(matches!(
            completed.recv_timeout(TIMEOUT).unwrap().end,
            RecordingEnd::TerminalOutput(TerminalOutputEnd::Pty(PtyOutputEnd::Eof))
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
        recorder.finish_session(TerminalOutputEnd::Pty(PtyOutputEnd::Eof));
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
            result
                .summary_message()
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
}

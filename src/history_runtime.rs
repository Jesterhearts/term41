use std::cell::Ref;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use config41::CommandEditorConfig;
use history41::HistoryError;
use history41::HistoryRetention;
use history41::HistoryStore;
use history41::StoreCommandRequest;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::app_events::AppEvent;
use crate::app_events::WindowEventSender;

const HISTORY_WRITE_QUEUE_SIZE: usize = 1024;
const GLOBAL_HISTORY_RETENTION_MULTIPLIER: usize = 20;
const HISTORY_OPEN_MAX_WAIT: Duration = Duration::from_secs(4);
const HISTORY_WRITE_RETRY_WINDOW: Duration = Duration::from_secs(4);
const HISTORY_WRITE_RETRY_DELAY: Duration = Duration::from_millis(50);
const HISTORY_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const HISTORY_INTERRUPT_GRACE: Duration = Duration::from_millis(100);
const HISTORY_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(test)]
const HISTORY_TEST_TIMEOUT: Duration = Duration::from_secs(30);

struct HistoryQueue {
    state: Mutex<QueueState>,
    wake: Condvar,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<HistoryJob>,
    normal_queued: usize,
    watching: bool,
    closed: bool,
}

impl HistoryQueue {
    fn new() -> Self {
        Self {
            state: Mutex::default(),
            wake: Condvar::new(),
        }
    }

    fn push(
        &self,
        job: HistoryJob,
    ) -> bool {
        let mut state = self.state.lock();
        if state.closed
            || (job.counts_toward_limit && state.normal_queued >= HISTORY_WRITE_QUEUE_SIZE)
        {
            return false;
        }
        if job.counts_toward_limit {
            state.normal_queued += 1;
        }
        state.jobs.push_back(job);
        self.wake.notify_one();
        true
    }

    fn pop_pending(&self) -> Option<HistoryJob> {
        let mut state = self.state.lock();
        let job = state.jobs.pop_front()?;
        if job.counts_toward_limit {
            state.normal_queued -= 1;
        }
        Some(job)
    }

    fn set_watching(
        &self,
        watching: bool,
    ) {
        let mut state = self.state.lock();
        if state.watching != watching {
            state.watching = watching;
            self.wake.notify_one();
        }
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        self.wake.notify_all();
    }

    #[cfg(test)]
    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }
}

pub(crate) struct HistoryWriter {
    queue: Arc<HistoryQueue>,
    worker: Option<HistoryWorker>,
    dropped_writes: AtomicU64,
    shutdown_deadline: Arc<OnceLock<Instant>>,
    events: WindowEventSender,
}

struct HistoryWorker {
    handle: JoinHandle<()>,
    finished: mpsc::Receiver<()>,
}

fn spawn_history_worker(job: impl FnOnce() + Send + 'static) -> std::io::Result<HistoryWorker> {
    let (done, finished) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("history-writer".into())
        .spawn(move || {
            let _done = done;
            job();
        })?;
    Ok(HistoryWorker { handle, finished })
}

type HistoryOperation = Box<dyn FnOnce(Result<&HistoryStore, &HistoryError>) + Send>;

struct HistoryJob {
    open_deadline: Instant,
    operation: HistoryOperation,
    counts_toward_limit: bool,
    requires_existing_database: bool,
}

impl HistoryJob {
    fn new(
        operation: HistoryOperation,
        counts_toward_limit: bool,
    ) -> Self {
        Self {
            open_deadline: Instant::now() + HISTORY_OPEN_MAX_WAIT,
            operation,
            counts_toward_limit,
            requires_existing_database: false,
        }
    }
}

impl HistoryWriter {
    #[cfg(test)]
    pub(crate) fn enqueue(
        &self,
        request: StoreCommandRequest,
    ) {
        assert!(self.enqueue_for_directory(request, None, |_| {}));
    }

    #[cfg(test)]
    pub(crate) fn drain_and_join_for_test(mut self) {
        self.queue.close();
        let worker = self.worker.take().unwrap();
        assert_eq!(
            worker.finished.recv_timeout(HISTORY_TEST_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "history worker did not finish draining"
        );
        worker.handle.join().unwrap();
    }

    pub(crate) fn enqueue_for_directory(
        &self,
        request: StoreCommandRequest,
        key: Option<history41::DirectoryKey>,
        failed: impl FnOnce(String) + Send + 'static,
    ) -> bool {
        let shutdown_deadline = self.shutdown_deadline.clone();
        let events = self.events.clone();
        let queued = self.submit(move |store| {
            let result = match store {
                Ok(store) => write_history_with_retry(store, request, key, &shutdown_deadline),
                Err(error) => Err(error.to_string()),
            };
            match result {
                Ok(true) => events.send(AppEvent::HistoryChanged),
                Ok(false) => {}
                Err(error) => {
                    warn!("persistent command history write failed: {error}");
                    failed(error);
                }
            }
        });
        if !queued {
            self.record_drop();
        }
        queued
    }

    pub(crate) fn submit(
        &self,
        job: impl FnOnce(Result<&HistoryStore, &HistoryError>) + Send + 'static,
    ) -> bool {
        self.queue.push(HistoryJob::new(Box::new(job), true))
    }

    fn enqueue_retention_trim(
        &self,
        max_entries_per_cwd: usize,
    ) -> bool {
        let events = self.events.clone();
        let shutdown_deadline = self.shutdown_deadline.clone();
        let retention = configured_retention(max_entries_per_cwd);
        let mut job = HistoryJob::new(
            Box::new(move |store| {
                let result = match store {
                    Ok(store) => retry_history_write(&shutdown_deadline, || {
                        history41::trim_to_retention(store, retention)
                    }),
                    Err(error) => Err(error.to_string()),
                };
                match result {
                    Ok(0) => {}
                    Ok(_) => events.send(AppEvent::HistoryChanged),
                    Err(error) => {
                        warn!("Could not apply the persistent command history limit: {error}")
                    }
                }
            }),
            false,
        );
        // Retention changes alone should not create a database.
        job.requires_existing_database = true;
        self.queue.push(job)
    }

    fn set_watching(
        &self,
        watching: bool,
    ) {
        self.queue.set_watching(watching);
    }

    #[cfg(test)]
    pub(crate) fn cleanup_cancellation(&self) -> impl FnMut() -> bool + Send + 'static {
        let shutdown_deadline = self.shutdown_deadline.clone();
        move || {
            shutdown_deadline
                .get()
                .is_some_and(|deadline| Instant::now() >= *deadline)
        }
    }

    fn record_drop(&self) {
        let dropped = self
            .dropped_writes
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if dropped == 1 || dropped.is_multiple_of(100) {
            warn!("persistent command history queue rejected {dropped} write request(s)");
        }
    }
}

fn write_history_with_retry(
    store: &HistoryStore,
    request: StoreCommandRequest,
    key: Option<history41::DirectoryKey>,
    shutdown_deadline: &OnceLock<Instant>,
) -> Result<bool, String> {
    let key = key.unwrap_or_else(|| history41::DirectoryKey::resolve(&request.cwd));
    retry_history_write(shutdown_deadline, || {
        history41::try_store_command_if_allowed(store, &request, &key)
    })
}

fn retry_history_write<T>(
    shutdown_deadline: &OnceLock<Instant>,
    mut operation: impl FnMut() -> Result<T, HistoryError>,
) -> Result<T, String> {
    let deadline = Instant::now() + HISTORY_WRITE_RETRY_WINDOW;
    // Keep the head job in place so a later delete cannot run before a retry.
    loop {
        if shutdown_deadline
            .get()
            .is_some_and(|deadline| Instant::now() >= *deadline)
        {
            return Err("history shutdown deadline elapsed".into());
        }
        match operation() {
            Err(error) if error.is_busy() => {
                let retry_deadline = shutdown_deadline
                    .get()
                    .map_or(deadline, |at| deadline.min(*at));
                let wait = retry_deadline.saturating_duration_since(Instant::now());
                thread::sleep(wait.min(HISTORY_WRITE_RETRY_DELAY));
                if Instant::now() >= deadline {
                    return Err(error.to_string());
                }
            }
            result => return result.map_err(|error| error.to_string()),
        }
    }
}

impl Drop for HistoryWriter {
    fn drop(&mut self) {
        let deadline = *self
            .shutdown_deadline
            .get_or_init(|| Instant::now() + HISTORY_SHUTDOWN_GRACE);
        self.queue.close();
        if let Some(worker) = self.worker.take() {
            let wait =
                (deadline + HISTORY_INTERRUPT_GRACE).saturating_duration_since(Instant::now());
            if worker.finished.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout) {
                // A filesystem or SQLite call can be stuck below the VM
                // progress hook. SQLite recovers any uncommitted transaction.
                warn!("Command history is still busy after the shutdown deadline");
            } else if let Err(error) = worker.handle.join() {
                debug!("persistent command history writer join failed: {error:?}");
            }
        }
    }
}

#[cfg(test)]
#[test]
fn shutdown_interrupts_compaction_after_committing_the_history_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.sqlite3");
    let writer =
        spawn_history_writer(path.clone(), WindowEventSender::discarded_for_test()).unwrap();
    writer.enqueue(store_request(
        "before".into(),
        dir.path().into(),
        &CommandEditorConfig::default(),
    ));
    let (started, running) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let mut cancel = writer.cleanup_cancellation();
    let mut announce = Some(started);
    assert!(writer.submit(move |store| {
        let outcome = history41::clear_all_with_cleanup_cancel(store.unwrap(), move || {
            if let Some(started) = announce.take() {
                started.send(()).unwrap();
                resumed.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
            }
            cancel()
        })
        .unwrap();
        finished.send(outcome).unwrap();
    }));
    running.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
    writer.shutdown_deadline.set(Instant::now()).unwrap();
    let dropping = Instant::now();
    resume.send(()).unwrap();
    drop(writer);
    assert!(dropping.elapsed() < HISTORY_SHUTDOWN_GRACE);
    let outcome = result.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
    assert_eq!(outcome.deleted_rows, 1);
    assert!(outcome.cleanup_error.is_some());
    let deadline = Instant::now() + HISTORY_TEST_TIMEOUT;
    let commands = loop {
        // The shutdown grace can expire before the worker drops its SQLite
        // connection, even after it reports the interrupted compaction.
        match history41::open(&path).and_then(|store| history41::all_commands(&store)) {
            Err(error) if error.is_busy() && Instant::now() < deadline => {
                thread::sleep(HISTORY_WRITE_RETRY_DELAY);
            }
            result => break result.unwrap(),
        }
    };
    assert!(commands.is_empty());
}

#[cfg(test)]
#[test]
fn shutdown_stops_waiting_for_a_history_job_stuck_outside_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let writer = spawn_history_writer(
        dir.path().join("history.sqlite3"),
        WindowEventSender::discarded_for_test(),
    )
    .unwrap();
    let (started, running) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let (finished, completed) = mpsc::channel();
    assert!(writer.submit(move |store| {
        assert!(store.is_ok());
        started.send(()).unwrap();
        resumed.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
        finished.send(()).unwrap();
    }));
    running.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
    writer.shutdown_deadline.set(Instant::now()).unwrap();
    let dropping = Instant::now();
    drop(writer);
    assert!(dropping.elapsed() < HISTORY_SHUTDOWN_GRACE);
    resume.send(()).unwrap();
    completed.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
}

#[derive(Clone)]
pub(crate) struct SharedHistoryWriter(Rc<SharedHistoryState>);

struct SharedHistoryState {
    events: WindowEventSender,
    writer: RefCell<WriterState>,
    shutdown_deadline: Arc<OnceLock<Instant>>,
}

enum WriterState {
    Uninitialized,
    Running(HistoryWriter),
    ShutDown,
}

impl SharedHistoryWriter {
    pub(crate) fn new(events: WindowEventSender) -> Self {
        Self(Rc::new(SharedHistoryState {
            events,
            writer: RefCell::new(WriterState::Uninitialized),
            shutdown_deadline: Arc::default(),
        }))
    }

    fn writer(
        &self,
        path: Option<PathBuf>,
    ) -> Option<Ref<'_, HistoryWriter>> {
        if matches!(*self.0.writer.borrow(), WriterState::Uninitialized) {
            let path = path.or_else(config41::history_db_path)?;
            let writer = start_history_writer(
                path,
                self.0.events.clone(),
                self.0.shutdown_deadline.clone(),
            )?;
            self.0.writer.replace(WriterState::Running(writer));
        }
        Ref::filter_map(self.0.writer.borrow(), |state| match state {
            WriterState::Running(writer) => Some(writer),
            WriterState::Uninitialized | WriterState::ShutDown => None,
        })
        .ok()
    }

    pub(crate) fn enqueue_for_directory(
        &self,
        request: StoreCommandRequest,
        key: Option<history41::DirectoryKey>,
        failed: impl FnOnce(String) + Send + 'static,
    ) -> bool {
        self.writer(None)
            .is_some_and(|writer| writer.enqueue_for_directory(request, key, failed))
    }

    pub(crate) fn submit(
        &self,
        job: impl FnOnce(Result<&HistoryStore, &HistoryError>) + Send + 'static,
    ) -> bool {
        self.writer(None).is_some_and(|writer| writer.submit(job))
    }

    pub(crate) fn schedule_retention_trim(
        &self,
        limit: usize,
    ) {
        if let Some(path) = config41::history_db_path() {
            self.schedule_retention_trim_at(path, limit);
        }
    }

    fn schedule_retention_trim_at(
        &self,
        path: PathBuf,
        limit: usize,
    ) {
        if !self
            .writer(Some(path))
            .is_some_and(|writer| writer.enqueue_retention_trim(limit))
        {
            warn!("Could not schedule the persistent command history trim");
        }
    }

    pub(crate) fn cleanup_cancellation(&self) -> impl FnMut() -> bool + Send + 'static {
        let deadline = self.0.shutdown_deadline.clone();
        move || {
            deadline
                .get()
                .is_some_and(|deadline| Instant::now() >= *deadline)
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        matches!(*self.0.writer.borrow(), WriterState::Running(_))
    }

    pub(crate) fn set_watching(
        &self,
        watching: bool,
    ) {
        if let WriterState::Running(writer) = &*self.0.writer.borrow() {
            writer.set_watching(watching);
        }
    }

    pub(crate) fn shutdown(&self) {
        let writer = self.0.writer.replace(WriterState::ShutDown);
        drop(writer);
    }

    #[cfg(test)]
    pub(crate) fn with_test_database(
        path: PathBuf,
        events: WindowEventSender,
    ) -> Self {
        let shared = Self::new(events.clone());
        let writer = start_history_writer(path, events, shared.0.shutdown_deadline.clone())
            .expect("history test writer could not start");
        shared.0.writer.replace(WriterState::Running(writer));
        shared
    }

    #[cfg(test)]
    pub(crate) fn drain_and_join_for_test(&self) {
        let WriterState::Running(writer) = self.0.writer.replace(WriterState::ShutDown) else {
            panic!("history writer was not installed");
        };
        writer.drain_and_join_for_test();
    }
}

#[cfg(test)]
fn spawn_history_writer(
    path: PathBuf,
    events: WindowEventSender,
) -> Option<HistoryWriter> {
    start_history_writer(path, events, Arc::default())
}

fn start_history_writer(
    path: PathBuf,
    events: WindowEventSender,
    shutdown_deadline: Arc<OnceLock<Instant>>,
) -> Option<HistoryWriter> {
    let queue = Arc::new(HistoryQueue::new());
    let worker_queue = queue.clone();
    let worker_deadline = shutdown_deadline.clone();
    let worker_events = events.clone();
    let worker = spawn_history_worker(move || {
        run_history_jobs(
            &path,
            &worker_queue,
            history41::open_recovering,
            Duration::from_secs(1),
            &worker_deadline,
            &worker_events,
        );
    })
    .map_err(|error| {
        warn!("persistent command history: failed to start writer thread: {error}");
        error
    })
    .ok()?;
    Some(HistoryWriter {
        queue,
        worker: Some(worker),
        dropped_writes: AtomicU64::default(),
        shutdown_deadline,
        events,
    })
}

fn history_database_exists(path: &Path) -> bool {
    match path.metadata() {
        Ok(metadata) => metadata.is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            warn!("Could not check the persistent command history database: {error}");
            false
        }
    }
}

fn next_history_job(
    queue: &HistoryQueue,
    store: Option<&HistoryStore>,
    external_version: &mut Option<i64>,
    refresh_at: &mut Instant,
    shutdown_deadline: &OnceLock<Instant>,
    events: &WindowEventSender,
) -> Option<HistoryJob> {
    loop {
        let mut state = queue.state.lock();
        if let Some(store) = store
            && state.watching
            && shutdown_deadline.get().is_none()
        {
            let now = Instant::now();
            if now >= *refresh_at {
                drop(state);
                if let Ok(version) = history41::external_data_version(store)
                    && external_version
                        .replace(version)
                        .is_some_and(|previous| version != previous)
                {
                    events.send(AppEvent::HistoryChanged);
                }
                *refresh_at = Instant::now() + HISTORY_REFRESH_INTERVAL;
                continue;
            }
        }
        if let Some(job) = state.jobs.pop_front() {
            if job.counts_toward_limit {
                state.normal_queued -= 1;
            }
            return Some(job);
        }
        if state.closed {
            return None;
        }
        if store.is_some() && state.watching && shutdown_deadline.get().is_none() {
            queue.wake.wait_until(&mut state, *refresh_at);
        } else {
            queue.wake.wait(&mut state);
        }
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "history worker panicked".to_owned()
    }
}

fn run_history_jobs(
    path: &Path,
    queue: &HistoryQueue,
    mut open: impl FnMut(&Path) -> Result<HistoryStore, HistoryError>,
    retry_delay: Duration,
    shutdown_deadline: &OnceLock<Instant>,
    events: &WindowEventSender,
) {
    let mut store: Option<HistoryStore> = None;
    let mut failure: Option<HistoryError> = None;
    let mut retry_at = Instant::now();
    let mut attempted_final_open = false;
    let mut external_version = None;
    let mut refresh_at = Instant::now();
    let timed_out = || {
        shutdown_deadline
            .get()
            .is_some_and(|deadline| Instant::now() >= *deadline)
    };
    let shutdown_error = HistoryError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "history shutdown deadline elapsed",
    ));
    while let Some(job) = next_history_job(
        queue,
        store.as_ref(),
        &mut external_version,
        &mut refresh_at,
        shutdown_deadline,
        events,
    ) {
        if job.requires_existing_database
            && store.is_none()
            && !timed_out()
            && !history_database_exists(path)
        {
            continue;
        }
        while store.is_none() {
            if timed_out() {
                break;
            }
            let shutting_down = shutdown_deadline.get().is_some();
            if let Some(error) = &failure {
                let now = Instant::now();
                if matches!(error, HistoryError::UnsupportedSchema(_))
                    || attempted_final_open
                    || (!shutting_down && now >= job.open_deadline)
                {
                    break;
                }
                let wake_at = match shutdown_deadline.get() {
                    Some(deadline) => retry_at.min(*deadline),
                    None => retry_at.min(job.open_deadline),
                };
                if now < wake_at {
                    if !shutting_down {
                        let mut state = queue.state.lock();
                        if !state.closed {
                            queue.wake.wait_until(&mut state, wake_at);
                            continue;
                        }
                    }
                    thread::sleep(wake_at.saturating_duration_since(Instant::now()));
                    continue;
                }
            }
            attempted_final_open = shutting_down;
            let opened = catch_unwind(AssertUnwindSafe(|| {
                open(path).map(|store| {
                    let version = history41::external_data_version(&store).ok();
                    (store, version)
                })
            }));
            let opened = match opened {
                Ok(opened) => opened,
                Err(payload) => {
                    let message = panic_message(payload);
                    error!("Could not open persistent command history: {message}");
                    let error = HistoryError::Io(std::io::Error::other(message));
                    // Fail accepted jobs in order because the panicking opener
                    // may have left state corrupted and cannot reopen safely.
                    queue.close();
                    complete_history_job(job, Err(&error));
                    while let Some(job) = queue.pop_pending() {
                        complete_history_job(job, Err(&error));
                    }
                    return;
                }
            };
            match opened {
                Ok((opened, version)) => {
                    external_version = version;
                    refresh_at = Instant::now() + HISTORY_REFRESH_INTERVAL;
                    store = Some(opened);
                }
                Err(error) => {
                    failure = Some(error);
                    retry_at = Instant::now() + retry_delay;
                }
            }
        }
        let result = if timed_out() {
            Err(&shutdown_error)
        } else {
            store
                .as_ref()
                .ok_or_else(|| failure.as_ref().expect("opening history returned an error"))
        };
        complete_history_job(job, result);
    }
    // Dropping the store on this dedicated thread keeps any WAL checkpoint off
    // the UI thread.
    drop(store);
}

fn complete_history_job(
    job: HistoryJob,
    result: Result<&HistoryStore, &HistoryError>,
) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(move || (job.operation)(result))) {
        error!(
            "A persistent history operation stopped unexpectedly: {}",
            panic_message(payload)
        );
    }
}

pub(crate) fn store_request(
    command: String,
    cwd: PathBuf,
    config: &CommandEditorConfig,
) -> StoreCommandRequest {
    StoreCommandRequest {
        command,
        cwd,
        submitted_at: std::time::SystemTime::now(),
        retention: configured_retention(config.max_persistent_history_per_dir),
        ignore_leading_space: true,
    }
}

pub(crate) fn configured_retention(max_entries_per_cwd: usize) -> HistoryRetention {
    HistoryRetention {
        max_entries_per_cwd: max_entries_per_cwd.max(1),
        max_global_entries: global_retention_limit(max_entries_per_cwd),
    }
}

fn global_retention_limit(max_entries_per_cwd: usize) -> usize {
    max_entries_per_cwd
        .max(1)
        .saturating_mul(GLOBAL_HISTORY_RETENTION_MULTIPLIER)
        .max(max_entries_per_cwd.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for_history_worker(
        writer: &HistoryWriter,
        timeout: Duration,
    ) {
        let (ready, worker_ready) = mpsc::channel();
        assert!(
            writer.submit(move |store| {
                let _ = ready.send(store.map(|_| ()).map_err(ToString::to_string));
            }),
            "history worker rejected the readiness check"
        );
        worker_ready
            .recv_timeout(timeout)
            .expect("history worker did not report readiness")
            .expect("history worker could not open the database");
    }

    #[test]
    fn shutdown_reopens_history_before_draining_accepted_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let queue = Arc::new(HistoryQueue::new());
        let worker_queue = queue.clone();
        let (failed, failure) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let shutdown_deadline = Arc::new(OnceLock::new());
        let worker_deadline = shutdown_deadline.clone();
        let worker_path = path.clone();
        let worker = spawn_history_worker(move || {
            let mut first = true;
            run_history_jobs(
                &worker_path,
                &worker_queue,
                move |path| {
                    if std::mem::take(&mut first) {
                        failed.send(()).unwrap();
                        resumed.recv().unwrap();
                        return Err(HistoryError::Io(std::io::ErrorKind::WouldBlock.into()));
                    }
                    history41::open_recovering(path)
                },
                Duration::ZERO,
                &worker_deadline,
                &WindowEventSender::discarded_for_test(),
            );
        })
        .unwrap();
        let writer = HistoryWriter {
            queue,
            worker: Some(worker),
            dropped_writes: AtomicU64::default(),
            shutdown_deadline: shutdown_deadline.clone(),
            events: WindowEventSender::discarded_for_test(),
        };
        for command in ["first", "second"] {
            writer.enqueue(store_request(
                command.into(),
                dir.path().into(),
                &CommandEditorConfig::default(),
            ));
        }
        failure.recv_timeout(Duration::from_secs(5)).unwrap();
        // This test checks reopen and write order. Allow time for SQLite to
        // create the database on a busy filesystem; the grace period has a
        // separate test.
        shutdown_deadline
            .set(Instant::now() + Duration::from_secs(30))
            .unwrap();
        resume.send(()).unwrap();
        drop(writer);
        let history = history41::open_recovering(&path).unwrap();
        let entries = history41::all_commands(&history).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            ["second", "first"]
        );
    }

    #[test]
    fn external_history_changes_notify_the_worker_only_while_watching() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let external_store = history41::open_recovering(&path).unwrap();
        let (notify, changes) = mpsc::channel();
        let writer = spawn_history_writer(path, WindowEventSender::Headless(notify)).unwrap();

        // The worker records the database version before it runs its first job.
        wait_for_history_worker(&writer, Duration::from_secs(5));

        history41::store_command(
            &external_store,
            store_request(
                "cargo check".into(),
                dir.path().into(),
                &CommandEditorConfig::default(),
            ),
        )
        .unwrap();
        assert!(matches!(
            changes.recv_timeout(HISTORY_REFRESH_INTERVAL * 2),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        writer.set_watching(true);
        assert!(matches!(
            changes.recv_timeout(Duration::from_secs(5)),
            Ok(AppEvent::HistoryChanged)
        ));

        // External changes must also be detected between queued jobs when the
        // refresh deadline elapses under load.
        let (entered, started) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        assert!(writer.submit(move |_| {
            entered.send(()).unwrap();
            resumed.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
        }));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let (blocked_tx, blocked_rx) = mpsc::channel();
        let (unblock_tx, unblock_rx) = mpsc::channel();
        assert!(writer.submit(move |_| {
            blocked_tx.send(()).unwrap();
            unblock_rx.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
        }));
        history41::store_command(
            &external_store,
            store_request(
                "cargo test".into(),
                dir.path().into(),
                &CommandEditorConfig::default(),
            ),
        )
        .unwrap();
        thread::sleep(HISTORY_REFRESH_INTERVAL + Duration::from_millis(50));
        resume.send(()).unwrap();
        blocked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            changes.recv_timeout(Duration::from_secs(5)),
            Ok(AppEvent::HistoryChanged)
        ));
        unblock_tx.send(()).unwrap();
    }

    #[test]
    fn a_panicking_history_opener_fails_accepted_jobs_in_order() {
        let queue = HistoryQueue::new();
        let (finished, results) = mpsc::channel();
        for id in 0..2 {
            let finished = finished.clone();
            assert!(queue.push(HistoryJob::new(
                Box::new(move |result| {
                    assert!(matches!(result, Err(HistoryError::Io(_))));
                    finished.send(id).unwrap();
                }),
                true,
            )));
        }
        run_history_jobs(
            Path::new(""),
            &queue,
            |_| panic!("opener stopped"),
            Duration::ZERO,
            &OnceLock::new(),
            &WindowEventSender::discarded_for_test(),
        );
        assert!(queue.is_closed());
        assert_eq!(results.try_iter().collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn a_busy_write_is_retried_before_the_following_delete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        drop(history41::open(&path).unwrap());
        let writer =
            spawn_history_writer(path.clone(), WindowEventSender::discarded_for_test()).unwrap();
        wait_for_history_worker(&writer, Duration::from_secs(15));

        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let config = CommandEditorConfig::default();
        writer.enqueue(store_request(
            "first".into(),
            dir.path().to_owned(),
            &config,
        ));
        writer.enqueue(store_request(
            "second".into(),
            dir.path().to_owned(),
            &config,
        ));
        let (deleted, result) = mpsc::channel();
        assert!(writer.submit(move |store| {
            let store = store.unwrap();
            let rows = history41::all_commands(store).unwrap();
            let first = rows.iter().find(|row| row.command == "first").unwrap();
            let outcome =
                history41::delete_entries(store, std::slice::from_ref(&first.key)).unwrap();
            deleted.send(outcome.deleted_entries).unwrap();
        }));
        assert_eq!(
            result.recv_timeout(Duration::from_secs(1)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        lock.execute_batch("COMMIT").unwrap();
        assert_eq!(result.recv_timeout(Duration::from_secs(15)).unwrap(), 1);
        drop(writer);
        let reopened = history41::open(&path).unwrap();
        let rows = history41::all_commands(&reopened).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].command, "second");
    }

    #[test]
    fn contended_history_jobs_share_one_shutdown_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let writer =
            spawn_history_writer(path.clone(), WindowEventSender::discarded_for_test()).unwrap();
        // Opening the store takes a SQLite write lock during schema
        // initialization.
        wait_for_history_worker(&writer, HISTORY_TEST_TIMEOUT);

        let key = history41::DirectoryKey::resolve(dir.path());
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (failed, failures) = mpsc::channel();
        for index in 0..8 {
            let failed = failed.clone();
            assert!(writer.enqueue_for_directory(
                store_request(
                    format!("write {index}"),
                    dir.path().into(),
                    &CommandEditorConfig::default()
                ),
                Some(key.clone()),
                move |error| failed.send(error).unwrap(),
            ));
        }
        drop(failed);
        let (done, stopped) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(8);
        let owner = thread::spawn(move || {
            drop(writer);
            let _ = done.send(());
        });
        let shutdown = stopped.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        // Drop can stop waiting while the worker is still draining. Keep the
        // lock held until the callbacks arrive, within the same test deadline.
        let mut failure_count = 0;
        while failures
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
        {
            failure_count += 1;
        }
        lock.execute_batch("ROLLBACK").unwrap();
        owner.join().unwrap();
        shutdown.unwrap();
        assert_eq!(failure_count, 8);
    }

    #[test]
    fn queued_history_keeps_the_directory_selected_at_submission() {
        let root = tempfile::tempdir().unwrap();
        let before = root.path().join("before");
        let after = root.path().join("after");
        std::fs::create_dir(&before).unwrap();
        std::fs::create_dir(&after).unwrap();

        let writer = spawn_history_writer(
            root.path().join("history.sqlite3"),
            WindowEventSender::discarded_for_test(),
        )
        .unwrap();
        let (unblock, blocked) = mpsc::channel();
        let (entered, started) = mpsc::channel();
        assert!(writer.submit(move |store| {
            store.unwrap();
            entered.send(()).unwrap();
            let _ = blocked.recv();
        }));
        started.recv_timeout(Duration::from_secs(15)).unwrap();
        writer.enqueue(store_request(
            "cargo doc".into(),
            before.clone(),
            &CommandEditorConfig::default(),
        ));
        writer.enqueue(store_request(
            "cargo check".into(),
            after.clone(),
            &CommandEditorConfig::default(),
        ));
        unblock.send(()).unwrap();

        let (send, receive) = mpsc::channel();
        assert!(writer.submit(move |store| {
            let store = store.unwrap();
            let recent = |cwd| {
                history41::recent_commands(
                    store,
                    history41::HistoryQuery {
                        cwd,
                        limit: 10,
                        include_global_fallback: false,
                    },
                )
                .unwrap()
            };
            send.send((recent(before), recent(after))).unwrap();
        }));
        let (before, after) = receive.recv_timeout(Duration::from_secs(15)).unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].command, "cargo doc");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].command, "cargo check");
    }

    #[test]
    fn global_retention_scales_from_per_directory_limit() {
        assert_eq!(global_retention_limit(0), 20);
        assert_eq!(global_retention_limit(5), 100);
    }

    #[test]
    fn startup_trim_does_not_create_a_database_or_data_directory() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let path = data.join("history.sqlite3");
        let (changed, changes) = mpsc::channel();
        let writer = SharedHistoryWriter::new(WindowEventSender::Headless(changed.clone()));
        writer.schedule_retention_trim_at(path.clone(), 1);
        writer.drain_and_join_for_test();
        drop(writer);
        assert!(!data.exists());

        std::fs::create_dir(&data).unwrap();
        let writer = SharedHistoryWriter::new(WindowEventSender::Headless(changed));
        writer.schedule_retention_trim_at(path.clone(), 1);
        writer.drain_and_join_for_test();
        drop(writer);
        assert_eq!(data.read_dir().unwrap().count(), 0);
        assert!(matches!(
            changes.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));

        let writer = SharedHistoryWriter::new(WindowEventSender::discarded_for_test());
        writer.schedule_retention_trim_at(path.clone(), 1);
        let (done, finished) = mpsc::channel();
        assert!(writer.submit(move |store| done.send(store.is_ok()).unwrap()));
        assert!(finished.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap());
        assert!(path.is_file());
    }

    #[test]
    fn startup_trim_limits_inactive_directories_and_global_history_before_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let store = history41::open(&path).unwrap();
        let inactive = dir.path().join("inactive");
        let other = dir.path().join("other");
        let config = CommandEditorConfig::default();
        for (name, cwd) in [("inactive", &inactive), ("other", &other)] {
            for index in 0..13 {
                history41::store_command(
                    &store,
                    store_request(format!("{name} {index}"), cwd.clone(), &config),
                )
                .unwrap();
            }
        }
        drop(store);

        let (changed, changes) = mpsc::channel();
        let writer = SharedHistoryWriter::new(WindowEventSender::Headless(changed));
        writer.schedule_retention_trim_at(path, 1);
        let (send, rows) = mpsc::channel();
        let unseen = dir.path().join("unseen");
        assert!(writer.submit(move |store| {
            let store = store.unwrap();
            let recent = |cwd, include_global_fallback| {
                history41::recent_commands(
                    store,
                    history41::HistoryQuery {
                        cwd,
                        limit: 30,
                        include_global_fallback,
                    },
                )
                .unwrap()
            };
            send.send((
                recent(inactive, false),
                recent(other, false),
                recent(unseen, true),
            ))
            .unwrap();
        }));
        let (inactive, other, global) = rows.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
        assert_eq!(inactive.len(), 1);
        assert_eq!(inactive[0].command, "inactive 12");
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].command, "other 12");
        assert_eq!(global.len(), 20);
        assert_eq!(global[0].command, "other 12");
        assert_eq!(global[19].command, "inactive 6");
        changes.try_recv().unwrap();
    }

    #[test]
    fn confirmed_trim_runs_in_order_even_when_the_normal_queue_is_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let (changed, changes) = mpsc::channel();
        let writer =
            spawn_history_writer(path.clone(), WindowEventSender::Headless(changed)).unwrap();
        let (started, running) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        assert!(writer.submit(move |store| {
            assert!(store.is_ok());
            started.send(()).unwrap();
            resumed.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
        }));
        running.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();

        let inactive = dir.path().join("inactive");
        for command in ["older", "newer"] {
            writer.enqueue(store_request(
                command.into(),
                inactive.clone(),
                &CommandEditorConfig::default(),
            ));
        }
        for _ in 2..HISTORY_WRITE_QUEUE_SIZE {
            assert!(writer.submit(|_| {}));
        }
        assert!(!writer.submit(|_| {}));
        assert!(writer.enqueue_retention_trim(1));
        assert!(writer.enqueue_retention_trim(1));
        resume.send(()).unwrap();
        for _ in 0..3 {
            changes.recv_timeout(HISTORY_TEST_TIMEOUT).unwrap();
        }
        writer.drain_and_join_for_test();
        assert!(matches!(
            changes.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        let store = history41::open(&path).unwrap();
        let entries = history41::recent_commands(
            &store,
            history41::HistoryQuery {
                cwd: inactive,
                limit: 10,
                include_global_fallback: false,
            },
        )
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "newer");
    }

    #[test]
    fn newer_schema_reports_an_error_to_every_job_without_retrying() {
        let queue = HistoryQueue::new();
        let (results, received) = mpsc::channel();
        for _ in 0..2 {
            let results = results.clone();
            assert!(queue.push(HistoryJob::new(
                Box::new(move |result| {
                    assert!(matches!(result, Err(HistoryError::UnsupportedSchema(42))));
                    results.send(()).unwrap();
                }),
                true,
            )));
        }
        queue.close();
        let opens = Arc::new(AtomicUsize::new(0));
        let count = opens.clone();
        run_history_jobs(
            Path::new("unused"),
            &queue,
            move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Err(HistoryError::UnsupportedSchema(42))
            },
            Duration::ZERO,
            &OnceLock::new(),
            &WindowEventSender::discarded_for_test(),
        );
        assert_eq!(opens.load(Ordering::Relaxed), 1);
        assert_eq!(received.try_iter().count(), 2);
    }

    #[test]
    fn a_temporary_open_failure_keeps_writes_before_a_following_read() {
        let stamp = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "term41-history-retry-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("history.sqlite3");
        let lock = std::fs::File::create(dir.join("history.sqlite3.open.lock")).unwrap();
        lock.lock().unwrap();
        let queue = Arc::new(HistoryQueue::new());
        let worker_queue = queue.clone();
        let shutdown_deadline = Arc::new(OnceLock::new());
        let worker_deadline = shutdown_deadline.clone();
        let worker = spawn_history_worker(move || {
            let mut failures_left = 3;
            let mut lock = Some(lock);
            run_history_jobs(
                &path,
                &worker_queue,
                move |path| {
                    let result = history41::open_recovering(path);
                    if failures_left > 0 {
                        assert!(matches!(
                            &result,
                            Err(HistoryError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock
                        ));
                        failures_left -= 1;
                        if failures_left == 0 {
                            // A concurrent PTY fork can hold a copy of this
                            // descriptor until it execs.
                            lock.take().unwrap().unlock().unwrap();
                        }
                    }
                    result
                },
                Duration::from_millis(20),
                &worker_deadline,
                &WindowEventSender::discarded_for_test(),
            );
        })
        .unwrap();
        let writer = HistoryWriter {
            queue,
            worker: Some(worker),
            dropped_writes: AtomicU64::default(),
            shutdown_deadline,
            events: WindowEventSender::discarded_for_test(),
        };
        let config = CommandEditorConfig::default();
        let discarded = dir.join("discarded");
        writer.enqueue(store_request("first".into(), discarded.clone(), &config));
        assert!(writer.submit(move |store| {
            history41::clear_cwd(store.unwrap(), &discarded).unwrap();
        }));
        writer.enqueue(store_request("second".into(), dir.clone(), &config));
        let (answer, response) = mpsc::channel();
        let cwd = dir.clone();
        assert!(writer.submit(move |store| {
            let entries = store.ok().and_then(|store| {
                history41::recent_commands(store, history41::HistoryQuery::cwd(cwd, 10)).ok()
            });
            answer.send(entries).unwrap();
        }));
        let entries = response
            .recv_timeout(HISTORY_TEST_TIMEOUT)
            .unwrap()
            .unwrap();
        assert_eq!(
            entries
                .into_iter()
                .map(|entry| entry.command)
                .collect::<Vec<_>>(),
            ["second"]
        );
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

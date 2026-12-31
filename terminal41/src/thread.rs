use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use futures_util::FutureExt;
use parking_lot::Mutex;
use pty_pipe41::PtyOutputEnd;
use pty_pipe41::PtyReader;
use tokio::runtime::Builder;
use tokio::runtime::Runtime;
use tokio::sync::Notify;

use crate::InputMirrorPublisher;
use crate::TermSnapshotPublisher;
use crate::Terminal;
use crate::TerminalEffects;
use crate::runtime;

// Keep terminal parsing off the PTY reactor. Each task owns one parser
// and yields between batches so busy tabs share a bounded number of CPUs.
pub(crate) fn parser_runtime() -> std::io::Result<&'static Runtime> {
    static PARSERS: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    PARSERS
        .get_or_init(|| {
            let cpus = std::thread::available_parallelism().map_or(2, usize::from);
            Builder::new_multi_thread()
                .worker_threads(cpus.clamp(2, 4))
                // Image decoding and archive building run on Tokio's blocking
                // pool so parser workers stay responsive for other tabs.
                .max_blocking_threads(2)
                .enable_time()
                .thread_name("term-parser")
                .build()
        })
        .as_ref()
        .map_err(|err| std::io::Error::new(err.kind(), err.to_string()))
}

/// Handle to a terminal task. Signals the task to stop on drop.
pub struct TerminalThread {
    starting: AtomicBool,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    output_prefix: Arc<Mutex<VecDeque<OutputPrefixRequest>>>,
    /// Shared with the PTY and the window host before the task starts.
    pub wake: Arc<Notify>,
}

pub(crate) struct OutputPrefixRequest {
    pub(crate) deadline: Instant,
    pub(crate) finish: Box<dyn FnOnce(Result<(), PtyOutputEnd>) + Send>,
}

fn cancel_output_prefixes(
    queue: &Mutex<VecDeque<OutputPrefixRequest>>,
    active: Option<runtime::OutputPrefix>,
    end: PtyOutputEnd,
) {
    let pending = std::mem::take(&mut *queue.lock());
    for request in active
        .into_iter()
        .map(|active| active.request)
        .chain(pending)
    {
        let _ = catch_unwind(AssertUnwindSafe(|| (request.finish)(Err(end))));
    }
}

/// How the terminal worker stopped delivering PTY output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalOutputEnd {
    /// The worker consumed the remaining buffered output from the PTY reader.
    Pty(PtyOutputEnd),
    /// The terminal task handle was dropped before normal output completion.
    Closed,
    /// The worker failed before it could finish delivering output.
    WorkerFailed,
}

pub type SnapshotReady = Box<dyn Fn() + Send + Sync>;
pub type TeeRead = Box<dyn Fn(&[u8]) + Send + Sync>;
pub type DeliverEffects = Box<dyn Fn(TerminalEffects) + Send + Sync>;
pub type OutputDrained = Box<dyn FnOnce(TerminalOutputEnd) + Send>;

/// Inputs and host callbacks for one terminal worker.
pub struct TerminalTaskSpec {
    pub name: String,
    pub terminal: Arc<Mutex<Terminal>>,
    pub pty_reader: PtyReader,
    pub snapshot_publisher: TermSnapshotPublisher,
    pub input_mirror_publisher: InputMirrorPublisher,
    pub snapshot_ready: SnapshotReady,
    pub tee_read: TeeRead,
    pub deliver_effects: DeliverEffects,
    pub output_drained: OutputDrained,
}

impl Default for TerminalThread {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalThread {
    /// Pass a clone of `wake` to the PTY to signal incoming output.
    pub fn new() -> Self {
        Self {
            starting: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            output_prefix: Arc::default(),
            wake: Arc::default(),
        }
    }

    pub fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// The window handles startup errors separately from task failures.
    pub fn failed_after_start(&self) -> bool {
        self.has_failed() && self.starting.load(Ordering::Acquire)
    }

    /// Deliver the PTY prefix buffered when the worker handles this request,
    /// then invoke the callback before delivering any later bytes.
    /// The worker handles queued requests in submission order. An unfinished
    /// request reports `DrainTimeout` on closure or `ReadFailed` on worker
    /// failure. If the worker has already failed or closed, the callback runs
    /// immediately.
    pub fn drain_output_prefix(
        &self,
        timeout: Duration,
        finish: impl FnOnce(Result<(), PtyOutputEnd>) + Send + 'static,
    ) {
        let mut queue = self.output_prefix.lock();
        let end = if self.has_failed() {
            Some(PtyOutputEnd::ReadFailed)
        } else if self.stop.load(Ordering::Acquire) {
            Some(PtyOutputEnd::DrainTimeout)
        } else {
            None
        };
        if let Some(end) = end {
            drop(queue);
            finish(Err(end));
            return;
        }
        queue.push_back(OutputPrefixRequest {
            deadline: Instant::now() + timeout,
            finish: Box::new(finish),
        });
        drop(queue);
        self.wake.notify_one();
    }

    /// Start the worker. Report output completion, closure, or failure once.
    /// Startup errors are returned to the caller rather than to the callback.
    pub fn spawn(
        &self,
        spec: TerminalTaskSpec,
    ) -> std::io::Result<()> {
        let TerminalTaskSpec {
            name,
            terminal,
            pty_reader,
            snapshot_publisher,
            input_mirror_publisher,
            snapshot_ready,
            tee_read,
            deliver_effects,
            output_drained,
        } = spec;
        if self.starting.swap(true, Ordering::AcqRel) {
            return Err(std::io::Error::other("terminal task already running"));
        }
        self.failed.store(false, Ordering::Release);

        let stop = self.stop.clone();
        let failed = self.failed.clone();
        let wake = self.wake.clone();
        let output_prefix = self.output_prefix.clone();

        let runtime = match parser_runtime() {
            Ok(runtime) => runtime,
            Err(err) => {
                self.starting.store(false, Ordering::Release);
                self.failed.store(true, Ordering::Release);
                cancel_output_prefixes(&self.output_prefix, None, PtyOutputEnd::ReadFailed);
                return Err(err);
            }
        };
        runtime.spawn(async move {
            // Recovery can still finish the output and any active prefix
            // request.
            let mut output_drained = Some(output_drained);
            let mut prefix = None;
            let task = runtime::run_terminal_task(
                runtime::TaskIo {
                    terminal,
                    pty_reader,
                    snapshot_publisher,
                    input_mirror_publisher,
                    snapshot_ready: &*snapshot_ready,
                    tee_read,
                    deliver_effects,
                },
                runtime::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut output_drained,
                },
            );
            if AssertUnwindSafe(task).catch_unwind().await.is_err() {
                failed.store(true, Ordering::Release);
                error!(
                    target: "term41::user_notification",
                    "{name} stopped after an unexpected failure"
                );
                if let Some(notify) = output_drained.take() {
                    let _ =
                        catch_unwind(AssertUnwindSafe(|| notify(TerminalOutputEnd::WorkerFailed)));
                }
                cancel_output_prefixes(&output_prefix, prefix, PtyOutputEnd::ReadFailed);
                let _ = catch_unwind(AssertUnwindSafe(snapshot_ready));
            } else {
                cancel_output_prefixes(&output_prefix, prefix, PtyOutputEnd::DrainTimeout);
            }
        });
        Ok(())
    }
}

impl Drop for TerminalThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if !self.starting.load(Ordering::Acquire) {
            cancel_output_prefixes(&self.output_prefix, None, PtyOutputEnd::DrainTimeout);
        } else {
            self.wake.notify_one();
        }
    }
}

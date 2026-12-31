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
use pty_pipe41::PtyResize;
use tokio::runtime::Builder;
use tokio::runtime::Runtime;
use tokio::sync::Notify;

use crate::HostCommand;
use crate::InputMirrorPublisher;
use crate::TermSnapshotPublisher;
use crate::Terminal;
use crate::TerminalEffects;
use crate::host_command::enqueue_coalesced;
use crate::host_command::execute_host_command;
use crate::processing::drain_host_reports;
use crate::runtime;
use crate::snapshot::publish_terminal_snapshot_at;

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
    host_commands_pending: Arc<AtomicBool>,
    host_commands: Arc<Mutex<VecDeque<HostCommand>>>,
    /// Shared with the PTY and the window host before the task starts.
    pub wake: Arc<Notify>,
}

fn clear_host_commands(
    pending: &AtomicBool,
    queue: &Mutex<VecDeque<HostCommand>>,
) {
    let mut locked = queue.lock();
    pending.store(false, Ordering::Release);
    let dropped = std::mem::take(&mut *locked);
    drop(locked);
    drop(dropped);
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
    pub terminal: Terminal,
    pub pty_reader: PtyReader,
    pub pty_resize: Option<PtyResize>,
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
            host_commands_pending: Arc::new(AtomicBool::new(false)),
            host_commands: Arc::default(),
            wake: Arc::default(),
        }
    }

    pub fn is_started(&self) -> bool {
        self.starting.load(Ordering::Acquire)
    }

    pub fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Whether the worker task has started and is still accepting queued host
    /// commands.
    pub fn is_accepting_commands(&self) -> bool {
        self.is_started() && !self.has_failed() && !self.stop.load(Ordering::Acquire)
    }

    /// Whether at least one host command is currently queued on this handle.
    pub fn has_pending_host_commands(&self) -> bool {
        self.host_commands_pending.load(Ordering::Acquire)
    }

    /// Queue a host command to run with exclusive terminal access on the
    /// worker task. Coalesceable commands supersede older queued updates in
    /// the trailing coalesceable run. Returns `false` if the worker has
    /// stopped or failed.
    pub fn submit_host_command(
        &self,
        command: HostCommand,
    ) -> bool {
        let mut queue = self.host_commands.lock();
        if self.has_failed() || self.stop.load(Ordering::Acquire) {
            return false;
        }
        enqueue_coalesced(&mut queue, command);
        self.host_commands_pending.store(true, Ordering::Release);
        drop(queue);
        self.wake.notify_one();
        true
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
            mut terminal,
            pty_reader,
            pty_resize,
            mut snapshot_publisher,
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
        let host_commands_pending = self.host_commands_pending.clone();
        let host_commands = self.host_commands.clone();

        let runtime = match parser_runtime() {
            Ok(runtime) => runtime,
            Err(err) => {
                self.starting.store(false, Ordering::Release);
                self.failed.store(true, Ordering::Release);
                cancel_output_prefixes(&self.output_prefix, None, PtyOutputEnd::ReadFailed);
                clear_host_commands(&self.host_commands_pending, &self.host_commands);
                return Err(err);
            }
        };

        // Drain leading startup-reconciliation commands (settings, permissions,
        // geometry, visibility) synchronously while this thread still owns
        // `terminal`, so frame 1 and immediate UI input observe reconciled
        // state before any PTY bytes are parsed. Stop at the first command
        // carrying callbacks, replies, or offloads so it runs inside the
        // worker task's panic boundary in strict FIFO order.
        let mut initial_effects = TerminalEffects::default();
        let mut ran_pre_start = false;
        let mut pre_start = {
            let mut queue = self.host_commands.lock();
            self.host_commands_pending.store(false, Ordering::Release);
            std::mem::take(&mut *queue)
        };
        while let Some(front) = pre_start.front() {
            if !front.is_pre_start_reconcile_command() {
                break;
            }
            let command = pre_start.pop_front().expect("checked front");
            let outcome = execute_host_command(
                &mut terminal,
                pty_resize.as_ref(),
                &name,
                command,
                &mut initial_effects,
            );
            debug_assert!(outcome.reply.is_none() && outcome.offload.is_none());
            let mut report_effects = TerminalEffects::default();
            drain_host_reports(&mut terminal.pane, &mut report_effects);
            initial_effects
                .extend_in_pty_order(report_effects, &mut terminal.pane.pending_clipboard_read);
            ran_pre_start = true;
        }
        if !pre_start.is_empty() {
            let mut queue = self.host_commands.lock();
            while let Some(cmd) = pre_start.pop_back() {
                queue.push_front(cmd);
            }
            self.host_commands_pending.store(true, Ordering::Release);
        }
        if ran_pre_start {
            terminal.pane.flush_palette_rows();
            input_mirror_publisher.publish(&terminal);
            publish_terminal_snapshot_at(&mut terminal, &mut snapshot_publisher, Instant::now());
        }

        runtime.spawn(async move {
            // Recovery can still finish the output and any active prefix
            // request.
            let mut output_drained = Some(output_drained);
            let mut prefix = None;
            let mut io = runtime::TaskIo {
                name: &name,
                terminal,
                pty_reader,
                pty_resize,
                snapshot_publisher,
                input_mirror_publisher,
                snapshot_ready: &*snapshot_ready,
                tee_read,
                deliver_effects,
            };
            let task = runtime::run_terminal_task_with_initial_effects(
                &mut io,
                runtime::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut output_drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
                initial_effects,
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
                clear_host_commands(&host_commands_pending, &host_commands);
                let _ = catch_unwind(AssertUnwindSafe(snapshot_ready));
            } else {
                cancel_output_prefixes(&output_prefix, prefix, PtyOutputEnd::DrainTimeout);
                clear_host_commands(&host_commands_pending, &host_commands);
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
            clear_host_commands(&self.host_commands_pending, &self.host_commands);
        } else {
            self.wake.notify_one();
        }
    }
}

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;
use pty_pipe41::MAX_READ_CHUNK;
use pty_pipe41::PtyGeometry;
use pty_pipe41::PtyOutputEnd;
use pty_pipe41::PtyReader;
use pty_pipe41::PtyResize;

use crate::HostCommand;
use crate::HostCommandSlot;
use crate::InputMirrorPublisher;
use crate::TermSnapshotPublisher;
use crate::Terminal;
use crate::TerminalEffects;
use crate::TerminalOutputEnd;
use crate::TerminalProcessor;
use crate::host_command::HostKittyFileOffload;
use crate::host_command::execute_host_command;
use crate::processing::BatchBudget;
use crate::processing::PARSE_SLICE;
use crate::processing::TerminalAccess;
use crate::processing::drain_host_reports;
use crate::snapshot::publish_terminal_snapshot_at;
use crate::thread::OutputPrefixRequest;

pub(crate) struct OutputPrefix {
    pub(crate) request: OutputPrefixRequest,
    remaining: usize,
}

fn finish_output_prefix(
    prefix: &mut Option<OutputPrefix>,
    end: Option<PtyOutputEnd>,
) -> bool {
    let Some(active) = prefix.as_ref() else {
        return false;
    };
    let result = match (active.remaining, end) {
        (_, Some(PtyOutputEnd::ReadFailed)) => Err(PtyOutputEnd::ReadFailed),
        (_, Some(PtyOutputEnd::DrainTimeout)) => Err(PtyOutputEnd::DrainTimeout),
        (0, _) => Ok(()),
        (_, Some(PtyOutputEnd::Eof)) => Err(PtyOutputEnd::DrainTimeout),
        _ if Instant::now() >= active.request.deadline => Err(PtyOutputEnd::DrainTimeout),
        _ => return false,
    };
    if let Some(active) = prefix.take() {
        (active.request.finish)(result);
    }
    true
}

const TERMINAL_BATCH_TIME_BUDGET: Duration = Duration::from_millis(4);
const SCROLL_FRAME_TIME: Duration = Duration::from_millis(16);
const SCROLL_PACING_LIMIT: Duration = Duration::from_millis(64);

fn next_wake_deadline(
    processor: &mut TerminalProcessor,
    terminal: &mut Terminal,
    now: Instant,
) -> Option<Instant> {
    // A stalled sender may never wake the task with another PTY read.
    processor.expire_payloads(terminal, now);
    processor.protocol_deadline(terminal, None)
}

fn can_pace_scroll(
    reader: &PtyReader,
    consumer_started: Instant,
    last_output: Instant,
    drain_requested: bool,
) -> bool {
    !drain_requested
        && !reader.output_ended()
        && reader
            .next_exit_drain_deadline(consumer_started, last_output)
            .is_none()
}

pub(crate) struct TaskIo<'a> {
    pub name: &'a str,
    pub terminal: Terminal,
    pub pty_reader: PtyReader,
    pub pty_resize: Option<PtyResize>,
    pub snapshot_publisher: TermSnapshotPublisher,
    pub input_mirror_publisher: InputMirrorPublisher,
    pub snapshot_ready: &'a (dyn Fn() + Send + Sync),
    pub tee_read: crate::thread::TeeRead,
    pub deliver_effects: crate::thread::DeliverEffects,
}

pub(crate) struct TaskControl<'a> {
    pub wake: &'a Arc<tokio::sync::Notify>,
    pub stop: &'a Arc<AtomicBool>,
    pub output_prefix: &'a Mutex<VecDeque<OutputPrefixRequest>>,
    pub prefix: &'a mut Option<OutputPrefix>,
    pub output_drained: &'a mut Option<crate::thread::OutputDrained>,
    pub host_commands_pending: &'a AtomicBool,
    pub host_commands: &'a Mutex<VecDeque<HostCommand>>,
}

enum OffloadOrigin {
    Parser,
    HostKittyFile { slot: Option<HostCommandSlot> },
}

struct CompletedInFlightOffload {
    origin: OffloadOrigin,
    completed: crate::offload::CompletedOffload,
}

struct InFlightOffload {
    origin: Option<OffloadOrigin>,
    pending: Arc<Mutex<Option<Box<crate::offload::OffloadJob>>>>,
    handle: tokio::task::JoinHandle<Option<crate::offload::CompletedOffload>>,
}

impl InFlightOffload {
    fn spawn(
        job: Box<crate::offload::OffloadJob>,
        stop: Arc<AtomicBool>,
        origin: OffloadOrigin,
    ) -> Self {
        let pending = Arc::new(Mutex::new(Some(job)));
        let slot = Arc::clone(&pending);
        let handle = tokio::task::spawn_blocking(move || {
            let job = slot.lock().take()?;
            if stop.load(Ordering::Acquire) {
                return None;
            }
            Some(job.run())
        });
        Self {
            origin: Some(origin),
            pending,
            handle,
        }
    }
}

impl Drop for InFlightOffload {
    fn drop(&mut self) {
        // Abort any unstarted queued blocking task and immediately drop its
        // payload/charges instead of waiting for Tokio's blocking pool to
        // dequeue the cancelled task. Already-running decodes are bounded by
        // TerminalLimits and finish asynchronously without delaying shutdown.
        self.handle.abort();
        drop(self.pending.lock().take());
    }
}

struct TaskLoopState {
    consumer_started: Instant,
    last_output: Instant,
    processor: TerminalProcessor,
    in_flight_offload: Option<InFlightOffload>,
    /// Set after a host Kitty file offload completes so the next turn gives
    /// PTY parsing a slice before starting another host Kitty file offload.
    parse_pty_before_kitty_file: bool,
    buf: Vec<u8>,
    read: usize,
    offset: usize,
    exit_drain_cutoff: Option<PtyOutputEnd>,
    scroll_delay_left: Duration,
}

impl TaskLoopState {
    fn new(started: Instant) -> Self {
        Self {
            consumer_started: started,
            last_output: started,
            processor: TerminalProcessor::new(),
            in_flight_offload: None,
            parse_pty_before_kitty_file: false,
            buf: vec![0; MAX_READ_CHUNK],
            read: 0,
            offset: 0,
            exit_drain_cutoff: None,
            scroll_delay_left: SCROLL_PACING_LIMIT,
        }
    }
}

#[derive(Default)]
struct BatchOutcome {
    hit_budget: bool,
    host_commands_blocked: bool,
    pace_scroll: bool,
    drained: Option<PtyOutputEnd>,
    effects: TerminalEffects,
}

fn spawn_pending_parser_offload(
    state: &mut TaskLoopState,
    stop: &Arc<AtomicBool>,
) {
    if state.in_flight_offload.is_none()
        && let Some(job) = state.processor.take_pending_offload()
    {
        state.in_flight_offload = Some(InFlightOffload::spawn(
            job,
            Arc::clone(stop),
            OffloadOrigin::Parser,
        ));
    }
}

#[cfg(test)]
pub(crate) async fn run_terminal_task(
    io: &mut TaskIo<'_>,
    control: TaskControl<'_>,
) {
    run_terminal_task_with_clock(io, control, TerminalEffects::default(), Instant::now).await;
}

pub(crate) async fn run_terminal_task_with_initial_effects(
    io: &mut TaskIo<'_>,
    control: TaskControl<'_>,
    initial_effects: TerminalEffects,
) {
    run_terminal_task_with_clock(io, control, initial_effects, Instant::now).await;
}

async fn run_terminal_task_with_clock(
    io: &mut TaskIo<'_>,
    mut control: TaskControl<'_>,
    initial_effects: TerminalEffects,
    expiry_now: impl Fn() -> Instant,
) {
    let started = Instant::now();
    io.pty_reader.begin_exit_drain_window(started);
    io.terminal
        .pane
        .pending_clipboard_read
        .set_task_wake(control.wake.clone());
    let mut state = TaskLoopState::new(started);
    if !control.stop.load(Ordering::Acquire) {
        deliver_batch(io, initial_effects);
    }
    let mut completed_offload: Option<CompletedInFlightOffload> = None;
    while !control.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let mut batch = if let Some(completed) = completed_offload.take() {
            // Always service exit-drain cutoffs, output-prefix requests, and
            // host work after a select! completion so a concurrent wake that
            // arrived alongside offload completion can never be lost.
            advance_exit_drain_cutoff(&mut state, &mut io.pty_reader, &control, now);
            advance_output_prefix(&mut control, &mut io.pty_reader, state.exit_drain_cutoff);
            let mut batch = match completed.origin {
                OffloadOrigin::Parser => {
                    commit_completed_offload(&mut state, io, &control, completed.completed)
                }
                OffloadOrigin::HostKittyFile { slot } => {
                    state.parse_pty_before_kitty_file = true;
                    commit_completed_host_kitty_file(io, completed.completed, slot)
                }
            };
            spawn_pending_parser_offload(&mut state, control.stop);
            let drain = drain_host_commands(
                &mut state,
                io,
                &control,
                now + TERMINAL_BATCH_TIME_BUDGET,
                &mut batch.effects,
            );
            apply_host_command_drain(&mut batch, drain);
            if state.in_flight_offload.is_some() {
                batch.hit_budget = matches!(drain, HostCommandDrain::HitBudget);
            }
            batch
        } else if state.in_flight_offload.is_some() {
            advance_exit_drain_cutoff(&mut state, &mut io.pty_reader, &control, now);
            advance_output_prefix(&mut control, &mut io.pty_reader, state.exit_drain_cutoff);
            let mut batch = BatchOutcome::default();
            let drain = drain_host_commands(
                &mut state,
                io,
                &control,
                now + TERMINAL_BATCH_TIME_BUDGET,
                &mut batch.effects,
            );
            apply_host_command_drain(&mut batch, drain);
            batch
        } else {
            process_batch(&mut state, io, &mut control, now)
        };
        if control.stop.load(Ordering::Acquire) {
            break;
        }
        spawn_pending_parser_offload(&mut state, control.stop);
        let (wake_deadline, search_pending) =
            publish_and_drain_host(&mut state, io, &mut batch, expiry_now());
        (io.snapshot_ready)();
        if let Some(end) = batch.drained
            && let Some(notify) = control.output_drained.take()
        {
            notify(TerminalOutputEnd::Pty(end));
        }
        if control.stop.load(Ordering::Acquire) {
            break;
        }
        completed_offload = sleep_until_next_wake(
            &mut state,
            &io.pty_reader,
            &mut control,
            &batch,
            wake_deadline,
            search_pending,
        )
        .await;
    }
    state.in_flight_offload = None;
    if control.output_drained.is_some() {
        // Save buffered bytes for a closed tab. Leave the callback available
        // for recovery if the consumer panics.
        io.pty_reader
            .drain_buffered_async(control.wake, &*io.tee_read)
            .await;
    }
    if let Some(notify) = control.output_drained.take() {
        notify(TerminalOutputEnd::Closed);
    }
}

fn should_pace_scroll(
    state: &TaskLoopState,
    reader: &mut PtyReader,
    control: &TaskControl<'_>,
) -> bool {
    !state.scroll_delay_left.is_zero()
        && state.read - state.offset + reader.buffered_output_len() < PARSE_SLICE
        && can_pace_scroll(
            reader,
            state.consumer_started,
            state.last_output,
            state.exit_drain_cutoff.is_some()
                || control.prefix.is_some()
                || !control.output_prefix.lock().is_empty(),
        )
}

fn commit_completed_offload(
    state: &mut TaskLoopState,
    io: &mut TaskIo<'_>,
    control: &TaskControl<'_>,
    completed: crate::offload::CompletedOffload,
) -> BatchOutcome {
    let pace_scroll = should_pace_scroll(state, &mut io.pty_reader, control);
    let mut batch = BatchOutcome::default();
    let before = io.terminal.pane.scroll_generation();
    state.processor.complete_offload(
        TerminalAccess::Worker(&mut io.terminal),
        completed,
        &mut batch.effects,
    );
    batch.pace_scroll = pace_scroll && io.terminal.pane.pace_scroll_since(before);
    apply_pty_text_area_resize(
        &mut io.terminal,
        io.pty_resize.as_ref(),
        io.name,
        &mut batch.effects,
    );
    io.input_mirror_publisher.publish(&io.terminal);
    // Resume parsing remaining buffered bytes, new PTY output, or EOF once
    // this offload finishes (sleeping a frame first if placement scrolled).
    batch.hit_budget = !state.processor.has_pending_offload();
    batch
}

fn commit_completed_host_kitty_file(
    io: &mut TaskIo<'_>,
    completed: crate::offload::CompletedOffload,
    slot: Option<HostCommandSlot>,
) -> BatchOutcome {
    let crate::offload::CompletedOffload::KittyFrameRender(frame) = completed else {
        unreachable!("host Kitty file offload can only run KittyFrameRender");
    };
    let mut batch = BatchOutcome::default();
    let mut file_effects = crate::graphics::finish_kitty_file_frame(
        &mut TerminalAccess::Exclusive(&mut io.terminal),
        frame,
    );
    let reply_bytes = std::mem::take(&mut file_effects.host_bytes);
    io.terminal
        .append_pty_replies(&mut batch.effects, reply_bytes);
    batch
        .effects
        .extend_in_pty_order(file_effects, &mut io.terminal.pane.pending_clipboard_read);
    let mut report_effects = TerminalEffects::default();
    drain_host_reports(&mut io.terminal.pane, &mut report_effects);
    batch
        .effects
        .extend_in_pty_order(report_effects, &mut io.terminal.pane.pending_clipboard_read);
    io.input_mirror_publisher.publish(&io.terminal);
    drop(slot);
    batch.hit_budget = true;
    batch
}

fn apply_pty_text_area_resize(
    terminal: &mut Terminal,
    pty_resize: Option<&PtyResize>,
    name: &str,
    effects: &mut TerminalEffects,
) {
    let Some(pty_resize) = pty_resize else {
        return;
    };
    if !std::mem::take(&mut effects.text_area_changed) {
        return;
    }
    let viewport = terminal.viewport();
    let geometry = PtyGeometry {
        cols: viewport.cols,
        rows: viewport.rows,
        cell_width: terminal.cell_width(),
        cell_height: terminal.cell_height(),
    };
    match pty_resize.resize_to(geometry) {
        Ok(()) => terminal.queue_resize_report(),
        Err(error) => warn!("could not resize PTY for {name}: {error}"),
    }
}

const MAX_HOST_COMMANDS_PER_SLICE: usize = 64;

#[derive(Clone, Copy)]
enum HostCommandDrain {
    /// No host commands were executed.
    Idle,
    /// One or more host commands ran and the queue is now empty.
    Drained,
    /// Host commands ran until hitting the per-turn budget while more remain.
    HitBudget,
    /// Remaining queued commands are waiting on an in-flight offload.
    BlockedOnOffload,
}

enum PopHostCommand {
    Empty,
    BlockedOnOffload,
    Command(HostCommand),
}

fn apply_host_command_drain(
    batch: &mut BatchOutcome,
    drain: HostCommandDrain,
) {
    match drain {
        HostCommandDrain::Idle | HostCommandDrain::Drained => {}
        HostCommandDrain::HitBudget => batch.hit_budget = true,
        HostCommandDrain::BlockedOnOffload => batch.host_commands_blocked = true,
    }
}

fn pop_host_command(
    control: &TaskControl<'_>,
    defer_kitty_files: bool,
) -> PopHostCommand {
    if !control.host_commands_pending.load(Ordering::Acquire) {
        return PopHostCommand::Empty;
    }
    let mut queue = control.host_commands.lock();
    if queue.is_empty() {
        control
            .host_commands_pending
            .store(false, Ordering::Release);
        return PopHostCommand::Empty;
    }
    // While an offload owns the single in-flight slot (or while reserving a
    // PTY slice between queued Kitty frame renders), let non-Kitty commands
    // drain in FIFO order while keeping Kitty file replies and denials
    // strictly ordered.
    let idx = if defer_kitty_files {
        queue.iter().position(|cmd| !cmd.is_kitty_file_command())
    } else {
        Some(0)
    };
    let Some(idx) = idx else {
        return PopHostCommand::BlockedOnOffload;
    };
    let command = queue.remove(idx).expect("checked index");
    if queue.is_empty() {
        control
            .host_commands_pending
            .store(false, Ordering::Release);
    }
    PopHostCommand::Command(command)
}

fn drain_host_commands(
    state: &mut TaskLoopState,
    io: &mut TaskIo<'_>,
    control: &TaskControl<'_>,
    deadline: Instant,
    effects: &mut TerminalEffects,
) -> HostCommandDrain {
    let mut executed = 0usize;
    while !control.stop.load(Ordering::Acquire) {
        if executed > 0 && (executed >= MAX_HOST_COMMANDS_PER_SLICE || Instant::now() >= deadline) {
            return if control.host_commands_pending.load(Ordering::Acquire) {
                HostCommandDrain::HitBudget
            } else {
                HostCommandDrain::Drained
            };
        }
        let defer_kitty_files =
            state.in_flight_offload.is_some() || state.parse_pty_before_kitty_file;
        let command = match pop_host_command(control, defer_kitty_files) {
            PopHostCommand::Empty => {
                return if executed > 0 {
                    HostCommandDrain::Drained
                } else {
                    HostCommandDrain::Idle
                };
            }
            PopHostCommand::BlockedOnOffload => return HostCommandDrain::BlockedOnOffload,
            PopHostCommand::Command(command) => command,
        };
        executed += 1;
        let outcome = execute_host_command(
            &mut io.terminal,
            io.pty_resize.as_ref(),
            io.name,
            command,
            effects,
        );
        let mut report_effects = TerminalEffects::default();
        drain_host_reports(&mut io.terminal.pane, &mut report_effects);
        effects.extend_in_pty_order(report_effects, &mut io.terminal.pane.pending_clipboard_read);
        io.input_mirror_publisher.publish(&io.terminal);
        if let Some(reply) = outcome.reply {
            reply.deliver();
        }
        if let Some(HostKittyFileOffload { job, slot }) = outcome.offload {
            state.in_flight_offload = Some(InFlightOffload::spawn(
                Box::new(crate::offload::OffloadJob::KittyFrameRender(job)),
                Arc::clone(control.stop),
                OffloadOrigin::HostKittyFile { slot },
            ));
            // Keep draining any runnable non-Kitty commands in the remaining
            // slice budget before sleeping on the frame offload.
        }
    }
    HostCommandDrain::Drained
}

fn advance_exit_drain_cutoff(
    state: &mut TaskLoopState,
    reader: &mut PtyReader,
    control: &TaskControl<'_>,
    now: Instant,
) {
    // Cut off incoming bytes even while the parser has accepted work left.
    if control.output_drained.is_some()
        && reader.advance_exit_drain(state.consumer_started, state.last_output, false, now)
    {
        state.exit_drain_cutoff = Some(PtyOutputEnd::DrainTimeout);
    }
}

fn advance_output_prefix(
    control: &mut TaskControl<'_>,
    reader: &mut PtyReader,
    cutoff: Option<PtyOutputEnd>,
) {
    loop {
        if control.prefix.is_none()
            && let Some(request) = control.output_prefix.lock().pop_front()
        {
            *control.prefix = Some(OutputPrefix {
                request,
                remaining: reader.buffered_output_len(),
            });
        }
        let end = completed_prefix_end(control.prefix, reader, cutoff);
        if !finish_output_prefix(control.prefix, end) {
            break;
        }
    }
}

fn process_batch(
    state: &mut TaskLoopState,
    io: &mut TaskIo<'_>,
    control: &mut TaskControl<'_>,
    batch_started: Instant,
) -> BatchOutcome {
    io.pty_reader.clear_pending();
    let mut batch = BatchOutcome::default();
    advance_exit_drain_cutoff(state, &mut io.pty_reader, control, batch_started);
    let batch_deadline = batch_started + TERMINAL_BATCH_TIME_BUDGET;
    let host_deadline = batch_started + (TERMINAL_BATCH_TIME_BUDGET / 2);
    let mut budget = BatchBudget::new(batch_deadline, 4096, false);
    budget.allow_async_offload = true;
    let mut host_commands_hit_budget = false;
    let mut host_commands_ran = false;
    while !control.stop.load(Ordering::Acquire) {
        advance_output_prefix(control, &mut io.pty_reader, state.exit_drain_cutoff);
        if !host_commands_hit_budget {
            match drain_host_commands(state, io, control, host_deadline, &mut batch.effects) {
                HostCommandDrain::Idle => {}
                HostCommandDrain::Drained => {
                    host_commands_ran = true;
                }
                HostCommandDrain::HitBudget => {
                    // Continue through one PTY parse slice before yielding so
                    // sustained host commands cannot starve PTY output.
                    host_commands_ran = true;
                    host_commands_hit_budget = true;
                    batch.hit_budget = true;
                }
                HostCommandDrain::BlockedOnOffload => {
                    if state.in_flight_offload.is_some() {
                        batch.host_commands_blocked = true;
                        break;
                    }
                    // Only Kitty file commands remain and we are reserving a
                    // PTY slice before starting the next Kitty file offload.
                }
            }
            if state.in_flight_offload.is_some() {
                break;
            }
        }
        if state.offset == state.read && !state.processor.has_pending_work() {
            match read_pty_chunk(state, io, control) {
                ReadOutcome::Read => {}
                ReadOutcome::Retry => continue,
                ReadOutcome::Empty(end) => {
                    if std::mem::take(&mut state.parse_pty_before_kitty_file)
                        && control.host_commands_pending.load(Ordering::Acquire)
                    {
                        // No PTY output was waiting; immediately resume the
                        // deferred Kitty file commands.
                        continue;
                    }
                    batch.drained = end;
                    break;
                }
            }
        }
        // We are about to parse a PTY slice, satisfying the interleave bound
        // before any subsequent Kitty file offload.
        state.parse_pty_before_kitty_file = false;
        // If an expensive host command (such as a large scrollback reflow)
        // consumed the batch deadline, reserve a minimum fresh parsing slice
        // so PTY processing still makes forward progress before yielding.
        if host_commands_ran && Instant::now() >= batch_deadline {
            budget = BatchBudget::new(
                Instant::now() + (TERMINAL_BATCH_TIME_BUDGET / 4),
                4096,
                false,
            );
            budget.allow_async_offload = true;
            host_commands_hit_budget = true;
            host_commands_ran = false;
        }
        // Animate small scrolls, then catch up until the stream runs dry.
        budget.pace_scroll = should_pace_scroll(state, &mut io.pty_reader, control);
        let before = io.terminal.pane.scroll_generation();
        state.offset += state.processor.process_into(
            TerminalAccess::Worker(&mut io.terminal),
            &state.buf[state.offset..state.read.min(state.offset + PARSE_SLICE)],
            Some(&mut budget),
            &mut batch.effects,
        );
        batch.pace_scroll = budget.pace_scroll && io.terminal.pane.pace_scroll_since(before);
        apply_pty_text_area_resize(
            &mut io.terminal,
            io.pty_resize.as_ref(),
            io.name,
            &mut batch.effects,
        );
        // Publish input state after each slice so wait-free key and mouse
        // readers see mode and prompt changes without waiting for the batch
        // and before any batch effects wake the window thread.
        io.input_mirror_publisher.publish(&io.terminal);
        // Encoding can take most of a batch. Deliver these replies before
        // collecting more clipboard text.
        if state.processor.has_pending_offload() {
            break;
        }
        if host_commands_hit_budget
            || batch
                .effects
                .clipboard_replies
                .iter()
                .any(crate::io::clipboard::ClipboardReply::needs_encoding)
            || budget.exhausted()
            || batch.pace_scroll
        {
            batch.hit_budget = true;
            break;
        }
    }
    batch
}

fn completed_prefix_end(
    prefix: &Option<OutputPrefix>,
    reader: &PtyReader,
    cutoff: Option<PtyOutputEnd>,
) -> Option<PtyOutputEnd> {
    prefix
        .as_ref()
        .filter(|prefix| prefix.remaining == 0)
        .and_then(|_| reader.output_end().or(cutoff))
}

enum ReadOutcome {
    Read,
    Retry,
    Empty(Option<PtyOutputEnd>),
}

fn read_pty_chunk(
    state: &mut TaskLoopState,
    io: &mut TaskIo<'_>,
    control: &mut TaskControl<'_>,
) -> ReadOutcome {
    if state.read != 0 {
        state.last_output = Instant::now();
    }
    // An empty read proves the output is drained only if the pump had
    // already ended before the read.
    let end = io.pty_reader.output_end();
    let read_limit = control.prefix.as_ref().map_or(state.buf.len(), |prefix| {
        prefix.remaining.min(state.buf.len())
    });
    state.read = io.pty_reader.read(&mut state.buf[..read_limit]);
    state.offset = 0;
    if state.read == 0 {
        if control.output_drained.is_some()
            && end.is_none()
            && io.pty_reader.advance_exit_drain(
                state.consumer_started,
                state.last_output,
                true,
                Instant::now(),
            )
        {
            // The pump can still commit staged bytes after the cutoff.
            state.exit_drain_cutoff = Some(PtyOutputEnd::DrainTimeout);
            return ReadOutcome::Retry;
        }
        state.scroll_delay_left = SCROLL_PACING_LIMIT;
        return if finish_output_prefix(control.prefix, end) {
            ReadOutcome::Retry
        } else {
            ReadOutcome::Empty(end)
        };
    }
    trace!("Read {} bytes from PTY", state.read);
    (io.tee_read)(&state.buf[..state.read]);
    if let Some(prefix) = control.prefix.as_mut() {
        prefix.remaining -= state.read;
    }
    let end = completed_prefix_end(control.prefix, &io.pty_reader, state.exit_drain_cutoff);
    finish_output_prefix(control.prefix, end);
    ReadOutcome::Read
}

fn publish_and_drain_host(
    state: &mut TaskLoopState,
    io: &mut TaskIo<'_>,
    batch: &mut BatchOutcome,
    expiry_now: Instant,
) -> (Option<Instant>, bool) {
    if batch.drained.is_some() {
        let effects = state
            .processor
            .finish_input_with_access(TerminalAccess::Worker(&mut io.terminal));
        batch
            .effects
            .extend_in_pty_order(effects, &mut io.terminal.pane.pending_clipboard_read);
        apply_pty_text_area_resize(
            &mut io.terminal,
            io.pty_resize.as_ref(),
            io.name,
            &mut batch.effects,
        );
        io.input_mirror_publisher.publish(&io.terminal);
    }
    deliver_batch(io, std::mem::take(&mut batch.effects));
    let mut host_effects = TerminalEffects::default();
    io.terminal.pane.flush_palette_rows();
    publish_terminal_snapshot_at(&mut io.terminal, &mut io.snapshot_publisher, Instant::now());
    // Host changes can wake the task without any new PTY output.
    drain_host_reports(&mut io.terminal.pane, &mut host_effects);
    let deadline = next_wake_deadline(&mut state.processor, &mut io.terminal, expiry_now);
    io.input_mirror_publisher.publish(&io.terminal);
    let search_pending = io.terminal.search().scan_pending();
    deliver_batch(io, host_effects);
    (deadline, search_pending)
}

fn deliver_batch(
    io: &TaskIo<'_>,
    mut effects: TerminalEffects,
) {
    if !effects.is_empty() {
        effects.encode_clipboard_replies();
        (io.deliver_effects)(effects);
    }
}

async fn sleep_until_next_wake(
    state: &mut TaskLoopState,
    reader: &PtyReader,
    control: &mut TaskControl<'_>,
    batch: &BatchOutcome,
    wake_deadline: Option<Instant>,
    search_pending: bool,
) -> Option<CompletedInFlightOffload> {
    let yield_turn = (batch.hit_budget || search_pending) && !batch.pace_scroll;
    let wait_deadline = if batch.hit_budget || search_pending {
        if batch.pace_scroll {
            // Count the whole frame against the burst limit, even when a
            // wake interrupts the wait.
            state.scroll_delay_left -= SCROLL_FRAME_TIME;
            let frame_deadline = Instant::now() + SCROLL_FRAME_TIME;
            Some(wake_deadline.map_or(frame_deadline, |deadline| deadline.min(frame_deadline)))
        } else if state.in_flight_offload.is_none() {
            tokio::task::yield_now().await;
            return None;
        } else {
            None
        }
    } else {
        let drain_deadline = control.output_drained.as_ref().and_then(|_| {
            if state.in_flight_offload.is_some() {
                reader.next_active_exit_drain_deadline(state.consumer_started, state.last_output)
            } else {
                reader.next_exit_drain_deadline(state.consumer_started, state.last_output)
            }
        });
        let prefix_deadline = control
            .prefix
            .as_ref()
            .map(|prefix| prefix.request.deadline);
        wake_deadline
            .into_iter()
            .chain(drain_deadline)
            .chain(prefix_deadline)
            .min()
    };

    let notified = control.wake.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if control.stop.load(Ordering::Acquire)
        || (!yield_turn
            && !batch.host_commands_blocked
            && control.host_commands_pending.load(Ordering::Acquire))
    {
        return None;
    }

    if let Some(offload) = state.in_flight_offload.as_mut() {
        let result = tokio::select! {
            biased;
            result = &mut offload.handle => Some(result),
            _ = async {
                if yield_turn {
                    tokio::task::yield_now().await;
                } else if let Some(deadline) = wait_deadline {
                    let _ = tokio::time::timeout_at(deadline.into(), &mut notified).await;
                } else {
                    notified.await;
                }
            } => None,
        };
        if let Some(result) = result {
            let mut finished = state.in_flight_offload.take().expect("checked in_flight");
            return match result {
                Ok(Some(completed)) => Some(CompletedInFlightOffload {
                    origin: finished.origin.take().expect("origin present"),
                    completed,
                }),
                Ok(None) => None,
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(_) => None,
            };
        }
        return None;
    }

    if let Some(deadline) = wait_deadline {
        let _ = tokio::time::timeout_at(deadline.into(), &mut notified).await;
    } else {
        notified.await;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    #[cfg(unix)]
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use parking_lot::Mutex;
    #[cfg(unix)]
    use pty_pipe41::PtyGeometry;
    use pty_pipe41::PtyOutputEnd;
    #[cfg(unix)]
    use pty_pipe41::test_support::TEST_GEOMETRY;
    use pty_pipe41::test_support::reader_with_ended_output;

    use crate::TerminalProcessor;
    use crate::processing::BatchBudget;
    use crate::processing::TerminalAccess;
    use crate::test_support::TestTerm;

    #[cfg(unix)]
    fn spawn_shell(
        geometry: PtyGeometry,
        script: &str,
        data_thread: impl Into<pty_pipe41::ConsumerWake>,
    ) -> (
        pty_pipe41::Pty,
        pty_pipe41::PtyWriter,
        pty_pipe41::PtyReader,
    ) {
        use pty_pipe41::LaunchCommand;
        use pty_pipe41::PtyLaunchOptions;

        pty_pipe41::Pty::spawn_with_options(
            1_u64,
            geometry,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    script.into(),
                ])),
                ..PtyLaunchOptions::default()
            },
            data_thread,
            |_, _| {},
        )
        .unwrap()
    }

    #[cfg(unix)]
    fn wait_for(
        description: &str,
        mut ready: impl FnMut() -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "{description}");
            thread::park_timeout(Duration::from_millis(1));
        }
    }

    #[cfg(unix)]
    fn spawn_shell_buffered(
        script: &str,
        min_buffered: usize,
    ) -> (
        pty_pipe41::Pty,
        pty_pipe41::PtyWriter,
        pty_pipe41::PtyReader,
    ) {
        let (pty, writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            script,
            Arc::new(OnceLock::from(thread::current())),
        );
        wait_for("PTY did not buffer the test input", || {
            reader.buffered_output_len() >= min_buffered
        });
        (pty, writer, reader)
    }

    fn test_task_io<'a>(
        mut terminal: crate::Terminal,
        pty_reader: pty_pipe41::PtyReader,
        snapshot_ready: &'a (dyn Fn() + Send + Sync),
    ) -> (super::TaskIo<'a>, crate::TermSnapshotOutput) {
        let (snapshot_publisher, output) = crate::terminal_snapshot_buffer(&mut terminal);
        let (input_mirror_publisher, _) = crate::input_mirror_channel(&terminal);
        let io = super::TaskIo {
            name: "test",
            terminal,
            pty_reader,
            pty_resize: None,
            snapshot_publisher,
            input_mirror_publisher,
            snapshot_ready,
            tee_read: Box::new(|_| {}),
            deliver_effects: Box::new(|_| {}),
        };
        (io, output)
    }

    fn test_worker_spec(
        name: &str,
        mut terminal: crate::Terminal,
        pty_reader: pty_pipe41::PtyReader,
    ) -> (crate::TerminalTaskSpec, crate::TermSnapshotOutput) {
        let (snapshot_publisher, output) = crate::terminal_snapshot_buffer(&mut terminal);
        let (input_mirror_publisher, _) = crate::input_mirror_channel(&terminal);
        let spec = crate::TerminalTaskSpec {
            name: name.into(),
            terminal,
            pty_reader,
            pty_resize: None,
            snapshot_publisher,
            input_mirror_publisher,
            snapshot_ready: Box::new(|| {}),
            tee_read: Box::new(|_| {}),
            deliver_effects: Box::new(|_| {}),
            output_drained: Box::new(|_| {}),
        };
        (spec, output)
    }

    fn run_task(
        mut io: super::TaskIo<'_>,
        stop: &Arc<AtomicBool>,
        mut output_drained: Option<Box<dyn FnOnce(crate::TerminalOutputEnd) + Send>>,
    ) -> crate::Terminal {
        let host_commands_pending = AtomicBool::new(false);
        let host_commands = Mutex::default();
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &Arc::default(),
                    stop,
                    output_prefix: &Mutex::default(),
                    prefix: &mut None,
                    output_drained: &mut output_drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));
        io.terminal
    }

    #[cfg(unix)]
    #[test]
    fn worker_delivers_approval_before_the_reply_waiting_behind_it() {
        let (_pty, _writer, reader) = spawn_shell_buffered(
            "printf '\\033[5n\\033]52;c;?\\007\\033[6n'",
            b"\x1b[5n\x1b]52;c;?\x07\x1b[6n".len(),
        );

        let mut terminal = TestTerm::new_80x24().inner;
        terminal.pane.protocol.feature_permissions.clipboard.read = config41::PermissionPolicy::Ask;
        let stop = Arc::new(AtomicBool::new(false));
        let replies = Arc::new(Mutex::new(Vec::new()));
        let delivered = replies.clone();
        let on_ready = || stop.store(true, Ordering::Release);
        let (mut io, _) = test_task_io(terminal, reader, &on_ready);
        io.deliver_effects = Box::new(move |effects| {
            delivered
                .lock()
                .push((effects.host_bytes, effects.clipboard_requests.len()));
            // Drop the approval to deny it. The host-report drain must then
            // deliver the cursor report without another PTY read.
            drop(effects.clipboard_requests);
        });
        run_task(io, &stop, None);
        assert_eq!(
            *replies.lock(),
            [(b"\x1b[0n".to_vec(), 1), (b"\x1b[1;1R".to_vec(), 0)]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_completed_clipboard_read_does_not_drop_a_repeat() {
        let (pty, _writer, _reader) = spawn_shell(
            TEST_GEOMETRY,
            "exec cat",
            Arc::new(OnceLock::from(thread::current())),
        );
        let foreground = pty.foreground();
        let group = foreground.process_group().unwrap();
        let mut term = TestTerm::new_80x24();
        term.pane.clipboard = clip41::Clipboard::in_memory();
        term.pane
            .clipboard
            .set(clip41::ClipboardKind::Clipboard, &"x".repeat(64 * 1024));
        term.pane.protocol.feature_permissions.clipboard.read = config41::PermissionPolicy::Ask;
        term.process(b"A\x1b]52;c;?\x07");
        term.effects
            .clipboard_requests
            .pop()
            .unwrap()
            .approve(Some((foreground, group)), |_| {})
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_after_drain = stop.clone();
        let (send, received) = mpsc::channel();
        let (mut io, mut output) = test_task_io(
            term.inner,
            reader_with_ended_output(b"\x1b[3b", PtyOutputEnd::Eof),
            &|| {},
        );
        io.deliver_effects = Box::new(move |effects| {
            send.send(effects.clipboard_replies).unwrap();
        });
        run_task(
            io,
            &stop,
            Some(Box::new(move |_| {
                stop_after_drain.store(true, Ordering::Release)
            })),
        );
        let replies = received.try_recv().unwrap();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].is_guarded() && !replies[0].needs_encoding());
        output.update();
        assert_eq!(output.read().rows[0].cells[..4], ["A", "A", "A", "A"]);
    }

    #[test]
    fn fifth_kitty_download_in_a_batch_replies_busy_across_parse_slices() {
        use std::fmt::Write;

        let mut input = b"\x1b]5113;ac=send;id=test\x07".to_vec();
        let mut expected = "\x1b]5113;ac=status;id=test;st=T0s=\x1b\\".to_owned();
        for (slice, byte) in (b'a'..=b'e').enumerate() {
            input.resize(input.len().max(slice * super::PARSE_SLICE), 0);
            let name = BASE64.encode([byte]);
            input.extend_from_slice(
                format!(
                    "\x1b]5113;ac=file;id=test;fid={byte};n={name}\x07\x1b]5113;ac=end_data;\
                     id=test;fid={byte};d={name}\x07"
                )
                .as_bytes(),
            );
            write!(
                expected,
                "\x1b]5113;ac=status;id=test;fid={byte};st=U1RBUlRFRA==\x1b\\\x1b]5113;ac=status;\
                 id=test;fid={byte};st={}\x1b\\",
                if byte == b'e' {
                    "RUJVU1k="
                } else {
                    "T0s=;sz=1"
                },
            )
            .unwrap();
        }

        let (mut io, _) = test_task_io(
            TestTerm::new_80x24().inner,
            reader_with_ended_output(&input, PtyOutputEnd::Eof),
            &|| {},
        );
        let host_commands_pending = AtomicBool::new(false);
        let host_commands = Mutex::default();
        let mut control = super::TaskControl {
            wake: &Arc::default(),
            stop: &Arc::default(),
            output_prefix: &Mutex::default(),
            prefix: &mut None,
            output_drained: &mut None,
            host_commands_pending: &host_commands_pending,
            host_commands: &host_commands,
        };
        let start = Instant::now();
        let mut state = super::TaskLoopState::new(start);
        let batch = super::process_batch(
            &mut state,
            &mut io,
            &mut control,
            start + Duration::from_secs(5),
        );
        assert_eq!(batch.drained, Some(PtyOutputEnd::Eof));
        let batch = batch.effects;
        assert_eq!(batch.host_bytes, expected.as_bytes());
        assert_eq!(batch.dropped_iterm_downloads, 1);
        let downloads: Vec<_> = batch
            .iterm_downloads
            .iter()
            .map(|download| download.bytes.as_slice())
            .collect();
        assert_eq!(downloads, [b"a", b"b", b"c", b"d"]);
    }

    #[test]
    fn parser_worker_decodes_a_large_single_part_upload() {
        let runtime = crate::thread::parser_runtime().unwrap();
        runtime
            .block_on(runtime.spawn(async {
                let term = Mutex::new(TestTerm::new_80x24().inner);
                let mut processor = TerminalProcessor::new();
                let pixels = vec![42; 4096];
                let input = format!(
                    "\x1b_Ga=t,f=32,s=32,v=32,i=7;{}\x1b\\",
                    BASE64.encode(&pixels)
                );
                for slice in input.as_bytes().chunks(super::PARSE_SLICE) {
                    let (consumed, _) =
                        processor.process(TerminalAccess::Worker(&mut term.lock()), slice, None);
                    assert_eq!(consumed, slice.len());
                }
                assert_eq!(
                    term.lock().kitty_images().get(7).unwrap().frames[0].pixels,
                    pixels
                );
            }))
            .unwrap();
    }

    #[test]
    fn idle_worker_wakes_for_unfinished_files_and_strings() {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut processor = TerminalProcessor::new();
        let start = Instant::now();
        processor.process_bytes(
            &mut terminal,
            b"\x1b]5113;id=test;ac=send;q=2\x07\x1b]5113;id=test;ac=file;fid=1;n=YQ==\x07",
        );
        let file_deadline = terminal.pane.protocol.kitty_transfers.deadline().unwrap();
        processor.process_bytes(&mut terminal, b"\x1b]2;unfinished");
        let first = super::next_wake_deadline(&mut processor, &mut terminal, start);
        assert_eq!(first, Some(file_deadline));
        let next = super::next_wake_deadline(&mut processor, &mut terminal, file_deadline);
        assert_eq!(terminal.pane.protocol.kitty_transfers.deadline(), None);
        if let Some(next) = next {
            assert!(next > file_deadline);
            assert_eq!(
                super::next_wake_deadline(&mut processor, &mut terminal, next),
                None
            );
        }
        processor.process_bytes(&mut terminal, b"hidden\x07");
        assert!(terminal.pane.metadata.current_title.is_none());
    }

    #[test]
    fn worker_delivers_a_large_osc52_reply_in_pty_order() {
        let mut terminal = TestTerm::new_80x24().inner;
        terminal.pane.clipboard = clip41::Clipboard::in_memory();
        let text = "\u{e9}a".repeat(256 * 1024) + "b";
        terminal
            .pane
            .clipboard
            .set(clip41::ClipboardKind::Clipboard, &text);
        terminal.pane.protocol.feature_permissions.clipboard.read =
            config41::PermissionPolicy::Allow;
        terminal.pane.protocol.feature_permissions.clipboard.write =
            config41::PermissionPolicy::Allow;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_after_drain = stop.clone();
        let replies = Arc::new(Mutex::new(Vec::new()));
        let delivered = replies.clone();
        let (mut io, _) = test_task_io(
            terminal,
            reader_with_ended_output(
                b"\x1b[5n\x1b]52;c;?\x07\x1b[6n\x1b]52;c;bmV3\x07\x1b]52;c;?\x07",
                pty_pipe41::PtyOutputEnd::Eof,
            ),
            &|| {},
        );
        io.deliver_effects = Box::new(move |effects| {
            assert!(effects.clipboard_replies.is_empty());
            delivered.lock().extend(effects.host_bytes);
        });
        run_task(
            io,
            &stop,
            Some(Box::new(move |end| {
                assert_eq!(
                    end,
                    crate::TerminalOutputEnd::Pty(pty_pipe41::PtyOutputEnd::Eof)
                );
                stop_after_drain.store(true, Ordering::Release);
            })),
        );
        let replies = replies.lock();
        let encoded = replies
            .strip_prefix(b"\x1b[0n\x1b]52;c;")
            .unwrap()
            .strip_suffix(b"\x1b\\\x1b[1;1R\x1b]52;c;bmV3\x1b\\")
            .unwrap();
        assert_eq!(BASE64.decode(encoded).unwrap(), text.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn idle_task_drains_reports_after_clipboard_approval_or_denial() {
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        use crate::TerminalEffects;

        let (pty, _writer, _reader) = spawn_shell(
            TEST_GEOMETRY,
            "exec cat",
            Arc::new(OnceLock::from(std::thread::current())),
        );
        let foreground = pty.foreground();
        let group = foreground.process_group().unwrap();

        let text = "approved".repeat(64 * 1024);
        for approved_group in [Some(group), None, Some(group.wrapping_add(1))] {
            let mut terminal = TestTerm::new_80x24().inner;
            terminal.pane.clipboard = clip41::Clipboard::in_memory();
            terminal
                .pane
                .clipboard
                .set(clip41::ClipboardKind::Clipboard, &text);
            terminal.pane.protocol.feature_permissions.clipboard.read =
                config41::PermissionPolicy::Ask;
            let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
            let (input_mirror_publisher, _) = crate::input_mirror_channel(&terminal);
            let reader = reader_with_ended_output(
                b"\x1b[5n\x1b]52;c;?\x07\x1b[6n",
                pty_pipe41::PtyOutputEnd::Eof,
            );
            let stop = Arc::new(AtomicBool::new(false));
            let effects = Arc::new(Mutex::new(VecDeque::<TerminalEffects>::new()));
            let delivered = effects.clone();
            let stop_after_reply = stop.clone();
            let deliver = move |batch: TerminalEffects| {
                if batch.clipboard_requests.is_empty() {
                    stop_after_reply.store(true, Ordering::Release);
                }
                delivered.lock().push_back(batch);
            };
            crate::thread::parser_runtime().unwrap().block_on(async {
                let wake = Arc::default();
                let output_prefix = Mutex::default();
                let mut prefix = None;
                let mut drained = None;
                let host_commands_pending = AtomicBool::new(false);
                let host_commands = Mutex::default();
                let mut io = super::TaskIo {
                    name: "test",
                    terminal,
                    pty_reader: reader,
                    pty_resize: None,
                    snapshot_publisher: publisher,
                    input_mirror_publisher,
                    snapshot_ready: &|| {},
                    tee_read: Box::new(|_| {}),
                    deliver_effects: Box::new(deliver),
                };
                let mut task = pin!(super::run_terminal_task(
                    &mut io,
                    super::TaskControl {
                        wake: &wake,
                        stop: &stop,
                        output_prefix: &output_prefix,
                        prefix: &mut prefix,
                        output_drained: &mut drained,
                        host_commands_pending: &host_commands_pending,
                        host_commands: &host_commands,
                    },
                ));
                assert!(
                    poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let mut first = effects.lock().pop_front().unwrap();
                assert_eq!(first.host_bytes, b"\x1b[0n");
                assert!(first.clipboard_replies.is_empty());
                let approval = first.clipboard_requests.pop().unwrap();
                if let Some(group) = approved_group {
                    approval
                        .approve(Some((foreground.clone(), group)), |_| {})
                        .unwrap();
                } else {
                    drop(approval);
                }
                tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .expect("clipboard decision did not wake the idle terminal");
            });
            let reply = effects.lock().pop_front().unwrap();
            if approved_group == Some(group) {
                assert!(reply.host_bytes.is_empty());
                assert_eq!(reply.clipboard_replies.len(), 2);
                assert!(reply.clipboard_replies[0].is_guarded());
                let encoded = reply.clipboard_replies[0]
                    .bytes()
                    .strip_prefix(b"\x1b]52;c;")
                    .unwrap()
                    .strip_suffix(b"\x1b\\")
                    .unwrap();
                assert_eq!(BASE64.decode(encoded).unwrap(), text.as_bytes());
                assert!(!reply.clipboard_replies[1].is_guarded());
                assert_eq!(reply.clipboard_replies[1].bytes(), b"\x1b[1;1R");
            } else {
                assert_eq!(reply.host_bytes, b"\x1b[1;1R");
                assert!(reply.clipboard_replies.is_empty());
            }
        }
    }

    #[test]
    fn repeat_slices_keep_later_input_in_order() {
        let mut term = TestTerm::new_80x24();
        let mut reference = TestTerm::new_80x24();
        let data = b"x\x1b[9000b\x1b[5000bZ";
        reference.process(data);
        let terminal = Mutex::new(term.inner);
        let mut processor = TerminalProcessor::new();
        let mut offset = 0;
        let mut batches = 0;
        let start = Instant::now();
        while offset < data.len() || processor.has_pending_work() {
            let mut budget = BatchBudget::new(start + Duration::from_secs(1), 1024, false);
            let (consumed, _) = processor.process(
                TerminalAccess::Worker(&mut terminal.lock()),
                &data[offset..],
                Some(&mut budget),
            );
            offset += consumed;
            batches += 1;
            assert!(batches < 100, "processor did not advance");
        }
        assert!(batches > 1);
        term.inner = terminal.into_inner();
        assert_eq!(
            term.inner.pane.active.cursor.row,
            reference.inner.pane.active.cursor.row
        );
        assert_eq!(
            term.inner.pane.active.cursor.col,
            reference.inner.pane.active.cursor.col
        );
        assert!(
            term.inner
                .pane
                .active
                .grid
                .rows
                .iter()
                .zip(reference.inner.pane.active.grid.rows.iter())
                .all(|(row, expected)| row.cells() == expected.cells())
        );
    }

    #[test]
    fn buffer_switch_and_synchronized_output_do_not_pause_for_scroll_pacing() {
        let mut term = TestTerm::new(10, 2, 0, 16, 8);
        term.process(b"A\r\nB\r\nC\x1b[?4h");
        let before = term.inner.pane.scroll_generation();
        term.process(b"\x1b[?1049h");
        assert!(!term.inner.pane.pace_scroll_since(before));
        term.process(b"\x1b[?2026hA\r\nB\r\nC");
        assert_ne!(before, term.inner.pane.scroll_generation());
        assert!(!term.inner.pane.pace_scroll_since(before));
    }

    #[test]
    fn smooth_scroll_yields_after_a_line_scroll_in_live_batches() {
        let mut term = TestTerm::new(10, 2, 0, 16, 8);
        let mut processor = TerminalProcessor::new();
        let mut budget = BatchBudget::new(Instant::now() + Duration::from_secs(5), 4096, true);
        let input = b"\x1b[?4hA\r\nB\r\nC";
        let (used, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            input,
            Some(&mut budget),
        );
        assert_eq!(&input[used..], b"C");
        processor.process_bytes(&mut term.inner, &input[used..]);
        assert_eq!(term.row_text(1).trim_end(), "C");
    }

    #[test]
    fn smooth_scroll_yields_at_each_wrap_in_a_continuous_ascii_run() {
        let mut term = TestTerm::new(4, 2, 0, 16, 8);
        let mut processor = TerminalProcessor::new();
        let mut budget = BatchBudget::new(Instant::now() + Duration::from_secs(5), 4096, true);
        let mode = b"\x1b[?4h";
        let input = b"\x1b[?4habcdefghijklmnopqrst";
        let (first, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            input,
            Some(&mut budget),
        );
        assert_eq!(first, mode.len() + 9);
        assert_eq!(term.row_text(0), "efgh");
        assert_eq!(term.row_text(1), "i   ");
        assert_eq!(term.pane.scroll_generation(), 1);

        let (second, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            &input[first..],
            Some(&mut budget),
        );
        assert_eq!(second, 4);
        assert_eq!(term.row_text(0), "ijkl");
        assert_eq!(term.row_text(1), "m   ");
        assert_eq!(term.pane.scroll_generation(), 2);

        budget.pace_scroll = false;
        let (rest, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            &input[first + second..],
            Some(&mut budget),
        );
        assert_eq!(first + second + rest, input.len());
        assert_eq!(term.row_text(0), "mnop");
        assert_eq!(term.row_text(1), "qrst");
        assert_eq!(term.pane.scroll_generation(), 3);
    }

    #[test]
    fn smooth_scroll_yields_between_characters_in_mixed_text() {
        let mut term = TestTerm::new(4, 2, 0, 16, 8);
        let mut reference = TestTerm::new(4, 2, 0, 16, 8);
        let mut processor = TerminalProcessor::new();
        let mut budget = BatchBudget::new(Instant::now() + Duration::from_secs(5), 4096, true);
        let input = "\x1b[?4h\x1b[?2027habécdéfg界\u{301}hi🦀jklmn";
        let mut remaining = input.as_bytes();
        for (expected, scrolls) in [
            ("\x1b[?4h\x1b[?2027habécdéfg界", 1),
            ("\u{301}hi🦀", 1),
            ("jkl", 1),
            ("mn", 0),
        ] {
            let before = term.pane.scroll_generation();
            let (used, _) = processor.process(
                TerminalAccess::Exclusive(&mut term.inner),
                remaining,
                Some(&mut budget),
            );
            assert_eq!(&remaining[..used], expected.as_bytes());
            assert_eq!(term.pane.scroll_generation() - before, scrolls);
            remaining = &remaining[used..];
        }
        assert!(remaining.is_empty());
        reference.process(input.as_bytes());
        for row in 0..2 {
            assert_eq!(term.row_text(row), reference.row_text(row));
        }
    }

    #[cfg(unix)]
    #[test]
    fn live_smooth_scroll_paces_with_an_output_completion_callback() {
        let (_pty, _writer, reader) = spawn_shell_buffered(
            "printf '\\033[?4hA\\r\\nB\\r\\nC'; exec cat",
            b"\x1b[?4hA\r\nB\r\nC".len(),
        );

        let now = Instant::now();
        assert!(!super::can_pace_scroll(&reader, now, now, true));
        let mut terminal = TestTerm::new(10, 2, 0, 16, 8).inner;
        let (publisher, output) = crate::terminal_snapshot_buffer(&mut terminal);
        let (input_mirror_publisher, _) = crate::input_mirror_channel(&terminal);
        let snapshots = Mutex::new((output, None::<Instant>));
        let stop = Arc::new(AtomicBool::new(false));
        let on_ready = || {
            let (output, first_snapshot) = &mut *snapshots.lock();
            let snapshot = output.read();
            if let Some(first) = *first_snapshot {
                assert_eq!(snapshot.rows[1].cells[0], "C");
                assert!(first.elapsed() >= Duration::from_millis(16));
                stop.store(true, Ordering::Release);
            } else {
                assert_eq!(snapshot.rows[0].cells[0], "B");
                assert_eq!(snapshot.rows[1].cells[0], " ");
                *first_snapshot = Some(Instant::now());
            }
        };
        let io = super::TaskIo {
            name: "test",
            terminal,
            pty_reader: reader,
            pty_resize: None,
            snapshot_publisher: publisher,
            input_mirror_publisher,
            snapshot_ready: &on_ready,
            tee_read: Box::new(|_| {}),
            deliver_effects: Box::new(|_| {}),
        };
        run_task(
            io,
            &stop,
            Some(Box::new(|end| {
                assert_eq!(end, crate::TerminalOutputEnd::Closed)
            })),
        );
    }

    #[cfg(unix)]
    #[test]
    fn live_smooth_scroll_catches_up_after_its_delay_limit() {
        let (_pty, _writer, reader) = spawn_shell_buffered(
            "stty -opost; printf '\\033[?4h'; i=0; while [ \"$i\" -lt 4000 ]; do printf '\\n'; \
             i=$((i + 1)); done; printf Z; exec cat",
            b"\x1b[?4h".len() + 4001,
        );

        let (mut io, mut output) =
            test_task_io(TestTerm::new(10, 2, 0, 16, 8).inner, reader, &|| {});
        let host_commands_pending = AtomicBool::new(false);
        let host_commands = Mutex::default();
        let mut control = super::TaskControl {
            wake: &Arc::default(),
            stop: &Arc::default(),
            output_prefix: &Mutex::default(),
            prefix: &mut None,
            output_drained: &mut None,
            host_commands_pending: &host_commands_pending,
            host_commands: &host_commands,
        };
        let start = Instant::now();
        let mut state = super::TaskLoopState::new(start);
        let runtime = crate::thread::parser_runtime().unwrap();
        for _ in 0..4 {
            let batch = super::process_batch(
                &mut state,
                &mut io,
                &mut control,
                start + Duration::from_secs(5),
            );
            assert!(batch.pace_scroll);
            runtime.block_on(super::sleep_until_next_wake(
                &mut state,
                &io.pty_reader,
                &mut control,
                &batch,
                None,
                false,
            ));
        }
        assert!(state.scroll_delay_left.is_zero());
        let mut batch = super::process_batch(
            &mut state,
            &mut io,
            &mut control,
            start + Duration::from_secs(5),
        );
        assert!(!batch.pace_scroll);
        super::publish_and_drain_host(&mut state, &mut io, &mut batch, Instant::now());
        output.update();
        assert_eq!(output.read().rows[1].cells[0], "Z");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_batch_yields_at_the_deadline_and_resumes_pending_output() {
        let mut terminal = TestTerm::new_80x24().inner;
        let start = Instant::now();
        let mut state = super::TaskLoopState::new(start);
        let mut budget = BatchBudget::new(start, 4096, false);
        budget.expire_after_checks(1);
        state.processor.process(
            TerminalAccess::Exclusive(&mut terminal),
            b"x\x1b[2b",
            Some(&mut budget),
        );
        assert!(state.processor.has_pending_work());

        let (mut io, _) = test_task_io(
            terminal,
            reader_with_ended_output(b"Z", PtyOutputEnd::Eof),
            &|| {},
        );
        let host_commands_pending = AtomicBool::new(false);
        let host_commands = Mutex::default();
        let mut control = super::TaskControl {
            wake: &Arc::default(),
            stop: &Arc::default(),
            output_prefix: &Mutex::default(),
            prefix: &mut None,
            output_drained: &mut None,
            host_commands_pending: &host_commands_pending,
            host_commands: &host_commands,
        };
        let expired = start - super::TERMINAL_BATCH_TIME_BUDGET;
        let batch = super::process_batch(&mut state, &mut io, &mut control, expired);
        assert!(batch.hit_budget);
        assert!(state.processor.has_pending_work());
        assert_eq!(
            io.terminal.pane.active.grid.rows[0].cells[..4],
            ["x", " ", " ", " "]
        );

        super::process_batch(&mut state, &mut io, &mut control, Instant::now());
        assert!(!state.processor.has_pending_work());
        assert_eq!(
            io.terminal.pane.active.grid.rows[0].cells[..4],
            ["x", "x", "x", "Z"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn worker_failure_reports_an_incomplete_output_end() {
        let worker = crate::TerminalThread::new();
        let (pty, mut writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf output; exec cat",
            worker.wake.clone(),
        );
        wait_for("PTY did not buffer the prefix", || {
            reader.buffered_output_len() > 0
        });
        let (prefix_done, prefixes) = mpsc::channel();
        for request in 1..=2 {
            let prefix_done = prefix_done.clone();
            worker.drain_output_prefix(Duration::from_secs(5), move |result| {
                prefix_done.send((request, result)).unwrap();
            });
        }
        let (done, end) = mpsc::channel();
        let disable_input = writer.input_shutdown_handle();
        let (mut spec, _) =
            test_worker_spec("terminal-failure-test", TestTerm::new_80x24().inner, reader);
        spec.tee_read = Box::new(|_| panic!("output consumer failed"));
        spec.output_drained = Box::new(move |end| {
            if end == crate::TerminalOutputEnd::WorkerFailed {
                disable_input.stop();
            }
            done.send(end).unwrap();
        });
        worker.spawn(spec).unwrap();
        assert_eq!(
            end.recv_timeout(Duration::from_secs(5)).unwrap(),
            crate::TerminalOutputEnd::WorkerFailed
        );
        assert!(worker.has_failed());
        for request in 1..=2 {
            assert_eq!(
                prefixes.recv_timeout(Duration::from_secs(5)).unwrap(),
                (request, Err(pty_pipe41::PtyOutputEnd::ReadFailed))
            );
        }
        worker.drain_output_prefix(Duration::from_secs(5), move |result| {
            prefix_done.send((3, result)).unwrap();
        });
        assert_eq!(
            prefixes.try_recv().unwrap(),
            (3, Err(pty_pipe41::PtyOutputEnd::ReadFailed))
        );
        assert_eq!(
            writer.write(b"hidden input").unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        drop(pty);
    }

    fn close_with_buffered_output(panic_on_tail: bool) -> (crate::TerminalOutputEnd, bool) {
        let worker = crate::TerminalThread::new();
        let mut bytes = vec![0; super::MAX_READ_CHUNK];
        bytes.push(b'Z');
        let (first_read, started) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let paused = Mutex::new(paused);
        let (done, drained) = mpsc::channel();
        let tail_received = Arc::new(AtomicBool::new(false));
        let received = tail_received.clone();
        let (mut spec, _) = test_worker_spec(
            "terminal-buffered-close-test",
            TestTerm::new_80x24().inner,
            reader_with_ended_output(&bytes, PtyOutputEnd::Eof),
        );
        spec.tee_read = Box::new(move |chunk| {
            if chunk.len() == super::MAX_READ_CHUNK {
                first_read.send(()).unwrap();
                paused.lock().recv_timeout(Duration::from_secs(5)).unwrap();
            } else {
                assert_eq!(chunk, b"Z");
                received.store(true, Ordering::Release);
                assert!(!panic_on_tail, "shutdown output consumer failed");
            }
        });
        spec.output_drained = Box::new(move |end| {
            done.send((end, tail_received.load(Ordering::Acquire)))
                .unwrap();
        });
        worker.spawn(spec).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(worker);
        resume.send(()).unwrap();
        let completion = drained.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            drained.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        completion
    }

    #[test]
    fn worker_reports_closure_after_saving_buffered_output() {
        assert_eq!(
            close_with_buffered_output(false),
            (crate::TerminalOutputEnd::Closed, true)
        );
    }

    #[test]
    fn worker_reports_failure_when_saving_buffered_output_panics_on_close() {
        assert_eq!(
            close_with_buffered_output(true),
            (crate::TerminalOutputEnd::WorkerFailed, true)
        );
    }

    #[test]
    fn pty_read_failure_flushes_a_trailing_legacy_byte() {
        let worker = crate::TerminalThread::new();
        let (done, drained) = mpsc::channel();
        let (mut spec, mut output) = test_worker_spec(
            "pty-read-failure-test",
            TestTerm::new_80x24().inner,
            reader_with_ended_output(b"A\xe9", PtyOutputEnd::ReadFailed),
        );
        spec.output_drained = Box::new(move |end| done.send(end).unwrap());
        worker.spawn(spec).unwrap();
        assert_eq!(
            drained.recv_timeout(Duration::from_secs(5)).unwrap(),
            crate::TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed)
        );
        output.update();
        assert_eq!(output.read().rows[0].cells[..2], ["A", "\u{e9}"]);
    }

    #[cfg(unix)]
    #[test]
    fn worker_closure_reports_queued_prefix_as_incomplete() {
        let worker = crate::TerminalThread::new();
        let (_pty, _writer, reader) = spawn_shell(TEST_GEOMETRY, "exec cat", worker.wake.clone());
        let (ready, first_snapshot) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let paused = Mutex::new(paused);
        let (prefix_done, prefix) = mpsc::channel();
        let (mut spec, _) =
            test_worker_spec("terminal-closure-test", TestTerm::new_80x24().inner, reader);
        spec.snapshot_ready = Box::new(move || {
            ready.send(()).unwrap();
            paused.lock().recv_timeout(Duration::from_secs(5)).unwrap();
        });
        worker.spawn(spec).unwrap();
        first_snapshot.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.drain_output_prefix(Duration::from_secs(5), move |result| {
            prefix_done.send(result).unwrap();
        });
        drop(worker);
        resume.send(()).unwrap();
        assert_eq!(
            prefix.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(pty_pipe41::PtyOutputEnd::DrainTimeout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn queued_output_prefix_drains_both_complete_in_order() {
        let worker = crate::TerminalThread::new();
        let (_pty, _writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf prefix; exec cat",
            worker.wake.clone(),
        );
        wait_for("PTY did not buffer the prefix", || {
            reader.buffered_output_len() >= b"prefix".len()
        });

        let (done, completed) = mpsc::channel();
        let bytes = std::sync::Arc::new(Mutex::new(Vec::new()));
        for request in 1..=2 {
            let done = done.clone();
            let bytes = bytes.clone();
            worker.drain_output_prefix(Duration::from_secs(5), move |result| {
                let _ = done.send((request, result, bytes.lock().clone()));
            });
        }

        let (mut spec, _) =
            test_worker_spec("queued-prefix-test", TestTerm::new_80x24().inner, reader);
        spec.tee_read = Box::new(move |chunk| bytes.lock().extend_from_slice(chunk));
        worker.spawn(spec).unwrap();

        for request in 1..=2 {
            assert_eq!(
                completed.recv_timeout(Duration::from_secs(5)).unwrap(),
                (request, Ok(()), b"prefix".to_vec())
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn last_prefix_read_reports_the_exit_drain_cutoff() {
        use super::OutputPrefixRequest;

        let (_pty, _writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "trap '' HUP; /bin/sleep 8 & printf prefix",
            Arc::new(OnceLock::from(thread::current())),
        );
        wait_for("PTY did not buffer the exit prefix", || {
            reader.buffered_output_len() >= b"prefix".len()
                && reader
                    .next_exit_drain_deadline(Instant::now(), Instant::now())
                    .is_some()
        });
        assert_eq!(reader.output_end(), None);

        let start = Instant::now();
        assert!(!super::can_pace_scroll(&reader, start, start, false));
        let (done, completed) = mpsc::channel();
        let requests = Mutex::new(VecDeque::from([OutputPrefixRequest {
            deadline: start + Duration::from_secs(5),
            finish: Box::new(move |result| done.send(result).unwrap()),
        }]));
        let (tee, bytes) = mpsc::channel();
        reader.begin_exit_drain_window(start);
        let mut state = super::TaskLoopState::new(start);
        let (mut io, _) = test_task_io(TestTerm::new_80x24().inner, reader, &|| {});
        io.tee_read = Box::new(move |chunk| tee.send(chunk.to_vec()).unwrap());
        let host_commands_pending = AtomicBool::new(false);
        let host_commands = Mutex::default();
        let mut control = super::TaskControl {
            wake: &Arc::default(),
            stop: &Arc::default(),
            output_prefix: &requests,
            prefix: &mut None,
            output_drained: &mut Some(Box::new(|_| {})),
            host_commands_pending: &host_commands_pending,
            host_commands: &host_commands,
        };
        // Reach the hard cutoff while the worker still has the prefix to read.
        super::process_batch(
            &mut state,
            &mut io,
            &mut control,
            start + Duration::from_secs(60),
        );
        assert_eq!(bytes.try_iter().flatten().collect::<Vec<_>>(), b"prefix");
        assert_eq!(
            completed.try_recv().unwrap(),
            Err(PtyOutputEnd::DrainTimeout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn pending_repeats_do_not_delay_the_exit_drain_cutoff() {
        let (_pty, mut writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "trap '' HUP; /bin/sleep 8 & printf 'x\\033[9000bZ'",
            Arc::new(OnceLock::from(thread::current())),
        );
        let data = b"x\x1b[9000bZ";
        let start = Instant::now();
        wait_for("PTY did not buffer output and report child exit", || {
            reader.buffered_output_len() >= data.len()
                && reader.next_exit_drain_deadline(start, start).is_some()
        });

        reader.begin_exit_drain_window(start);
        let mut state = super::TaskLoopState::new(start);
        let (mut io, mut output) = test_task_io(TestTerm::new_80x24().inner, reader, &|| {});
        io.tee_read = Box::new(move |chunk| assert_eq!(chunk, data));
        let host_commands_pending = AtomicBool::new(false);
        let host_commands = Mutex::default();
        let mut control = super::TaskControl {
            wake: &Arc::default(),
            stop: &Arc::default(),
            output_prefix: &Mutex::default(),
            prefix: &mut None,
            output_drained: &mut Some(Box::new(|_| {})),
            host_commands_pending: &host_commands_pending,
            host_commands: &host_commands,
        };
        let first = super::process_batch(&mut state, &mut io, &mut control, Instant::now());
        assert!(first.hit_budget);
        assert!(state.processor.has_pending_work());

        let cutoff = start + Duration::from_secs(60);
        let mut batch = super::process_batch(&mut state, &mut io, &mut control, cutoff);
        assert_eq!(state.exit_drain_cutoff, Some(PtyOutputEnd::DrainTimeout));
        assert_eq!(
            writer.reserve_write(1).err().unwrap().kind(),
            std::io::ErrorKind::BrokenPipe
        );

        while batch.drained.is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "PTY did not drain"
            );
            batch = super::process_batch(&mut state, &mut io, &mut control, cutoff);
        }
        assert_eq!(batch.drained, Some(PtyOutputEnd::DrainTimeout));
        super::publish_and_drain_host(&mut state, &mut io, &mut batch, Instant::now());
        output.update();
        assert!(
            output
                .read()
                .rows
                .iter()
                .any(|row| row.cells.iter().any(|cell| cell == "Z"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_update_watchdog_publishes_without_more_pty_output() {
        let worker = crate::TerminalThread::new();
        let (_pty, _writer, reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf '\\033[?2026hA'; exec cat",
            worker.wake.clone(),
        );
        let (ready, snapshots) = mpsc::channel();
        let (mut spec, output) = test_worker_spec(
            "synchronized-watchdog-test",
            TestTerm::new_80x24().inner,
            reader,
        );
        let output = Mutex::new(output);
        spec.snapshot_ready = Box::new(move || {
            let mut output = output.lock();
            let _ = ready.send(output.read().clone());
        });
        worker.spawn(spec).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_pending = false;
        loop {
            let snapshot = snapshots
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if snapshot.synchronized_update_active {
                saw_pending = true;
            } else if saw_pending {
                assert_eq!(snapshot.rows[0].cells[0], "A");
                break;
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn child_exit_drain_timeout_flushes_a_trailing_legacy_byte() {
        let worker = crate::TerminalThread::new();
        let (_pty, _writer, reader) = spawn_shell(
            TEST_GEOMETRY,
            "trap '' HUP; /bin/sleep 8 & printf 'before exit\\351'",
            worker.wake.clone(),
        );
        let (done, drained) = mpsc::channel();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let tee = bytes.clone();
        let (mut spec, mut output) = test_worker_spec(
            "pty-drain-timeout-test",
            TestTerm::new_80x24().inner,
            reader,
        );
        spec.tee_read = Box::new(move |chunk| tee.lock().extend_from_slice(chunk));
        spec.output_drained = Box::new(move |end| {
            done.send(end == crate::TerminalOutputEnd::Pty(PtyOutputEnd::DrainTimeout))
                .unwrap()
        });
        worker.spawn(spec).unwrap();
        assert!(drained.recv_timeout(Duration::from_secs(6)).unwrap());
        assert_eq!(*bytes.lock(), b"before exit\xe9");
        output.update();
        assert_eq!(output.read().rows[0].cells[11], "\u{e9}");
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_consumer_drains_finite_output_after_its_child_exits() {
        use std::sync::atomic::AtomicUsize;

        let worker = crate::TerminalThread::new();
        let (_pty, _writer, reader) = spawn_shell(
            TEST_GEOMETRY,
            "trap '' HUP; /usr/bin/head -c 524288 /dev/zero &",
            worker.wake.clone(),
        );
        let (done, drained) = mpsc::channel();
        let length = Arc::new(AtomicUsize::new(0));
        let tee = length.clone();
        let delay = AtomicBool::new(true);
        let (mut spec, _) =
            test_worker_spec("pty-finite-drain-test", TestTerm::new_80x24().inner, reader);
        spec.tee_read = Box::new(move |bytes| {
            if delay.swap(false, Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2250));
            }
            tee.fetch_add(bytes.len(), Ordering::Relaxed);
        });
        spec.output_drained = Box::new(move |end| done.send(end).unwrap());
        worker.spawn(spec).unwrap();
        assert_eq!(
            drained.recv_timeout(Duration::from_secs(10)).unwrap(),
            crate::TerminalOutputEnd::Pty(pty_pipe41::PtyOutputEnd::Eof)
        );
        assert_eq!(length.load(Ordering::Relaxed), 524288);
    }

    #[cfg(unix)]
    #[test]
    fn pty_eof_flushes_a_legacy_byte_without_interrupting_split_utf8() {
        let first_cell = |script: &str| {
            let worker = crate::TerminalThread::new();
            let (_pty, _writer, reader) = spawn_shell(
                PtyGeometry {
                    cols: 10,
                    rows: 4,
                    ..TEST_GEOMETRY
                },
                script,
                worker.wake.clone(),
            );
            let (done, drained) = mpsc::channel();
            let (mut spec, mut output) = test_worker_spec(
                "pty-encoding-test",
                TestTerm::new(10, 4, 10, 16, 8).inner,
                reader,
            );
            spec.output_drained = Box::new(move |end| done.send(end).unwrap());
            worker.spawn(spec).unwrap();
            assert_eq!(
                drained.recv_timeout(Duration::from_secs(5)).unwrap(),
                crate::TerminalOutputEnd::Pty(pty_pipe41::PtyOutputEnd::Eof)
            );
            output.update();
            output.read().rows[0].cells[0].clone()
        };

        let legacy = first_cell("printf '\\351\\n'");
        assert_ne!(legacy, " ");
        assert_eq!(first_cell("printf '\\351'"), legacy);
        assert_eq!(
            first_cell("printf '\\347'; sleep .05; printf '\\225\\214'"),
            "\u{754c}"
        );
    }

    #[test]
    fn worker_publishes_live_input_mirror_during_synchronized_update() {
        let mut terminal = TestTerm::new_80x24().inner;
        let (snapshot_publisher, mut snapshot_output) =
            crate::terminal_snapshot_buffer(&mut terminal);
        let (input_mirror_publisher, input_mirror_reader) = crate::input_mirror_channel(&terminal);
        // Enable synchronized output (DEC 2026), then change input modes while
        // the rendered scene stays frozen.
        let reader = reader_with_ended_output(
            b"\x1b[?2026h\x1b[?2004h\x1b[?1000h\x1b[?1006h",
            pty_pipe41::PtyOutputEnd::Eof,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stop_on_ready = stop.clone();
        let io = super::TaskIo {
            name: "test",
            terminal,
            pty_reader: reader,
            pty_resize: None,
            snapshot_publisher,
            input_mirror_publisher,
            snapshot_ready: &move || {
                stop_on_ready.store(true, Ordering::Release);
            },
            tee_read: Box::new(|_| {}),
            deliver_effects: Box::new(|_| {}),
        };
        run_task(io, &stop, None);

        let mirror = input_mirror_reader.load();
        assert!(mirror.bracketed_paste);
        assert_eq!(mirror.mouse_tracking, crate::MouseTracking::Normal);
        assert_eq!(mirror.mouse_encoding, crate::MouseEncoding::Sgr);
        snapshot_output.update();
        assert!(snapshot_output.read().synchronized_update_active);
    }

    #[test]
    fn worker_publishes_input_mirror_before_delivering_effects() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("tok"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=tok\x07");
        let prompt_id = term.shell_prompt_id().expect("initial prompt id");
        let mut terminal = term.inner;
        let (snapshot_publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let (input_mirror_publisher, input_mirror_reader) = crate::input_mirror_channel(&terminal);
        assert_eq!(
            input_mirror_reader.load().prompt.phase,
            crate::ShellIntegrationPhase::Command
        );
        assert_eq!(input_mirror_reader.load().prompt.last_executed_prompt, None);

        let reader =
            reader_with_ended_output(b"\x1b]133;C;term41=tok\x07", pty_pipe41::PtyOutputEnd::Eof);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_on_ready = stop.clone();
        let observed_in_effects = Arc::new(Mutex::new(None));
        let observed_capture = observed_in_effects.clone();
        let mirror_in_effects = input_mirror_reader.clone();
        let io = super::TaskIo {
            name: "test",
            terminal,
            pty_reader: reader,
            pty_resize: None,
            snapshot_publisher,
            input_mirror_publisher,
            snapshot_ready: &move || {
                stop_on_ready.store(true, Ordering::Release);
            },
            tee_read: Box::new(|_| {}),
            deliver_effects: Box::new(move |effects| {
                if effects.input_context_changed {
                    *observed_capture.lock() = Some(mirror_in_effects.load());
                }
            }),
        };
        run_task(io, &stop, None);

        let observed = observed_in_effects
            .lock()
            .take()
            .expect("effects callback should observe input_context_changed");
        assert_eq!(observed.prompt.phase, crate::ShellIntegrationPhase::Output);
        assert_eq!(observed.prompt.last_executed_prompt, Some(prompt_id));
        assert!(observed.prompt.shell_prompt_allows_history(prompt_id));
    }

    #[test]
    fn worker_offloads_kitty_direct_image_and_preserves_pty_reply_order() {
        let pixels = vec![42_u8; 4096];
        let input = format!(
            "\x1b[5n\x1b_Ga=t,f=32,s=32,v=32,i=7;{}\x1b\\\x1b[6n",
            BASE64.encode(&pixels)
        );
        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(input.as_bytes(), pty_pipe41::PtyOutputEnd::Eof);
        let (mut io, _output) = test_task_io(terminal, reader, &|| {});
        let replies = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured = replies.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_on_drain = stop.clone();
        io.deliver_effects = Box::new(move |effects| {
            captured.lock().extend_from_slice(&effects.host_bytes);
        });
        let terminal = run_task(
            io,
            &stop,
            Some(Box::new(move |_| {
                stop_on_drain.store(true, Ordering::Release);
            })),
        );

        assert_eq!(
            terminal.kitty_images().get(7).unwrap().frames[0].pixels,
            pixels
        );
        assert_eq!(*replies.lock(), b"\x1b[0n\x1b_Gi=7;OK\x1b\\\x1b[1;1R");
    }

    #[test]
    fn worker_offloads_sixel_iterm_and_kitty_animation_frames() {
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[10, 20, 30, 255]).unwrap();
        }
        let iterm = format!(
            "\x1b]1337;File=inline=1;size={}:{}\x07",
            png_bytes.len(),
            BASE64.encode(&png_bytes)
        );
        let sixel = "\x1bPq#0;2;100;0;0#0~-\x1b\\";
        let kitty_root = format!(
            "\x1b_Ga=t,f=32,s=1,v=1,i=11;{}\x1b\\",
            BASE64.encode([1, 2, 3, 255])
        );
        let kitty_frame = format!(
            "\x1b_Ga=f,f=32,s=1,v=1,i=11,z=50;{}\x1b\\",
            BASE64.encode([4, 5, 6, 255])
        );
        let kitty_compose = "\x1b_Ga=c,i=11,r=1,c=2,w=1,h=1\x1b\\";
        let input = format!("{sixel}{iterm}{kitty_root}{kitty_frame}{kitty_compose}");

        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(input.as_bytes(), pty_pipe41::PtyOutputEnd::Eof);
        let (mut io, _output) = test_task_io(terminal, reader, &|| {});
        let replies = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured = replies.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_on_drain = stop.clone();
        io.deliver_effects = Box::new(move |effects| {
            captured.lock().extend_from_slice(&effects.host_bytes);
        });
        let terminal = run_task(
            io,
            &stop,
            Some(Box::new(move |_| {
                stop_on_drain.store(true, Ordering::Release);
            })),
        );

        assert_eq!(terminal.active().images.len(), 2);
        let animated = terminal.kitty_images().get(11).unwrap();
        assert_eq!(animated.frames[0].pixels, [1, 2, 3, 255]);
        assert_eq!(
            *replies.lock(),
            b"\x1b_Gi=11;OK\x1b\\\x1b_Gi=11,r=2;OK\x1b\\\x1b_Gi=11;OK\x1b\\"
        );
    }

    #[test]
    fn worker_offloads_kitty_transfer_archive() {
        let input = concat!(
            "\x1b]5113;id=arch;ac=send;q=0\x07",
            "\x1b]5113;id=arch;ac=file;fid=1;ft=directory;n=ZGly\x07",
            "\x1b]5113;id=arch;ac=file;fid=2;n=ZGlyL2EudHh0\x07",
            "\x1b]5113;id=arch;ac=end_data;fid=2;d=aGVsbG8=\x07",
            "\x1b]5113;id=arch;ac=finish\x07",
        );
        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(input.as_bytes(), pty_pipe41::PtyOutputEnd::Eof);
        let (mut io, _output) = test_task_io(terminal, reader, &|| {});
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let captured = downloads.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_on_drain = stop.clone();
        io.deliver_effects = Box::new(move |effects| {
            captured.lock().extend(effects.iterm_downloads);
        });
        run_task(
            io,
            &stop,
            Some(Box::new(move |_| {
                stop_on_drain.store(true, Ordering::Release);
            })),
        );

        let downloads = downloads.lock();
        assert_eq!(downloads.len(), 1);
        assert!(!downloads[0].bytes.is_empty());
    }

    #[test]
    fn host_wakes_service_snapshots_and_reports_while_offload_waits_for_blocking_pool() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        // Build a dedicated runtime with 1 blocking thread so we can occupy the
        // blocking pool deterministically and verify that the parser task still
        // services host wakes while its offload is queued.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let pixels = vec![7_u8; 64];
        let input = format!(
            "\x1b_Ga=t,f=32,s=4,v=4,i=3;{}\x1b\\",
            BASE64.encode(&pixels)
        );
        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(input.as_bytes(), pty_pipe41::PtyOutputEnd::Eof);
        let ready_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ready_counter = ready_count.clone();
        let on_ready = move || {
            ready_counter.fetch_add(1, Ordering::AcqRel);
        };
        let (mut io, mut output) = test_task_io(terminal, reader, &on_ready);
        let replies = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_replies = replies.clone();
        io.deliver_effects = Box::new(move |effects| {
            captured_replies
                .lock()
                .extend_from_slice(&effects.host_bytes);
        });

        runtime.block_on(async {
            let wake = Arc::new(tokio::sync::Notify::new());
            let stop = Arc::new(AtomicBool::new(false));
            let output_prefix = Mutex::default();
            let mut prefix = None;
            let mut drained = None;
            let host_commands_pending = AtomicBool::new(false);
            let host_commands = Mutex::new(VecDeque::new());
            let mut task = pin!(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));

            // First poll parses the Kitty APC and queues the offload on the
            // occupied blocking pool.
            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            let before_wake = ready_count.load(Ordering::Acquire);

            // Queue host-side work (search open + host reply) and wake the task
            // while the offload is still queued.
            {
                let mut queue = host_commands.lock();
                queue.push_back(crate::HostCommand::UpdateSearch(
                    crate::OwnedSearchAction::Open,
                ));
                queue.push_back(crate::HostCommand::SetViewHidden(true));
                host_commands_pending.store(true, Ordering::Release);
            }
            wake.notify_one();
            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(ready_count.load(Ordering::Acquire) > before_wake);
            output.update();
            assert!(output.read().search_active);

            // Now stop the task while the offload is still queued; it must
            // cancel the queued job and exit without waiting for the blocker.
            stop.store(true, Ordering::Release);
            wake.notify_one();
            tokio::time::timeout(Duration::from_secs(2), task.as_mut())
                .await
                .expect("task should exit promptly on stop while offload is queued");
        });

        let _ = release_tx.send(());
        runtime.block_on(blocker).unwrap();
        // Because the queued offload was aborted on stop, it must not have
        // committed the image after shutdown.
        assert!(io.terminal.kitty_images().get(3).is_none());
        assert!(replies.lock().is_empty());
    }

    #[test]
    fn stopping_terminal_immediately_releases_queued_offload_render_charge() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Seed a 2-frame Kitty image, then send a composition command whose
        // KittyFrameRender offload reserves render_budget before waiting on
        // the occupied blocking pool.
        let mut terminal = TestTerm::new_80x24().inner;
        let mut seed = TerminalProcessor::new();
        let seed_seq = format!(
            "\x1b_Ga=t,f=32,s=4,v=4,i=21;{}\x1b\\\x1b_Ga=f,f=32,s=4,v=4,i=21;{}\x1b\\",
            BASE64.encode(vec![1_u8; 64]),
            BASE64.encode(vec![2_u8; 64]),
        );
        seed.process_bytes(&mut terminal, seed_seq.as_bytes());
        assert_eq!(terminal.pane.images.render_budget.used(), 0);

        let budget = terminal.pane.images.render_budget.clone();
        let reader = reader_with_ended_output(
            b"\x1b_Ga=c,i=21,r=1,c=2,w=4,h=4\x1b\\",
            pty_pipe41::PtyOutputEnd::Eof,
        );
        let (mut io, _output) = test_task_io(terminal, reader, &|| {});

        runtime.block_on(async {
            let wake = Arc::new(tokio::sync::Notify::new());
            let stop = Arc::new(AtomicBool::new(false));
            let output_prefix = Mutex::new(VecDeque::new());
            let mut prefix = None;
            let mut drained = None;
            let host_commands_pending = AtomicBool::new(false);
            let host_commands = Mutex::default();
            let mut task = pin!(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));

            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert_eq!(budget.used(), 64);

            // Stop while the blocking thread is STILL occupied; Drop must
            // release the queued job's RenderCharge before the blocker exits.
            stop.store(true, Ordering::Release);
            wake.notify_one();
            tokio::time::timeout(Duration::from_secs(2), task.as_mut())
                .await
                .expect("task should exit promptly on stop");
            assert_eq!(budget.used(), 0);
        });

        let _ = release_tx.send(());
        runtime.block_on(blocker).unwrap();
    }

    #[test]
    fn queued_output_prefix_and_standalone_iterm_file_behave_correctly_during_offload() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Start an unrelated unfinished multipart iTerm upload, then send a
        // standalone iTerm File download whose decode will wait behind the
        // blocking-pool blocker while the multipart upload expires.
        let mut terminal = TestTerm::new_80x24().inner;
        let mut seed_processor = TerminalProcessor::new();
        seed_processor.process_bytes(&mut terminal, b"\x1b]1337;MultipartFile=\x07");

        let input = b"\x1b]1337;File=:YQ==\x07";
        let reader = reader_with_ended_output(input, pty_pipe41::PtyOutputEnd::Eof);
        // Drive payload expiry with a controlled clock so expiry is guaranteed
        // not to happen on the first poll, to happen on the second poll while
        // the standalone File decode is blocked, and not to happen after the
        // blocking pool is released.
        let base_now = Instant::now();
        let multipart_deadline = base_now + Duration::from_secs(300);
        terminal.pane.images.iterm_upload.deadline = Some(multipart_deadline);
        let revision_before = terminal.pane.images.iterm_upload.revision;
        let expiry_clock = Arc::new(Mutex::new(base_now));
        let (mut io, _output) = test_task_io(terminal, reader, &|| {});
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let captured = downloads.clone();
        io.deliver_effects = Box::new(move |effects| {
            captured.lock().extend(effects.iterm_downloads);
        });

        runtime.block_on(async {
            let wake = Arc::new(tokio::sync::Notify::new());
            let stop = Arc::new(AtomicBool::new(false));
            let output_prefix = Mutex::new(VecDeque::new());
            let mut prefix = None;
            let mut drained = None;
            let host_commands_pending = AtomicBool::new(false);
            let host_commands = Mutex::default();
            let clock = Arc::clone(&expiry_clock);
            let mut task = pin!(super::run_terminal_task_with_clock(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
                crate::TerminalEffects::default(),
                move || *clock.lock(),
            ));

            // First poll parses the standalone File OSC and queues the offload
            // while expiry_clock is still before multipart_deadline.
            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(downloads.lock().is_empty());

            // Advance the controlled clock past multipart_deadline while the
            // standalone File decode is still blocked on the pool, queue an
            // output-prefix request, and poll once so both run before release.
            *expiry_clock.lock() = multipart_deadline + Duration::from_secs(1);
            let (prefix_tx, prefix_rx) = mpsc::channel();
            output_prefix
                .lock()
                .push_back(crate::thread::OutputPrefixRequest {
                    deadline: Instant::now() + Duration::from_secs(5),
                    finish: Box::new(move |result| {
                        let _ = prefix_tx.send(result);
                    }),
                });
            wake.notify_one();
            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert_eq!(prefix_rx.try_recv().unwrap(), Ok(()));
            assert!(downloads.lock().is_empty());

            // Move the controlled clock back before multipart_deadline before
            // releasing the blocking pool so post-release polls cannot expire
            // the upload; the revision change checked below can only have
            // occurred during the pending-offload poll above.
            *expiry_clock.lock() = base_now;

            // Release the blocking pool so the standalone iTerm file completes;
            // it must NOT be discarded by the unrelated multipart expiry.
            let _ = release_tx.send(());
            let deadline = Instant::now() + Duration::from_secs(5);
            while downloads.lock().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "standalone iTerm file did not finish"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
                let _ = poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx))).await;
            }
            stop.store(true, Ordering::Release);
            wake.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(2), task.as_mut()).await;
        });

        assert_ne!(
            io.terminal.pane.images.iterm_upload.revision, revision_before,
            "unrelated multipart upload should have expired while offload waited"
        );
        assert!(io.terminal.pane.images.iterm_upload.deadline.is_none());

        runtime.block_on(blocker).unwrap();
        let downloads = downloads.lock();
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].bytes, b"a");
    }

    #[cfg(feature = "file-media")]
    #[test]
    fn revoking_kitty_file_policy_while_queued_skips_temporary_file_io() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let path = std::env::temp_dir().join(format!(
            "tty-graphics-protocol-revoked-{}.rgba",
            std::process::id()
        ));
        std::fs::write(&path, [1, 2, 3, 4]).unwrap();

        let mut terminal = TestTerm::new_80x24().inner;
        let mut permissions = terminal.pane.protocol.feature_permissions.clone();
        permissions.kitty_graphics_files = config41::PermissionPolicy::Allow;
        permissions.kitty_graphics_temporary_media = true;
        terminal.set_feature_permissions(permissions);

        let input = format!(
            "\x1b_Ga=t,t=t,f=32,s=1,v=1,i=19;{}\x1b\\",
            BASE64.encode(path.as_os_str().as_encoded_bytes())
        );
        let reader = reader_with_ended_output(input.as_bytes(), pty_pipe41::PtyOutputEnd::Eof);
        let mut revoked_permissions = terminal.pane.protocol.feature_permissions.clone();
        revoked_permissions.kitty_graphics_files = config41::PermissionPolicy::Deny;
        let (mut io, _output) = test_task_io(terminal, reader, &|| {});
        let replies = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured = replies.clone();
        io.deliver_effects = Box::new(move |effects| {
            captured.lock().extend_from_slice(&effects.host_bytes);
        });

        runtime.block_on(async {
            let wake = Arc::new(tokio::sync::Notify::new());
            let stop = Arc::new(AtomicBool::new(false));
            let output_prefix = Mutex::new(VecDeque::new());
            let mut prefix = None;
            let mut drained = None;
            let host_commands_pending = AtomicBool::new(false);
            let host_commands = Mutex::new(VecDeque::new());
            let mut task = pin!(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));

            // Queue the auto-approved temporary file offload behind the
            // blocker.
            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );

            // Revoke Kitty file permissions via HostCommand while the job is
            // still queued behind the blocker.
            host_commands
                .lock()
                .push_back(crate::HostCommand::SetFeaturePermissions(Box::new(
                    revoked_permissions,
                )));
            host_commands_pending.store(true, Ordering::Release);
            wake.notify_one();
            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(!host_commands_pending.load(Ordering::Acquire));

            // Release the blocker so the queued job runs; it must skip file
            // I/O (leaving the temporary file untouched on disk) and emit
            // EPERM.
            let _ = release_tx.send(());
            let deadline = Instant::now() + Duration::from_secs(5);
            while replies.lock().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "revoked file reply did not arrive"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
                let _ = poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx))).await;
            }
            stop.store(true, Ordering::Release);
            wake.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(2), task.as_mut()).await;
        });

        runtime.block_on(blocker).unwrap();
        let existed = path.exists();
        let _ = std::fs::remove_file(&path);
        assert!(
            existed,
            "revoked queued job must not unlink temporary media"
        );
        assert_eq!(*replies.lock(), b"\x1b_Gi=19;EPERM\x1b\\");
        assert!(io.terminal.kitty_images().get(19).is_none());
    }

    #[derive(Debug, Clone, Default)]
    struct DummyCoverage;

    impl crate::GlyphCoverage for DummyCoverage {
        fn covers(
            &self,
            _ch: char,
        ) -> Option<bool> {
            Some(true)
        }
    }

    #[test]
    fn host_commands_drain_in_order_and_publish_input_mirror_and_effects() {
        let worker = crate::TerminalThread::new();
        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(b"", pty_pipe41::PtyOutputEnd::Eof);
        let (mut spec, mut output) = test_worker_spec("host-cmd-test", terminal, reader);
        let mirror_reader = spec.input_mirror_publisher.reader();
        let replies = Arc::new(Mutex::new(Vec::<u8>::new()));
        let emoji_modes = Arc::new(Mutex::new(Vec::new()));
        let captured_replies = Arc::clone(&replies);
        let captured_modes = Arc::clone(&emoji_modes);
        spec.deliver_effects = Box::new(move |effects| {
            captured_replies
                .lock()
                .extend_from_slice(&effects.host_bytes);
            if let Some(mode) = effects.emoji_compatibility_mode {
                captured_modes.lock().push(mode);
            }
        });
        worker.spawn(spec).unwrap();

        let perms = config41::FeaturePermissions {
            notifications: false,
            ..Default::default()
        };
        assert!(
            worker.submit_host_command(crate::HostCommand::SetFeaturePermissions(Box::new(perms)))
        );
        assert!(
            worker.submit_host_command(crate::HostCommand::KittyFileDenials {
                replies: vec![b"first-".to_vec(), b"second".to_vec()],
                slot: None,
            })
        );
        assert!(worker.submit_host_command(crate::HostCommand::ResizeGrid {
            cols: 90,
            rows: 30,
            cell_width: 9,
            cell_height: 18,
            coverage: Arc::new(DummyCoverage),
            resize_epoch: Some(7),
        }));
        assert!(worker.submit_host_command(crate::HostCommand::CycleEmojiCompatibility));

        let deadline = Instant::now() + Duration::from_secs(5);
        while *replies.lock() != b"first-second" || emoji_modes.lock().is_empty() {
            assert!(
                Instant::now() < deadline,
                "host command effects not delivered"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        while {
            let mirror = mirror_reader.load();
            mirror.host_resize_epoch != 7 || mirror.notifications_enabled
        } {
            assert!(Instant::now() < deadline, "input mirror not published");
            std::thread::sleep(Duration::from_millis(2));
        }
        while {
            output.update();
            let snap = output.read();
            snap.visuals.host_resize_epoch != 7 || snap.viewport_cols != 90
        } {
            assert!(
                Instant::now() < deadline,
                "host command snapshot not published"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn host_commands_drain_while_offload_waits_for_blocking_pool() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let pixels = vec![9_u8; 64];
        let input = format!(
            "\x1b_Ga=t,f=32,s=4,v=4,i=25;{}\x1b\\",
            BASE64.encode(&pixels)
        );
        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(input.as_bytes(), pty_pipe41::PtyOutputEnd::Eof);
        let (mut io, mut output) = test_task_io(terminal, reader, &|| {});
        let mirror_reader = io.input_mirror_publisher.reader();
        let host_commands_pending = AtomicBool::new(false);
        let host_commands = Mutex::new(VecDeque::new());

        runtime.block_on(async {
            let wake = Arc::new(tokio::sync::Notify::new());
            let stop = Arc::new(AtomicBool::new(false));
            let output_prefix = Mutex::default();
            let mut prefix = None;
            let mut drained = None;
            let mut task = pin!(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));

            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );

            // Queue a non-Kitty host command while the image offload waits for
            // the blocking pool; the parser task must drain and publish it
            // promptly.
            host_commands
                .lock()
                .push_back(crate::HostCommand::ResizeGrid {
                    cols: 100,
                    rows: 32,
                    cell_width: 8,
                    cell_height: 16,
                    coverage: Arc::new(DummyCoverage),
                    resize_epoch: Some(3),
                });
            host_commands_pending.store(true, Ordering::Release);
            wake.notify_one();

            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(!host_commands_pending.load(Ordering::Acquire));
            assert_eq!(mirror_reader.load().host_resize_epoch, 3);
            assert_eq!(mirror_reader.load().viewport_cols, 100);
            output.update();
            assert_eq!(output.read().visuals.host_resize_epoch, 3);
            assert_eq!(output.read().viewport_cols, 100);

            stop.store(true, Ordering::Release);
            wake.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(2), task.as_mut()).await;
        });

        let _ = release_tx.send(());
        runtime.block_on(blocker).unwrap();
    }

    #[test]
    fn coalesced_host_commands_respect_barriers_and_bound_turn_work() {
        let mut queue = VecDeque::new();
        let coverage: Arc<dyn crate::GlyphCoverage> = Arc::new(DummyCoverage);

        crate::host_command::enqueue_coalesced(
            &mut queue,
            crate::HostCommand::ResizeGrid {
                cols: 70,
                rows: 20,
                cell_width: 8,
                cell_height: 16,
                coverage: Arc::clone(&coverage),
                resize_epoch: Some(1),
            },
        );
        // Non-coalesceable barrier preserves the earlier resize.
        crate::host_command::enqueue_coalesced(
            &mut queue,
            crate::HostCommand::SetHostResizePermission(false),
        );
        crate::host_command::enqueue_coalesced(
            &mut queue,
            crate::HostCommand::ResizeGrid {
                cols: 90,
                rows: 25,
                cell_width: 8,
                cell_height: 16,
                coverage: Arc::clone(&coverage),
                resize_epoch: Some(2),
            },
        );
        crate::host_command::enqueue_coalesced(
            &mut queue,
            crate::HostCommand::CellDimensions {
                cell_width: 9,
                cell_height: 18,
                coverage: Arc::clone(&coverage),
                resize_epoch: Some(3),
            },
        );
        crate::host_command::enqueue_coalesced(
            &mut queue,
            crate::HostCommand::RetryPtySize {
                coverage: Arc::clone(&coverage),
            },
        );
        crate::host_command::enqueue_coalesced(
            &mut queue,
            crate::HostCommand::SetMonitorPixels(Some((1920, 1080))),
        );
        crate::host_command::enqueue_coalesced(
            &mut queue,
            crate::HostCommand::ResizeGrid {
                cols: 120,
                rows: 40,
                cell_width: 10,
                cell_height: 20,
                coverage,
                resize_epoch: Some(4),
            },
        );

        assert_eq!(queue.len(), 4);
        assert!(matches!(
            queue[0],
            crate::HostCommand::ResizeGrid {
                cols: 70,
                resize_epoch: Some(1),
                ..
            }
        ));
        assert!(matches!(
            queue[1],
            crate::HostCommand::SetHostResizePermission(false)
        ));
        assert!(matches!(
            queue[2],
            crate::HostCommand::SetMonitorPixels(Some((1920, 1080)))
        ));
        assert!(matches!(
            queue[3],
            crate::HostCommand::ResizeGrid {
                cols: 120,
                resize_epoch: Some(4),
                ..
            }
        ));

        // Visibility transitions are preserved (for mode 2033) while
        // back-to-back identical states coalesce.
        let mut vis_queue = VecDeque::new();
        crate::host_command::enqueue_coalesced(
            &mut vis_queue,
            crate::HostCommand::SetViewHidden(true),
        );
        crate::host_command::enqueue_coalesced(
            &mut vis_queue,
            crate::HostCommand::SetViewHidden(true),
        );
        crate::host_command::enqueue_coalesced(
            &mut vis_queue,
            crate::HostCommand::SetViewHidden(false),
        );
        assert_eq!(vis_queue.len(), 2);
        assert!(matches!(
            vis_queue[0],
            crate::HostCommand::SetViewHidden(true)
        ));
        assert!(matches!(
            vis_queue[1],
            crate::HostCommand::SetViewHidden(false)
        ));

        // Exceed MAX_HOST_COMMANDS_PER_SLICE on a running worker and verify
        // every command drains across turns in order.
        let worker = crate::TerminalThread::new();
        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(b"", pty_pipe41::PtyOutputEnd::Eof);
        let (mut spec, _output) = test_worker_spec("bound-test", terminal, reader);
        let replies = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured = Arc::clone(&replies);
        spec.deliver_effects = Box::new(move |effects| {
            captured.lock().extend_from_slice(&effects.host_bytes);
        });
        worker.spawn(spec).unwrap();
        let total = super::MAX_HOST_COMMANDS_PER_SLICE + 10;
        for idx in 0..total {
            assert!(
                worker.submit_host_command(crate::HostCommand::KittyFileDenials {
                    replies: vec![format!("{idx},").into_bytes()],
                    slot: None,
                })
            );
        }

        let expected: String = (0..total).map(|idx| format!("{idx},")).collect();
        let deadline = Instant::now() + Duration::from_secs(5);
        while *replies.lock() != expected.as_bytes() {
            assert!(
                Instant::now() < deadline,
                "bounded host commands did not finish draining"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn host_command_backlog_does_not_starve_pty_parsing_or_output_prefix() {
        let mut queue = VecDeque::new();
        for _ in 0..super::MAX_HOST_COMMANDS_PER_SLICE + 10 {
            queue.push_back(crate::HostCommand::SetHostResizePermission(true));
        }

        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(b"hello", pty_pipe41::PtyOutputEnd::Eof);
        let (mut io, _output) = test_task_io(terminal, reader, &|| {});
        let wake = Arc::new(tokio::sync::Notify::new());
        let stop = Arc::new(AtomicBool::new(false));
        let output_prefix = Mutex::new(VecDeque::new());
        let (prefix_tx, prefix_rx) = mpsc::channel();
        output_prefix
            .lock()
            .push_back(crate::thread::OutputPrefixRequest {
                deadline: Instant::now() + Duration::from_secs(5),
                finish: Box::new(move |result| {
                    let _ = prefix_tx.send(result);
                }),
            });
        let mut prefix = None;
        let mut drained = None;
        let host_commands_pending = AtomicBool::new(true);
        let host_commands = Mutex::new(queue);
        let mut state = super::TaskLoopState::new(Instant::now());
        let mut control = super::TaskControl {
            wake: &wake,
            stop: &stop,
            output_prefix: &output_prefix,
            prefix: &mut prefix,
            output_drained: &mut drained,
            host_commands_pending: &host_commands_pending,
            host_commands: &host_commands,
        };

        // Host commands hit their per-slice limit and the original batch
        // deadline is already expired (simulating an expensive reflow), yet
        // PTY output and the queued output-prefix barrier both advance in the
        // same turn.
        let expired = Instant::now() - super::TERMINAL_BATCH_TIME_BUDGET;
        let batch = super::process_batch(&mut state, &mut io, &mut control, expired);
        assert!(batch.hit_budget);
        assert!(host_commands_pending.load(Ordering::Acquire));
        assert_eq!(prefix_rx.try_recv().unwrap(), Ok(()));
        assert!(
            crate::snapshot_terminal(&mut io.terminal).rows[0]
                .cells
                .concat()
                .starts_with("hello")
        );
    }

    #[test]
    fn spawn_drains_pre_start_host_commands_synchronously_before_first_pty_parse() {
        let worker = crate::TerminalThread::new();
        for _ in 0..super::MAX_HOST_COMMANDS_PER_SLICE {
            assert!(worker.submit_host_command(crate::HostCommand::SetHostResizePermission(true)));
        }
        assert!(worker.submit_host_command(crate::HostCommand::ResizeGrid {
            cols: 100,
            rows: 30,
            cell_width: 8,
            cell_height: 16,
            coverage: Arc::new(DummyCoverage),
            resize_epoch: None,
        }));
        assert!(worker.has_pending_host_commands());

        let terminal = TestTerm::new_80x24().inner;
        // Position the cursor past column 80 and write a marker; on an 80-col
        // grid this clamps to column 80 and wraps, whereas on 100x30 it lands
        // intact at column 84 (0-based) on row 0.
        let reader = reader_with_ended_output(b"\x1b[1;85HMARKER", pty_pipe41::PtyOutputEnd::Eof);
        let (mut spec, mut output) = test_worker_spec("pre-start-drain", terminal, reader);
        let mirror = spec.input_mirror_publisher.reader();
        let drained = Arc::new(AtomicBool::new(false));
        let drained_flag = Arc::clone(&drained);
        spec.output_drained = Box::new(move |_| {
            drained_flag.store(true, Ordering::Release);
        });

        worker.spawn(spec).unwrap();

        // Pre-start commands are already reconciled and published when spawn()
        // returns, before waiting on the worker task.
        assert!(!worker.has_pending_host_commands());
        assert_eq!(
            (mirror.load().viewport_cols, mirror.load().total_rows),
            (100, 30)
        );
        output.update();
        assert_eq!(
            (output.read().viewport_cols, output.read().viewport_rows),
            (100, 30)
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while !drained.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "worker did not drain initial PTY output"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        output.update();
        let snapshot = output.read();
        assert_eq!((snapshot.viewport_cols, snapshot.viewport_rows), (100, 30));
        let row0: String = snapshot.rows[0].cells[84..90].concat();
        assert_eq!(row0, "MARKER");
    }

    #[test]
    fn spawn_defers_non_reconcile_commands_to_worker_panic_boundary() {
        let worker = crate::TerminalThread::new();
        assert!(worker.submit_host_command(crate::HostCommand::ResizeGrid {
            cols: 96,
            rows: 28,
            cell_width: 8,
            cell_height: 16,
            coverage: Arc::new(DummyCoverage),
            resize_epoch: None,
        }));
        let (barrier_tx, barrier_rx) = crate::host_reply_channel();
        assert!(worker.submit_host_command(crate::HostCommand::SyncBarrier(barrier_tx)));
        // A reconcile command queued behind SyncBarrier stays behind it in
        // strict FIFO order rather than overtaking it during spawn().
        assert!(worker.submit_host_command(crate::HostCommand::ResizeGrid {
            cols: 110,
            rows: 32,
            cell_width: 8,
            cell_height: 16,
            coverage: Arc::new(DummyCoverage),
            resize_epoch: None,
        }));

        let terminal = TestTerm::new_80x24().inner;
        let reader = reader_with_ended_output(b"", pty_pipe41::PtyOutputEnd::Eof);
        let (spec, mut output) = test_worker_spec("pre-start-boundary", terminal, reader);
        let mirror = spec.input_mirror_publisher.reader();
        worker.spawn(spec).unwrap();

        // Wait for the worker task to pass the barrier and drain the trailing
        // resize.
        barrier_rx
            .recv()
            .expect("worker task should deliver deferred barrier reply");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let current = mirror.load();
            output.update();
            let snap = output.read();
            if (current.viewport_cols, current.total_rows) == (110, 32)
                && (snap.viewport_cols, snap.viewport_rows) == (110, 32)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "worker did not publish trailing resize mirror and snapshot after deferred barrier"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[cfg(feature = "file-media")]
    #[test]
    fn prepared_kitty_file_frame_offloads_off_lock_and_preserves_reply_order() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let mut term = TestTerm::new_80x24();
        term.inner
            .set_feature_permissions(config41::FeaturePermissions {
                kitty_graphics_files: config41::PermissionPolicy::Ask,
                ..Default::default()
            });
        let base_pixels = vec![10_u8; 16];
        term.process(
            format!(
                "\x1b_Ga=t,f=32,s=2,v=2,i=31;{}\x1b\\",
                BASE64.encode(&base_pixels)
            )
            .as_bytes(),
        );
        let _ = term.take_pending_output();

        let frame_path = std::env::temp_dir().join(format!(
            "term41-kitty-frame-offload-test-{}.raw",
            std::process::id()
        ));
        std::fs::write(&frame_path, vec![200_u8; 16]).unwrap();
        let encoded_path = BASE64.encode(frame_path.to_string_lossy().as_bytes());
        term.process(format!("\x1b_Ga=f,t=f,f=32,s=2,v=2,i=31;{encoded_path}\x1b\\").as_bytes());
        let first_request = term.effects.kitty_file_requests.pop().unwrap();
        let first_prepared = first_request.prepare();
        term.process(format!("\x1b_Ga=f,t=f,f=32,s=2,v=2,i=31;{encoded_path}\x1b\\").as_bytes());
        let second_request = term.effects.kitty_file_requests.pop().unwrap();
        let second_prepared = second_request.prepare();
        let _ = std::fs::remove_file(&frame_path);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let reader = reader_with_ended_output(b"PTY-INTERLEAVE", pty_pipe41::PtyOutputEnd::Eof);
        let (mut io, mut output) = test_task_io(term.inner, reader, &|| {});
        let replies = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured = Arc::clone(&replies);
        io.deliver_effects = Box::new(move |effects| {
            captured.lock().extend_from_slice(&effects.host_bytes);
        });
        let frame_slot_dropped = Arc::new(AtomicBool::new(false));
        let denial_slot_dropped = Arc::new(AtomicBool::new(false));
        let host_commands_pending = AtomicBool::new(true);
        let mut queue = VecDeque::new();
        queue.push_back(crate::HostCommand::ApplyKittyFile {
            file: Box::new(first_prepared),
            slot: Some(Box::new(DropFlag(Arc::clone(&frame_slot_dropped)))),
        });
        // Follow with a second Kitty frame + denial (must wait behind the
        // first frame and interleave with PTY parsing) and a non-Kitty command
        // (must not be head-of-line blocked by the frame).
        queue.push_back(crate::HostCommand::ApplyKittyFile {
            file: Box::new(second_prepared),
            slot: None,
        });
        queue.push_back(crate::HostCommand::KittyFileDenials {
            replies: vec![b"FOLLOWUP".to_vec()],
            slot: Some(Box::new(DropFlag(Arc::clone(&denial_slot_dropped)))),
        });
        queue.push_back(crate::HostCommand::SetMonitorPixels(Some((2560, 1440))));
        let (non_kitty_reply_tx, non_kitty_reply_rx) = crate::host_reply_channel();
        queue.push_back(crate::HostCommand::Selection(Box::new(
            crate::SelectionCommand::ReadCopy {
                presented: None,
                output_synchronized_hint: false,
                clear_if_empty: false,
                reply: non_kitty_reply_tx,
            },
        )));
        let host_commands = Mutex::new(queue);

        runtime.block_on(async {
            let wake = Arc::new(tokio::sync::Notify::new());
            let stop = Arc::new(AtomicBool::new(false));
            let output_prefix = Mutex::default();
            let mut prefix = None;
            let mut drained = None;
            let mut task = pin!(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));

            // Poll once: ApplyKittyFile starts the frame offload on the
            // blocking pool without letting FOLLOWUP overtake it, AND
            // non-Kitty commands (SetMonitorPixels + ReadCopy) drain and
            // execute in the very same turn without needing a second wake.
            assert!(
                poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(
                non_kitty_reply_rx.try_recv().is_ok(),
                "non-Kitty commands must execute while Kitty frame offload is blocked"
            );
            {
                let queued = host_commands.lock();
                assert_eq!(
                    queued.len(),
                    2,
                    "only deferred Kitty file commands should remain queued"
                );
                assert!(matches!(
                    queued[0],
                    crate::HostCommand::ApplyKittyFile { .. }
                ));
                assert!(matches!(
                    queued[1],
                    crate::HostCommand::KittyFileDenials { .. }
                ));
            }
            assert!(!frame_slot_dropped.load(Ordering::Acquire));
            assert!(!denial_slot_dropped.load(Ordering::Acquire));
            assert!(
                replies.lock().is_empty(),
                "followup denial must not overtake in-flight Kitty file frame"
            );

            // Release the blocking pool so the first frame finishes, then PTY
            // output interleaves before/alongside the second frame and
            // followup denial.
            let _ = release_tx.send(());
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut saw_pty_before_second_frame = false;
            while !replies.lock().ends_with(b"FOLLOWUP") {
                assert!(Instant::now() < deadline, "frame reply did not finish");
                tokio::select! {
                    _ = task.as_mut() => panic!("task exited unexpectedly"),
                    _ = tokio::time::sleep(Duration::from_millis(2)) => {}
                }
                output.update();
                if !saw_pty_before_second_frame
                    && output.read().rows[0]
                        .cells
                        .concat()
                        .starts_with("PTY-INTERLEAVE")
                {
                    saw_pty_before_second_frame = true;
                }
            }

            assert!(saw_pty_before_second_frame);
            assert_eq!(
                *replies.lock(),
                b"\x1b_Gi=31,r=2;OK\x1b\\\x1b_Gi=31,r=3;OK\x1b\\FOLLOWUP"
            );
            assert!(frame_slot_dropped.load(Ordering::Acquire));
            assert!(denial_slot_dropped.load(Ordering::Acquire));

            stop.store(true, Ordering::Release);
            wake.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(2), task.as_mut()).await;
        });

        assert_eq!(io.terminal.pane.protocol.monitor_pixels, Some((2560, 1440)));
        assert!(io.terminal.kitty_images().frame_identity(31, 2).is_some());
        assert!(io.terminal.kitty_images().frame_identity(31, 3).is_some());
        runtime.block_on(blocker).unwrap();
    }

    #[test]
    fn host_commands_keep_kitty_replies_and_reports_behind_clipboard_reads() {
        let mut term = TestTerm::new_80x24();
        let mut perms = config41::FeaturePermissions::default();
        perms.clipboard.read = config41::PermissionPolicy::Ask;
        term.inner.set_feature_permissions(perms);
        // Queue an OSC 52 clipboard read requiring approval.
        term.process(b"\x1b]52;c;?\x07");
        let approval = term.effects.clipboard_requests.pop().unwrap();
        assert!(term.take_pending_output().is_empty());

        let reader = reader_with_ended_output(b"", pty_pipe41::PtyOutputEnd::Eof);
        let (mut io, _output) = test_task_io(term.inner, reader, &|| {});
        let wake = Arc::new(tokio::sync::Notify::new());
        let stop = Arc::new(AtomicBool::new(false));
        let output_prefix = Mutex::default();
        let mut prefix = None;
        let mut drained = None;
        let host_commands_pending = AtomicBool::new(true);
        let mut queue = VecDeque::new();
        queue.push_back(crate::HostCommand::KittyFileDenials {
            replies: vec![b"KITTY-AFTER-CLIP".to_vec()],
            slot: None,
        });
        let host_commands = Mutex::new(queue);
        let mut state = super::TaskLoopState::new(Instant::now());
        let control = super::TaskControl {
            wake: &wake,
            stop: &stop,
            output_prefix: &output_prefix,
            prefix: &mut prefix,
            output_drained: &mut drained,
            host_commands_pending: &host_commands_pending,
            host_commands: &host_commands,
        };

        // Drain the Kitty denial while the clipboard read is awaiting
        // approval: it must be held behind the pending clipboard read.
        let mut effects = crate::TerminalEffects::default();
        super::drain_host_commands(
            &mut state,
            &mut io,
            &control,
            Instant::now() + Duration::from_secs(1),
            &mut effects,
        );
        assert!(effects.host_bytes.is_empty());
        assert!(effects.clipboard_replies.is_empty());

        // Deny the clipboard read, then drain two commands in one pass where
        // the first drains the clipboard completion (with deferred Kitty
        // denial) and the second triggers a host report behind a queued
        // clipboard reply.
        drop(approval);
        let mut batch_effects = crate::TerminalEffects::default();
        batch_effects
            .clipboard_replies
            .push(crate::io::clipboard::ClipboardReply::unguarded(
                b"CLIP-FIRST|".to_vec(),
            ));
        io.terminal.queue_host_reply(b"REPORT-LAST").unwrap();
        host_commands
            .lock()
            .push_back(crate::HostCommand::SetViewHidden(true));
        host_commands_pending.store(true, Ordering::Release);
        super::drain_host_commands(
            &mut state,
            &mut io,
            &control,
            Instant::now() + Duration::from_secs(1),
            &mut batch_effects,
        );
        // Existing clipboard_replies must stay ahead of host reports drained
        // afterward.
        assert!(batch_effects.host_bytes.is_empty());
        batch_effects.encode_clipboard_replies();
        assert_eq!(
            batch_effects.host_bytes,
            b"CLIP-FIRST|KITTY-AFTER-CLIPREPORT-LAST"
        );
    }

    #[test]
    fn locator_input_commands_serialize_and_publish_mirror_before_reply() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        let mut term = TestTerm::new_80x24();
        // Enable one-shot DEC Locator reporting on button press (CSI 2;2'z +
        // CSI 1'{).
        term.process(b"\x1b[2;2'z\x1b[1'{");
        assert!(matches!(
            term.inner.input_mirror().mouse_tracking,
            crate::MouseTracking::Locator { .. }
        ));

        let reader = reader_with_ended_output(b"", pty_pipe41::PtyOutputEnd::Eof);
        let (snapshot_publisher, _output) = crate::terminal_snapshot_buffer(&mut term.inner);
        let (input_mirror_publisher, input_mirror) = crate::input_mirror_channel(&term.inner);
        let mut io = super::TaskIo {
            name: "test-locator",
            terminal: term.inner,
            pty_reader: reader,
            pty_resize: None,
            snapshot_publisher,
            input_mirror_publisher,
            snapshot_ready: &|| {},
            tee_read: Box::new(|_| {}),
            deliver_effects: Box::new(|_| {}),
        };

        let wake = Arc::new(tokio::sync::Notify::new());
        let stop = Arc::new(AtomicBool::new(false));
        let output_prefix = Mutex::default();
        let mut prefix = None;
        let mut drained = None;
        let host_commands_pending = AtomicBool::new(true);
        let (reply, reply_rx) = crate::host_reply_channel();
        let (leave_reply, leave_rx) = crate::host_reply_channel();
        let mut queue = VecDeque::new();
        queue.push_back(crate::HostCommand::LocatorInput {
            input: crate::LocatorInput::Mouse {
                input: crate::HostMouse {
                    kind: crate::MouseEventKind::Press,
                    button: crate::MouseButton::Left,
                    col: 3,
                    row: 2,
                    pixel_x: 24,
                    pixel_y: 32,
                    mods: crate::MouseModifiers::default(),
                },
                expected_geometry_generation: 0,
            },
            reply,
        });
        queue.push_back(crate::HostCommand::LocatorInput {
            input: crate::LocatorInput::Leave,
            reply: leave_reply,
        });
        let host_commands = Mutex::new(queue);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut task = pin!(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));

            let deadline = Instant::now() + Duration::from_secs(5);
            let mut outcome = None;
            let mut leave_result = None;
            while outcome.is_none() || leave_result.is_none() {
                assert!(
                    Instant::now() < deadline,
                    "locator replies did not arrive before deadline"
                );
                assert!(
                    poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                if outcome.is_none() {
                    outcome = reply_rx.try_recv().ok();
                }
                if leave_result.is_none() {
                    leave_result = leave_rx.try_recv().ok();
                }
                if outcome.is_none() || leave_result.is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }

            let outcome = outcome.unwrap();
            assert!(outcome.applied);
            assert_eq!(outcome.host_bytes, b"\x1b[2;4;3;4;1&w");
            let leave = leave_result.unwrap();
            assert!(leave.applied);
            assert!(leave.host_bytes.is_empty());
            // One-shot DEC Locator disarm must already be visible in
            // InputMirror by the time the caller receives the reply.
            assert_eq!(
                input_mirror.load().mouse_tracking,
                crate::MouseTracking::Off
            );

            stop.store(true, Ordering::Release);
            wake.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(2), task.as_mut()).await;
        });
    }

    #[test]
    fn locator_mouse_rejects_stale_resize_epoch_after_queued_resize() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        let mut term = TestTerm::new_80x24();
        // Enable one-shot DEC Locator reporting on button press (CSI 2;2'z +
        // CSI 1'{).
        term.process(b"\x1b[2;2'z\x1b[1'{");
        let stale_geometry_generation = term.inner.input_mirror().geometry_generation;

        let reader = reader_with_ended_output(b"", pty_pipe41::PtyOutputEnd::Eof);
        let (snapshot_publisher, _output) = crate::terminal_snapshot_buffer(&mut term.inner);
        let (input_mirror_publisher, input_mirror) = crate::input_mirror_channel(&term.inner);
        let mut io = super::TaskIo {
            name: "test-locator-resize",
            terminal: term.inner,
            pty_reader: reader,
            pty_resize: None,
            snapshot_publisher,
            input_mirror_publisher,
            snapshot_ready: &|| {},
            tee_read: Box::new(|_| {}),
            deliver_effects: Box::new(|_| {}),
        };

        let wake = Arc::new(tokio::sync::Notify::new());
        let stop = Arc::new(AtomicBool::new(false));
        let output_prefix = Mutex::default();
        let mut prefix = None;
        let mut drained = None;
        let host_commands_pending = AtomicBool::new(true);
        let (mouse_reply, mouse_rx) = crate::host_reply_channel();
        let mut queue = VecDeque::new();
        queue.push_back(crate::HostCommand::ResizeGrid {
            cols: 40,
            rows: 12,
            cell_width: 8,
            cell_height: 16,
            coverage: Arc::new(DummyCoverage),
            resize_epoch: Some(1),
        });
        queue.push_back(crate::HostCommand::LocatorInput {
            input: crate::LocatorInput::Mouse {
                input: crate::HostMouse {
                    kind: crate::MouseEventKind::Press,
                    button: crate::MouseButton::Left,
                    col: 79,
                    row: 23,
                    pixel_x: 632,
                    pixel_y: 368,
                    mods: crate::MouseModifiers::default(),
                },
                expected_geometry_generation: stale_geometry_generation,
            },
            reply: mouse_reply,
        });
        let host_commands = Mutex::new(queue);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut task = pin!(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));

            let deadline = Instant::now() + Duration::from_secs(5);
            let mut outcome = None;
            while outcome.is_none() {
                assert!(
                    Instant::now() < deadline,
                    "locator reply did not arrive before deadline"
                );
                assert!(
                    poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                outcome = mouse_rx.try_recv().ok();
                if outcome.is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }

            let outcome = outcome.unwrap();
            assert!(!outcome.applied);
            assert!(outcome.host_bytes.is_empty());
            // The stale pre-resize press must not disarm the one-shot locator.
            assert!(matches!(
                input_mirror.load().mouse_tracking,
                crate::MouseTracking::Locator { one_shot: true, .. }
            ));

            stop.store(true, Ordering::Release);
            wake.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(2), task.as_mut()).await;
        });
    }

    #[test]
    fn locator_release_across_queued_resize_clears_button_without_stale_coords() {
        use std::future::Future;
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        let mut term = TestTerm::new_80x24();
        // Continuous DEC Locator reporting on press + release (`CSI 1;2'z` +
        // `CSI 1;3'{`).
        term.process(b"\x1b[1;2'z\x1b[1;3'{");
        let initial_geometry_generation = term.inner.input_mirror().geometry_generation;

        let reader = reader_with_ended_output(b"", pty_pipe41::PtyOutputEnd::Eof);
        let (snapshot_publisher, _output) = crate::terminal_snapshot_buffer(&mut term.inner);
        let (input_mirror_publisher, _input_mirror) = crate::input_mirror_channel(&term.inner);
        let mut io = super::TaskIo {
            name: "test-locator-release-resize",
            terminal: term.inner,
            pty_reader: reader,
            pty_resize: None,
            snapshot_publisher,
            input_mirror_publisher,
            snapshot_ready: &|| {},
            tee_read: Box::new(|_| {}),
            deliver_effects: Box::new(|_| {}),
        };

        let wake = Arc::new(tokio::sync::Notify::new());
        let stop = Arc::new(AtomicBool::new(false));
        let output_prefix = Mutex::default();
        let mut prefix = None;
        let mut drained = None;
        let host_commands_pending = AtomicBool::new(true);
        let (press_reply, press_rx) = crate::host_reply_channel();
        let (release_reply, release_rx) = crate::host_reply_channel();
        let (motion_reply, motion_rx) = crate::host_reply_channel();
        let mut queue = VecDeque::new();
        queue.push_back(crate::HostCommand::LocatorInput {
            input: crate::LocatorInput::Mouse {
                input: crate::HostMouse {
                    kind: crate::MouseEventKind::Press,
                    button: crate::MouseButton::Left,
                    col: 3,
                    row: 2,
                    pixel_x: 24,
                    pixel_y: 32,
                    mods: crate::MouseModifiers::default(),
                },
                expected_geometry_generation: initial_geometry_generation,
            },
            reply: press_reply,
        });
        queue.push_back(crate::HostCommand::ResizeGrid {
            cols: 40,
            rows: 12,
            cell_width: 8,
            cell_height: 16,
            coverage: Arc::new(DummyCoverage),
            resize_epoch: Some(1),
        });
        // Release arrives with the pre-resize generation and out-of-bounds
        // coordinates: must clear the held button and report unavailable
        // rather than installing stale coordinates or sticking the button.
        queue.push_back(crate::HostCommand::LocatorInput {
            input: crate::LocatorInput::Mouse {
                input: crate::HostMouse {
                    kind: crate::MouseEventKind::Release,
                    button: crate::MouseButton::Left,
                    col: 79,
                    row: 23,
                    pixel_x: 632,
                    pixel_y: 368,
                    mods: crate::MouseModifiers::default(),
                },
                expected_geometry_generation: initial_geometry_generation,
            },
            reply: release_reply,
        });
        // A post-resize motion restores position; verify button mask is 0.
        queue.push_back(crate::HostCommand::LocatorInput {
            input: crate::LocatorInput::Mouse {
                input: crate::HostMouse {
                    kind: crate::MouseEventKind::Motion,
                    button: crate::MouseButton::None,
                    col: 1,
                    row: 1,
                    pixel_x: 8,
                    pixel_y: 16,
                    mods: crate::MouseModifiers::default(),
                },
                expected_geometry_generation: initial_geometry_generation + 1,
            },
            reply: motion_reply,
        });
        let host_commands = Mutex::new(queue);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut task = pin!(super::run_terminal_task(
                &mut io,
                super::TaskControl {
                    wake: &wake,
                    stop: &stop,
                    output_prefix: &output_prefix,
                    prefix: &mut prefix,
                    output_drained: &mut drained,
                    host_commands_pending: &host_commands_pending,
                    host_commands: &host_commands,
                },
            ));

            let deadline = Instant::now() + Duration::from_secs(5);
            let mut press = None;
            let mut release = None;
            let mut motion = None;
            while press.is_none() || release.is_none() || motion.is_none() {
                assert!(
                    Instant::now() < deadline,
                    "locator replies did not arrive before deadline"
                );
                assert!(
                    poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                if press.is_none() {
                    press = press_rx.try_recv().ok();
                }
                if release.is_none() {
                    release = release_rx.try_recv().ok();
                }
                if motion.is_none() {
                    motion = motion_rx.try_recv().ok();
                }
                if press.is_none() || release.is_none() || motion.is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }

            assert_eq!(press.unwrap().host_bytes, b"\x1b[2;4;3;4;1&w");
            let release = release.unwrap();
            assert!(release.applied);
            assert_eq!(release.host_bytes, b"\x1b[0&w");
            assert!(motion.unwrap().applied);

            stop.store(true, Ordering::Release);
            wake.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(2), task.as_mut()).await;
        });

        let effects = TerminalProcessor::new().process_bytes(&mut io.terminal, b"\x1b['|");
        // Button mask must be 0 (not stuck at 4) at post-resize cell (2, 2).
        assert_eq!(effects.host_bytes, b"\x1b[1;0;2;2;1&w");
    }

    #[test]
    fn locator_mouse_rejects_stale_coords_after_protocol_driven_resize() {
        let mut term = TestTerm::new_80x24();
        // Enable DECCOLM (CSI ? 40 h) and DEC Locator press + release.
        term.process(b"\x1b[?40h\x1b[1;2'z\x1b[1;3'{");
        let pre_resize_gen = term.inner.input_mirror().geometry_generation;

        // Press at (3, 2) at the pre-resize generation.
        let (press_tx, press_rx) = crate::host_reply_channel();
        crate::apply_host_command_sync(
            &mut term.inner,
            None,
            crate::HostCommand::LocatorInput {
                input: crate::LocatorInput::Mouse {
                    input: crate::HostMouse {
                        kind: crate::MouseEventKind::Press,
                        button: crate::MouseButton::Left,
                        col: 3,
                        row: 2,
                        pixel_x: 24,
                        pixel_y: 32,
                        mods: crate::MouseModifiers::default(),
                    },
                    expected_geometry_generation: pre_resize_gen,
                },
                reply: press_tx,
            },
        );
        assert_eq!(press_rx.recv().unwrap().host_bytes, b"\x1b[2;4;3;4;1&w");

        // Protocol-driven DECSSDT enables the host-writable status line,
        // shrinking the viewport from 24 to 23 rows without touching
        // host_resize_epoch.
        term.process(b"\x1b[2$~");
        assert_eq!(term.inner.input_mirror().viewport_rows, 23);
        assert_eq!(term.inner.input_mirror().host_resize_epoch, 0);
        assert_ne!(
            term.inner.input_mirror().geometry_generation,
            pre_resize_gen
        );

        // Stale pre-DECCOLM motion is rejected.
        let (motion_tx, motion_rx) = crate::host_reply_channel();
        crate::apply_host_command_sync(
            &mut term.inner,
            None,
            crate::HostCommand::LocatorInput {
                input: crate::LocatorInput::Mouse {
                    input: crate::HostMouse {
                        kind: crate::MouseEventKind::Motion,
                        button: crate::MouseButton::None,
                        col: 79,
                        row: 23,
                        pixel_x: 632,
                        pixel_y: 368,
                        mods: crate::MouseModifiers::default(),
                    },
                    expected_geometry_generation: pre_resize_gen,
                },
                reply: motion_tx,
            },
        );
        let stale_motion = motion_rx.recv().unwrap();
        assert!(!stale_motion.applied);
        assert!(stale_motion.host_bytes.is_empty());

        // Stale pre-DECCOLM release still clears the button and emits
        // unavailable (`CSI 0&w`) instead of installing stale coordinates.
        let (release_tx, release_rx) = crate::host_reply_channel();
        crate::apply_host_command_sync(
            &mut term.inner,
            None,
            crate::HostCommand::LocatorInput {
                input: crate::LocatorInput::Mouse {
                    input: crate::HostMouse {
                        kind: crate::MouseEventKind::Release,
                        button: crate::MouseButton::Left,
                        col: 79,
                        row: 23,
                        pixel_x: 632,
                        pixel_y: 368,
                        mods: crate::MouseModifiers::default(),
                    },
                    expected_geometry_generation: pre_resize_gen,
                },
                reply: release_tx,
            },
        );
        let stale_release = release_rx.recv().unwrap();
        assert!(stale_release.applied);
        assert_eq!(stale_release.host_bytes, b"\x1b[0&w");
    }

    #[test]
    fn selection_autoscroll_defers_when_geometry_generation_changes() {
        let mut term = TestTerm::new(20, 4, 50, 16, 8);
        for idx in 0..10 {
            term.process(format!("line {idx}\r\n").as_bytes());
        }
        assert_eq!(term.scroll_viewport_up(3), 3);
        let initial_offset = term.inner.viewport_offset();
        let stale_gen = term.inner.input_mirror().geometry_generation;

        // Start a live selection on the visible viewport.
        let (start_tx, start_rx) = crate::host_reply_channel();
        crate::apply_host_command_sync(
            &mut term.inner,
            None,
            crate::HostCommand::Selection(Box::new(crate::SelectionCommand::Start(
                crate::StartSelectionRequest {
                    presented: None,
                    output_synchronized_hint: false,
                    col: 0,
                    viewport_row: 0,
                    expected_geometry_generation: Some(stale_gen),
                    shift: false,
                    alt: false,
                    mode: crate::selection::SelectionMode::Word,
                    reply: start_tx,
                },
            ))),
        );
        assert!(matches!(
            start_rx.recv().unwrap(),
            crate::StartSelectionOutcome::Live {
                selection_started: true,
                ..
            }
        ));

        // Height-only resize preserves the live selection while advancing
        // geometry_generation.
        term.inner.resize(20, 6);
        assert!(term.inner.has_selection());
        assert_ne!(term.inner.input_mirror().geometry_generation, stale_gen);
        let offset_after_resize = term.inner.viewport_offset();

        // A stale headless Start request rejects without replacing selection.
        let (stale_start_tx, stale_start_rx) = crate::host_reply_channel();
        crate::apply_host_command_sync(
            &mut term.inner,
            None,
            crate::HostCommand::Selection(Box::new(crate::SelectionCommand::Start(
                crate::StartSelectionRequest {
                    presented: None,
                    output_synchronized_hint: false,
                    col: 0,
                    viewport_row: 3,
                    expected_geometry_generation: Some(stale_gen),
                    shift: false,
                    alt: false,
                    mode: crate::selection::SelectionMode::Char,
                    reply: stale_start_tx,
                },
            ))),
        );
        assert!(matches!(
            stale_start_rx.recv().unwrap(),
            crate::StartSelectionOutcome::Stale
        ));
        assert!(term.inner.has_selection());

        // An autoscroll request computed from the pre-resize mirror must defer
        // without scrolling or extending to stale pre-resize coordinates.
        let (scroll_tx, scroll_rx) = crate::host_reply_channel();
        crate::apply_host_command_sync(
            &mut term.inner,
            None,
            crate::HostCommand::Selection(Box::new(crate::SelectionCommand::Autoscroll(
                crate::SelectionAutoscrollRequest {
                    direction_up: false,
                    presented: None,
                    captured: None,
                    output_synchronized_hint: false,
                    col: 0,
                    viewport_row: 3,
                    expected_geometry_generation: stale_gen,
                    reply: scroll_tx,
                },
            ))),
        );
        assert!(matches!(
            scroll_rx.recv().unwrap(),
            crate::SelectionAutoscrollOutcome::WaitingForPresentation
        ));
        assert_eq!(term.inner.viewport_offset(), offset_after_resize);
        assert!(initial_offset > 0);
    }

    #[test]
    fn open_gutter_popup_omits_cleanup_token_when_prompt_has_no_selectable_command() {
        let mut term = TestTerm::new(20, 4, 50, 16, 8);
        // Prompt with no OSC 133;B command-start marker, plus an unrelated
        // existing selection on the output line.
        term.process(
            b"\x1b]133;A\x07$ prompt\r\n\x1b]133;C\x07unrelated output\r\n\x1b]133;D;0\x07",
        );
        let (start_tx, start_rx) = crate::host_reply_channel();
        crate::apply_host_command_sync(
            &mut term.inner,
            None,
            crate::HostCommand::Selection(Box::new(crate::SelectionCommand::Start(
                crate::StartSelectionRequest {
                    presented: None,
                    output_synchronized_hint: false,
                    col: 0,
                    viewport_row: 2,
                    expected_geometry_generation: None,
                    shift: false,
                    alt: false,
                    mode: crate::selection::SelectionMode::Word,
                    reply: start_tx,
                },
            ))),
        );
        assert!(matches!(
            start_rx.recv().unwrap(),
            crate::StartSelectionOutcome::Live {
                selection_started: true,
                ..
            }
        ));
        let existing_revision = term.inner.selection_revision();

        let (popup_tx, popup_rx) = crate::host_reply_channel();
        crate::apply_host_command_sync(
            &mut term.inner,
            None,
            crate::HostCommand::OpenGutterPopup(Box::new(crate::OpenGutterPopupRequest {
                presented: None,
                output_synchronized_hint: false,
                screen_row: 1,
                expected_geometry_generation: None,
                clear_previous_selection: false,
                reply: popup_tx,
            })),
        );
        let crate::OpenGutterPopupOutcome::Opened(block) = popup_rx.recv().unwrap() else {
            panic!("expected gutter popup block to open");
        };
        assert_eq!(term.inner.selection_revision(), existing_revision);
        assert!(
            block.selection_clear.is_none(),
            "must not capture unrelated selection as gutter cleanup token"
        );
    }
}

//! Typed host-originated commands executed on the terminal worker task.

mod gutter;
mod selection;

use std::any::Any;
use std::collections::VecDeque;
use std::io;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use clip41::ClipboardKind;
use clip41::mime::PasteFormats;
use config41::Config;
use config41::FeaturePermissions;
pub use gutter::GutterCommandBlock;
pub use gutter::OpenGutterPopupOutcome;
pub use gutter::OpenGutterPopupRequest;
use gutter::execute_open_gutter_popup;
use pty_pipe41::EditKeyRun;
use pty_pipe41::InputDelivery;
use pty_pipe41::PtyForeground;
use pty_pipe41::PtyGeometry;
use pty_pipe41::PtyInputHandle;
use pty_pipe41::PtyResize;
use pty_pipe41::WriteReservation;
pub use selection::ExtendDragOutcome;
pub use selection::ExtendDragRequest;
pub use selection::LiveSelectionCopy;
pub use selection::LiveSelectionRead;
pub use selection::SelectionAutoscrollOutcome;
pub use selection::SelectionAutoscrollRequest;
pub use selection::SelectionCommand;
use selection::SelectionReply;
pub use selection::StartSelectionOutcome;
pub use selection::StartSelectionRequest;
use selection::execute_selection_command;

use crate::C1Mode;
use crate::GlyphCoverage;
use crate::HostInput;
use crate::HostMouse;
use crate::MouseEventKind;
use crate::MouseTracking;
use crate::PasteMode;
use crate::PreparedKittyFile;
use crate::PromptInputMirror;
use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::TerminalEffects;
use crate::apply_host_input;
use crate::graphics::animation::KittyFrameRenderOffload;
use crate::processing::TerminalAccess;
use crate::settings::RuntimeSettings;
use crate::view::ScrollTarget;
use crate::view::SearchAction;

/// Opaque drop token carried alongside a host command until the worker
/// finishes consuming (or discarding) it.
pub type HostCommandSlot = Box<dyn Any + Send>;

/// One-shot, nonblocking reply sender for synchronous host commands.
///
/// Always backed by a capacity-1 channel so delivering a reply can never block
/// the terminal worker or deadlock synchronous callers.
pub struct HostReply<T>(mpsc::SyncSender<T>);

/// Receiving half paired with [`HostReply`].
pub struct HostReplyReceiver<T>(mpsc::Receiver<T>);

/// Create a paired one-shot [`HostReply`] / [`HostReplyReceiver`] channel.
pub fn host_reply_channel<T>() -> (HostReply<T>, HostReplyReceiver<T>) {
    let (tx, rx) = mpsc::sync_channel(1);
    (HostReply(tx), HostReplyReceiver(rx))
}

impl<T> HostReply<T> {
    pub(crate) fn send(
        self,
        value: T,
    ) {
        let _ = self.0.try_send(value);
    }
}

impl<T> HostReplyReceiver<T> {
    pub fn recv(self) -> Result<T, mpsc::RecvError> {
        self.0.recv()
    }

    pub fn try_recv(&self) -> Result<T, mpsc::TryRecvError> {
        self.0.try_recv()
    }
}

/// Owned counterpart of [`SearchAction`] for cross-thread host commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedSearchAction {
    Open,
    OpenRegex,
    ToggleRegex,
    Close,
    Append(String),
    Backspace,
    Previous,
    Next,
}

impl From<SearchAction<'_>> for OwnedSearchAction {
    fn from(action: SearchAction<'_>) -> Self {
        match action {
            SearchAction::Open => Self::Open,
            SearchAction::OpenRegex => Self::OpenRegex,
            SearchAction::ToggleRegex => Self::ToggleRegex,
            SearchAction::Close => Self::Close,
            SearchAction::Append(text) => Self::Append(text.to_owned()),
            SearchAction::Backspace => Self::Backspace,
            SearchAction::Previous => Self::Previous,
            SearchAction::Next => Self::Next,
        }
    }
}

impl OwnedSearchAction {
    pub fn as_action(&self) -> SearchAction<'_> {
        match self {
            Self::Open => SearchAction::Open,
            Self::OpenRegex => SearchAction::OpenRegex,
            Self::ToggleRegex => SearchAction::ToggleRegex,
            Self::Close => SearchAction::Close,
            Self::Append(text) => SearchAction::Append(text),
            Self::Backspace => SearchAction::Backspace,
            Self::Previous => SearchAction::Previous,
            Self::Next => SearchAction::Next,
        }
    }
}

/// Write mode for a worker-serialized ANSI half-duplex (`SRM`) local-echo
/// input transaction.
pub enum LocalEchoWrite {
    Plain,
    Tracked {
        reservation: Option<WriteReservation>,
    },
    Interrupt {
        release_bytes: usize,
    },
    Followup {
        delivery: InputDelivery,
        has_release: bool,
    },
}

/// Writer return value from an accepted [`LocalEchoWrite`].
pub enum LocalEchoOutcome {
    Plain,
    Tracked {
        delivery: InputDelivery,
        reservation: Option<WriteReservation>,
    },
    Interrupt {
        release: Option<WriteReservation>,
    },
}

/// Result of executing [`HostCommand::EchoKeyboardInput`] atomically on the
/// terminal worker task.
pub struct LocalEchoResult {
    pub outcome: LocalEchoOutcome,
    pub prompt: PromptInputMirror,
    pub needs_snapshot: bool,
}

/// Request payload for [`HostCommand::EchoKeyboardInput`].
pub struct LocalEchoRequest {
    pub writer: PtyInputHandle,
    pub bytes: Vec<u8>,
    pub write: LocalEchoWrite,
    /// Optional hook invoked on the worker thread immediately after the PTY
    /// write succeeds and before the worker reads subsequent PTY output.
    pub on_written: Option<Box<dyn FnOnce() + Send>>,
    pub reply: HostReply<io::Result<LocalEchoResult>>,
}

/// Live terminal and foreground state that must still match when committing a
/// clipboard or popup rerun paste on the worker task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteTargetCheck {
    pub alternate: bool,
    pub bracketed: bool,
    pub paste_events: bool,
    pub phase: ShellIntegrationPhase,
    pub prompt: Option<u64>,
    pub foreground: Option<u32>,
    pub expected_c1: Option<C1Mode>,
}

/// Live shell-editor invariants rechecked on the worker before committing a
/// deferred editor paste or dependent edit/submit/cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorModeCheck {
    pub prompt: Option<u64>,
    pub bracketed_paste: Option<bool>,
    pub require_bash_multiline_replay: bool,
    pub app_cursor_keys: Option<bool>,
}

/// Write mode for a deferred command-editor paste or dependent replay on the
/// worker task.
pub enum EditorPasteWrite {
    EncodedEdit {
        spans: Vec<Range<usize>>,
        bracketed: bool,
        key_runs: Vec<EditKeyRun>,
        predecessor: Option<InputDelivery>,
    },
    ShellEdit {
        predecessor: Option<InputDelivery>,
    },
    Interrupt,
}

/// Payload kind for [`HostCommand::CommitPaste`].
pub enum PasteCommitPayload {
    /// Finish a deferred clipboard paste using prepared bytes.
    DeferredBytes(Vec<u8>),
    /// Announce a Kitty OSC 5522 paste event (installing `paste_grant`
    /// atomically) and finish the deferred paste.
    KittyEvent {
        kind: ClipboardKind,
        formats: PasteFormats,
        nonce: Option<[u8; 24]>,
    },
    /// Encode and queue a standalone popup rerun paste (`write_edit_paste`).
    PopupRerun { text: String, mode: PasteMode },
    /// Validate live paste target and shell-editor modes, queue a deferred
    /// command-editor paste or dependent write, and optionally clear selection
    /// and reset the viewport atomically on the worker task.
    EditorWrite {
        bytes: Vec<u8>,
        mode_check: Option<EditorModeCheck>,
        write: EditorPasteWrite,
        clear_selection: bool,
        reset_viewport: bool,
    },
}

/// Result of an accepted [`HostCommand::CommitPaste`].
pub struct CommitPasteResult {
    pub prompt: Option<PromptInputMirror>,
    pub delivery: Option<InputDelivery>,
}

/// Failure reason for [`HostCommand::CommitPaste`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitPasteError {
    TargetChanged,
    StateChanged,
    Empty,
    WriteFailed,
}

/// Request payload for [`HostCommand::CommitPaste`].
pub struct CommitPasteRequest {
    pub writer: PtyInputHandle,
    pub foreground: PtyForeground,
    pub exited: Arc<AtomicBool>,
    pub expected: PasteTargetCheck,
    pub payload: PasteCommitPayload,
    pub reply: HostReply<Result<CommitPasteResult, CommitPasteError>>,
}

/// Request payload for [`HostCommand::PasteSearch`].
pub struct PasteSearchRequest {
    pub text: String,
    pub followups: Vec<OwnedSearchAction>,
    pub max_query_bytes: usize,
    pub reply: HostReply<Result<(), &'static str>>,
}

/// Host-originated DEC locator transition serialized on the terminal worker.
///
/// DEC locator state (`position`, `buttons`, `filter`, one-shot disarm, and
/// pointer shape) is jointly mutated and queried by PTY escape sequences
/// (`DECRQLP`, `DECEFR`, `DECELR`, `DECSLE`), so mutations run on the worker
/// and return encoded report bytes for the UI thread's shared `PtyWriter`
/// path. Because the UI thread awaits each reply and writes the bytes before
/// processing the next pointer or focus event, UI-to-UI ordering
/// (`PointerLeft`, `Mouse`, `FocusLost` + `CSI O`) stays intact without
/// duplicating `PtyWriter` reservation, delivery, and shell-handoff logic
/// across crates. This intentionally accepts the narrow cross-thread
/// scheduling window where a PTY-originated `DECRQLP` reply parsed right after
/// the worker replies can enter the PTY queue ahead of the UI-written locator
/// report (matching the concurrent-writer model already used by standard xterm
/// mouse and keyboard input).
pub enum LocatorInput {
    Mouse {
        input: HostMouse,
        expected_geometry_generation: u64,
    },
    /// Clear DEC locator position and consume any active filter rectangle on
    /// pointer leave or focus loss.
    Leave,
}

/// Result of executing a [`LocatorInput`] transition on the terminal worker.
pub struct LocatorInputResult {
    /// Encoded DEC locator report bytes (empty when no report fired or when
    /// the request was rejected as stale).
    pub host_bytes: Vec<u8>,
    /// Whether the event was applied (`false` when locator tracking was no
    /// longer active or `expected_geometry_generation` did not match the
    /// worker's current geometry generation).
    pub applied: bool,
    /// Whether `modes.pointer` changed (for example, one-shot disarm).
    pub pointer_changed: bool,
    /// Latest prompt mirror for shell handoff tracking after a successful PTY
    /// write.
    pub prompt: PromptInputMirror,
}

/// Host-originated mutation queued for execution on the terminal worker task.
pub enum HostCommand {
    /// Synchronize the terminal grid, font metrics, and PTY geometry.
    /// Supersedes queued `ResizeGrid`, `CellDimensions`, and `RetryPtySize`
    /// commands in the trailing coalesceable run.
    ResizeGrid {
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        coverage: Arc<dyn GlyphCoverage>,
        resize_epoch: Option<u64>,
    },
    /// Synchronize pixel cell dimensions, glyph coverage, and PTY geometry.
    /// Supersedes queued `CellDimensions` commands in the trailing
    /// coalesceable run.
    CellDimensions {
        cell_width: u32,
        cell_height: u32,
        coverage: Arc<dyn GlyphCoverage>,
        resize_epoch: Option<u64>,
    },
    /// Re-apply the terminal's current geometry to the PTY if a prior resize
    /// fell out of sync. Supersedes queued `RetryPtySize` commands in the
    /// trailing coalesceable run.
    RetryPtySize { coverage: Arc<dyn GlyphCoverage> },
    /// Apply runtime configuration settings and optional scrollback trim.
    ApplySettings {
        config: Box<Config>,
        approved_trim_limit: Option<u32>,
        allow_host_resize: bool,
        resize_epoch: Option<u64>,
    },
    /// Replace the pane's feature permissions.
    SetFeaturePermissions(Box<FeaturePermissions>),
    /// Update whether VT host-resize sequences are permitted on this pane.
    SetHostResizePermission(bool),
    /// Update the monitor pixel dimensions reported to XTWINOPS queries.
    /// Supersedes queued `SetMonitorPixels` commands in the trailing
    /// coalesceable run.
    SetMonitorPixels(Option<(u32, u32)>),
    /// Update whether the terminal view is hidden (minimized/occluded/tabbed).
    SetViewHidden(bool),
    /// Cycle the runtime emoji compatibility mode and report the resulting
    /// mode via [`TerminalEffects::emoji_compatibility_mode`].
    CycleEmojiCompatibility,
    /// Apply one search action on the view's Find state.
    UpdateSearch(OwnedSearchAction),
    /// Apply a sequence of search actions under a single shared scan deadline.
    UpdateSearchBatch(Vec<OwnedSearchAction>),
    /// Validate Find query length against live search state, append pasted
    /// text, and replay queued Find keys under one shared scan deadline.
    PasteSearch(Box<PasteSearchRequest>),
    /// Signal the sender after all prior non-Kitty host commands have run and
    /// the updated `InputMirror` has been published. Deferred Kitty file
    /// commands may still be waiting on an in-flight offload so UI barriers
    /// never stall behind image decoding or animation frame rendering.
    SyncBarrier(HostReply<()>),
    /// Scroll the viewport by one page up or down.
    ScrollPage { up: bool },
    /// Scroll the viewport by `lines` (negative = up, positive = down).
    ScrollLines(i32),
    /// Scroll the viewport to a prompt/mark/command target.
    ScrollTo(ScrollTarget),
    /// Reset the viewport to the live bottom (`viewport_offset = 0`).
    ResetViewport,
    /// Write keyboard or IME bytes to the PTY and echo them locally under
    /// ANSI half-duplex mode (`SRM`) atomically on the worker task.
    EchoKeyboardInput(Box<LocalEchoRequest>),
    /// Validate live terminal state, install any Kitty paste grant, write the
    /// paste to the PTY, and reset the viewport atomically on the worker task.
    CommitPaste(Box<CommitPasteRequest>),
    /// Serialize DEC locator mouse, pointer-leave, and focus-loss transitions
    /// on the terminal worker task.
    LocatorInput {
        input: LocatorInput,
        reply: HostReply<LocatorInputResult>,
    },
    /// Run a typed selection query or mutation on the terminal worker task.
    Selection(Box<SelectionCommand>),
    /// Validate the clicked frame, select the clicked command block, and
    /// extract its gutter popup text on the terminal worker task.
    OpenGutterPopup(Box<OpenGutterPopupRequest>),
    /// Deliver queued Kitty graphics file denial replies in order.
    KittyFileDenials {
        replies: Vec<Vec<u8>>,
        slot: Option<HostCommandSlot>,
    },
    /// Apply a prepared Kitty graphics file reply. Any animation frame render
    /// runs on Tokio's blocking pool without holding the terminal lock or
    /// occupying a parser worker thread.
    ApplyKittyFile {
        file: Box<PreparedKittyFile>,
        slot: Option<HostCommandSlot>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoalesceClass {
    ResizeGrid,
    CellDimensions,
    RetryPtySize,
    MonitorPixels,
}

impl CoalesceClass {
    fn supersedes(
        self,
        older: Self,
    ) -> bool {
        match self {
            Self::ResizeGrid => matches!(
                older,
                Self::ResizeGrid | Self::CellDimensions | Self::RetryPtySize
            ),
            Self::CellDimensions => older == Self::CellDimensions,
            Self::RetryPtySize => older == Self::RetryPtySize,
            Self::MonitorPixels => older == Self::MonitorPixels,
        }
    }
}

impl HostCommand {
    fn coalesce_class(&self) -> Option<CoalesceClass> {
        match self {
            Self::ResizeGrid { .. } => Some(CoalesceClass::ResizeGrid),
            Self::CellDimensions { .. } => Some(CoalesceClass::CellDimensions),
            Self::RetryPtySize { .. } => Some(CoalesceClass::RetryPtySize),
            Self::SetMonitorPixels(_) => Some(CoalesceClass::MonitorPixels),
            Self::SetViewHidden(_)
            | Self::ApplySettings { .. }
            | Self::SetFeaturePermissions(_)
            | Self::SetHostResizePermission(_)
            | Self::CycleEmojiCompatibility
            | Self::UpdateSearch(_)
            | Self::UpdateSearchBatch(_)
            | Self::PasteSearch(_)
            | Self::SyncBarrier(_)
            | Self::ScrollPage { .. }
            | Self::ScrollLines(_)
            | Self::ScrollTo(_)
            | Self::ResetViewport
            | Self::EchoKeyboardInput(_)
            | Self::CommitPaste(_)
            | Self::LocatorInput { .. }
            | Self::Selection(_)
            | Self::OpenGutterPopup(_)
            | Self::KittyFileDenials { .. }
            | Self::ApplyKittyFile { .. } => None,
        }
    }

    pub(crate) fn is_kitty_file_command(&self) -> bool {
        matches!(
            self,
            Self::ApplyKittyFile { .. } | Self::KittyFileDenials { .. }
        )
    }

    /// Whether this command is a pure startup-reconciliation command (no
    /// caller callbacks, reply channels, PTY input writes, or async offloads)
    /// that `TerminalThread::spawn` may drain synchronously before starting
    /// the parser worker task.
    pub(crate) fn is_pre_start_reconcile_command(&self) -> bool {
        match self {
            Self::ResizeGrid { .. }
            | Self::CellDimensions { .. }
            | Self::RetryPtySize { .. }
            | Self::ApplySettings { .. }
            | Self::SetFeaturePermissions(_)
            | Self::SetHostResizePermission(_)
            | Self::SetMonitorPixels(_)
            | Self::SetViewHidden(_) => true,
            Self::CycleEmojiCompatibility
            | Self::UpdateSearch(_)
            | Self::UpdateSearchBatch(_)
            | Self::PasteSearch(_)
            | Self::SyncBarrier(_)
            | Self::ScrollPage { .. }
            | Self::ScrollLines(_)
            | Self::ScrollTo(_)
            | Self::ResetViewport
            | Self::EchoKeyboardInput(_)
            | Self::CommitPaste(_)
            | Self::LocatorInput { .. }
            | Self::Selection(_)
            | Self::OpenGutterPopup(_)
            | Self::KittyFileDenials { .. }
            | Self::ApplyKittyFile { .. } => false,
        }
    }
}

/// Push `command` onto `queue`, collapsing any older superseded commands in
/// the trailing coalesceable suffix while treating non-coalesceable commands
/// as strict ordering barriers.
pub(crate) fn enqueue_coalesced(
    queue: &mut VecDeque<HostCommand>,
    command: HostCommand,
) {
    // Preserve every visibility transition (mode 2033 reports both hide and
    // show) while avoiding back-to-back duplicate states.
    if let HostCommand::SetViewHidden(hidden) = command
        && matches!(queue.back(), Some(HostCommand::SetViewHidden(prev)) if *prev == hidden)
    {
        return;
    }
    if let Some(key) = command.coalesce_class() {
        let mut barrier = queue.len();
        while barrier > 0 && queue[barrier - 1].coalesce_class().is_some() {
            barrier -= 1;
        }
        let mut idx = barrier;
        while idx < queue.len() {
            if queue[idx]
                .coalesce_class()
                .is_some_and(|old| key.supersedes(old))
            {
                queue.remove(idx);
            } else {
                idx += 1;
            }
        }
    }
    queue.push_back(command);
}

pub(crate) struct HostKittyFileOffload {
    pub(crate) job: KittyFrameRenderOffload,
    pub(crate) slot: Option<HostCommandSlot>,
}

/// Typed reply delivered after the worker publishes the updated `InputMirror`.
pub(crate) enum PostPublishReply {
    Barrier(HostReply<()>),
    PasteSearch(
        HostReply<Result<(), &'static str>>,
        Result<(), &'static str>,
    ),
    LocalEcho(
        HostReply<io::Result<LocalEchoResult>>,
        io::Result<LocalEchoResult>,
    ),
    CommitPaste(
        HostReply<Result<CommitPasteResult, CommitPasteError>>,
        Result<CommitPasteResult, CommitPasteError>,
    ),
    LocatorInput(HostReply<LocatorInputResult>, LocatorInputResult),
    Selection(SelectionReply),
    OpenGutterPopup(HostReply<OpenGutterPopupOutcome>, OpenGutterPopupOutcome),
}

impl PostPublishReply {
    pub(crate) fn deliver(self) {
        match self {
            Self::Barrier(tx) => tx.send(()),
            Self::PasteSearch(tx, result) => tx.send(result),
            Self::LocalEcho(tx, result) => tx.send(result),
            Self::CommitPaste(tx, result) => tx.send(result),
            Self::LocatorInput(tx, result) => tx.send(result),
            Self::Selection(reply) => reply.deliver(),
            Self::OpenGutterPopup(tx, outcome) => tx.send(outcome),
        }
    }
}

pub(crate) struct HostCommandOutcome {
    pub(crate) offload: Option<HostKittyFileOffload>,
    pub(crate) reply: Option<PostPublishReply>,
}

fn pty_geometry(terminal: &Terminal) -> PtyGeometry {
    let viewport = terminal.viewport();
    PtyGeometry {
        cols: viewport.cols,
        rows: viewport.rows,
        cell_width: terminal.cell_width(),
        cell_height: terminal.cell_height(),
    }
}

fn resize_pty_and_report(
    terminal: &mut Terminal,
    pty_resize: Option<&PtyResize>,
    name: &str,
) {
    let Some(pty_resize) = pty_resize else {
        return;
    };
    match pty_resize.resize_to(pty_geometry(terminal)) {
        Ok(()) => terminal.queue_resize_report(),
        Err(error) => warn!("could not resize PTY for {name}: {error}"),
    }
}

fn apply_search_actions_bounded(
    terminal: &mut Terminal,
    actions: Vec<OwnedSearchAction>,
    deadline: utils41::Instant,
) {
    for action in actions {
        if !matches!(
            action,
            OwnedSearchAction::Open | OwnedSearchAction::OpenRegex
        ) && !terminal.search().is_active()
        {
            break;
        }
        terminal.update_search_with_deadline(action.as_action(), deadline);
    }
}

fn execute_local_echo(
    terminal: &mut Terminal,
    request: LocalEchoRequest,
) -> PostPublishReply {
    let LocalEchoRequest {
        writer,
        bytes,
        write,
        on_written,
        reply,
    } = request;
    let outcome = match write {
        LocalEchoWrite::Plain => writer.write(&bytes).map(|()| LocalEchoOutcome::Plain),
        LocalEchoWrite::Tracked { reservation } => {
            writer
                .write_tracked(&bytes)
                .map(|delivery| LocalEchoOutcome::Tracked {
                    delivery,
                    reservation,
                })
        }
        LocalEchoWrite::Interrupt { release_bytes } => writer
            .write_interrupt(&bytes, release_bytes)
            .map(|release| LocalEchoOutcome::Interrupt { release }),
        LocalEchoWrite::Followup {
            delivery,
            has_release,
        } => writer
            .write_followup(&delivery, &bytes, has_release)
            .map(|()| LocalEchoOutcome::Plain),
    };
    let result = outcome.map(|outcome| {
        if let Some(on_written) = on_written {
            on_written();
        }
        let prompt = terminal.input_mirror().prompt;
        let echoed = terminal.echo_keyboard_input(&bytes);
        let scrolled = terminal.scroll_viewport_down(u32::MAX) != 0;
        LocalEchoResult {
            outcome,
            prompt,
            needs_snapshot: echoed || scrolled,
        }
    });
    PostPublishReply::LocalEcho(reply, result)
}

fn execute_commit_paste(
    terminal: &mut Terminal,
    request: CommitPasteRequest,
) -> PostPublishReply {
    let CommitPasteRequest {
        writer,
        foreground,
        exited,
        expected,
        payload,
        reply,
    } = request;
    let result = (|| {
        let mirror = terminal.input_mirror();
        let target_matches = !exited.load(Ordering::Acquire)
            && mirror.on_alt_screen == expected.alternate
            && mirror.bracketed_paste == expected.bracketed
            && mirror.paste_events == expected.paste_events
            && mirror.prompt.phase == expected.phase
            && mirror.prompt.prompt_id == expected.prompt
            && foreground.process_group() == expected.foreground;
        if !target_matches {
            return Err(CommitPasteError::TargetChanged);
        }
        match payload {
            PasteCommitPayload::DeferredBytes(bytes) => {
                if (expected.bracketed || expected.paste_events)
                    .then_some(terminal.pane().modes.c1_mode)
                    != expected.expected_c1
                {
                    return Err(CommitPasteError::TargetChanged);
                }
                if bytes.is_empty()
                    || (expected.bracketed
                        && matches!(
                            bytes.as_slice(),
                            b"\x1b[200~\x1b[201~" | b"\x9b200~\x9b201~"
                        ))
                {
                    return Err(CommitPasteError::Empty);
                }
                writer
                    .finish_deferred_paste_owned(
                        bytes,
                        expected.bracketed && !expected.paste_events,
                    )
                    .map_err(|_| CommitPasteError::WriteFailed)?;
                terminal.set_viewport_offset(0);
                Ok(CommitPasteResult {
                    prompt: Some(mirror.prompt),
                    delivery: None,
                })
            }
            PasteCommitPayload::KittyEvent {
                kind,
                formats,
                nonce,
            } => {
                if Some(terminal.pane().modes.c1_mode) != expected.expected_c1 {
                    return Err(CommitPasteError::TargetChanged);
                }
                let recipient = expected.foreground.map(|group| (foreground, group));
                let bytes = terminal.kitty_paste_event(kind, formats, recipient, nonce);
                if bytes.is_empty() {
                    return Err(CommitPasteError::Empty);
                }
                writer
                    .finish_deferred_paste_owned(bytes, false)
                    .map_err(|_| CommitPasteError::WriteFailed)?;
                terminal.set_viewport_offset(0);
                Ok(CommitPasteResult {
                    prompt: Some(mirror.prompt),
                    delivery: None,
                })
            }
            PasteCommitPayload::PopupRerun { text, mode } => {
                let bracketed = match mode {
                    PasteMode::Bracketed => true,
                    PasteMode::Terminal => expected.bracketed,
                    PasteMode::Clipboard(_) => {
                        expected.bracketed && !terminal.paste_events_enabled()
                    }
                };
                let bytes = apply_host_input(terminal, HostInput::PasteText { text: &text, mode })
                    .host_bytes;
                if bytes.is_empty() {
                    return Ok(CommitPasteResult {
                        prompt: None,
                        delivery: None,
                    });
                }
                let len = bytes.len();
                writer
                    .write_edit_paste(bytes, 0..len, bracketed)
                    .map_err(|_| CommitPasteError::WriteFailed)?;
                terminal.set_viewport_offset(0);
                Ok(CommitPasteResult {
                    prompt: Some(mirror.prompt),
                    delivery: None,
                })
            }
            PasteCommitPayload::EditorWrite {
                bytes,
                mode_check,
                write,
                clear_selection,
                reset_viewport,
            } => {
                if let Some(check) = mode_check {
                    let prompt_ok =
                        check.prompt.is_some() && terminal.shell_prompt_id() == check.prompt;
                    let bracket_ok = check
                        .bracketed_paste
                        .is_none_or(|b| terminal.pane().modes.bracketed_paste == b);
                    let replay_ok =
                        !check.require_bash_multiline_replay || terminal.bash_multiline_replay();
                    let app_cursor_ok = check
                        .app_cursor_keys
                        .is_none_or(|app| crate::view::app_cursor_keys(terminal.active()) == app);
                    if !prompt_ok || !bracket_ok || !replay_ok || !app_cursor_ok {
                        return Err(CommitPasteError::StateChanged);
                    }
                }
                let delivery = match write {
                    EditorPasteWrite::EncodedEdit {
                        spans,
                        bracketed,
                        key_runs,
                        predecessor,
                    } => {
                        let delivery = writer
                            .write_encoded_edit_with_pastes(
                                bytes,
                                spans,
                                bracketed,
                                key_runs,
                                predecessor.as_ref(),
                            )
                            .map_err(|_| CommitPasteError::WriteFailed)?;
                        Some(delivery)
                    }
                    EditorPasteWrite::ShellEdit { predecessor } => {
                        let written = if bytes.is_empty() {
                            true
                        } else if let Some(delivery) = predecessor.as_ref() {
                            writer.write_followup(delivery, &bytes, true).is_ok()
                                && !delivery.discarded()
                        } else {
                            writer.write(&bytes).is_ok()
                        };
                        if !written {
                            return Err(CommitPasteError::WriteFailed);
                        }
                        None
                    }
                    EditorPasteWrite::Interrupt => {
                        writer
                            .write_interrupt(&bytes, 0)
                            .map_err(|_| CommitPasteError::WriteFailed)?;
                        None
                    }
                };
                if clear_selection {
                    terminal.clear_selection();
                }
                if reset_viewport {
                    terminal.set_viewport_offset(0);
                }
                Ok(CommitPasteResult {
                    prompt: Some(mirror.prompt),
                    delivery,
                })
            }
        }
    })();
    PostPublishReply::CommitPaste(reply, result)
}

fn execute_locator_input(
    terminal: &mut Terminal,
    input: LocatorInput,
) -> LocatorInputResult {
    let prompt = crate::PromptInputMirror::capture(&terminal.pane);
    match input {
        LocatorInput::Mouse {
            input,
            expected_geometry_generation,
        } => {
            if !matches!(
                terminal.pane().modes.mouse_tracking,
                MouseTracking::Locator { .. }
            ) {
                return LocatorInputResult {
                    host_bytes: Vec::new(),
                    applied: false,
                    pointer_changed: false,
                    prompt,
                };
            }
            if terminal.pane.geometry_generation != expected_geometry_generation {
                if input.kind != MouseEventKind::Release {
                    return LocatorInputResult {
                        host_bytes: Vec::new(),
                        applied: false,
                        pointer_changed: false,
                        prompt,
                    };
                }
                let tracking_before = terminal.pane().modes.mouse_tracking;
                let pointer_before = terminal.pane().modes.pointer;
                let page = crate::report::current_page_number(&terminal.pane.active);
                let mut host_bytes = Vec::new();
                crate::locator::release_stale(
                    &mut terminal.pane.modes,
                    input.button,
                    page,
                    &mut host_bytes,
                );
                if tracking_before != terminal.pane.modes.mouse_tracking {
                    crate::osc::pointer::select(
                        &mut terminal.pane.modes,
                        terminal.pane.active.is_alternate,
                    );
                }
                return LocatorInputResult {
                    host_bytes,
                    applied: true,
                    pointer_changed: pointer_before != terminal.pane().modes.pointer,
                    prompt,
                };
            }
            let pointer_before = terminal.pane().modes.pointer;
            let host_bytes = apply_host_input(terminal, HostInput::Mouse(input)).host_bytes;
            LocatorInputResult {
                host_bytes,
                applied: true,
                pointer_changed: pointer_before != terminal.pane().modes.pointer,
                prompt,
            }
        }
        LocatorInput::Leave => {
            // Route through `apply_host_input` so disarming a one-shot
            // locator also refreshes the selected pointer shape.
            let pointer_before = terminal.pane().modes.pointer;
            let host_bytes = apply_host_input(terminal, HostInput::PointerLeft).host_bytes;
            LocatorInputResult {
                host_bytes,
                applied: true,
                pointer_changed: pointer_before != terminal.pane().modes.pointer,
                prompt,
            }
        }
    }
}

/// Execute one [`HostCommand`] against `terminal` on the worker task,
/// collecting host-visible effects and returning any Kitty animation frame
/// render that must run on Tokio's blocking pool plus any post-publish reply.
pub(crate) fn execute_host_command(
    terminal: &mut Terminal,
    pty_resize: Option<&PtyResize>,
    name: &str,
    command: HostCommand,
    effects: &mut TerminalEffects,
) -> HostCommandOutcome {
    let mut command_effects = TerminalEffects::default();
    let mut offload = None;
    let mut reply = None;
    let mut check_mirror = false;

    let (pane_before, view_before) = match &command {
        HostCommand::ResizeGrid { .. }
        | HostCommand::CellDimensions { .. }
        | HostCommand::ApplySettings { .. }
        | HostCommand::SetFeaturePermissions(_)
        | HostCommand::SetHostResizePermission(_)
        | HostCommand::LocatorInput { .. }
        | HostCommand::Selection(_)
        | HostCommand::OpenGutterPopup(_) => {
            check_mirror = true;
            (
                Some(crate::InputMirror::capture_pane(&terminal.pane)),
                Some(crate::snapshot_dirty::ViewInputContextBaseline::capture(
                    &terminal.pane,
                    std::slice::from_ref(&terminal.view),
                )),
            )
        }
        _ => (None, None),
    };

    match command {
        HostCommand::ResizeGrid {
            cols,
            rows,
            cell_width,
            cell_height,
            coverage,
            resize_epoch,
        } => {
            terminal.set_glyph_coverage(Some(coverage));
            let cell_size_changed =
                (terminal.cell_width(), terminal.cell_height()) != (cell_width, cell_height);
            if cell_size_changed {
                terminal.set_cell_dimensions(cell_width, cell_height);
            }
            let grid_changed = terminal.viewport().cols != cols
                || crate::view::total_rows(terminal.active(), terminal.viewport()) != rows;
            if grid_changed {
                terminal.resize(cols, rows);
            }
            if let Some(epoch) = resize_epoch {
                terminal.mark_host_resize_epoch(epoch);
            }
            let geometry = pty_geometry(terminal);
            if pty_resize.is_some_and(|pty| {
                cell_size_changed || grid_changed || !pty.is_current_geometry(geometry)
            }) {
                resize_pty_and_report(terminal, pty_resize, name);
            }
        }
        HostCommand::CellDimensions {
            cell_width,
            cell_height,
            coverage,
            resize_epoch,
        } => {
            terminal.set_glyph_coverage(Some(coverage));
            let changed =
                (terminal.cell_width(), terminal.cell_height()) != (cell_width, cell_height);
            if changed {
                terminal.set_cell_dimensions(cell_width, cell_height);
            }
            if let Some(epoch) = resize_epoch {
                terminal.mark_host_resize_epoch(epoch);
            }
            if changed {
                resize_pty_and_report(terminal, pty_resize, name);
            }
        }
        HostCommand::RetryPtySize { coverage } => {
            terminal.set_glyph_coverage(Some(coverage));
            let geometry = pty_geometry(terminal);
            if pty_resize.is_some_and(|pty| !pty.is_current_geometry(geometry)) {
                resize_pty_and_report(terminal, pty_resize, name);
            }
        }
        HostCommand::ApplySettings {
            config,
            approved_trim_limit,
            allow_host_resize,
            resize_epoch,
        } => {
            let before = (terminal.viewport().cols, terminal.viewport().rows);
            let mut settings = RuntimeSettings::from(config.as_ref());
            if let Some(approved) = approved_trim_limit {
                settings.scrollback_lines = settings.scrollback_lines.max(approved);
                terminal.apply_settings(settings);
            } else {
                terminal.apply_settings_preserving_scrollback(settings);
            }
            if terminal.pane().protocol.feature_permissions.host_resize != allow_host_resize {
                terminal.with_pane_mut(|pane| {
                    pane.protocol.feature_permissions.host_resize = allow_host_resize;
                });
            }
            if let Some(epoch) = resize_epoch {
                terminal.mark_host_resize_epoch(epoch);
            }
            if before != (terminal.viewport().cols, terminal.viewport().rows) {
                resize_pty_and_report(terminal, pty_resize, name);
            }
        }
        HostCommand::SetFeaturePermissions(permissions) => {
            terminal.set_feature_permissions(*permissions);
        }
        HostCommand::SetHostResizePermission(allow) => {
            if terminal.pane().protocol.feature_permissions.host_resize != allow {
                terminal.with_pane_mut(|pane| {
                    pane.protocol.feature_permissions.host_resize = allow;
                });
            }
        }
        HostCommand::SetMonitorPixels(monitor_pixels) => {
            terminal.with_pane_mut(|pane| {
                pane.protocol.monitor_pixels = monitor_pixels;
            });
        }
        HostCommand::SetViewHidden(hidden) => {
            terminal.set_view_hidden(hidden);
        }
        HostCommand::CycleEmojiCompatibility => {
            command_effects.emoji_compatibility_mode =
                Some(terminal.cycle_emoji_compatibility_mode());
        }
        HostCommand::UpdateSearch(action) => {
            terminal.update_search(action.as_action());
        }
        HostCommand::UpdateSearchBatch(actions) => {
            let deadline = crate::selection::search::scan_deadline();
            apply_search_actions_bounded(terminal, actions, deadline);
        }
        HostCommand::PasteSearch(request) => {
            let PasteSearchRequest {
                text,
                followups,
                max_query_bytes,
                reply: tx,
            } = *request;
            let result = if !terminal.search().is_active() {
                Ok(())
            } else {
                let remaining = max_query_bytes.saturating_sub(terminal.search().query().len());
                if text.len() > remaining {
                    Err("Clipboard text would make the Find query too long")
                } else {
                    let deadline = crate::selection::search::scan_deadline();
                    terminal.update_search_with_deadline(SearchAction::Append(&text), deadline);
                    apply_search_actions_bounded(terminal, followups, deadline);
                    Ok(())
                }
            };
            reply = Some(PostPublishReply::PasteSearch(tx, result));
        }
        HostCommand::SyncBarrier(tx) => {
            reply = Some(PostPublishReply::Barrier(tx));
        }
        HostCommand::ScrollPage { up } => {
            let rows = terminal.viewport().rows;
            if up {
                terminal.scroll_viewport_up(rows);
            } else {
                terminal.scroll_viewport_down(rows);
            }
        }
        HostCommand::ScrollLines(lines) => {
            if lines < 0 {
                terminal.scroll_viewport_up(lines.unsigned_abs());
            } else if lines > 0 {
                terminal.scroll_viewport_down(lines as u32);
            }
        }
        HostCommand::ScrollTo(target) => {
            terminal.scroll_to(target);
        }
        HostCommand::ResetViewport => {
            terminal.set_viewport_offset(0);
        }
        HostCommand::EchoKeyboardInput(request) => {
            reply = Some(execute_local_echo(terminal, *request));
        }
        HostCommand::CommitPaste(request) => {
            reply = Some(execute_commit_paste(terminal, *request));
        }
        HostCommand::LocatorInput { input, reply: tx } => {
            let result = execute_locator_input(terminal, input);
            reply = Some(PostPublishReply::LocatorInput(tx, result));
        }
        HostCommand::Selection(command) => {
            reply = execute_selection_command(terminal, *command).map(PostPublishReply::Selection);
        }
        HostCommand::OpenGutterPopup(request) => {
            let (tx, outcome) = execute_open_gutter_popup(terminal, *request);
            reply = Some(PostPublishReply::OpenGutterPopup(tx, outcome));
        }
        HostCommand::KittyFileDenials { replies, slot } => {
            for reply_bytes in replies {
                terminal.append_pty_replies(&mut command_effects, reply_bytes);
            }
            drop(slot);
        }
        HostCommand::ApplyKittyFile { file, slot } => {
            let (mut file_effects, frame_offload) = crate::graphics::start_kitty_file_with_access(
                &mut TerminalAccess::Exclusive(terminal),
                *file,
            );
            let reply_bytes = std::mem::take(&mut file_effects.host_bytes);
            terminal.append_pty_replies(&mut command_effects, reply_bytes);
            command_effects
                .extend_in_pty_order(file_effects, &mut terminal.pane.pending_clipboard_read);
            if let Some(job) = frame_offload {
                offload = Some(HostKittyFileOffload { job, slot });
            } else {
                drop(slot);
            }
        }
    }

    if check_mirror {
        if let Some(before) = pane_before {
            let changed = before != crate::InputMirror::capture_pane(&terminal.pane);
            command_effects.pane_input_mirror_changed |= changed;
            command_effects.input_context_changed |= changed;
        }
        if let Some(before) = view_before {
            command_effects.view_input_mirror_changed |=
                before.changed(&terminal.pane, std::slice::from_ref(&terminal.view));
        }
    }
    effects.extend_in_pty_order(command_effects, &mut terminal.pane.pending_clipboard_read);
    HostCommandOutcome { offload, reply }
}

/// Synchronously execute one [`HostCommand`] for callers without a running
/// worker task (such as synchronous unit tests).
pub fn apply_host_command_sync(
    terminal: &mut Terminal,
    pty_resize: Option<&PtyResize>,
    command: HostCommand,
) -> TerminalEffects {
    let mut effects = TerminalEffects::default();
    let HostCommandOutcome { offload, reply } =
        execute_host_command(terminal, pty_resize, "terminal", command, &mut effects);
    if let Some(HostKittyFileOffload { job, slot }) = offload {
        let completed = job.run();
        let mut frame_effects = crate::graphics::finish_kitty_file_frame(
            &mut TerminalAccess::Exclusive(terminal),
            completed,
        );
        let reply_bytes = std::mem::take(&mut frame_effects.host_bytes);
        terminal.append_pty_replies(&mut effects, reply_bytes);
        effects.extend_in_pty_order(frame_effects, &mut terminal.pane.pending_clipboard_read);
        drop(slot);
    }
    if let Some(reply) = reply {
        reply.deliver();
    }
    effects
}

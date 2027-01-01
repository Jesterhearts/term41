use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Instant;

use commands41::CommandEditor;
use commands41::CommandLineView;
use commands41::HistoryEntry;
use config41::CommandEditorConfig;
use input_encoding41::KittyKeyIdentity;
use parking_lot::Mutex;
use pty_pipe41::Pty;
use pty_pipe41::PtyWriter;
use renderer_sw41::StartupPresenter;
use renderer41::PermissionModal;
use renderer41::PreeditState;
use renderer41::TabContextMenu;
pub(crate) use renderer41::TabId;
use terminal41::TermSnapshotOutput;
use terminal41::Terminal;
use terminal41::TerminalThread;
pub(crate) use view41::ViewId;
use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::PhysicalKey;
use winit::window::Window;

use super::editor_history::RecentHistoryCache;
use super::editor_history::RecentHistoryKey;
use super::editor_history::SessionShellHistory;
use super::editor_history::ShellHistoryProvider;
use super::history_deletion::HistoryDeletionSelection;
use super::kitty_files::PendingKittyFileReplies;
use super::paste::PendingLocalPaste;
use super::paste::PreparedLocalPaste;
use super::terminal_state::PasteId;
use super::terminal_state::PasteTerminalState;
use crate::app_events::WindowProxy;
use crate::command_catalog::CommandCatalog;
use crate::history_runtime::SharedHistoryWriter;
use crate::output_recording::RecorderControl;
use crate::renderer;
use crate::session::LaunchEnvironment;
use crate::session::SessionRoute;

/// Messages handled by a live window host on the event loop thread.
pub(crate) enum WindowMessage {
    HostWake,
    #[cfg(feature = "hardware-accelerated")]
    GpuPrepared(Option<Box<renderer_hw41::PreparedRenderer>>),
    #[cfg(feature = "hardware-accelerated")]
    GpuRequestRedraw(Arc<AtomicBool>),
    #[cfg(feature = "hardware-accelerated")]
    GpuLost(Option<Box<crate::renderer::pasted_background::PreparedWallpaperPaste>>),
    #[cfg(feature = "hardware-accelerated")]
    WallpaperPasteResult(Result<Option<(u64, u64)>, ()>),
    WallpaperClearFailed(String),
    SoftwareWallpaperSaved(
        Result<Option<Box<crate::renderer::pasted_background::SavedWallpaperPaste>>, String>,
    ),
    Command(CommandMessage),
    ShowToast(String),
    DownloadFinished(
        Arc<AtomicBool>,
        std::io::Result<super::downloads::SaveOutcome>,
    ),
}

pub(crate) enum CommandMessage {
    RecentHistoryLoaded {
        key: RecentHistoryKey,
        entries: Option<Arc<[HistoryEntry]>>,
    },
    AllHistoryLoaded(
        u64,
        Result<super::history_deletion::HistoryDeletionPreview, String>,
    ),
    HistoryDeletionFiltered(u64, super::history_deletion::HistoryFilterResult),
    HistoryMutationFinished(Result<String, String>),
    CatalogLoaded(CommandCatalog),
    PathCompletionLoaded {
        tab_id: ViewId,
        generation: u64,
        result: commands41::PathCompletionResult,
    },
}

/// Worker replies addressed to a session follow it across window moves.
pub(crate) enum TabMessage {
    NotificationReply {
        group: u32,
        bytes: Vec<u8>,
    },
    LaunchCommandFinished(Option<u32>),
    TerminalEffects(crate::session::PendingEffects),
    PtyWriteFailed(String),
    ClipboardWritten(clip41::WriteOutcome),
    PermissionRequestsReady,
    KittyFileReady(Box<terminal41::PreparedKittyFile>),
    RecordingReady(std::io::Result<crate::output_recording::PreparedRecording>),
    RecordingFinished(crate::output_recording::RecordingResult),
    SelectionCopied {
        outcome: clip41::WriteOutcome,
        clear: Option<(super::selection::CopySelection, String)>,
    },
    ShellHistoryLoaded {
        limit: usize,
        provider: ShellHistoryProvider,
        entries: Option<Arc<[HistoryEntry]>>,
    },
    LocalPasteReady {
        id: PasteId,
        paste: PreparedLocalPaste,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RecordingStart {
    #[default]
    Idle,
    Preparing,
    Canceled,
}

/// Read-only handles and initial flags extracted from a [`Terminal`] before
/// moving sole ownership of the terminal into the parser worker task.
pub(crate) struct PaneTerminalHandles {
    pub(crate) clipboard: clip41::Clipboard,
    pub(crate) input_mirror: terminal41::InputMirrorReader,
    pub(crate) kitty_file_policy: terminal41::KittyFilePolicyHandle,
    pub(crate) view_hidden: bool,
}

impl PaneTerminalHandles {
    pub(crate) fn from_terminal(terminal: &Terminal) -> (Self, terminal41::InputMirrorPublisher) {
        let (publisher, input_mirror) = terminal41::input_mirror_channel(terminal);
        let handles = Self {
            clipboard: terminal.pane().clipboard.clone(),
            input_mirror,
            kitty_file_policy: terminal.kitty_file_policy_handle(),
            view_hidden: terminal.is_view_hidden(),
        };
        (handles, publisher)
    }
}

/// Test-only holder for an unstarted [`Terminal`] in synchronous unit tests
/// that do not spawn the parser worker task.
///
/// Once a test moves the terminal into a worker via [`Self::take_for_worker`]
/// (or constructs a real session via `PaneSession::new`), the slot becomes
/// empty and no mutex is shared with the running parser task.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct SyncedTerminal {
    slot: Arc<Mutex<Option<(Terminal, terminal41::InputMirrorPublisher)>>>,
}

#[cfg(test)]
pub(crate) struct SyncedTerminalGuard<'a> {
    guard: parking_lot::MutexGuard<'a, Option<(Terminal, terminal41::InputMirrorPublisher)>>,
    mutated: bool,
}

#[cfg(test)]
impl SyncedTerminal {
    pub(crate) fn new(
        terminal: Terminal,
        publisher: terminal41::InputMirrorPublisher,
    ) -> Self {
        Self {
            slot: Arc::new(Mutex::new(Some((terminal, publisher)))),
        }
    }

    pub(crate) fn moved_to_worker() -> Self {
        Self {
            slot: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn is_present(&self) -> bool {
        self.slot.lock().is_some()
    }

    pub(crate) fn lock(&self) -> SyncedTerminalGuard<'_> {
        let guard = self.slot.lock();
        assert!(
            guard.is_some(),
            "terminal ownership has moved to the parser worker task"
        );
        SyncedTerminalGuard {
            guard,
            mutated: false,
        }
    }

    pub(crate) fn take_for_worker(&self) -> (Terminal, terminal41::InputMirrorPublisher) {
        self.slot
            .lock()
            .take()
            .expect("terminal ownership was already moved to the parser worker task")
    }
}

#[cfg(test)]
impl std::ops::Deref for SyncedTerminalGuard<'_> {
    type Target = Terminal;

    fn deref(&self) -> &Self::Target {
        &self.guard.as_ref().expect("checked present on lock").0
    }
}

#[cfg(test)]
impl std::ops::DerefMut for SyncedTerminalGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.mutated = true;
        &mut self.guard.as_mut().expect("checked present on lock").0
    }
}

#[cfg(test)]
impl Drop for SyncedTerminalGuard<'_> {
    fn drop(&mut self) {
        if self.mutated
            && let Some((terminal, publisher)) = self.guard.as_ref()
        {
            publisher.publish(terminal);
        }
    }
}

pub(crate) struct PaneSession {
    pub(crate) id: ViewId,
    pub(crate) snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
    #[cfg(test)]
    pub(crate) terminal: SyncedTerminal,
    pub(crate) clipboard: clip41::Clipboard,
    pub(crate) input_mirror: terminal41::InputMirrorReader,
    pub(crate) kitty_file_policy: terminal41::KittyFilePolicyHandle,
    /// Signal the terminal task to stop before dropping the PTY.
    pub(crate) terminal_worker: Arc<terminal41::TerminalThread>,
    pub(crate) pty: Pty,
    /// The window grid this pane matches, if it has been fitted in this window.
    pub(crate) window_sync_epoch: Option<u64>,
    /// Last pane grid dimensions `(cols, rows)` fitted to this pane.
    pub(crate) synced_grid: Option<(u32, u32)>,
    /// Resize epoch of the latest queued `ResizeGrid` command targeting
    /// `synced_grid`. Distinct from non-grid resize epochs (such as
    /// `ApplySettings` or `CellDimensions`) so pending settings reloads do not
    /// override an application-requested grid on tab activation.
    pub(crate) pending_grid_resize_epoch: Option<u64>,
    /// Last view-hidden state requested for this pane, so tab switches only
    /// wake workers whose visibility actually transitioned.
    pub(crate) view_hidden: bool,
    /// True when a queued async scroll or search-step command may have moved
    /// the viewport off the live bottom before `InputMirror::viewport_offset`
    /// reflects it.
    pub(crate) pending_viewport_scroll: bool,
    /// Unique ownership token for this pane's current window/presenter
    /// attachment. Minted fresh on every attach or presenter handoff so a
    /// frame prepared before detachment cannot commit after reattachment to
    /// the same window.
    pub(crate) presentation_owner: crate::session::PresenterId,
    pub(crate) writer: PtyWriter,
    pub(crate) pending_focus_report: Option<super::input::PendingFocusReport>,
    pub(super) pending_kitty_file_replies: PendingKittyFileReplies,
    pub(crate) foreground: pty_pipe41::PtyForeground,
    pub(crate) job_watch: Option<super::notifications::JobWatch>,
    pub(crate) recorder: RecorderControl,
    pub(crate) recording_start: RecordingStart,
    pub(crate) shell_editor: TabShellEditor,
    pub(crate) pending_local_paste: Option<PendingLocalPaste>,
    pub(crate) shell_history: SessionShellHistory,
    pub(crate) launch: SessionLaunchData,
    pub(crate) route: Arc<SessionRoute>,
}

pub(crate) struct TabShellEditor {
    pub(crate) editor: CommandEditor,
    pub(crate) shell: Option<hooks41::Shell>,
    pub(super) editing: super::shell_editing::ShellEditing,
}

impl Drop for PaneSession {
    fn drop(&mut self) {
        crate::perf_ctrl_c::forget_tab(self.id);
    }
}

impl PaneSession {
    pub(crate) fn wake_terminal(&self) {
        self.terminal_worker.wake.notify_one();
    }

    /// Submit a typed [`terminal41::HostCommand`] to the terminal worker task
    /// via its `host_commands_pending` queue. In synchronous unit tests whose
    /// worker has never started, execute it inline against the test-only
    /// unstarted terminal and return the resulting effects.
    pub(crate) fn run_host_command(
        &self,
        command: terminal41::HostCommand,
    ) -> Option<terminal41::TerminalEffects> {
        #[cfg(test)]
        if !self.terminal_worker.is_started() && self.terminal.is_present() {
            let pty = self.pty.resize_handle();
            let effects =
                terminal41::apply_host_command_sync(&mut self.terminal.lock(), Some(&pty), command);
            self.wake_terminal();
            return Some(effects);
        }
        self.terminal_worker.submit_host_command(command);
        None
    }

    /// Wait until all previously submitted non-Kitty host commands have
    /// executed and published their updated `InputMirror`. Returns `false` if
    /// the worker stopped or failed before reaching the barrier.
    pub(crate) fn sync_worker_barrier(&self) -> bool {
        if !self.terminal_worker.is_started() {
            return true;
        }
        let (tx, rx) = terminal41::host_reply_channel();
        if !self
            .terminal_worker
            .submit_host_command(terminal41::HostCommand::SyncBarrier(tx))
        {
            return false;
        }
        rx.recv().is_ok()
    }

    pub(crate) fn update_search(
        &mut self,
        action: terminal41::OwnedSearchAction,
    ) {
        let touches_selection = matches!(
            action,
            terminal41::OwnedSearchAction::Open
                | terminal41::OwnedSearchAction::OpenRegex
                | terminal41::OwnedSearchAction::Close
        );
        self.run_host_command(terminal41::HostCommand::UpdateSearch(action));
        if touches_selection {
            // Opening Find clears a promoted search selection and closing Find
            // promotes the focused match to a selection. Synchronize through
            // a post-publish barrier so `InputMirror` (`search_active`,
            // `has_selection`, `viewport_offset`) and live selection are up to
            // date before immediate typing or Copy actions.
            self.sync_worker_barrier();
        } else {
            self.pending_viewport_scroll = true;
        }
    }

    pub(crate) fn update_search_batch(
        &mut self,
        actions: Vec<terminal41::OwnedSearchAction>,
    ) {
        if actions.is_empty() {
            return;
        }
        let touches_selection = actions.iter().any(|action| {
            matches!(
                action,
                terminal41::OwnedSearchAction::Open
                    | terminal41::OwnedSearchAction::OpenRegex
                    | terminal41::OwnedSearchAction::Close
            )
        });
        self.run_host_command(terminal41::HostCommand::UpdateSearchBatch(actions));
        if touches_selection {
            self.sync_worker_barrier();
        } else {
            self.pending_viewport_scroll = true;
        }
    }

    pub(crate) fn paste_search(
        &mut self,
        text: String,
        followups: Vec<terminal41::OwnedSearchAction>,
        max_query_bytes: usize,
    ) -> Result<(), &'static str> {
        let (reply, rx) = terminal41::host_reply_channel();
        self.run_host_command(terminal41::HostCommand::PasteSearch(Box::new(
            terminal41::PasteSearchRequest {
                text,
                followups,
                max_query_bytes,
                reply,
            },
        )));
        let result = rx
            .recv()
            .map_err(|_| "Could not paste into Find: terminal session is closed")?;
        if result.is_ok() {
            self.pending_viewport_scroll = false;
        }
        result
    }

    pub(crate) fn scroll_page(
        &mut self,
        up: bool,
    ) {
        self.pending_viewport_scroll = true;
        self.run_host_command(terminal41::HostCommand::ScrollPage { up });
    }

    pub(crate) fn scroll_lines(
        &mut self,
        lines: i32,
    ) {
        if lines == 0 {
            return;
        }
        self.pending_viewport_scroll = true;
        self.run_host_command(terminal41::HostCommand::ScrollLines(lines));
    }

    pub(crate) fn scroll_to(
        &mut self,
        target: terminal41::view::ScrollTarget,
    ) {
        self.pending_viewport_scroll = true;
        self.run_host_command(terminal41::HostCommand::ScrollTo(target));
    }

    pub(crate) fn reset_viewport_if_scrolled(
        &mut self,
        mirror: &terminal41::InputMirror,
    ) -> bool {
        if mirror.viewport_offset != 0 || self.pending_viewport_scroll {
            self.pending_viewport_scroll = false;
            self.run_host_command(terminal41::HostCommand::ResetViewport);
            true
        } else {
            false
        }
    }

    pub(crate) fn echo_keyboard_input(
        &mut self,
        bytes: Vec<u8>,
        write: terminal41::LocalEchoWrite,
        on_written: Option<Box<dyn FnOnce() + Send>>,
    ) -> std::io::Result<terminal41::LocalEchoResult> {
        let (reply, rx) = terminal41::host_reply_channel();
        let writer = self.writer.input_handle();
        self.run_host_command(terminal41::HostCommand::EchoKeyboardInput(Box::new(
            terminal41::LocalEchoRequest {
                writer,
                bytes,
                write,
                on_written,
                reply,
            },
        )));
        let result = rx
            .recv()
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))??;
        self.pending_viewport_scroll = false;
        Ok(result)
    }

    pub(crate) fn commit_paste(
        &mut self,
        expected: PasteTerminalState,
        expected_c1: Option<terminal41::C1Mode>,
        payload: terminal41::PasteCommitPayload,
    ) -> Result<terminal41::CommitPasteResult, terminal41::CommitPasteError> {
        let resets_viewport = match &payload {
            terminal41::PasteCommitPayload::EditorWrite { reset_viewport, .. } => *reset_viewport,
            _ => true,
        };
        let (reply, rx) = terminal41::host_reply_channel();
        self.run_host_command(terminal41::HostCommand::CommitPaste(Box::new(
            terminal41::CommitPasteRequest {
                writer: self.writer.input_handle(),
                foreground: self.foreground.clone(),
                exited: Arc::clone(&self.route.exited),
                expected: expected.to_paste_target_check(expected_c1),
                payload,
                reply,
            },
        )));
        let result = rx
            .recv()
            .map_err(|_| terminal41::CommitPasteError::WriteFailed)??;
        if resets_viewport && result.prompt.is_some() {
            self.pending_viewport_scroll = false;
        }
        Ok(result)
    }

    /// Apply a DEC locator transition on the terminal worker and return the
    /// encoded report bytes for the UI thread's shared `PtyWriter` path.
    ///
    /// Keeping PTY writes on the UI thread avoids duplicating reservation,
    /// delivery, and shell-handoff logic across crates while preserving strict
    /// UI-to-UI ordering (the UI awaits each reply and writes before handling
    /// the next event); see [`terminal41::LocatorInput`] for the rationale.
    pub(crate) fn send_locator_input(
        &self,
        input: terminal41::LocatorInput,
    ) -> Option<terminal41::LocatorInputResult> {
        let (reply, rx) = terminal41::host_reply_channel();
        self.run_host_command(terminal41::HostCommand::LocatorInput { input, reply });
        rx.recv().ok()
    }

    pub(crate) fn clear_selection(&self) {
        if self.input_mirror().has_selection_anchor {
            self.run_host_command(terminal41::HostCommand::Selection(Box::new(
                terminal41::SelectionCommand::Clear,
            )));
        }
    }

    pub(crate) fn clear_selection_if_revision(
        &self,
        revision: u64,
    ) {
        self.run_host_command(terminal41::HostCommand::Selection(Box::new(
            terminal41::SelectionCommand::ClearIfRevision(revision),
        )));
    }

    pub(crate) fn clear_selection_if_matches(
        &self,
        selection: terminal41::selection::Selection,
        revision: u64,
        expected_text: String,
    ) -> bool {
        let (reply, rx) = terminal41::host_reply_channel();
        self.run_host_command(terminal41::HostCommand::Selection(Box::new(
            terminal41::SelectionCommand::ClearIfMatches {
                selection,
                revision,
                expected_text,
                reply,
            },
        )));
        rx.recv().unwrap_or(false)
    }

    pub(crate) fn read_selection_copy(
        &self,
        presented: Option<Arc<terminal41::TermSnapshot>>,
        output_synchronized_hint: bool,
        clear_if_empty: bool,
    ) -> terminal41::LiveSelectionRead {
        let (reply, rx) = terminal41::host_reply_channel();
        self.run_host_command(terminal41::HostCommand::Selection(Box::new(
            terminal41::SelectionCommand::ReadCopy {
                presented,
                output_synchronized_hint,
                clear_if_empty,
                reply,
            },
        )));
        rx.recv().unwrap_or(terminal41::LiveSelectionRead {
            has_selection: false,
            copy: None,
        })
    }

    pub(crate) fn snapshot_for_link_check(
        &self,
        output_synchronized_hint: bool,
    ) -> Option<terminal41::TermSnapshot> {
        let (reply, rx) = terminal41::host_reply_channel();
        self.run_host_command(terminal41::HostCommand::Selection(Box::new(
            terminal41::SelectionCommand::SnapshotForLinkCheck {
                output_synchronized_hint,
                reply,
            },
        )));
        rx.recv().ok().flatten()
    }

    pub(crate) fn run_selection_command<T>(
        &self,
        build: impl FnOnce(terminal41::HostReply<T>) -> terminal41::SelectionCommand,
    ) -> Option<T> {
        let (reply, rx) = terminal41::host_reply_channel();
        self.run_host_command(terminal41::HostCommand::Selection(Box::new(build(reply))));
        rx.recv().ok()
    }

    pub(crate) fn open_gutter_popup(
        &self,
        presented: Option<Arc<terminal41::TermSnapshot>>,
        output_synchronized_hint: bool,
        screen_row: u32,
        expected_geometry_generation: Option<u64>,
        clear_previous_selection: bool,
    ) -> terminal41::OpenGutterPopupOutcome {
        let (reply, rx) = terminal41::host_reply_channel();
        self.run_host_command(terminal41::HostCommand::OpenGutterPopup(Box::new(
            terminal41::OpenGutterPopupRequest {
                presented,
                output_synchronized_hint,
                screen_row,
                expected_geometry_generation,
                clear_previous_selection,
                reply,
            },
        )));
        rx.recv()
            .unwrap_or(terminal41::OpenGutterPopupOutcome::NoBlock)
    }

    pub(crate) fn bind_presentation_owner(&mut self) -> crate::session::PresenterId {
        let owner = crate::session::PresenterId::next();
        self.presentation_owner = owner;
        self.route.set_presenter_owner(Some(owner));
        owner
    }

    pub(crate) fn clear_presentation_owner(&self) {
        self.route.set_presenter_owner(None);
    }

    /// Load the latest published input mirror without taking the terminal lock.
    ///
    /// Interactive input routing intentionally uses this wait-free snapshot
    /// rather than waiting on an in-flight parser slice: unrendered PTY output
    /// is already asynchronous with respect to user input, and the worker
    /// publishes updates after every completed parse slice and before
    /// delivering effects.
    pub(crate) fn input_mirror(&self) -> Arc<terminal41::InputMirror> {
        self.input_mirror.load()
    }

    pub(super) fn paste_target_from_mirror(
        &self,
        mirror: &terminal41::InputMirror,
    ) -> PasteTerminalState {
        PasteTerminalState::capture_from_mirror(mirror, self.foreground.process_group())
    }

    pub(super) fn paste_target_matches_mirror(
        &self,
        target: PasteTerminalState,
        mirror: &terminal41::InputMirror,
    ) -> bool {
        !self.route.exited.load(Ordering::Acquire)
            && self.paste_target_from_mirror(mirror) == target
    }

    #[cfg(test)]
    pub(super) fn paste_target(
        &self,
        terminal: &Terminal,
    ) -> PasteTerminalState {
        self.paste_target_from_mirror(&terminal.input_mirror())
    }

    pub(super) fn terminal_paste_pending(&self) -> bool {
        self.pending_local_paste.as_ref().is_some_and(|paste| {
            paste.destination() == super::paste::LocalPasteDestination::Terminal
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: ViewId,
        handles: PaneTerminalHandles,
        snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
        terminal_worker: Arc<TerminalThread>,
        pty: Pty,
        writer: PtyWriter,
        window_sync_epoch: Option<u64>,
        recorder: RecorderControl,
        launch: SessionLaunchData,
        route: Arc<SessionRoute>,
    ) -> Self {
        let PaneTerminalHandles {
            clipboard,
            input_mirror,
            kitty_file_policy,
            view_hidden,
        } = handles;
        let presentation_owner = crate::session::PresenterId::next();
        route.set_presenter_owner(Some(presentation_owner));
        let foreground = pty.foreground();
        let job_watch =
            (!route.retain_on_exit && pty.shell_prompt_token().is_none()).then(Default::default);
        let shell = pty.hooked_shell();
        Self {
            id,
            snapshot_output,
            #[cfg(test)]
            terminal: SyncedTerminal::moved_to_worker(),
            clipboard,
            input_mirror,
            kitty_file_policy,
            terminal_worker,
            pty,
            window_sync_epoch,
            synced_grid: None,
            pending_grid_resize_epoch: None,
            view_hidden,
            pending_viewport_scroll: false,
            presentation_owner,
            writer,
            pending_focus_report: None,
            pending_kitty_file_replies: PendingKittyFileReplies::default(),
            foreground,
            job_watch,
            recorder,
            recording_start: RecordingStart::Idle,
            shell_editor: TabShellEditor {
                editor: CommandEditor::new(),
                shell,
                editing: Default::default(),
            },
            pending_local_paste: None,
            shell_history: Default::default(),
            launch,
            route,
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_for_test(
        id: ViewId,
        terminal: Terminal,
        snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
        terminal_worker: Arc<TerminalThread>,
        pty: Pty,
        writer: PtyWriter,
        window_sync_epoch: Option<u64>,
        recorder: RecorderControl,
        launch: SessionLaunchData,
        route: Arc<SessionRoute>,
    ) -> Self {
        let (handles, publisher) = PaneTerminalHandles::from_terminal(&terminal);
        let mut pane = Self::new(
            id,
            handles,
            snapshot_output,
            terminal_worker,
            pty,
            writer,
            window_sync_epoch,
            recorder,
            launch,
            route,
        );
        pane.terminal = SyncedTerminal::new(terminal, publisher);
        pane
    }
}

#[derive(Clone, Default)]
pub(crate) struct SessionLaunchData {
    pub(crate) environment: Option<LaunchEnvironment>,
    pub(crate) directory: Option<PathBuf>,
    /// The original launcher's mask for follow-up tabs and windows.
    pub(crate) umask: Option<u16>,
}

pub(crate) use renderer41::RecordingPopup as RecordingPopupView;

#[derive(Clone)]
pub(crate) struct ToastView {
    pub(crate) text: String,
}

pub(crate) use renderer41::HistoryConfirmationModal as HistoryConfirmationView;

pub(crate) enum Confirmation {
    Limits(config41::HistoryLimits),
    CloseWindow(Vec<ViewId>),
    History(HistoryConfirmation),
    RestoreWorkspace(crate::workspace::WorkspaceSlot),
    DeleteWorkspace(
        crate::workspace::WorkspaceSlot,
        crate::workspace::WorkspaceSlotRevision,
    ),
}

pub(crate) enum HistoryConfirmation {
    ClearAll,
    ClearDirectory(history41::DirectoryKey),
    DeleteEntries(HistoryDeletionSelection),
}

pub(crate) enum OverlayMousePress {
    Permission(
        renderer41::PermissionChoice,
        renderer41::card::ConsentGeometry,
    ),
    Palette(super::command_palette::PalettePress),
}

pub(crate) enum HistoryDeletionSlot {
    Opening,
    Open(renderer41::HistoryDeletionView),
}

#[derive(Clone)]
pub(crate) enum RecordingPopupSlot {
    Start(RecordingPopupView),
    Close(RecordingPopupView),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RecordingPopupKind {
    Start,
    Close,
}

pub(crate) struct PaletteViewSlot {
    pub(crate) overlay: super::command_palette::PaletteOverlay,
    pub(crate) view: Arc<renderer41::CommandPaletteView>,
}

#[derive(Default)]
pub(crate) struct ModalViews {
    pub(crate) recording: Option<RecordingPopupSlot>,
    pub(crate) permission: Option<PermissionModal>,
    pub(crate) palette: Option<PaletteViewSlot>,
    pub(crate) confirmation: Option<HistoryConfirmationView>,
    pub(crate) history_deletion: Option<HistoryDeletionSlot>,
}

impl ModalViews {
    pub(crate) fn palette_view(
        &self,
        overlay: super::command_palette::PaletteOverlay,
    ) -> Option<&Arc<renderer41::CommandPaletteView>> {
        self.palette
            .as_ref()
            .filter(|slot| slot.overlay == overlay)
            .map(|slot| &slot.view)
    }

    #[cfg(test)]
    pub(crate) fn command_palette(&self) -> Option<&Arc<renderer41::CommandPaletteView>> {
        self.palette_view(super::command_palette::PaletteOverlay::Command)
    }

    #[cfg(test)]
    pub(crate) fn window_picker(&self) -> Option<&Arc<renderer41::CommandPaletteView>> {
        self.palette_view(super::command_palette::PaletteOverlay::WindowPicker)
    }

    pub(crate) fn invalidate_presentations(&mut self) {
        if let Some(modal) = self.permission.as_mut() {
            modal.invalidate_presentation();
        }
        if let Some(HistoryDeletionSlot::Open(view)) = self.history_deletion.as_mut() {
            view.invalidate_presentation();
        }
        if let Some(modal) = self.confirmation.as_mut() {
            modal.invalidate_presentation();
        }
        if let Some(modal) = self.recording.as_mut() {
            modal.invalidate_presentation();
        }
    }

    pub(super) fn active_kind(&self) -> Option<ModalInput> {
        modal_priority(
            self.permission.is_some(),
            self.confirmation.is_some(),
            self.recording.as_ref().map(RecordingPopupSlot::kind),
            self.palette.as_ref().map(|slot| slot.overlay),
            self.history_deletion.is_some(),
        )
    }

    pub(super) fn active_dialog(&self) -> (Option<ModalInput>, Option<renderer41::Dialog>) {
        use renderer41::Dialog;

        let active = self.active_kind();
        let dialog = match active {
            Some(ModalInput::Permission) => self.permission.clone().map(Dialog::Permission),
            Some(ModalInput::Confirmation) => self.confirmation.clone().map(Dialog::Confirmation),
            Some(
                ModalInput::WindowPicker | ModalInput::WorkspacePicker | ModalInput::CommandPalette,
            ) => self
                .palette
                .as_ref()
                .map(|slot| Dialog::Palette(Arc::clone(&slot.view))),
            Some(ModalInput::HistoryDeletion) => match &self.history_deletion {
                Some(HistoryDeletionSlot::Open(view)) => {
                    Some(Dialog::HistoryDeletion(view.clone()))
                }
                _ => None,
            },
            Some(ModalInput::Recording) => self
                .recording
                .as_ref()
                .map(|slot| Dialog::Recording(slot.view().clone())),
            None => None,
        };
        (active, dialog)
    }
}

impl RecordingPopupSlot {
    pub(super) fn kind(&self) -> RecordingPopupKind {
        match self {
            Self::Start(_) => RecordingPopupKind::Start,
            Self::Close(_) => RecordingPopupKind::Close,
        }
    }

    pub(crate) fn view(&self) -> &RecordingPopupView {
        match self {
            Self::Start(view) | Self::Close(view) => view,
        }
    }

    fn invalidate_presentation(&mut self) {
        match self {
            Self::Start(view) | Self::Close(view) => view.invalidate_presentation(),
        }
    }
}

pub(crate) enum TabRecordingClose {
    Tab {
        tab_id: TabId,
        views: Vec<ViewId>,
    },
    Pane(ViewId),
    OtherTabs {
        keep: TabId,
        tabs: Vec<TabId>,
        views: Vec<ViewId>,
    },
}

impl TabRecordingClose {
    pub(crate) fn tabs(&self) -> &[ViewId] {
        match self {
            Self::Tab { views, .. } | Self::OtherTabs { views, .. } => views,
            Self::Pane(view) => std::slice::from_ref(view),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UrlHoverModifiers {
    pub(crate) ctrl_no_alt: bool,
    pub(crate) shift: bool,
}

/// Open gutter popup view paired with the live selection token installed when
/// the popup opened, so dismissing the popup on any path automatically drops
/// the retained selection text.
pub(crate) struct GutterPopupState {
    pub(crate) view: renderer41::GutterPopup,
    pub(crate) selection_clear: Option<terminal41::LiveSelectionCopy>,
}

impl From<renderer41::GutterPopup> for GutterPopupState {
    fn from(view: renderer41::GutterPopup) -> Self {
        Self {
            view,
            selection_clear: None,
        }
    }
}

impl std::ops::Deref for GutterPopupState {
    type Target = renderer41::GutterPopup;

    fn deref(&self) -> &Self::Target {
        &self.view
    }
}

impl std::ops::DerefMut for GutterPopupState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.view
    }
}

#[derive(Default)]
pub(crate) struct SharedPresentation {
    pub(crate) command_editor_config: Arc<CommandEditorConfig>,
    pub(crate) command_editor_views: HashMap<ViewId, CommandLineView>,
    pub(crate) last_presented_tab: Option<ViewId>,
    pub(crate) presented_split_layout: term41::split::SplitLayout,
    pub(crate) presented_tab_bar: Option<renderer::tab_presentation::PresentedTabBar>,
    pub(crate) first_paint_started_at: Option<Instant>,
    pub(crate) tab_drag: Option<TabDrag>,
    pub(crate) tab_drop_slot: Option<super::TabDropSlot>,
    pub(crate) hovered_tab_bar_button: Option<renderer41::TabBarHover>,
    pub(crate) image_hover_pointer: Option<(f32, f32)>,
    /// Keep tracking motion while either a visible or pending frame can show a
    /// tooltip.
    pub(crate) image_tooltips_possible: bool,
    pub(crate) detect_urls_disabled: bool,
    pub(crate) pointer_in_resize_border: bool,
    pub(crate) url_hover_modifiers: UrlHoverModifiers,
    pub(crate) tab_context_menu: Option<TabContextMenu>,
    pub(crate) gutter_popup: Option<GutterPopupState>,
    pub(crate) modals: ModalViews,
    pub(crate) toast: Option<ToastView>,
    pub(crate) preedit: Option<PreeditState>,
}

impl SharedPresentation {
    pub(crate) fn clear_terminal_presentation(&mut self) {
        self.last_presented_tab = None;
        self.presented_split_layout = term41::split::SplitLayout::default();
        self.presented_tab_bar = None;
        self.image_tooltips_possible = false;
    }

    pub(crate) fn record_terminal_presentation(
        &mut self,
        tab_id: ViewId,
        tab_bar: renderer::tab_presentation::PresentedTabBar,
        split_layout: term41::split::SplitLayout,
        image_tooltips_possible: bool,
    ) {
        // A pending terminal frame can paint before launch is acknowledged.
        // Both presenters share the timer across surface failures and handoffs.
        if let Some(started_at) = self.first_paint_started_at.take() {
            tracing::info!("TTFP: {} ms", started_at.elapsed().as_millis());
        }
        self.last_presented_tab = Some(tab_id);
        self.presented_split_layout = split_layout;
        self.presented_tab_bar = Some(tab_bar);
        self.image_tooltips_possible = image_tooltips_possible;
    }

    pub(crate) fn invalidate_command_editor_completion_views(&mut self) {
        if !self.command_editor_config.enabled {
            self.command_editor_views.clear();
            return;
        }
        for view in self.command_editor_views.values_mut() {
            super::command_editor::clear_view_completions(view);
        }
    }

    pub(crate) fn invalidate_consent_presentations(&mut self) {
        self.modals.invalidate_presentations();
    }

    fn rendered_modal(&self) -> Option<ModalInput> {
        self.modals.active_kind()
    }

    pub(crate) fn overlays(&self) -> renderer41::Overlays {
        let (active, dialog) = self.modals.active_dialog();
        renderer41::Overlays {
            dialog,
            toast: self.toast.as_ref().map(|toast| renderer41::Toast {
                text: toast.text.clone(),
            }),
            preedit: self
                .preedit
                .as_ref()
                .filter(|preedit| {
                    use renderer41::PreeditField;

                    matches!(
                        (active, preedit.field),
                        (None, PreeditField::Terminal | PreeditField::Find)
                            | (
                                Some(ModalInput::CommandPalette),
                                PreeditField::CommandPalette
                            )
                            | (
                                Some(ModalInput::HistoryDeletion),
                                PreeditField::HistoryFilter
                            )
                    )
                })
                .cloned(),
            image_hover_pointer: self.tooltip_pointer(),
        }
    }

    pub(crate) fn tab_bar_hover(&self) -> Option<renderer41::TabBarHover> {
        if self.tab_drop_slot.is_some() || self.pointer_in_resize_border {
            return None;
        }
        self.hovered_tab_bar_button.filter(|hover| {
            !matches!(hover, renderer41::TabBarHover::Tab(_)) || !self.popups_cover_terminal()
        })
    }

    pub(crate) fn detect_urls(&self) -> bool {
        !self.detect_urls_disabled
    }

    pub(crate) fn set_detect_urls(
        &mut self,
        enabled: bool,
    ) {
        self.detect_urls_disabled = !enabled;
    }

    pub(crate) fn url_hover_pointer(&self) -> Option<(f32, f32)> {
        self.tooltip_pointer().filter(|_| {
            self.detect_urls()
                && self.url_hover_modifiers.ctrl_no_alt
                && !self.pointer_in_resize_border
        })
    }

    pub(super) fn tooltip_pointer(&self) -> Option<(f32, f32)> {
        self.image_hover_pointer.filter(|_| {
            self.tab_drag.is_none()
                && self.tab_drop_slot.is_none()
                && self.preedit.is_none()
                && !self.popups_cover_terminal()
        })
    }

    pub(super) fn popups_cover_terminal(&self) -> bool {
        self.tab_context_menu.is_some()
            || self.gutter_popup.is_some()
            || self.rendered_modal().is_some()
    }
}

pub(crate) struct WindowHost {
    pub(crate) backdrop: super::WindowBackdrop,
    pub(crate) window: Option<Arc<Window>>,
    pub(in crate::window_host) window_occluded: bool,
    pub(crate) startup: StartupState,
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) gpu: super::gpu::GpuState,
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) gpu_presenter_spawned: bool,
    pub(crate) session: super::session::WindowSession,
    pub(crate) input: InputRuntime,
    pub(in crate::window_host) command: CommandRuntime,
    pub(crate) render: RenderRuntime,
    pub(in crate::window_host) keyboard: KeyboardRuntime,
    pub(crate) mouse: MouseRuntime,
    pub(crate) metrics: WindowMetrics,
    pub(crate) modals: ModalRuntime,
}

pub(crate) struct WindowHostInit {
    pub(crate) backdrop: super::WindowBackdrop,
    pub(crate) window: Option<Arc<Window>>,
    pub(crate) startup: StartupState,
    pub(crate) session: super::session::WindowSessionInit,
    pub(crate) endpoints: HashMap<ViewId, PaneSession>,
    pub(crate) active_tab: Option<ViewId>,
    pub(crate) launch_environment: Option<LaunchEnvironment>,
    pub(crate) launch_umask: Option<u16>,
    pub(crate) history_writer: SharedHistoryWriter,
    pub(crate) render: RenderRuntime,
    pub(crate) metrics: WindowMetrics,
}

impl WindowHost {
    pub(crate) fn new(mut init: WindowHostInit) -> Self {
        for pane in init.endpoints.values_mut() {
            pane.bind_presentation_owner();
        }
        Self {
            backdrop: init.backdrop,
            window: init.window,
            window_occluded: false,
            startup: init.startup,
            #[cfg(feature = "hardware-accelerated")]
            gpu: super::gpu::GpuState::SoftwareOnly,
            #[cfg(feature = "hardware-accelerated")]
            gpu_presenter_spawned: false,
            session: super::session::WindowSession::new(init.session),
            input: InputRuntime {
                job_monitor: Default::default(),
                reset_job_watches: false,
                tab_focus_generation: 0,
                pending_tab_focus: None,
                new_tab_input: None,
                endpoints: init.endpoints,
                closing_tabs: Default::default(),
                active_tab: init.active_tab,
                window_hidden: false,
                window_focused: false,
                launch_environment: init.launch_environment,
                launch_umask: init.launch_umask,
            },
            command: CommandRuntime::new(init.history_writer),
            render: init.render,
            keyboard: KeyboardRuntime::default(),
            mouse: MouseRuntime::default(),
            metrics: init.metrics,
            modals: ModalRuntime::default(),
        }
    }

    pub(in crate::window_host) fn layout_metrics(&self) -> super::geometry::LayoutMetrics {
        #[cfg(test)]
        if let Some((cell_width, cell_height, gutter_width)) = self.metrics.test_cell_metrics {
            return super::geometry::LayoutMetrics {
                cell_width,
                cell_height,
                gutter_width,
                tab_count: self.session.splits.tab_count(),
            };
        }
        let cell_width = self.session.font_system.cell_width();
        let cell_height = self.session.font_system.cell_height();
        let gutter_width = if self.session.config.gutter {
            renderer41::compute_gutter_width(cell_width)
        } else {
            0
        };
        super::geometry::LayoutMetrics {
            cell_width,
            cell_height,
            gutter_width,
            tab_count: self.session.splits.tab_count(),
        }
    }

    pub(crate) fn consent_geometry(&self) -> renderer41::card::ConsentGeometry {
        self.layout_metrics()
            .consent_geometry(self.metrics.window_size)
    }

    #[cfg(test)]
    pub(crate) fn set_test_cell_metrics(
        &mut self,
        cell_width: u32,
        cell_height: u32,
        gutter_width: u32,
    ) {
        self.metrics.test_cell_metrics = Some((cell_width, cell_height, gutter_width));
    }

    pub(crate) fn ordered_pane_ids(&self) -> Vec<ViewId> {
        let count = self.input.endpoints.len();
        let mut ids = Vec::with_capacity(count);
        let mut seen = HashSet::with_capacity(count);
        for tab in self.session.splits.tabs() {
            let start = ids.len();
            tab.collect_panes(&mut ids);
            let mut write = start;
            for read in start..ids.len() {
                let id = ids[read];
                if self.input.endpoints.contains_key(&id) && seen.insert(id) {
                    ids[write] = id;
                    write += 1;
                }
            }
            ids.truncate(write);
        }
        if seen.len() < count {
            let extra_start = ids.len();
            for &id in self.input.endpoints.keys() {
                if seen.insert(id) {
                    ids.push(id);
                }
            }
            ids[extra_start..].sort_unstable();
        }
        ids
    }
}

pub(crate) struct StartupState {
    pub(crate) launch_presented: bool,
    pub(crate) software_only: bool,
    pub(crate) presenter: Option<StartupPresenter>,
    pub(crate) present_failures: u8,
    pub(crate) next_redraw: Option<Instant>,
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) start_time: Instant,
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) app_started: Instant,
}

pub(crate) struct InputRuntime {
    pub(in crate::window_host) job_monitor: pty_pipe41::JobMonitor,
    pub(super) reset_job_watches: bool,
    pub(crate) endpoints: HashMap<ViewId, PaneSession>,
    pub(crate) closing_tabs: HashSet<ViewId>,
    pub(crate) active_tab: Option<ViewId>,
    pub(crate) tab_focus_generation: u64,
    pub(crate) pending_tab_focus: Option<u64>,
    pub(crate) new_tab_input: Option<NewTabInput>,
    pub(in crate::window_host) window_hidden: bool,
    pub(in crate::window_host) window_focused: bool,
    pub(crate) launch_environment: Option<LaunchEnvironment>,
    pub(crate) launch_umask: Option<u16>,
}

impl InputRuntime {
    pub(in crate::window_host) fn active_endpoint(&self) -> Option<&PaneSession> {
        self.endpoints.get(&self.active_tab?)
    }

    pub(super) fn can_select_tab(
        &self,
        tab: ViewId,
    ) -> bool {
        self.endpoints.contains_key(&tab) && !self.closing_tabs.contains(&tab)
    }
}

#[derive(Default)]
pub(crate) struct NewTabInput {
    pub(crate) events: Vec<NewTabEvent>,
    pub(crate) overflowed: bool,
    pub(crate) preedit: Option<PendingPreedit>,
}

pub(crate) struct PendingPreedit {
    pub(super) text: String,
    pub(super) cursor: Option<(usize, usize)>,
}

pub(crate) enum NewTabEvent {
    Input {
        event: winit::event::WindowEvent,
        modifiers: ModifiersState,
        lock_keys: terminal41::KittyKeys,
        physical_modifiers: PhysicalModifierState,
        ime_preedit_active: bool,
    },
    ImeCommit(String),
    Open {
        launch: crate::session::SessionLaunch,
        placement: super::NewTabPlacement,
    },
    OpenFromActiveTab,
    OpenFromShortcut,
    Split(term41::split::SplitAxis),
    #[cfg(test)]
    TestKey {
        key: Key,
        code: winit::keyboard::KeyCode,
        modifiers: ModifiersState,
    },
}

impl NewTabEvent {
    pub(crate) fn opens_tab(&self) -> bool {
        matches!(
            self,
            Self::Open { .. } | Self::OpenFromActiveTab | Self::OpenFromShortcut | Self::Split(_)
        )
    }
}

impl NewTabInput {
    pub(crate) fn has_queued_events(&self) -> bool {
        self.overflowed || !self.events.is_empty()
    }

    pub(crate) fn push(
        &mut self,
        event: NewTabEvent,
    ) {
        if self.events.len() == 128 {
            self.overflowed = true;
            self.events.retain(NewTabEvent::opens_tab);
            self.preedit = None;
        }
        if self.events.len() < 128 && (!self.overflowed || event.opens_tab()) {
            self.events.push(event);
        }
    }
}

pub(in crate::window_host) struct CommandRuntime {
    pub(super) merged_history: super::editor_history::MergedHistory,
    pub(in crate::window_host) path_completions: super::path_completion::PathCompletions,
    pub(in crate::window_host) catalogs: crate::command_catalog::CommandCatalogs,
    pub(in crate::window_host) history_writer: SharedHistoryWriter,
    pub(in crate::window_host) recent_history: RecentHistoryCache,
}

impl CommandRuntime {
    pub(in crate::window_host) fn new(history_writer: SharedHistoryWriter) -> Self {
        Self {
            merged_history: Default::default(),
            path_completions: Default::default(),
            catalogs: Default::default(),
            history_writer,
            recent_history: Default::default(),
        }
    }
}

pub(crate) struct RenderRuntime {
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) frame_ready: Option<Arc<AtomicBool>>,
    pub(crate) input_state: Arc<Mutex<SharedPresentation>>,
    pub(crate) event_proxy: WindowProxy,
}

#[derive(Default)]
pub(in crate::window_host) struct KeyboardRuntime {
    pub(in crate::window_host) rejected_paste_submit:
        Option<super::paste::submit_guard::RejectedPasteSubmit>,
    pub(crate) modifiers: ModifiersState,
    pub(crate) lock_keys: terminal41::KittyKeys,
    pub(in crate::window_host) physical_modifiers: PhysicalModifierState,
    /// Press ownership and normalized encoding data for keys sent to a PTY.
    /// Releases stay paired with the original tab. Repeats reuse the original
    /// key only while its tab remains active.
    pub(in crate::window_host) forwarded_keys: HashMap<PhysicalKey, ForwardedKey>,
    pub(in crate::window_host) dec_modifier_owners: [Option<ModifierPress>; 3],
    pub(in crate::window_host) local_keys: HashMap<PhysicalKey, LocalKeyOwner>,
    pub(crate) ime_preedit_active: bool,
    pub(crate) ime_owner: Option<ImeOwner>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalKeyOwner {
    Modal(ModalInput),
    Shortcut {
        action: config41::keybindings::Action,
        // Tab navigation keeps ownership when the shortcut changes tabs.
        tab: Option<ViewId>,
    },
    Find(ViewId),
    Editor(ViewId),
    Terminal(ViewId),
}

impl LocalKeyOwner {
    pub(super) fn tab_id(self) -> Option<ViewId> {
        match self {
            Self::Modal(_) => None,
            Self::Shortcut { tab, .. } => tab,
            Self::Find(tab) | Self::Editor(tab) | Self::Terminal(tab) => Some(tab),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImeOwner {
    Tab {
        tab: ViewId,
        owner: LocalKeyOwner,
        // The same editor on a new shell prompt cannot finish an old
        // composition.
        editor_prompt: Option<u64>,
    },
    PendingTab,
    Canceled,
}

pub(crate) struct ModifierPress {
    pub(crate) tab_id: ViewId,
    pub(crate) delivery: pty_pipe41::InputDelivery,
    pub(crate) release_bytes: Vec<u8>,
    pub(crate) release: pty_pipe41::WriteReservation,
}

pub(crate) struct ForwardedKey {
    pub(crate) tab_id: ViewId,
    pub(crate) delivery: pty_pipe41::InputDelivery,
    pub(crate) encoding: ForwardedKeyEncoding,
    pub(crate) release: Option<(KittyKeyIdentity, pty_pipe41::WriteReservation)>,
}

#[derive(Clone)]
pub(crate) enum ForwardedKeyEncoding {
    Sequence(input_encoding41::EncodedKey),
    Terminal {
        key: Key,
        key_without_modifiers: Key,
        location: KeyLocation,
        native_option: bool,
    },
}

#[derive(Default)]
pub(crate) struct MouseRuntime {
    pub(crate) last_cursor: Option<winit::window::CursorIcon>,
    pub(in crate::window_host) pos: (f64, f64),
    pub(crate) position_known: bool,
    pub(in crate::window_host) mouse_buttons: MouseButtonState,
    pub(in crate::window_host) reported_presses: HashMap<MouseButton, ReportedMousePress>,
    pub(in crate::window_host) last_motion_position: Option<(ViewId, (u32, u32))>,
    pub(in crate::window_host) last_locator_reset_epoch: Option<(ViewId, u64)>,
    pub(in crate::window_host) last_click_time: Option<Instant>,
    pub(in crate::window_host) last_titlebar_click: Option<(Instant, (f64, f64))>,
    pub(in crate::window_host) last_click_cell: Option<(u32, u32)>,
    pub(crate) overlay_mouse_press: Option<OverlayMousePress>,
    pub(in crate::window_host) live_drag_anchor:
        Option<Arc<terminal41::selection::CapturedSelection>>,
    pub(in crate::window_host) click_count: u32,
    pub(in crate::window_host) left_drag_active: bool,
    pub(in crate::window_host) selection_drag_moved: bool,
    pub(in crate::window_host) selection_autoscroll_direction: Option<SelectionAutoscroll>,
    pub(in crate::window_host) selection_autoscroll_next: Option<Instant>,
    pub(in crate::window_host) divider_drag: Option<(TabId, term41::split::Divider)>,
    pub(in crate::window_host) hovered_pane: Option<ViewId>,
    pub(in crate::window_host) wheel: super::mouse::WheelScroll,
}

pub(crate) struct ReportedMousePress {
    pub(crate) tab: ViewId,
    pub(crate) last_position: MouseReportPosition,
    pub(crate) last_position_geometry_generation: u64,
    pub(crate) delivery: MouseDelivery,
    pub(crate) release: pty_pipe41::WriteReservation,
}

#[derive(Clone)]
pub(crate) struct MouseDelivery {
    pub(crate) locator: bool,
    pub(crate) input: pty_pipe41::InputDelivery,
}

#[derive(Clone, Copy)]
pub(crate) struct TabDrag {
    pub(crate) tab_id: TabId,
    pub(crate) grab_offset: f32,
    pub(crate) left: f32,
    pub(crate) in_bar: bool,
}

impl TabDrag {
    pub(crate) fn left_for(
        self,
        tab_id: TabId,
    ) -> Option<f32> {
        (self.tab_id == tab_id && self.in_bar).then_some(self.left)
    }
}

pub(crate) struct WindowMetrics {
    pub(crate) monitor_pixels: Option<(u32, u32)>,
    pub(crate) window_size: (u32, u32),
    pub(crate) pending_resize: Option<winit::dpi::PhysicalSize<u32>>,
    pub(crate) initial_size: Option<(u32, u32)>,
    pub(crate) initial_grid: config41::WindowDimensions,
    #[cfg(test)]
    pub(crate) test_cell_metrics: Option<(u32, u32, u32)>,
}

pub(crate) enum PaletteModal {
    Command(super::command_palette::CommandPaletteState),
    WindowPicker(super::window_picker::WindowPicker),
    WorkspacePicker(super::workspace_picker::WorkspacePicker),
}

impl PaletteModal {
    pub(super) fn overlay(&self) -> super::command_palette::PaletteOverlay {
        match self {
            Self::Command(_) => super::command_palette::PaletteOverlay::Command,
            Self::WindowPicker(_) => super::command_palette::PaletteOverlay::WindowPicker,
            Self::WorkspacePicker(_) => super::command_palette::PaletteOverlay::WorkspacePicker,
        }
    }

    pub(super) fn render_slot(&self) -> PaletteViewSlot {
        let view = match self {
            Self::Command(palette) => palette.render_view(),
            Self::WindowPicker(picker) => picker.render_view(),
            Self::WorkspacePicker(picker) => picker.render_view(),
        };
        PaletteViewSlot {
            overlay: self.overlay(),
            view: Arc::new(view),
        }
    }
}

#[derive(Default)]
enum HistoryDeletionPhase {
    #[default]
    Closed,
    Opening,
    Open(Box<super::history_deletion::HistoryDeletionState>),
}

#[derive(Default)]
pub(crate) struct HistoryDeletionRuntime {
    generation: u64,
    phase: HistoryDeletionPhase,
    pub(super) filter_in_flight: Option<u64>,
    pub(super) filter_scorer: Option<super::fuzzy::FuzzyScorer>,
}

impl HistoryDeletionRuntime {
    pub(super) fn render_slot(&self) -> Option<HistoryDeletionSlot> {
        match &self.phase {
            HistoryDeletionPhase::Closed => None,
            HistoryDeletionPhase::Opening => Some(HistoryDeletionSlot::Opening),
            HistoryDeletionPhase::Open(state) => {
                Some(HistoryDeletionSlot::Open(state.render_view()))
            }
        }
    }

    pub(super) fn is_active(&self) -> bool {
        !matches!(self.phase, HistoryDeletionPhase::Closed)
    }

    pub(super) fn is_opening(&self) -> bool {
        matches!(self.phase, HistoryDeletionPhase::Opening)
    }

    pub(super) fn is_opening_generation(
        &self,
        generation: u64,
    ) -> bool {
        self.is_opening() && self.generation == generation
    }

    pub(crate) fn state(&self) -> Option<&super::history_deletion::HistoryDeletionState> {
        match &self.phase {
            HistoryDeletionPhase::Open(state) => Some(state),
            HistoryDeletionPhase::Closed | HistoryDeletionPhase::Opening => None,
        }
    }

    pub(crate) fn state_mut(
        &mut self
    ) -> Option<&mut super::history_deletion::HistoryDeletionState> {
        match &mut self.phase {
            HistoryDeletionPhase::Open(state) => Some(state),
            HistoryDeletionPhase::Closed | HistoryDeletionPhase::Opening => None,
        }
    }

    pub(crate) fn invalidate_lookup(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub(super) fn begin_opening(&mut self) -> u64 {
        let generation = self.invalidate_lookup();
        self.phase = HistoryDeletionPhase::Opening;
        generation
    }

    pub(crate) fn open(
        &mut self,
        state: super::history_deletion::HistoryDeletionState,
    ) {
        self.phase = HistoryDeletionPhase::Open(Box::new(state));
    }

    pub(super) fn close(&mut self) {
        self.phase = HistoryDeletionPhase::Closed;
    }

    pub(super) fn cancel_opening(&mut self) -> bool {
        if self.is_opening() {
            self.phase = HistoryDeletionPhase::Closed;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn take_state(&mut self) -> Option<super::history_deletion::HistoryDeletionState> {
        match std::mem::take(&mut self.phase) {
            HistoryDeletionPhase::Open(state) => Some(*state),
            other => {
                self.phase = other;
                None
            }
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CloseConfirmationScope {
    #[default]
    Window,
    Tab,
}

#[derive(Default)]
pub(crate) struct ModalRuntime {
    pub(crate) history_deletion: HistoryDeletionRuntime,
    pub(crate) palette: Option<PaletteModal>,
    pub(crate) recording: super::recording::RecordingModalState,
    pub(crate) permissions: super::permissions::PermissionQueue,
    pub(crate) pending_download: Option<super::downloads::PendingDownload>,
    pub(crate) confirmation: Option<Confirmation>,
    pub(super) close_confirmation_scope: CloseConfirmationScope,
    pub(super) pending_close_confirmation: Option<PendingCloseConfirmation>,

    pub(crate) toast_deadline: Option<Instant>,
}

pub(super) struct PendingCloseConfirmation {
    pub(super) tabs: Vec<ViewId>,
    pub(super) scope: CloseConfirmationScope,
    pub(super) after_history_review: bool,
}

impl ModalRuntime {
    pub(super) fn active_modal(&self) -> Option<ModalInput> {
        modal_priority(
            self.permissions.active().is_some(),
            self.confirmation.is_some(),
            self.recording.popup_kind(),
            self.palette.as_ref().map(PaletteModal::overlay),
            self.history_deletion.is_active(),
        )
    }

    pub(crate) fn command_palette(&self) -> Option<&super::command_palette::CommandPaletteState> {
        match &self.palette {
            Some(PaletteModal::Command(palette)) => Some(palette),
            _ => None,
        }
    }

    pub(crate) fn command_palette_mut(
        &mut self
    ) -> Option<&mut super::command_palette::CommandPaletteState> {
        match &mut self.palette {
            Some(PaletteModal::Command(palette)) => Some(palette),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn take_command_palette(
        &mut self
    ) -> Option<super::command_palette::CommandPaletteState> {
        match self.palette.take() {
            Some(PaletteModal::Command(palette)) => Some(palette),
            other => {
                self.palette = other;
                None
            }
        }
    }

    pub(super) fn window_picker(&self) -> Option<&super::window_picker::WindowPicker> {
        match &self.palette {
            Some(PaletteModal::WindowPicker(picker)) => Some(picker),
            _ => None,
        }
    }

    pub(super) fn window_picker_mut(&mut self) -> Option<&mut super::window_picker::WindowPicker> {
        match &mut self.palette {
            Some(PaletteModal::WindowPicker(picker)) => Some(picker),
            _ => None,
        }
    }

    pub(super) fn take_window_picker(&mut self) -> Option<super::window_picker::WindowPicker> {
        match self.palette.take() {
            Some(PaletteModal::WindowPicker(picker)) => Some(picker),
            other => {
                self.palette = other;
                None
            }
        }
    }

    pub(crate) fn workspace_picker(&self) -> Option<&super::workspace_picker::WorkspacePicker> {
        match &self.palette {
            Some(PaletteModal::WorkspacePicker(picker)) => Some(picker),
            _ => None,
        }
    }

    pub(super) fn workspace_picker_mut(
        &mut self
    ) -> Option<&mut super::workspace_picker::WorkspacePicker> {
        match &mut self.palette {
            Some(PaletteModal::WorkspacePicker(picker)) => Some(picker),
            _ => None,
        }
    }

    pub(super) fn take_workspace_picker(
        &mut self
    ) -> Option<super::workspace_picker::WorkspacePicker> {
        match self.palette.take() {
            Some(PaletteModal::WorkspacePicker(picker)) => Some(picker),
            other => {
                self.palette = other;
                None
            }
        }
    }

    pub(super) fn remove_tab_picker(
        &mut self,
        tab_id: TabId,
    ) -> bool {
        self.palette
            .take_if(|modal| {
                matches!(modal, PaletteModal::WindowPicker(picker) if picker.tab_id() == tab_id)
            })
            .is_some()
    }

    pub(crate) fn invalidate_history_lookup(&mut self) -> u64 {
        self.history_deletion.invalidate_lookup()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModalInput {
    Permission,
    Confirmation,
    WindowPicker,
    WorkspacePicker,
    CommandPalette,
    HistoryDeletion,
    Recording,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputOverlay {
    Modal(ModalInput),
    TabMenu,
    GutterMenu,
}

fn modal_priority(
    permission: bool,
    confirmation: bool,
    recording: Option<RecordingPopupKind>,
    palette: Option<super::command_palette::PaletteOverlay>,
    history: bool,
) -> Option<ModalInput> {
    if permission {
        Some(ModalInput::Permission)
    } else if confirmation {
        Some(ModalInput::Confirmation)
    } else if recording == Some(RecordingPopupKind::Close) {
        Some(ModalInput::Recording)
    } else if let Some(overlay) = palette {
        Some(overlay.modal_input())
    } else if history {
        Some(ModalInput::HistoryDeletion)
    } else {
        recording.map(|_| ModalInput::Recording)
    }
}

pub(super) fn input_overlay(host: &WindowHost) -> Option<InputOverlay> {
    if let Some(modal) = host.modals.active_modal() {
        return Some(InputOverlay::Modal(modal));
    }
    input_overlay_from_state(&host.modals, &host.render.input_state.lock())
}

pub(super) fn input_overlay_from_state(
    modals: &ModalRuntime,
    state: &SharedPresentation,
) -> Option<InputOverlay> {
    if let Some(modal) = modals.active_modal() {
        Some(InputOverlay::Modal(modal))
    } else if state.tab_context_menu.is_some() {
        Some(InputOverlay::TabMenu)
    } else if state.gutter_popup.is_some() {
        Some(InputOverlay::GutterMenu)
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) fn modal_input_owner(host: &WindowHost) -> Option<ModalInput> {
    host.modals.active_modal()
}

#[derive(Clone, Copy)]
pub(crate) enum WindowButton {
    Minimize = 0,
    Maximize = 1,
    Close = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopupRerunPasteTarget {
    Editor,
    Terminal(terminal41::PasteMode),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionAutoscroll {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionCopySource {
    Terminal,
    Editor,
}

#[derive(Default, Copy, Clone)]
pub(crate) struct PhysicalModifierState {
    pub(crate) shift_left: bool,
    pub(crate) shift_right: bool,
    pub(crate) control_left: bool,
    pub(crate) control_right: bool,
    pub(crate) alt_left: bool,
    pub(crate) alt_right: bool,
    pub(crate) super_left: bool,
    pub(crate) super_right: bool,
}

#[derive(Default, Copy, Clone)]
pub(crate) struct MouseButtonState {
    pub(crate) left: bool,
    pub(crate) middle: bool,
    pub(crate) right: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MouseReportPosition {
    pub(crate) col: u32,
    pub(crate) row: u32,
    pub(crate) pixel_x: u32,
    pub(crate) pixel_y: u32,
}

impl MouseButtonState {
    pub(crate) fn set(
        &mut self,
        button: MouseButton,
        pressed: bool,
    ) {
        match button {
            MouseButton::Left => self.left = pressed,
            MouseButton::Middle => self.middle = pressed,
            MouseButton::Right => self.right = pressed,
            _ => {}
        }
    }
}

impl PhysicalModifierState {
    pub(crate) fn modifiers(self) -> ModifiersState {
        let mut mods = ModifiersState::empty();
        mods.set(ModifiersState::SHIFT, self.shift_left || self.shift_right);
        mods.set(
            ModifiersState::CONTROL,
            self.control_left || self.control_right,
        );
        mods.set(ModifiersState::ALT, self.alt_left || self.alt_right);
        mods.set(ModifiersState::SUPER, self.super_left || self.super_right);
        mods
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window_host::PermissionDecision;
    use crate::window_host::PermissionRequest;

    #[test]
    fn pending_dialogs_take_focus_and_render_in_priority_order() {
        use renderer41::Dialog;

        let (mut host, _) = super::super::headless_host();
        let recording = RecordingPopupView::new(vec!["Save recording?".into()]);
        let confirmation = HistoryConfirmationView::new(
            "Close 2 terminal sessions?".into(),
            "Enter closes this window and its sessions. Escape cancels.".into(),
        );
        host.modals.recording = super::super::recording::RecordingModalState::PendingStart {
            tab_id: ViewId(1),
            path: PathBuf::new(),
        };
        host.set_recording_popup_view(RecordingPopupSlot::Start(recording.clone()));
        host.modals
            .history_deletion
            .open(super::super::history_deletion_view(Vec::new()));
        crate::window_host::history_actions::publish_history_deletion(&mut host);
        crate::window_host::command_palette::open_command_palette(&mut host);
        host.modals.confirmation = Some(Confirmation::CloseWindow(vec![ViewId(1), ViewId(2)]));
        host.set_history_confirmation_view(Some(confirmation.clone()));
        host.modals.permissions.enqueue(
            Some(ViewId(1)),
            ViewId(1),
            PermissionRequest::OpenLink("https://example.com".into()),
        );
        host.modals.permissions.show_next();
        host.set_permission_view(PermissionModal::new("Access clipboard?".into()));
        let geometry = renderer41::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (800.0, 600.0),
            tab_bar_h: 16.0,
        };
        let now = Instant::now();
        let overlays = |host: &WindowHost| host.render.input_state.lock().overlays();

        assert_eq!(modal_input_owner(&host), Some(ModalInput::Permission));
        let permission = overlays(&host);
        assert!(matches!(permission.dialog, Some(Dialog::Permission(_))));
        permission.resolve().record_dialog_presentation(
            renderer41::DialogPresentation::Complete,
            geometry,
            0.0,
            now,
        );
        assert!(!confirmation.was_presented_at(geometry));
        assert!(!recording.was_presented_at(geometry, 0.0));
        host.modals.permissions.settle(PermissionDecision::Deny);
        host.dismiss_permission_view();

        assert_eq!(modal_input_owner(&host), Some(ModalInput::Confirmation));
        let close = overlays(&host);
        assert!(matches!(close.dialog, Some(Dialog::Confirmation(_))));
        close.resolve().record_dialog_presentation(
            renderer41::DialogPresentation::Complete,
            geometry,
            0.0,
            now,
        );
        assert!(confirmation.was_presented_at(geometry));
        assert!(!recording.was_presented_at(geometry, 0.0));
        host.modals.confirmation = None;
        host.set_history_confirmation_view(None);

        assert_eq!(modal_input_owner(&host), Some(ModalInput::CommandPalette));
        assert!(matches!(
            overlays(&host).dialog,
            Some(Dialog::Palette(view)) if view.show_cursor
        ));
        super::super::window_picker::open_window_picker(&mut host, TabId(1), Vec::new());
        assert_eq!(modal_input_owner(&host), Some(ModalInput::WindowPicker));
        assert!(matches!(
            overlays(&host).dialog,
            Some(Dialog::Palette(view)) if !view.show_cursor
        ));
        host.dismiss_palette();

        assert_eq!(modal_input_owner(&host), Some(ModalInput::HistoryDeletion));
        assert!(matches!(
            overlays(&host).dialog,
            Some(Dialog::HistoryDeletion(_))
        ));
        host.dismiss_history_deletion();

        assert_eq!(modal_input_owner(&host), Some(ModalInput::Recording));
        assert!(matches!(overlays(&host).dialog, Some(Dialog::Recording(_))));
        super::super::recording::dismiss_recording_popup(&mut host);

        assert_eq!(modal_input_owner(&host), None);
        assert!(overlays(&host).dialog.is_none());
    }

    #[test]
    fn modal_suppresses_tooltips_but_not_window_button_hover() {
        let mut state = SharedPresentation {
            hovered_tab_bar_button: Some(renderer41::TabBarHover::Tab(0)),
            image_hover_pointer: Some((12.0, 40.0)),
            image_tooltips_possible: true,
            ..SharedPresentation::default()
        };
        assert_eq!(state.tab_bar_hover(), Some(renderer41::TabBarHover::Tab(0)));
        assert_eq!(state.overlays().image_hover_pointer, Some((12.0, 40.0)));

        state.modals.recording = Some(RecordingPopupSlot::Start(RecordingPopupView::new(vec![])));
        assert_eq!(state.tab_bar_hover(), None);
        assert_eq!(state.overlays().image_hover_pointer, None);
        state.hovered_tab_bar_button = Some(renderer41::TabBarHover::Close);
        assert_eq!(state.tab_bar_hover(), Some(renderer41::TabBarHover::Close));

        state.modals.recording = None;
        state.hovered_tab_bar_button = Some(renderer41::TabBarHover::Tab(0));
        assert_eq!(state.tab_bar_hover(), Some(renderer41::TabBarHover::Tab(0)));
        state.modals.permission = Some(PermissionModal::new("test".into()));
        assert_eq!(state.tab_bar_hover(), None);

        state.modals.permission = None;
        state.preedit = Some(PreeditState {
            text: "abc".into(),
            cursor: None,
            field: renderer41::PreeditField::Terminal,
        });
        assert_eq!(state.overlays().image_hover_pointer, None);

        state.preedit = None;
        state.url_hover_modifiers.ctrl_no_alt = true;
        assert_eq!(state.url_hover_pointer(), Some((12.0, 40.0)));
        state.pointer_in_resize_border = true;
        assert_eq!(state.url_hover_pointer(), None);
        for hover in [
            renderer41::TabBarHover::Tab(0),
            renderer41::TabBarHover::NewTab,
            renderer41::TabBarHover::Minimize,
            renderer41::TabBarHover::Maximize,
            renderer41::TabBarHover::Close,
        ] {
            state.hovered_tab_bar_button = Some(hover);
            assert_eq!(state.tab_bar_hover(), None);
        }
        state.pointer_in_resize_border = false;
        assert_eq!(state.url_hover_pointer(), Some((12.0, 40.0)));
        assert_eq!(state.tab_bar_hover(), Some(renderer41::TabBarHover::Close));
    }

    #[test]
    fn synced_terminal_publishes_mirror_only_after_mutable_access() {
        let term = terminal41::test_support::TestTerm::new_80x24().inner;
        let (publisher, reader) = terminal41::input_mirror_channel(&term);
        let synced = SyncedTerminal::new(term, publisher);

        let initial = reader.load();
        assert!(!initial.search_active);
        {
            let guard = synced.lock();
            assert!(!guard.search().is_active());
        }
        assert!(Arc::ptr_eq(&initial, &reader.load()));

        {
            let mut guard = synced.lock();
            guard.update_search(terminal41::view::SearchAction::Open);
        }
        let updated = reader.load();
        assert!(updated.search_active);
        assert!(!Arc::ptr_eq(&initial, &updated));
    }

    #[cfg(unix)]
    #[test]
    fn queued_scroll_followed_by_reset_viewport_stays_ordered_on_worker() {
        let mut term = terminal41::test_support::TestTerm::new(80, 24, 100, 16, 8);
        for _ in 0..50 {
            term.process(b"line\r\n");
        }
        let mut pane =
            super::super::test_support::test_running_pty(ViewId(1), term.inner, "exec cat");
        let mirror = pane.input_mirror();
        assert_eq!(mirror.viewport_offset, 0);
        pane.scroll_page(true);
        assert!(pane.reset_viewport_if_scrolled(&mirror));
        assert!(!pane.reset_viewport_if_scrolled(&mirror));

        assert!(pane.sync_worker_barrier());
        assert_eq!(pane.input_mirror().viewport_offset, 0);
        assert!(!pane.terminal.is_present());
    }

    #[cfg(unix)]
    #[test]
    fn focus_loss_with_active_locator_filter_orders_locator_leave_before_focus_out_on_worker() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        // Enable focus reporting + DEC Locator + active filter rectangle.
        term.process(b"\x1b[?1004h\x1b[1;2'z\x1b[1'{");
        term.mouse_report(
            terminal41::MouseEventKind::Motion,
            terminal41::MouseButton::None,
            1,
            1,
            Default::default(),
        );
        term.process(b"\x1b[1;1;10;10'w");
        let mut pane =
            super::super::test_support::test_running_pty(ViewId(1), term.inner, "exec cat");
        let (writer, sink) = pty_pipe41::test_support::memory_pty_writer().unwrap();
        pane.writer = writer;

        super::super::input::report_terminal_focus(&mut pane, false, std::time::Instant::now())
            .unwrap();
        let expected = b"\x1b[0&w\x1b[O";
        assert_eq!(
            sink.wait_for_len(expected.len(), std::time::Duration::from_secs(2)),
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn focus_loss_disarming_one_shot_locator_restores_default_pointer() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.compatibility.default_pointer = winit::window::CursorIcon::Text;
        config.compatibility.grabbed_pointer = winit::window::CursorIcon::Default;
        term.inner.apply_settings((&config).into());
        let default_pointer = term.inner.input_mirror().pointer;
        assert_eq!(default_pointer, winit::window::CursorIcon::Text);
        // Enable one-shot DEC Locator (`CSI 2;2'z`) + active filter rectangle.
        term.process(b"\x1b[2;2'z\x1b[1'{");
        assert_eq!(
            term.inner.input_mirror().pointer,
            winit::window::CursorIcon::Default
        );
        term.mouse_report(
            terminal41::MouseEventKind::Motion,
            terminal41::MouseButton::None,
            1,
            1,
            Default::default(),
        );
        term.process(b"\x1b[1;1;10;10'w");

        let mut pane =
            super::super::test_support::test_running_pty(ViewId(1), term.inner, "exec cat");
        let (writer, sink) = pty_pipe41::test_support::memory_pty_writer().unwrap();
        pane.writer = writer;

        super::super::input::report_terminal_focus(&mut pane, false, std::time::Instant::now())
            .unwrap();
        assert_eq!(
            sink.wait_for_len(5, std::time::Duration::from_secs(2)),
            b"\x1b[0&w"
        );
        let mirror = pane.input_mirror();
        assert_eq!(mirror.mouse_tracking, terminal41::MouseTracking::Off);
        assert_eq!(mirror.pointer, default_pointer);
    }

    #[cfg(unix)]
    #[test]
    fn selection_commands_run_and_publish_input_mirror_on_running_worker() {
        let mut term = terminal41::test_support::TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b[?1049hhello world\r\nsecond line");
        let pane = super::super::test_support::test_running_pty(ViewId(1), term.inner, "exec cat");
        assert!(!pane.input_mirror().has_selection);

        let started = pane
            .run_selection_command(|reply| {
                terminal41::SelectionCommand::Start(terminal41::StartSelectionRequest {
                    presented: None,
                    output_synchronized_hint: false,
                    col: 0,
                    viewport_row: 0,
                    expected_geometry_generation: Some(pane.input_mirror().geometry_generation),
                    shift: false,
                    alt: false,
                    mode: terminal41::selection::SelectionMode::Char,
                    reply,
                })
            })
            .expect("start reply");
        assert!(matches!(
            started,
            terminal41::StartSelectionOutcome::Live {
                extended: false,
                selection_started: true,
                ..
            }
        ));
        assert!(pane.input_mirror().has_selection_anchor);
        assert!(!pane.input_mirror().has_selection);

        let extended = pane
            .run_selection_command(|reply| {
                terminal41::SelectionCommand::ExtendDrag(terminal41::ExtendDragRequest {
                    presented: None,
                    output_synchronized_hint: false,
                    col: 4,
                    viewport_row: 0,
                    expected_geometry_generation: Some(pane.input_mirror().geometry_generation),
                    captured_cell: None,
                    live_drag_anchor: None,
                    reply,
                })
            })
            .expect("extend reply");
        assert!(matches!(extended, terminal41::ExtendDragOutcome::Live));
        assert!(pane.input_mirror().has_selection);

        let read = pane.read_selection_copy(None, false, false);
        assert!(read.has_selection);
        let copy = read.copy.expect("selection copy");
        assert_eq!(copy.text, "hello");

        assert!(!pane.clear_selection_if_matches(
            copy.selection.clone(),
            copy.revision,
            "wrong".into()
        ));
        assert!(pane.input_mirror().has_selection);
        assert!(pane.clear_selection_if_matches(copy.selection, copy.revision, copy.text));
        assert!(!pane.input_mirror().has_selection);
        assert!(!pane.input_mirror().has_selection_anchor);
    }

    #[cfg(unix)]
    #[test]
    fn open_gutter_popup_selects_command_and_returns_block_on_running_worker() {
        let mut term = terminal41::test_support::TestTerm::new(20, 4, 100, 16, 8);
        term.process(
            b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n\x1b]133;C\x07hi\r\n\x1b]133;D;0\x07",
        );
        let pane = super::super::test_support::test_running_pty(ViewId(1), term.inner, "exec cat");
        assert!(!pane.input_mirror().has_selection);

        // On a 4-row primary screen with 3 lines (prompt, output, blank cursor
        // line), bottom alignment places the prompt at display row 1.
        let outcome = pane.open_gutter_popup(
            None,
            false,
            1,
            Some(pane.input_mirror().geometry_generation),
            false,
        );
        let terminal41::OpenGutterPopupOutcome::Opened(block) = outcome else {
            panic!("expected gutter command block to open");
        };
        assert_eq!(block.output.as_deref(), Some("hi"));
        assert!(block.selection_clear.is_some());
        assert!(pane.input_mirror().has_selection);

        // Even if synchronized output begins before the user clicks Copy in
        // the gutter popup, the cleanup token returned when the popup opened
        // still clears the highlighted command selection without a second read
        // RPC.
        let mut sync_term = terminal41::test_support::TestTerm::new(20, 4, 100, 16, 8);
        sync_term.process(
            b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n\x1b]133;C\x07hi\r\n\x1b]133;D;0\x07",
        );
        let mut sync_pane = super::super::test_support::test_running_pty(
            ViewId(2),
            sync_term.inner,
            "stty raw -echo && printf '\\033[?2004h' && exec cat",
        );
        // Wait until the child switches the PTY to raw mode before writing
        // raw escape sequences.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !sync_pane.input_mirror().bracketed_paste {
            assert!(
                std::time::Instant::now() < deadline,
                "raw PTY child did not become ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let terminal41::OpenGutterPopupOutcome::Opened(sync_block) = sync_pane.open_gutter_popup(
            None,
            false,
            1,
            Some(sync_pane.input_mirror().geometry_generation),
            false,
        ) else {
            panic!("expected gutter command block to open");
        };
        let copy = sync_block
            .selection_clear
            .expect("popup open should capture cleanup token");
        // Send DECSET 2026 through cat so synchronized update starts on the
        // running worker, then wait for the mirror to reflect it.
        sync_pane.writer.write(b"\x1b[?2026h").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while sync_pane.input_mirror().synchronized_update_since.is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "synchronized update did not publish"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(sync_pane.clear_selection_if_matches(copy.selection, copy.revision, copy.text));
        assert!(!sync_pane.input_mirror().has_selection);
    }
}

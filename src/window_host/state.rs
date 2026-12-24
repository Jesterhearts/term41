use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Instant;

use commands41::CommandEditor;
use commands41::CommandLineView;
use commands41::HistoryEntry;
use config41::CommandEditorConfig;
use config41::keybindings::Keybindings;
use input_encoding41::KittyKeyIdentity;
use parking_lot::Mutex;
use pty_pipe41::Pty;
use pty_pipe41::PtyWriter;
use renderer_sw41::StartupPresenter;
use renderer41::PermissionModal;
use renderer41::PreeditState;
use renderer41::TabContextMenu;
pub(crate) use renderer41::TabId;
use smol_str::SmolStr;
use terminal41::KittyFileRequest;
use terminal41::TermSnapshotOutput;
use terminal41::Terminal;
use terminal41::TerminalThread;
use terminal41::io::clipboard::ClipboardApproval;
use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::KeyLocation;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;
use winit::window::Window;

use super::history_deletion::HistoryDeletionSelection;
use super::paste::PasteTerminalState;
use super::paste::PendingLocalPaste;
use super::paste::PreparedLocalPaste;
use crate::app::WindowAddress;
use crate::app::WindowProxy;
use crate::command_catalog::CommandCatalog;
use crate::history_runtime::HistoryWriter;
use crate::output_recording::RecorderControl;
use crate::renderer;
use crate::renderer::RenderEvent;
use crate::session::LaunchEnvironment;
use crate::session::SessionRoute;

/// Messages handled by a live window host on the event loop thread.
pub(crate) enum WindowMessage {
    CancelTabClosures(Vec<TabId>),
    PreparedSoftwareBackground {
        path: PathBuf,
        opacity: f32,
        playback: image41::background::BackgroundPlayback,
        first: Arc<image41::background::BackgroundFrame>,
    },
    SetTitle(String),
    RequestUserAttention,
    RequestStartupRedraw,
    #[cfg(feature = "hardware-accelerated")]
    RequestHardwareRedraw(Arc<AtomicBool>),
    #[cfg(all(feature = "hardware-accelerated", target_os = "macos"))]
    PrepareStartupSurface {
        factory: renderer_hw41::SurfaceFactory,
        reply: mpsc::SyncSender<Option<renderer_hw41::PreparedSurface>>,
    },
    #[cfg(feature = "hardware-accelerated")]
    TakeStartupTabs,
    #[cfg(feature = "hardware-accelerated")]
    ReleaseStartupSurface {
        reply: mpsc::SyncSender<()>,
    },
    OpenInputTab {
        focus_request: u64,
        tab_id: TabId,
        endpoint: Box<InputEndpoint>,
        start_terminal: crate::session::PendingTerminalWorker,
    },
    RemoveInputEndpoint(TabId),
    RecentHistoryLoaded {
        key: RecentHistoryKey,
        entries: Option<Arc<[HistoryEntry]>>,
    },
    AllHistoryLoaded(u64, Result<super::HistoryDeletionView, String>),
    HistoryDeletionFiltered(u64, super::HistoryDeletionView),
    HistoryMutationFinished(Result<String, String>),
    CommandCatalogLoaded(CommandCatalog),
    CommandEditorConfigChanged,
    PathCompletionLoaded {
        tab_id: TabId,
        generation: u64,
        result: commands41::PathCompletionResult,
    },
    SetActiveInputTab {
        tab_id: Option<TabId>,
        focus_request: Option<u64>,
    },
    NewInputTabFailed {
        focus_request: u64,
        tab_id: Option<TabId>,
        error: crate::session::LaunchFailure,
    },
    UseSoftwareRenderer,
    #[cfg(feature = "hardware-accelerated")]
    RestoreSoftwareRenderer(Box<font41::FontSystem>),
    SoftwareScriptOutput(crate::renderer::script_status::SoftwareScriptOutput),
    SoftwareBackground {
        background: Option<(PathBuf, Option<image41::background::BackgroundPlayback>)>,
        opacity: f32,
        replace: bool,
    },
    SoftwareBell,
    SoftwareLayout {
        fonts: Box<font41::FontSystem>,
        gutter: bool,
        new_tab_text: SmolStr,
    },
    InitialFontMetrics {
        cell_width: u32,
        cell_height: u32,
        gutter: bool,
    },
    ShowCloseWindowConfirmation(Vec<TabId>),
    ReviewQuitRecordings(Vec<TabId>),
    FinalizeQuitRecordings(Vec<TabId>),
    FinalizeRecordingsBeforeClose {
        tabs: Vec<TabId>,
    },
    FinalizeTabRecordings(TabRecordingClose),
    ShowToast(String),
    DownloadFinished(
        Arc<AtomicBool>,
        std::io::Result<super::downloads::SaveOutcome>,
    ),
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
        requested_at: Instant,
        paste: PreparedLocalPaste,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum TabDestination {
    NewWindow(Option<winit::dpi::PhysicalPosition<i32>>),
    Existing {
        window: WindowAddress,
        before: Option<TabId>,
    },
}

pub(crate) enum TabTransfer {
    Detach(TabId),
    Attach {
        tab: Arc<TabAttachment>,
        before: Option<TabId>,
        focus_generation: Option<u64>,
        recover_on_stop: bool,
    },
    FinishDetach,
    Close(TabId),
}

/// Serializes the app's commit with the renderer returning a tab on shutdown.
pub(crate) struct TabAttachment(Mutex<AttachmentState>);

enum AttachmentState {
    Available(Box<Tab>),
    Attached,
    Finished,
}

impl TabAttachment {
    pub(crate) fn new(tab: Tab) -> Self {
        Self(Mutex::new(AttachmentState::Available(Box::new(tab))))
    }

    pub(crate) fn attach(&self) -> Option<Tab> {
        self.take_available(AttachmentState::Attached)
    }

    pub(crate) fn recover(&self) -> Option<Tab> {
        self.take_available(AttachmentState::Finished)
    }

    fn take_available(
        &self,
        next: AttachmentState,
    ) -> Option<Tab> {
        let mut state = self.0.lock();
        if !matches!(*state, AttachmentState::Available(_)) {
            return None;
        }
        let AttachmentState::Available(tab) = std::mem::replace(&mut *state, next) else {
            unreachable!();
        };
        Some(*tab)
    }

    pub(crate) fn commit(&self) -> bool {
        let mut state = self.0.lock();
        if !matches!(*state, AttachmentState::Attached) {
            return false;
        }
        *state = AttachmentState::Finished;
        true
    }

    pub(crate) fn return_from_renderer(
        &self,
        tab: Tab,
    ) {
        let mut state = self.0.lock();
        if matches!(*state, AttachmentState::Attached) {
            *state = AttachmentState::Available(Box::new(tab));
        }
    }
}

pub(crate) struct DetachedTab {
    pub(crate) tab: Tab,
    pub(crate) restore: TabRestore,
}

#[derive(Clone, Copy)]
pub(crate) struct TabRestore {
    pub(crate) before: Option<TabId>,
    pub(crate) was_active: bool,
}

pub(crate) struct Tab {
    pub(crate) id: TabId,
    pub(crate) terminal: Arc<Mutex<Terminal>>,
    pub(crate) snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
    /// Signal the terminal task to stop before dropping the PTY.
    pub(crate) terminal_thread: Arc<TerminalThread>,
    pub(crate) pty: Pty,
    /// The window grid this tab matches, if it has been fitted in this window.
    pub(crate) window_sync_epoch: Option<u64>,
    pub(crate) startup_grid: Option<crate::renderer::grid::StartupTabGrid>,
    pub(crate) route: Arc<SessionRoute>,
}

impl Tab {
    pub(crate) fn new(
        id: TabId,
        terminal: Arc<Mutex<Terminal>>,
        snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
        terminal_thread: Arc<TerminalThread>,
        pty: Pty,
        window_sync_epoch: Option<u64>,
        route: Arc<SessionRoute>,
    ) -> Self {
        Self {
            id,
            terminal,
            snapshot_output,
            terminal_thread,
            pty,
            window_sync_epoch,
            startup_grid: None,
            route,
        }
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        crate::perf_ctrl_c::forget_tab(self.id);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RecordingStart {
    #[default]
    Idle,
    Preparing,
    Canceled,
}

pub(crate) struct InputEndpoint {
    pub(crate) snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
    pub(crate) terminal: Arc<Mutex<Terminal>>,
    pub(crate) terminal_thread: pty_pipe41::ConsumerWake,
    pub(crate) terminal_worker: std::sync::Weak<terminal41::TerminalThread>,
    pub(crate) writer: PtyWriter,
    pub(crate) pending_focus_report: Option<super::input::PendingFocusReport>,
    pub(crate) foreground: pty_pipe41::PtyForeground,
    pub(crate) job_watch: Option<super::notifications::JobWatch>,
    pub(crate) recorder: RecorderControl,
    pub(crate) recording_start: RecordingStart,
    pub(crate) command_editor: CommandEditor,
    pub(crate) hooked_shell: Option<hooks41::Shell>,
    pub(crate) shell_editing: super::shell_editing::ShellEditing,
    pub(crate) pending_local_paste: Option<PendingLocalPaste>,
    pub(crate) shell_history: SessionShellHistory,
    pub(crate) launch: SessionLaunchData,
    pub(crate) route: Arc<SessionRoute>,
}

impl InputEndpoint {
    pub(crate) fn new(
        terminal: Arc<Mutex<Terminal>>,
        snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
        terminal_thread: pty_pipe41::ConsumerWake,
        terminal_worker: std::sync::Weak<TerminalThread>,
        writer: PtyWriter,
        pty: &Pty,
        recorder: RecorderControl,
        launch: SessionLaunchData,
        route: Arc<SessionRoute>,
    ) -> Self {
        Self {
            snapshot_output,
            terminal,
            terminal_thread,
            terminal_worker,
            writer,
            pending_focus_report: None,
            foreground: pty.foreground(),
            job_watch: (!route.retain_on_exit && pty.shell_prompt_token().is_none())
                .then(Default::default),
            recorder,
            recording_start: RecordingStart::Idle,
            command_editor: CommandEditor::new(),
            hooked_shell: pty.hooked_shell(),
            shell_editing: Default::default(),
            pending_local_paste: None,
            shell_history: Default::default(),
            launch,
            route,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct SessionLaunchData {
    pub(crate) environment: Option<LaunchEnvironment>,
    pub(crate) directory: Option<PathBuf>,
    /// The original launcher's mask for follow-up tabs and windows.
    pub(crate) umask: Option<u16>,
}

#[derive(Default)]
pub(crate) struct SessionShellHistory {
    pub(crate) provider: ShellHistoryProvider,
    pub(crate) loaded: Option<(usize, Arc<[HistoryEntry]>)>,
    pub(crate) loading: bool,
    pub(crate) next_load: Option<(usize, Instant)>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ShellHistoryProvider {
    pub(crate) reported: Option<terminal41::ShellHistoryFile>,
    pub(crate) directory: Option<PathBuf>,
}

pub(crate) use renderer41::RecordingPopup as RecordingPopupView;

#[derive(Clone)]
pub(crate) struct ToastView {
    pub(crate) text: String,
}

pub(crate) use renderer41::HistoryConfirmationModal as HistoryConfirmationView;

pub(crate) enum Confirmation {
    Limits(config41::HistoryLimits),
    CloseWindow(Vec<TabId>),
    History(HistoryConfirmation),
}

pub(crate) enum HistoryConfirmation {
    ClearAll,
    ClearDirectory(history41::DirectoryKey),
    DeleteEntries(HistoryDeletionSelection),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PermissionDecision {
    Allow,
    Deny,
}

pub(crate) enum PermissionRequest {
    Clipboard(ClipboardApproval, Option<u32>),
    KittyFile(Box<KittyFileRequest>),
    ItermDownload(terminal41::ItermDownload),
    SaveDownloadCopy {
        path: PathBuf,
        bytes: Vec<u8>,
    },
    OpenLink(String),
    RawPaste {
        requested_at: Instant,
        target: PasteTerminalState,
        text: String,
    },
}

impl PermissionRequest {
    pub(crate) fn coalesces_with(
        &self,
        other: &Self,
    ) -> bool {
        match (self, other) {
            (Self::KittyFile(a), Self::KittyFile(b)) => a.coalesces_with(b),
            (Self::OpenLink(a), Self::OpenLink(b)) => a == b,
            _ => false,
        }
    }
}

pub(crate) struct PermissionModalState {
    pub(crate) tab_id: TabId,
    pub(crate) request: PermissionRequest,
    pub(crate) pressed: Option<(
        renderer41::PermissionChoice,
        renderer41::card::ConsentGeometry,
    )>,
}

pub(crate) enum RecordingPopupState {
    PendingStart {
        tab_id: TabId,
        path: PathBuf,
    },
    PendingClose {
        tabs: Vec<TabId>,
    },
    FinishingWindow {
        tabs: Vec<TabId>,
        recordings: Vec<crate::output_recording::ClosingRecording>,
        // Keep these in the total without prompting about them again.
        confirmed_failures: usize,
    },
}

pub(crate) enum QuitRecordingReview {
    Reviewing,
    Approved {
        recorders: Vec<(TabId, RecorderControl)>,
        confirmed_failures: usize,
    },
    Committed,
}

pub(crate) enum TabRecordingClose {
    Tab(TabId),
    OtherTabs { keep: TabId, tabs: Vec<TabId> },
}

impl TabRecordingClose {
    pub(crate) fn tabs(&self) -> &[TabId] {
        match self {
            Self::Tab(tab) => std::slice::from_ref(tab),
            Self::OtherTabs { tabs, .. } => tabs,
        }
    }
}

#[derive(Default)]
pub(crate) struct InputState {
    pub(crate) keybindings: Keybindings,
    pub(crate) command_editor_config: Arc<CommandEditorConfig>,
    pub(crate) command_editor_views: HashMap<TabId, CommandLineView>,
    pub(crate) tab_count: usize,
    pub(crate) tab_order: Vec<TabId>,
    pub(crate) last_presented_tab: Option<TabId>,
    pub(crate) presented_tab_bar: Option<renderer::tab_presentation::PresentedTabBar>,
    pub(crate) first_paint_started_at: Option<Instant>,
    pub(crate) tab_focus_generation: u64,
    pub(crate) tab_drag: Option<TabDrag>,
    pub(crate) tab_drop_slot: Option<super::TabDropSlot>,
    pub(crate) cell_width: u32,
    pub(crate) cell_height: u32,
    pub(crate) gutter_width: u32,
    pub(crate) hovered_tab_bar_button: Option<renderer41::TabBarHover>,
    pub(crate) image_hover_pointer: Option<(f32, f32)>,
    /// Keep tracking motion while either a visible or pending frame can show a
    /// tooltip.
    pub(crate) image_tooltips_possible: bool,
    pub(crate) tab_context_menu: Option<TabContextMenu>,
    pub(crate) gutter_popup: Option<renderer41::GutterPopup>,
    pub(crate) recording_popup: Option<RecordingPopupView>,
    pub(crate) recording_close_priority: bool,
    pub(crate) permission_modal: Option<PermissionModal>,
    pub(crate) command_palette: Option<super::CommandPaletteView>,
    pub(crate) window_picker: Option<super::WindowPicker>,
    pub(crate) history_confirmation: Option<HistoryConfirmationView>,
    pub(crate) history_deletion: Option<super::HistoryDeletionView>,
    pub(crate) toast: Option<ToastView>,
    pub(crate) preedit: Option<PreeditState>,
    pub(crate) pending_bell: Option<TabId>,
}

#[derive(Clone, Copy)]
pub(super) struct LayoutMetrics {
    pub(super) cell_width: u32,
    pub(super) cell_height: u32,
    pub(super) gutter_width: u32,
    pub(super) tab_count: usize,
}

impl LayoutMetrics {
    pub(super) fn tab_bar_height(self) -> u32 {
        if self.tab_count == 0 {
            0
        } else {
            renderer41::layout::tab_bar_height(self.cell_height)
        }
    }

    pub(super) fn consent_geometry(
        self,
        (width, height): (u32, u32),
    ) -> renderer41::card::ConsentGeometry {
        renderer41::card::ConsentGeometry {
            cell: (self.cell_width as f32, self.cell_height as f32),
            surface: (width as f32, height as f32),
            tab_bar_h: self.tab_bar_height() as f32,
        }
    }

    pub(super) fn palette_geometry(
        self,
        (width, height): (u32, u32),
    ) -> renderer41::card::ConsentGeometry {
        renderer41::card::ConsentGeometry {
            cell: (self.cell_width as f32, self.cell_height as f32),
            surface: (width as f32, height as f32),
            tab_bar_h: renderer41::layout::tab_bar_height(self.cell_height) as f32,
        }
    }
}

impl From<&InputState> for LayoutMetrics {
    fn from(state: &InputState) -> Self {
        Self {
            cell_width: state.cell_width,
            cell_height: state.cell_height,
            gutter_width: state.gutter_width,
            tab_count: state.tab_count,
        }
    }
}

impl InputState {
    pub(crate) fn clear_terminal_presentation(&mut self) {
        self.last_presented_tab = None;
        self.presented_tab_bar = None;
        self.image_tooltips_possible = false;
    }

    pub(crate) fn record_terminal_presentation(
        &mut self,
        tab_id: TabId,
        tab_bar: renderer::tab_presentation::PresentedTabBar,
        image_tooltips_possible: bool,
    ) {
        // A pending terminal frame can paint before launch is acknowledged.
        // Both presenters share the timer across surface failures and handoffs.
        if let Some(started_at) = self.first_paint_started_at.take() {
            tracing::info!("TTFP: {} ms", started_at.elapsed().as_millis());
        }
        self.last_presented_tab = Some(tab_id);
        self.presented_tab_bar = Some(tab_bar);
        self.image_tooltips_possible = image_tooltips_possible;
    }

    pub(crate) fn invalidate_command_editor_completion_views(&mut self) {
        if !self.command_editor_config.enabled {
            self.command_editor_views.clear();
            return;
        }
        for view in self.command_editor_views.values_mut() {
            view.completion = None;
            view.candidates.clear();
            view.candidate_index = 0;
        }
    }

    pub(crate) fn invalidate_consent_presentations(&mut self) {
        if let Some(modal) = self.permission_modal.as_mut() {
            modal.invalidate_presentation();
        }
        if let Some(view) = self.history_deletion.as_mut() {
            view.invalidate_presentation();
        }
        if let Some(modal) = self.history_confirmation.as_mut() {
            modal.invalidate_presentation();
        }
        if let Some(modal) = self.recording_popup.as_mut() {
            modal.invalidate_presentation();
        }
    }

    fn active_modal(&self) -> Option<ModalInput> {
        if self.permission_modal.is_some() {
            Some(ModalInput::Permission)
        } else if self.history_confirmation.is_some() {
            Some(ModalInput::Confirmation)
        } else if self.recording_close_priority && self.recording_popup.is_some() {
            Some(ModalInput::Recording)
        } else if self.window_picker.is_some() {
            Some(ModalInput::WindowPicker)
        } else if self.command_palette.is_some() {
            Some(ModalInput::CommandPalette)
        } else if self.history_deletion.is_some() {
            Some(ModalInput::HistoryDeletion)
        } else if self.recording_popup.is_some() {
            Some(ModalInput::Recording)
        } else {
            None
        }
    }

    pub(crate) fn overlays(&self) -> renderer41::Overlays {
        use renderer41::Dialog;

        let active = self.active_modal();
        let dialog = match active {
            Some(ModalInput::Permission) => self.permission_modal.clone().map(Dialog::Permission),
            Some(ModalInput::Confirmation) => {
                self.history_confirmation.clone().map(Dialog::Confirmation)
            }
            Some(ModalInput::WindowPicker) => self
                .window_picker
                .as_ref()
                .map(|view| Dialog::Palette(view.render_view())),
            Some(ModalInput::CommandPalette) => self
                .command_palette
                .as_ref()
                .map(|view| Dialog::Palette(view.render_view())),
            Some(ModalInput::HistoryDeletion) => self
                .history_deletion
                .as_ref()
                .map(|view| Dialog::HistoryDeletion(view.render_view())),
            Some(ModalInput::Recording) => self.recording_popup.clone().map(Dialog::Recording),
            None => None,
        };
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
        if self.tab_drop_slot.is_some() {
            return None;
        }
        self.hovered_tab_bar_button.filter(|hover| {
            !matches!(hover, renderer41::TabBarHover::Tab(_)) || !self.popups_cover_terminal()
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

    fn popups_cover_terminal(&self) -> bool {
        self.tab_context_menu.is_some()
            || self.gutter_popup.is_some()
            || self.active_modal().is_some()
    }
}

pub(crate) struct WindowHost {
    pub(crate) window: Option<Arc<Window>>,
    pub(crate) window_occluded: bool,
    pub(crate) startup: StartupState,
    pub(crate) input: InputRuntime,
    pub(in crate::window_host) command: CommandRuntime,
    pub(crate) render: RenderRuntime,
    pub(crate) keyboard: KeyboardRuntime,
    pub(crate) mouse: MouseRuntime,
    pub(crate) metrics: WindowMetrics,
    pub(crate) modals: ModalRuntime,
}

pub(crate) struct WindowHostInit {
    pub(crate) window: Option<Arc<Window>>,
    pub(crate) startup: StartupState,
    pub(crate) endpoints: HashMap<TabId, InputEndpoint>,
    pub(crate) active_tab: Option<TabId>,
    pub(crate) transferring_tab: Option<TabId>,
    pub(crate) launch_environment: Option<LaunchEnvironment>,
    pub(crate) launch_umask: Option<u16>,
    pub(crate) history_writer: Rc<RefCell<Option<HistoryWriter>>>,
    pub(crate) render: RenderRuntime,
    pub(crate) metrics: WindowMetrics,
}

impl WindowHost {
    pub(crate) fn new(init: WindowHostInit) -> Self {
        Self {
            window: init.window,
            window_occluded: false,
            startup: init.startup,
            input: InputRuntime {
                job_monitor: Default::default(),
                pending_tab_focus: None,
                new_tab_input: init.transferring_tab.map(|tab| NewTabInput {
                    transferring_tab: Some(tab),
                    ..Default::default()
                }),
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
}

pub(crate) struct StartupState {
    pub(crate) launch_presented: bool,
    pub(crate) software_only: bool,
    pub(crate) presenter: Option<StartupPresenter>,
    pub(crate) present_failures: u8,
    pub(crate) tabs: Vec<Tab>,
    pub(crate) next_redraw: Option<Instant>,
    pub(crate) release_tx: Option<mpsc::SyncSender<Vec<Tab>>>,
    pub(crate) script_output: Option<crate::renderer::script_status::SoftwareScriptOutput>,
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) start_time: Instant,
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) app_started: Instant,
}

pub(crate) struct InputRuntime {
    pub(in crate::window_host) job_monitor: pty_pipe41::JobMonitor,
    pub(crate) endpoints: HashMap<TabId, InputEndpoint>,
    pub(crate) closing_tabs: HashSet<TabId>,
    pub(crate) active_tab: Option<TabId>,
    pub(crate) pending_tab_focus: Option<u64>,
    pub(crate) new_tab_input: Option<NewTabInput>,
    pub(in crate::window_host) window_hidden: bool,
    pub(crate) window_focused: bool,
    pub(in crate::window_host) launch_environment: Option<LaunchEnvironment>,
    pub(in crate::window_host) launch_umask: Option<u16>,
}

impl InputRuntime {
    pub(in crate::window_host) fn active_endpoint(&self) -> Option<&InputEndpoint> {
        self.endpoints.get(&self.active_tab?)
    }

    pub(super) fn can_select_tab(
        &self,
        tab: TabId,
    ) -> bool {
        self.endpoints.contains_key(&tab) && !self.closing_tabs.contains(&tab)
    }
}

#[derive(Default)]
pub(crate) struct NewTabInput {
    pub(crate) events: Vec<NewTabEvent>,
    pub(crate) overflowed: bool,
    pub(crate) transferring_tab: Option<TabId>,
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
    Open(crate::session::SessionLaunch),
    OpenFromActiveTab,
    OpenFromShortcut,
}

impl NewTabEvent {
    pub(crate) fn opens_tab(&self) -> bool {
        matches!(
            self,
            Self::Open(_) | Self::OpenFromActiveTab | Self::OpenFromShortcut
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
    pub(super) merged_history: super::history_actions::MergedHistory,
    pub(in crate::window_host) path_completions: super::command_runtime::PathCompletions,
    pub(in crate::window_host) catalogs: crate::command_catalog::CommandCatalogs,
    pub(in crate::window_host) history_writer: Rc<RefCell<Option<HistoryWriter>>>,
    pub(in crate::window_host) recent_history: HashMap<RecentHistoryKey, RecentHistory>,
}

impl CommandRuntime {
    pub(in crate::window_host) fn new(history_writer: Rc<RefCell<Option<HistoryWriter>>>) -> Self {
        Self {
            merged_history: Default::default(),
            path_completions: Default::default(),
            catalogs: Default::default(),
            history_writer,
            recent_history: Default::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RecentHistoryKey {
    pub(crate) cwd: PathBuf,
    pub(crate) limit: usize,
    pub(crate) physical: bool,
}

#[derive(Default)]
pub(crate) struct RecentHistory {
    pub(crate) entries: Arc<[HistoryEntry]>,
    pub(crate) load: RecentHistoryLoad,
    pub(crate) next_load: Option<Instant>,
}

#[derive(Default, PartialEq, Eq)]
pub(crate) enum RecentHistoryLoad {
    #[default]
    Idle,
    Pending,
    Invalidated,
}

pub(crate) struct RenderRuntime {
    #[cfg(feature = "hardware-accelerated")]
    pub(crate) frame_ready: Option<Arc<AtomicBool>>,
    pub(crate) input_state: Arc<Mutex<InputState>>,
    pub(crate) event_tx: mpsc::Sender<RenderEvent>,
    pub(crate) transfer_tx: mpsc::Sender<TabTransfer>,
    pub(crate) thread_handle: Arc<term41::RenderWake>,
    pub(crate) event_proxy: WindowProxy,
    pub(crate) config_reload: Arc<renderer::PendingConfigReload>,
}

#[derive(Default)]
pub(crate) struct KeyboardRuntime {
    pub(in crate::window_host) rejected_paste_submit: Option<(TabId, Instant)>,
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
        tab: Option<TabId>,
    },
    Find(TabId),
    Editor(TabId),
    Terminal(TabId),
}

impl LocalKeyOwner {
    pub(super) fn tab_id(self) -> Option<TabId> {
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
        tab: TabId,
        owner: LocalKeyOwner,
        // The same editor on a new shell prompt cannot finish an old
        // composition.
        editor_prompt: Option<u64>,
    },
    PendingTab,
    Canceled,
}

pub(crate) struct ModifierPress {
    pub(crate) tab_id: TabId,
    pub(crate) delivery: pty_pipe41::InputDelivery,
    pub(crate) release_bytes: Vec<u8>,
    pub(crate) release: pty_pipe41::WriteReservation,
}

pub(crate) struct ForwardedKey {
    pub(crate) tab_id: TabId,
    pub(crate) delivery: pty_pipe41::InputDelivery,
    pub(crate) encoding: ForwardedKeyEncoding,
    pub(crate) release: Option<(KittyKeyIdentity, pty_pipe41::WriteReservation)>,
}

#[derive(Clone)]
pub(crate) enum ForwardedKeyEncoding {
    Sequence(Vec<u8>),
    Terminal {
        key: Key,
        key_without_modifiers: Key,
        location: KeyLocation,
        native_option: bool,
    },
}

#[derive(Default)]
pub(crate) struct MouseRuntime {
    #[cfg(test)]
    pub(crate) last_cursor: std::cell::Cell<Option<winit::window::CursorIcon>>,
    pub(crate) pos: (f64, f64),
    pub(crate) position_known: bool,
    pub(in crate::window_host) mouse_buttons: MouseButtonState,
    pub(in crate::window_host) reported_presses: HashMap<MouseButton, ReportedMousePress>,
    pub(in crate::window_host) last_motion_position: Option<(u32, u32)>,
    pub(in crate::window_host) last_click_time: Option<Instant>,
    pub(in crate::window_host) last_titlebar_click: Option<(Instant, (f64, f64))>,
    pub(in crate::window_host) last_click_cell: Option<(u32, u32)>,
    pub(crate) palette_pressed_row: Option<super::command_palette::CommandPalettePress>,
    pub(in crate::window_host) live_drag_anchor: Option<terminal41::selection::CapturedSelection>,
    pub(in crate::window_host) click_count: u32,
    pub(in crate::window_host) left_drag_active: bool,
    pub(in crate::window_host) selection_drag_moved: bool,
    pub(in crate::window_host) selection_autoscroll_direction: Option<SelectionAutoscroll>,
    pub(in crate::window_host) selection_autoscroll_next: Option<Instant>,
    pub(in crate::window_host) wheel: super::mouse::WheelScroll,
}

pub(crate) struct ReportedMousePress {
    pub(crate) tab: TabId,
    pub(crate) last_position: MouseReportPosition,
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
    pub(crate) initial_size: Option<(u32, u32)>,
    pub(crate) initial_grid: config41::WindowDimensions,
    pub(crate) new_tab_text: SmolStr,
}

#[derive(Default)]
pub(crate) struct ModalRuntime {
    pub(in crate::window_host) history_lookup_generation: u64,
    pub(in crate::window_host) history_deletion_opening: bool,
    pub(super) history_filter_in_flight: Option<u64>,
    pub(crate) recording_popup: Option<RecordingPopupState>,
    pub(crate) permission_modal: Option<PermissionModalState>,
    pub(crate) pending_download: Option<super::downloads::PendingDownload>,
    pub(crate) confirmation: Option<Confirmation>,
    pub(crate) pending_close_confirmation: Option<Vec<TabId>>,
    pub(crate) recording_close_tabs: Option<TabRecordingClose>,
    pub(super) recording_close_recorders: Vec<(TabId, RecorderControl)>,
    pub(super) recording_close_failures: Vec<String>,
    pub(crate) quit_recording_review: Option<QuitRecordingReview>,
    pub(crate) queued_permission_requests: VecDeque<(TabId, PermissionRequest)>,
    pub(crate) toast_deadline: Option<Instant>,
}

impl ModalRuntime {
    pub(super) fn recording_close_pending(&self) -> bool {
        matches!(
            self.recording_popup,
            Some(
                RecordingPopupState::PendingClose { .. }
                    | RecordingPopupState::FinishingWindow { .. }
            )
        )
    }

    pub(super) fn blocks_recording_start(&self) -> bool {
        if self.quit_recording_review.is_some() {
            return true;
        }
        self.recording_close_pending()
            || matches!(self.confirmation, Some(Confirmation::CloseWindow(_)))
            || self.pending_close_confirmation.is_some()
    }

    pub(crate) fn reset_quit_recording_review(&mut self) {
        if self.quit_recording_review.take().is_some() {
            self.recording_close_failures.clear();
        }
    }

    pub(crate) fn invalidate_history_lookup(&mut self) -> u64 {
        self.history_deletion_opening = false;
        self.history_lookup_generation = self.history_lookup_generation.wrapping_add(1);
        self.history_lookup_generation
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModalInput {
    Permission,
    Confirmation,
    WindowPicker,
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

pub(super) fn input_overlay(host: &WindowHost) -> Option<InputOverlay> {
    let state = host.render.input_state.lock();
    let modal = active_modal(&state, &host.modals);
    if let Some(modal) = modal {
        Some(InputOverlay::Modal(modal))
    } else if state.tab_context_menu.is_some() {
        Some(InputOverlay::TabMenu)
    } else if state.gutter_popup.is_some() {
        Some(InputOverlay::GutterMenu)
    } else {
        None
    }
}

pub(super) fn active_modal(
    state: &InputState,
    modals: &ModalRuntime,
) -> Option<ModalInput> {
    state.active_modal().or(modals
        .history_deletion_opening
        .then_some(ModalInput::HistoryDeletion))
}

pub(crate) fn modal_input_owner(host: &WindowHost) -> Option<ModalInput> {
    match input_overlay(host) {
        Some(InputOverlay::Modal(modal)) => Some(modal),
        _ => None,
    }
}

pub(crate) fn permission_key_decision(
    key: &Key,
    modifiers: ModifiersState,
) -> Option<PermissionDecision> {
    let letter_allowed = !modifiers
        .intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER);
    match key {
        Key::Character(text) if letter_allowed && text.eq_ignore_ascii_case("y") => {
            Some(PermissionDecision::Allow)
        }
        Key::Character(text) if letter_allowed && text.eq_ignore_ascii_case("n") => {
            Some(PermissionDecision::Deny)
        }
        Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Escape) => {
            Some(PermissionDecision::Deny)
        }
        _ => None,
    }
}

#[cfg(test)]
mod permission_key_tests {
    use super::*;

    #[test]
    fn permission_keys_accept_y_in_either_case() {
        assert_eq!(
            permission_key_decision(&Key::Character("y".into()), ModifiersState::empty()),
            Some(PermissionDecision::Allow)
        );
        assert_eq!(
            permission_key_decision(&Key::Character("Y".into()), ModifiersState::SHIFT),
            Some(PermissionDecision::Allow)
        );
    }

    #[test]
    fn permission_keys_ignore_unrelated_letters() {
        assert_eq!(
            permission_key_decision(&Key::Character("x".into()), ModifiersState::empty()),
            None
        );
    }

    #[test]
    fn permission_keys_reject_shortcut_modifiers() {
        for modifier in [
            ModifiersState::CONTROL,
            ModifiersState::ALT,
            ModifiersState::SUPER,
        ] {
            for letter in ["Y", "N"] {
                assert_eq!(
                    permission_key_decision(
                        &Key::Character(letter.into()),
                        modifier | ModifiersState::SHIFT
                    ),
                    None
                );
            }
        }
    }

    #[test]
    fn permission_keys_default_to_no_for_n_enter_and_escape() {
        assert_eq!(
            permission_key_decision(&Key::Character("n".into()), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
        assert_eq!(
            permission_key_decision(&Key::Named(NamedKey::Enter), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
        assert_eq!(
            permission_key_decision(&Key::Named(NamedKey::Escape), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
    }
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

    #[test]
    fn pending_dialogs_take_focus_and_render_in_priority_order() {
        use renderer41::Dialog;

        let (mut host, _) = super::super::headless_host();
        super::super::window_picker::open_window_picker(&mut host, TabId(1), Vec::new());
        let input_state = &host.render.input_state;
        let recording = RecordingPopupView::new(vec!["Save recording?".into()]);
        let confirmation = HistoryConfirmationView::new(
            "Close 2 terminal sessions?".into(),
            "Enter closes this window and its sessions. Escape cancels.".into(),
        );
        {
            let mut state = input_state.lock();
            state.permission_modal = Some(PermissionModal::new("Access clipboard?".into()));
            state.history_confirmation = Some(confirmation.clone());
            state.command_palette = Some(super::super::command_palette::command_palette_view());
            state.history_deletion = Some(super::super::history_deletion_view(Vec::new()));
            state.recording_popup = Some(recording.clone());
        }
        let geometry = renderer41::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (800.0, 600.0),
            tab_bar_h: 16.0,
        };
        let now = Instant::now();
        let overlays = || input_state.lock().overlays();

        assert_eq!(modal_input_owner(&host), Some(ModalInput::Permission));
        let permission = overlays();
        assert!(matches!(permission.dialog, Some(Dialog::Permission(_))));
        permission
            .resolve()
            .acknowledge_presentation(true, geometry, 0.0, now);
        assert!(!confirmation.was_presented_at(geometry));
        assert!(!recording.was_presented_at(geometry, 0.0));
        input_state.lock().permission_modal = None;

        assert_eq!(modal_input_owner(&host), Some(ModalInput::Confirmation));
        let close = overlays();
        assert!(matches!(close.dialog, Some(Dialog::Confirmation(_))));
        close
            .resolve()
            .acknowledge_presentation(true, geometry, 0.0, now);
        assert!(confirmation.was_presented_at(geometry));
        assert!(!recording.was_presented_at(geometry, 0.0));
        input_state.lock().history_confirmation = None;

        assert_eq!(modal_input_owner(&host), Some(ModalInput::WindowPicker));
        assert!(matches!(
            overlays().dialog,
            Some(Dialog::Palette(view)) if !view.show_cursor
        ));
        input_state.lock().window_picker = None;

        assert_eq!(modal_input_owner(&host), Some(ModalInput::CommandPalette));
        assert!(matches!(
            overlays().dialog,
            Some(Dialog::Palette(view)) if view.show_cursor
        ));
        input_state.lock().command_palette = None;

        assert_eq!(modal_input_owner(&host), Some(ModalInput::HistoryDeletion));
        assert!(matches!(
            overlays().dialog,
            Some(Dialog::HistoryDeletion(_))
        ));
        input_state.lock().history_deletion = None;

        assert_eq!(modal_input_owner(&host), Some(ModalInput::Recording));
        assert!(matches!(overlays().dialog, Some(Dialog::Recording(_))));
        input_state.lock().recording_popup = None;

        assert_eq!(modal_input_owner(&host), None);
        assert!(overlays().dialog.is_none());
    }

    #[test]
    fn modal_suppresses_tooltips_but_not_window_button_hover() {
        let mut state = InputState {
            keybindings: Keybindings::default(),
            command_editor_config: Arc::default(),
            command_editor_views: HashMap::new(),
            tab_count: 1,
            tab_order: vec![TabId(0)],
            last_presented_tab: None,
            presented_tab_bar: None,
            first_paint_started_at: None,
            tab_focus_generation: 0,
            tab_drag: None,
            tab_drop_slot: None,
            cell_width: 10,
            cell_height: 20,
            gutter_width: 0,
            hovered_tab_bar_button: Some(renderer41::TabBarHover::Tab(0)),
            image_hover_pointer: Some((12.0, 40.0)),
            image_tooltips_possible: true,
            tab_context_menu: None,
            gutter_popup: None,
            recording_popup: None,
            recording_close_priority: false,
            permission_modal: None,
            command_palette: None,
            window_picker: None,
            history_confirmation: None,
            history_deletion: None,
            toast: None,
            preedit: None,
            pending_bell: None,
        };
        assert_eq!(state.tab_bar_hover(), Some(renderer41::TabBarHover::Tab(0)));
        assert_eq!(state.overlays().image_hover_pointer, Some((12.0, 40.0)));

        state.recording_popup = Some(RecordingPopupView::new(vec![]));
        assert_eq!(state.tab_bar_hover(), None);
        assert_eq!(state.overlays().image_hover_pointer, None);
        state.hovered_tab_bar_button = Some(renderer41::TabBarHover::Close);
        assert_eq!(state.tab_bar_hover(), Some(renderer41::TabBarHover::Close));

        state.recording_popup = None;
        state.hovered_tab_bar_button = Some(renderer41::TabBarHover::Tab(0));
        assert_eq!(state.tab_bar_hover(), Some(renderer41::TabBarHover::Tab(0)));
        state.permission_modal = Some(PermissionModal::new("test".into()));
        assert_eq!(state.tab_bar_hover(), None);

        state.permission_modal = None;
        state.preedit = Some(PreeditState {
            text: "abc".into(),
            cursor: None,
            field: renderer41::PreeditField::Terminal,
        });
        assert_eq!(state.overlays().image_hover_pointer, None);
    }
}

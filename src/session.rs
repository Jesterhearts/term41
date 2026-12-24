//! Terminal session construction.
//!
//! A session is one PTY, one [`Terminal`], one terminal task, and the two
//! halves the application keeps them in: a [`Tab`], owned by the render
//! thread, and an [`InputEndpoint`], owned by the window thread. Both new
//! windows and new tabs use this setup.

use std::borrow::Cow;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use config41::Config;
use font41::FontSystem;
use parking_lot::Mutex;
use pty_pipe41::ExitStatus;
use pty_pipe41::LaunchCommand;
use pty_pipe41::Pty;
use pty_pipe41::PtyGeometry;
use pty_pipe41::PtyLaunchOptions;
use terminal41::Terminal;
use terminal41::TerminalEffects;
use terminal41::TerminalOutputEnd;
use terminal41::TerminalThread;
use terminal41::io::clipboard::ClipboardApproval;
use terminal41::selection::CapturedSelection;
use terminal41::settings;

use crate::app::AppEvent;
use crate::app::WindowEventSender;
use crate::app::WindowProxy;
use crate::output_recording::RecorderControl;
use crate::window_host::InputEndpoint;
use crate::window_host::SessionLaunchData;
use crate::window_host::Tab;
use crate::window_host::TabId;
use crate::window_host::TabMessage;
use crate::window_host::WindowMessage;

pub(crate) type LaunchEnvironment = Arc<[(OsString, OsString)]>;

pub(crate) fn unconfirmed_launch_message(error: impl std::fmt::Display) -> String {
    format!("The requested process may have run. Check its effects before retrying: {error}")
}

#[derive(Debug)]
pub(crate) enum LaunchFailure {
    NotStarted(String),
    PossiblyStarted(String),
}

impl LaunchFailure {
    pub(crate) fn classify(
        message: String,
        possibly_started: bool,
    ) -> Self {
        if possibly_started {
            Self::PossiblyStarted(message)
        } else {
            Self::NotStarted(message)
        }
    }

    pub(crate) fn from_pty_error(error: io::Error) -> Self {
        let child_started = error
            .get_ref()
            .is_some_and(|error| error.is::<pty_pipe41::ChildStartedError>());
        Self::classify(error.to_string(), child_started)
    }

    pub(crate) fn user_message(self) -> String {
        match self {
            Self::NotStarted(message) => message,
            Self::PossiblyStarted(message) => unconfirmed_launch_message(message),
        }
    }
}

impl std::fmt::Display for LaunchFailure {
    fn fmt(
        &self,
        formatter: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match self {
            Self::NotStarted(message) | Self::PossiblyStarted(message) => {
                formatter.write_str(message)
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionSpawn(Mutex<SpawnState>);

#[derive(Default)]
enum SpawnState {
    #[default]
    Waiting,
    Canceled,
    Starting,
    CanceledAfterStart,
}

impl SpawnState {
    fn canceled(&self) -> bool {
        matches!(self, Self::Canceled | Self::CanceledAfterStart)
    }
}

impl SessionSpawn {
    pub(crate) fn check_running(
        &self,
        deadline: Instant,
    ) -> io::Result<()> {
        if Instant::now() >= deadline || self.0.lock().canceled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }

    pub(crate) fn begin(
        &self,
        deadline: Instant,
    ) -> io::Result<()> {
        let mut state = self.0.lock();
        if Instant::now() >= deadline || state.canceled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        *state = SpawnState::Starting;
        Ok(())
    }

    /// Stop setup and report whether it crossed the spawn boundary.
    pub(crate) fn cancel(&self) -> bool {
        let mut state = self.0.lock();
        match *state {
            SpawnState::Starting | SpawnState::CanceledAfterStart => {
                *state = SpawnState::CanceledAfterStart;
                true
            }
            SpawnState::Waiting | SpawnState::Canceled => {
                *state = SpawnState::Canceled;
                false
            }
        }
    }
}

pub(crate) fn usable_launch_directory(path: &Path) -> bool {
    path.is_absolute() && path.is_dir()
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SessionLaunch {
    pub(crate) environment: Option<LaunchEnvironment>,
    pub(crate) umask: Option<u16>,
    pub(crate) directory_source: Option<LaunchDirectorySource>,
}

pub(crate) struct PreparedSessionLaunch {
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) environment: Option<LaunchEnvironment>,
    pub(crate) umask: Option<u16>,
}

#[derive(Debug, Clone)]
pub(crate) struct LaunchDirectorySource {
    pub(crate) foreground: pty_pipe41::PtyForeground,
    pub(crate) reported: Option<PathBuf>,
    pub(crate) initial: Option<PathBuf>,
    pub(crate) home: Option<PathBuf>,
    pub(crate) argument: Option<String>,
}

impl LaunchDirectorySource {
    fn current_directory(&self) -> Option<PathBuf> {
        let foreground = self.foreground.working_directory();
        [
            foreground.as_deref(),
            self.reported.as_deref(),
            self.initial.as_deref(),
            self.home.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find(|dir| usable_launch_directory(dir))
        .map(std::path::Path::to_owned)
    }

    fn prepare(self) -> std::io::Result<Option<PathBuf>> {
        let Some(argument) = &self.argument else {
            return Ok(self.current_directory());
        };
        let mut path = resolve_command_palette_working_directory(self.home.as_deref(), argument)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "No working directory for this argument",
                )
            })?;
        if path.is_relative()
            && let Some(base) = self.current_directory()
        {
            path = base.join(path);
        }
        if path.is_relative() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("No session directory for relative path: {}", path.display()),
            ));
        }
        if !path.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("No such directory: {}", path.display()),
            ));
        }
        Ok(Some(path))
    }
}

impl SessionLaunch {
    pub(crate) fn prepare(self) -> std::io::Result<PreparedSessionLaunch> {
        Ok(PreparedSessionLaunch {
            cwd: self
                .directory_source
                .map(LaunchDirectorySource::prepare)
                .transpose()?
                .flatten(),
            environment: self.environment,
            umask: self.umask,
        })
    }
}

pub(crate) fn next_tab_id() -> TabId {
    static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(0);
    TabId(NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed))
}

/// Everything that differs between one session and the next.
pub(crate) struct SessionRequest {
    pub(crate) id: TabId,
    /// Terminal grid width in cells.
    pub(crate) cols: u32,
    /// Terminal grid height in cells, including the status row when visible.
    /// The PTY is sized to the main area only.
    pub(crate) rows: u32,
    /// Working directory for the child process. `None` inherits ours.
    pub(crate) cwd: Option<PathBuf>,
    /// Program to run in place of the user's shell, from the command line.
    pub(crate) command: Option<LaunchCommand>,
    /// Launcher's environment for a window opened by another term41 process.
    pub(crate) environment: Option<LaunchEnvironment>,
    pub(crate) umask: Option<u16>,
    pub(crate) window_sync_epoch: Option<u64>,
}

/// The terminal and child watcher outlive changes in render ownership.
pub(crate) struct SessionRoute {
    pub(crate) view: Mutex<SessionView>,
    pub(crate) background_header: Mutex<Option<TabHeader>>,
    presentation: Mutex<PresentationState>,
    pub(crate) exited: AtomicBool,
    pub(crate) output_end: OnceLock<TerminalOutputEnd>,
    pub(crate) retain_on_exit: bool,
    pub(crate) exit_status: Mutex<Option<String>>,
    pub(crate) reported_exit: AtomicBool,
    pub(crate) pending_permissions: Mutex<PendingPermissions>,
}

#[derive(Default)]
struct PresentationState {
    // The last complete scene survives surface replacement and tab moves.
    scene: Option<PresentedTerminalScene>,
    selection: Option<Arc<CapturedSelection>>,
}

#[derive(Clone)]
pub(crate) struct PresentedTerminalScene {
    pub(crate) snapshot: Arc<terminal41::TermSnapshot>,
    pub(crate) images: Arc<[terminal41::VisibleImage]>,
    pub(crate) blink_sampled_at: std::time::Instant,
}

impl PresentedTerminalScene {
    pub(crate) fn is_synchronized(&self) -> bool {
        self.snapshot.synchronized_scene.is_some()
    }
}

impl SessionRoute {
    pub(crate) fn new(
        renderer: Arc<term41::RenderWake>,
        retain_on_exit: bool,
    ) -> Self {
        Self {
            view: Mutex::new(SessionView {
                renderer,
                startup_redraw: None,
            }),
            background_header: Mutex::default(),
            presentation: Mutex::default(),
            exited: AtomicBool::default(),
            output_end: OnceLock::new(),
            retain_on_exit,
            exit_status: Mutex::default(),
            reported_exit: AtomicBool::default(),
            pending_permissions: Mutex::default(),
        }
    }

    pub(crate) fn presented_scene(&self) -> Option<PresentedTerminalScene> {
        self.presentation.lock().scene.clone()
    }

    pub(crate) fn set_startup_redraw(
        &self,
        proxy: Option<WindowProxy>,
    ) {
        self.view.lock().startup_redraw = proxy;
    }

    pub(crate) fn captured_selection(&self) -> Option<Arc<CapturedSelection>> {
        self.presentation.lock().selection.clone()
    }

    pub(crate) fn take_captured_selection(&self) -> Option<Arc<CapturedSelection>> {
        self.presentation.lock().selection.take()
    }

    pub(crate) fn presentation_snapshot(
        &self
    ) -> (
        Option<PresentedTerminalScene>,
        Option<Arc<CapturedSelection>>,
    ) {
        self.with_presentation(|scene, selection| (scene.cloned(), selection.clone()))
    }

    pub(crate) fn with_presentation<T>(
        &self,
        update: impl FnOnce(Option<&PresentedTerminalScene>, &mut Option<Arc<CapturedSelection>>) -> T,
    ) -> T {
        let mut presentation = self.presentation.lock();
        let PresentationState { scene, selection } = &mut *presentation;
        update(scene.as_ref(), selection)
    }

    #[cfg(test)]
    pub(crate) fn take_presented_scene(&self) -> Option<PresentedTerminalScene> {
        self.presentation.lock().scene.take()
    }

    pub(crate) fn finish_output(
        &self,
        recorder: &RecorderControl,
        end: TerminalOutputEnd,
    ) {
        // Close the recording queue before the renderer can handle child exit.
        recorder.finish_session(end);
        let _ = self.output_end.set(end);
        self.view.lock().renderer.notify();
    }

    pub(crate) fn set_snapshot_foreground(
        &self,
        foreground: bool,
        snapshots: &Mutex<terminal41::TermSnapshotOutput>,
    ) {
        let mut header = self.background_header.lock();
        if foreground {
            *header = None;
        } else if header.is_none() {
            // The renderer will read at least this publication on the frame
            // that switches tabs. Later changes must wake it again.
            *header = Some(TabHeader::from_snapshot(snapshots.lock().read()));
        }
    }

    pub(crate) fn notify_published_snapshot(
        &self,
        snapshots: &Mutex<terminal41::TermSnapshotOutput>,
    ) {
        let mut header = self.background_header.lock();
        let view = self.view.lock();
        if view.startup_redraw.is_none()
            && let Some(previous) = header.as_mut()
        {
            let mut output = snapshots.lock();
            let snapshot = output.read();
            if previous.title == snapshot.current_title && previous.activity == snapshot.activity {
                return;
            }
            *previous = TabHeader::from_snapshot(snapshot);
        }
        notify_snapshot_ready(&view);
    }

    pub(crate) fn commit_presentation(
        &self,
        scene: PresentedTerminalScene,
    ) {
        let mut presentation = self.presentation.lock();
        if presentation
            .selection
            .as_ref()
            .is_some_and(|selected| !selected.matches_scene(&scene.snapshot))
        {
            presentation.selection.take();
        }
        presentation.scene = Some(scene);
    }
}

#[cfg(test)]
pub(crate) fn captured_selection_for_scene(
    route: &SessionRoute,
    scene: &PresentedTerminalScene,
) -> Option<Arc<terminal41::selection::CapturedSelection>> {
    route
        .captured_selection()
        .filter(|selection| selection.matches_scene(&scene.snapshot))
}

pub(crate) fn scene_for_synchronized_update(
    incoming: &terminal41::TermSnapshot,
    presented: Option<PresentedTerminalScene>,
) -> (Option<PresentedTerminalScene>, bool) {
    let Some(committed) = &incoming.synchronized_scene else {
        return (presented, false);
    };
    if presented.as_ref().is_some_and(|scene| {
        scene
            .snapshot
            .synchronized_scene
            .as_ref()
            .is_some_and(|source| Arc::ptr_eq(source, committed))
    }) {
        return (presented, false);
    }
    let mut snapshot = committed.snapshot.as_ref().clone();
    // Image-only changes do not have to advance a row generation. Track
    // the scene that was presented so a new capture still gets painted.
    snapshot.synchronized_scene = Some(committed.clone());
    renderer41::frame_state::apply_sticky_prompt(
        &mut snapshot,
        committed.snapshot.visuals.sticky_prompt.clone(),
    );
    (
        Some(PresentedTerminalScene {
            snapshot: Arc::new(snapshot),
            images: committed.images.clone(),
            blink_sampled_at: committed.sampled_at,
        }),
        true,
    )
}

pub(crate) fn snapshot_for_tab_preview<'a>(
    incoming: &'a terminal41::TermSnapshot,
    route: &SessionRoute,
) -> Cow<'a, terminal41::TermSnapshot> {
    if !incoming.synchronized_update_active {
        return Cow::Borrowed(incoming);
    }
    let (scene, _) = scene_for_synchronized_update(incoming, route.presented_scene());
    let snapshot = match scene {
        Some(scene) => {
            renderer41::frame_state::suspended_terminal_snapshot(&scene.snapshot, incoming)
        }
        None => renderer41::frame_state::initial_synchronized_snapshot(incoming),
    };
    Cow::Owned(snapshot)
}

#[cfg(all(test, unix))]
#[test]
fn tab_preview_uses_the_latest_synchronized_capture_before_presentation() {
    let (tab, _, _reader) = crate::renderer::test_support::test_tab_pty(TabId(1), "exec cat");
    let mut terminal = terminal41::test_support::TestTerm::new_80x24();
    let snapshot = |terminal: &mut terminal41::Terminal| {
        let (_, mut output) = terminal41::terminal_snapshot_buffer(terminal);
        output.read().clone()
    };

    terminal.process(b"old\x1b[?2026h");
    let first = snapshot(&mut terminal.inner);
    let (presented, _) = scene_for_synchronized_update(&first, None);
    tab.route.commit_presentation(presented.unwrap());

    terminal.process(b"\x1b[?2026l\rnew\x1b[?2026h\rhidden");
    let incoming = snapshot(&mut terminal.inner);
    let preview = snapshot_for_tab_preview(&incoming, &tab.route);
    assert_eq!(preview.rows[0].cells.concat().trim_end(), "new");
    let presented = tab.route.presented_scene();
    let presented = presented.as_ref().unwrap();
    assert_eq!(presented.snapshot.rows[0].cells.concat().trim_end(), "old");
}

#[test]
fn a_different_synchronized_capture_is_presented_even_if_rows_are_unchanged() {
    let mut terminal = terminal41::test_support::TestTerm::new_80x24();
    terminal.process(b"\x1b[?2026h");
    let (_, first) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
    let (presented, changed) = scene_for_synchronized_update(first.output_buffer(), None);
    assert!(changed);
    let (presented, changed) = scene_for_synchronized_update(first.output_buffer(), presented);
    assert!(!changed);

    terminal.process(b"\x1b[?2026l\x1b[?2026h");
    let (_, next) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
    let next = next.output_buffer();
    let mut presented = presented.unwrap();
    // Toggling mode 2026 also invalidates the row cache. Equalize the
    // generations to check that capture identity alone triggers the repaint.
    Arc::make_mut(&mut presented.snapshot).generation = next
        .synchronized_scene
        .as_ref()
        .unwrap()
        .snapshot
        .generation;
    let (_, changed) = scene_for_synchronized_update(next, Some(presented));
    assert!(changed);
}

#[derive(Default)]
pub(crate) struct PendingPermissions {
    pub(crate) clipboard: Vec<(ClipboardApproval, Option<u32>)>,
    pub(crate) files: TerminalEffects,
}

impl PendingPermissions {
    /// Returns whether the session dropped a clipboard approval because its
    /// queue was full.
    fn extend(
        &mut self,
        mut requests: TerminalEffects,
        group: Option<u32>,
    ) -> bool {
        let mut dropped_clipboard_request = false;
        for request in std::mem::take(&mut requests.clipboard_requests) {
            if self.clipboard.len() < terminal41::MAX_PERMISSION_REQUESTS {
                self.clipboard.push((request, group));
            } else {
                dropped_clipboard_request = true;
            }
        }
        self.files.extend(requests);
        dropped_clipboard_request
    }
}

/// Return whether the window thread needs a notification for the queued
/// requests.
fn queue_permission_requests(
    pending: &Mutex<PendingPermissions>,
    terminal: &Mutex<Terminal>,
    effects: &mut TerminalEffects,
    process_group: Option<u32>,
) -> bool {
    let requests = TerminalEffects {
        clipboard_requests: std::mem::take(&mut effects.clipboard_requests),
        kitty_file_requests: std::mem::take(&mut effects.kitty_file_requests),
        iterm_downloads: std::mem::take(&mut effects.iterm_downloads),
        dropped_iterm_downloads: std::mem::take(&mut effects.dropped_iterm_downloads),
        ..TerminalEffects::default()
    };
    if requests.is_empty() {
        return false;
    }
    let mut pending = pending.lock();
    let notify = pending.clipboard.is_empty() && pending.files.is_empty();
    effects.bell |= pending.extend(requests, process_group);
    let denied_file_replies = std::mem::take(&mut pending.files.host_bytes);
    drop(pending);
    if !denied_file_replies.is_empty() {
        terminal
            .lock()
            .append_pty_replies(effects, denied_file_replies);
    }
    notify
}

#[derive(Default)]
pub(crate) struct WindowEffects {
    pub(crate) input_context_changed: bool,
    pub(crate) resize_request: Option<(u32, u32)>,
    pub(crate) bell: bool,
    pub(crate) notification: Option<String>,
    pub(crate) kitty_notifications: terminal41::NotificationBatch,
    pub(crate) pointer_changed: bool,
    pub(crate) command_finished: Option<i32>,
    pub(crate) reply_error: Option<io::Error>,
}

#[derive(Default, Clone)]
pub(crate) struct PendingEffects(Arc<Mutex<Option<WindowEffects>>>);

impl PendingEffects {
    /// Only the transition from empty to pending needs a window event.
    /// Taking the batch under the same lock rearms the next notification.
    pub(crate) fn publish(
        &self,
        writer: &pty_pipe41::PtyReplyWriter,
        mut effects: TerminalEffects,
    ) -> Option<TabMessage> {
        // Stop at the first rejection so later replies cannot overtake it.
        let replies = std::mem::take(&mut effects.clipboard_replies);
        let result = writer
            .write(std::mem::take(&mut effects.host_bytes), None)
            .and_then(|()| {
                replies
                    .into_iter()
                    .try_for_each(|reply| reply.enqueue_reply(writer))
            });
        if effects.is_empty() && result.is_ok() {
            return None;
        }
        debug_assert!(
            effects.clipboard_requests.is_empty()
                && effects.kitty_file_requests.is_empty()
                && effects.iterm_downloads.is_empty()
                && effects.dropped_iterm_downloads == 0
                && !effects.text_area_changed
        );
        let mut slot = self.0.lock();
        let notify = slot.is_none();
        let pending = slot.get_or_insert_default();
        pending.input_context_changed |= effects.input_context_changed;
        pending.bell |= effects.bell;
        pending.pointer_changed |= effects.pointer_changed;
        pending
            .kitty_notifications
            .extend(effects.kitty_notifications);
        if effects.notification.is_some() {
            pending.notification = effects.notification;
        }
        pending.resize_request = effects.resize_request.or(pending.resize_request);
        pending.command_finished = effects.command_finished.or(pending.command_finished);
        if let Err(error) = result {
            pending.reply_error = Some(error);
        }
        notify.then(|| TabMessage::TerminalEffects(self.clone()))
    }

    pub(crate) fn take(&self) -> WindowEffects {
        self.0
            .lock()
            .take()
            .expect("one notification per pending batch")
    }
}

pub(crate) struct SessionView {
    pub(crate) renderer: Arc<term41::RenderWake>,
    pub(crate) startup_redraw: Option<WindowProxy>,
}

pub(crate) struct TabHeader {
    title: Option<String>,
    activity: Option<terminal41::TabActivity>,
}

impl TabHeader {
    fn from_snapshot(snapshot: &terminal41::TermSnapshot) -> Self {
        Self {
            title: snapshot.current_title.clone(),
            activity: snapshot.activity.clone(),
        }
    }
}

pub(crate) fn notify_snapshot_ready(view: &SessionView) {
    if let Some(proxy) = &view.startup_redraw {
        proxy.send_event(WindowMessage::RequestStartupRedraw);
    }
    view.renderer.notify_snapshot();
}

/// A live session, split by the thread that owns each half.
pub(crate) struct Session {
    pub(crate) tab: Tab,
    pub(crate) endpoint: InputEndpoint,
    /// Start processing once the window thread can route replies and the
    /// terminal has its initial view visibility.
    pub(crate) start_terminal: PendingTerminalWorker,
}

pub(crate) struct PendingTerminalWorker(PendingWorker);

enum PendingWorker {
    Terminal(Box<TerminalWorker>),
    #[cfg(test)]
    Test(TestTerminalStart),
}

struct TerminalWorker {
    worker: std::sync::Weak<TerminalThread>,
    task: terminal41::TerminalTaskSpec,
    input: pty_pipe41::InputShutdown,
    recorder: RecorderControl,
    completion: Option<LaunchCommandCompletion>,
}

#[cfg(test)]
pub(crate) enum TestTerminalStart {
    Ready,
    Unavailable,
    Notify(std::sync::mpsc::Sender<()>),
    OpenSearch(Arc<Mutex<Terminal>>),
}

impl PendingTerminalWorker {
    #[cfg(test)]
    pub(crate) fn for_test(start: TestTerminalStart) -> Self {
        Self(PendingWorker::Test(start))
    }

    pub(crate) fn start(self) -> io::Result<()> {
        match self.0 {
            PendingWorker::Terminal(pending) => {
                let TerminalWorker {
                    worker,
                    task,
                    input,
                    recorder,
                    completion,
                } = *pending;
                let Some(worker) = worker.upgrade() else {
                    input.stop();
                    recorder.finish_session(TerminalOutputEnd::Closed);
                    return Err(io::Error::other("terminal session was closed"));
                };
                if let Err(error) = worker.spawn(task) {
                    input.stop();
                    recorder.finish_session(TerminalOutputEnd::WorkerFailed);
                    return Err(error);
                }
                if let Some(completion) = completion {
                    completion.endpoint_ready();
                }
                Ok(())
            }
            #[cfg(test)]
            PendingWorker::Test(start) => {
                match start {
                    TestTerminalStart::Ready => {}
                    TestTerminalStart::Unavailable => {
                        return Err(io::Error::other("worker unavailable"));
                    }
                    TestTerminalStart::Notify(sender) => sender.send(()).unwrap(),
                    TestTerminalStart::OpenSearch(terminal) => {
                        terminal
                            .lock()
                            .update_search(terminal41::view::SearchAction::Open);
                    }
                }
                Ok(())
            }
        }
    }
}

enum CompletionState {
    WaitingForEndpoint,
    Pending(Option<u32>),
    EndpointReady,
}

#[derive(Clone)]
struct LaunchCommandCompletion {
    id: TabId,
    events: WindowEventSender,
    state: Arc<Mutex<CompletionState>>,
}

impl LaunchCommandCompletion {
    fn child_exited(
        &self,
        code: Option<u32>,
    ) {
        let mut state = self.state.lock();
        if matches!(*state, CompletionState::EndpointReady) {
            drop(state);
            self.send(code);
        } else {
            *state = CompletionState::Pending(code);
        }
    }

    fn endpoint_ready(&self) {
        let previous = std::mem::replace(&mut *self.state.lock(), CompletionState::EndpointReady);
        if let CompletionState::Pending(code) = previous {
            self.send(code);
        }
    }

    fn send(
        &self,
        code: Option<u32>,
    ) {
        self.events.send(AppEvent::Tab(
            self.id,
            TabMessage::LaunchCommandFinished(code),
        ));
    }
}

fn notify_launch_command_exit(
    completion: Option<&LaunchCommandCompletion>,
    status: Option<&ExitStatus>,
) {
    if let Some(completion) = completion {
        let code = status
            .filter(|status| status.signal().is_none())
            .map(ExitStatus::exit_code);
        completion.child_exited(code);
    }
}

pub(crate) fn pty_geometry(terminal: &Terminal) -> PtyGeometry {
    let viewport = terminal.viewport();
    PtyGeometry {
        cols: viewport.cols,
        rows: viewport.rows,
        cell_width: terminal.cell_width(),
        cell_height: terminal.cell_height(),
    }
}

fn launch_command_line(command: &LaunchCommand) -> String {
    use std::fmt::Write;

    let mut line = String::new();
    let args = match command {
        LaunchCommand::Argv(args) => args.as_slice(),
        #[cfg(windows)]
        LaunchCommand::Cmd(text) => {
            line.push_str("--cmd");
            std::slice::from_ref(text)
        }
    };
    for arg in args {
        if !line.is_empty() {
            line.push(' ');
        }
        if let Some(word) = arg.to_str()
            && !word.is_empty()
            && word
                .chars()
                .all(|c| c.is_alphanumeric() || "_-./:=+@,".contains(c))
        {
            line.push_str(word);
        } else {
            // Quote argument boundaries and escape terminal controls and
            // invalid bytes.
            write!(line, "{arg:?}").unwrap();
        }
    }
    line
}

fn display_launch_command(
    terminal: &mut Terminal,
    mut line: String,
) {
    if line.is_empty() {
        return;
    }
    line.push_str("\r\n");
    let _ = terminal41::TerminalProcessor::new().process_bytes(terminal, line.as_bytes());
}

/// Spawn the PTY and its child, and prepare the terminal and its worker.
#[cfg(all(test, unix))]
pub(crate) fn spawn_session(
    request: SessionRequest,
    config: &Config,
    fonts: &FontSystem,
    render_thread_handle: Arc<term41::RenderWake>,
    events: WindowEventSender,
) -> io::Result<Session> {
    spawn_session_inner(request, config, fonts, render_thread_handle, events, None)
}

pub(crate) fn spawn_session_before(
    request: SessionRequest,
    config: &Config,
    fonts: &FontSystem,
    render_thread_handle: Arc<term41::RenderWake>,
    events: WindowEventSender,
    spawn: &SessionSpawn,
    deadline: Instant,
) -> io::Result<Session> {
    spawn_session_inner(
        request,
        config,
        fonts,
        render_thread_handle,
        events,
        Some((spawn, deadline)),
    )
}

fn spawn_session_inner(
    request: SessionRequest,
    config: &Config,
    fonts: &FontSystem,
    render_thread_handle: Arc<term41::RenderWake>,
    events: WindowEventSender,
    spawn: Option<(&SessionSpawn, Instant)>,
) -> io::Result<Session> {
    let SessionRequest {
        id,
        cols,
        rows,
        cwd,
        command,
        environment,
        umask,
        window_sync_epoch,
    } = request;
    let cell_width = fonts.cell_width();
    let cell_height = fonts.cell_height();
    let mut terminal = Terminal::new(
        cols,
        rows,
        config.scrollback_lines,
        config.status_line,
        config.feature_permissions.clone(),
        config.limits,
        cell_height,
        cell_width,
        config.palette.clone(),
    );
    terminal.protocol.notification_support = match notify41::capabilities() {
        notify41::Capabilities::Text => terminal41::NotificationSupport::Text,
        notify41::Capabilities::ImagesAndClose => terminal41::NotificationSupport::ImagesAndClose,
        notify41::Capabilities::Interactive => terminal41::NotificationSupport::Interactive,
    };
    // A shell can produce output before the parser starts waiting.
    let terminal_thread = Arc::new(TerminalThread::new());
    let terminal_thread_handle = terminal_thread.wake.clone();
    let route = Arc::new(SessionRoute::new(render_thread_handle, command.is_some()));

    let launch_directory = cwd.clone().or_else(|| {
        if environment.is_none() {
            std::env::current_dir().ok()
        } else {
            None
        }
    });
    let child_route = route.clone();
    // The child can exit before the window thread installs its endpoint.
    // Keep its completion with the session until start_terminal makes it
    // routable.
    let completion = route.retain_on_exit.then(|| LaunchCommandCompletion {
        id,
        events: events.clone(),
        state: Arc::new(Mutex::new(CompletionState::WaitingForEndpoint)),
    });
    let child_completion = completion.clone();
    let launch_line = command.as_ref().map(launch_command_line);
    let (pty, writer, pty_reader) = tracing::debug_span!("spawn_pty").in_scope(|| {
        let term_features = terminal41::iterm_features::term_features(&config.feature_permissions);
        if let Some((spawn, deadline)) = spawn {
            spawn.begin(deadline)?;
        }
        Pty::spawn_with_options(
            id,
            pty_geometry(&terminal),
            PtyLaunchOptions {
                term_features: Some(term_features),
                command,
                environment: environment.as_deref(),
                shell_hooks: config.shell_integration.hooks || config.command_editor.enabled,
                cwd,
                umask,
            },
            terminal_thread_handle.clone(),
            move |_, status| {
                notify_launch_command_exit(child_completion.as_ref(), status.as_ref());
                *child_route.exit_status.lock() = status.map(|status| status.to_string());
                child_route.exited.store(true, Ordering::Release);
                child_route.view.lock().renderer.notify();
            },
        )
    })?;
    let write_events = events.clone();
    writer.notify_write_failure(move |error| {
        write_events.send(AppEvent::Tab(id, TabMessage::PtyWriteFailed(error)));
    });

    terminal.apply_settings(settings::RuntimeSettings::from(config));
    terminal.set_shell_prompt_token(pty.shell_prompt_token());
    terminal.set_grapheme_fonts(fonts);

    // Seed the first snapshot before the worker can consume any child output.
    if let Some(line) = launch_line {
        display_launch_command(&mut terminal, line);
    }
    let (snapshot_publisher, snapshot_output) = terminal41::terminal_snapshot_buffer(&mut terminal);
    let snapshot_output = Arc::new(Mutex::new(snapshot_output));
    let terminal = Arc::new(Mutex::new(terminal));
    let recorder = RecorderControl::new();

    let endpoint = InputEndpoint::new(
        terminal.clone(),
        snapshot_output.clone(),
        terminal_thread_handle.into(),
        Arc::downgrade(&terminal_thread),
        writer,
        &pty,
        recorder.clone(),
        SessionLaunchData {
            environment,
            directory: launch_directory,
            umask,
        },
        route.clone(),
    );
    let start_terminal = prepare_terminal_worker(
        id,
        events,
        &endpoint,
        &pty,
        pty_reader,
        snapshot_publisher,
        completion,
    );
    let tab = Tab::new(
        id,
        terminal,
        snapshot_output,
        terminal_thread,
        pty,
        window_sync_epoch,
        route,
    );
    Ok(Session {
        start_terminal,
        endpoint,
        tab,
    })
}

fn prepare_terminal_worker(
    id: TabId,
    events: WindowEventSender,
    endpoint: &InputEndpoint,
    pty: &Pty,
    pty_reader: pty_pipe41::PtyReader,
    snapshot_publisher: terminal41::TermSnapshotPublisher,
    completion: Option<LaunchCommandCompletion>,
) -> PendingTerminalWorker {
    let snapshots = endpoint.snapshot_output.clone();
    let snapshot_route = endpoint.route.clone();
    let output = endpoint.recorder.clone();
    #[cfg(target_os = "linux")]
    let output_events = events.clone();
    let resize = pty.resize_handle();
    let effects = PtyEffects {
        id,
        events,
        route: endpoint.route.clone(),
        terminal: endpoint.terminal.clone(),
        foreground: endpoint.foreground.clone(),
        replies: endpoint.writer.reply_writer(),
        pending: PendingEffects::default(),
    };
    let shutdown_input = endpoint.writer.input_shutdown_handle();
    let drained_input = shutdown_input.clone();
    let drain_route = endpoint.route.clone();
    let drain_recorder = endpoint.recorder.clone();
    let task = terminal41::TerminalTaskSpec {
        name: format!("terminal-{}", id.0),
        terminal: endpoint.terminal.clone(),
        pty_reader,
        snapshot_publisher,
        snapshot_ready: Box::new(move || snapshot_route.notify_published_snapshot(&snapshots)),
        tee_read: Box::new(move |bytes| {
            handle_pty_output(
                id,
                bytes,
                &output,
                #[cfg(target_os = "linux")]
                &output_events,
            )
        }),
        deliver_effects: Box::new(move |batch| handle_terminal_effects(&effects, &resize, batch)),
        output_drained: Box::new(move |end| {
            handle_terminal_shutdown(id, &drained_input, &drain_route, &drain_recorder, end);
        }),
    };
    PendingTerminalWorker(PendingWorker::Terminal(Box::new(TerminalWorker {
        worker: endpoint.terminal_worker.clone(),
        task,
        input: shutdown_input,
        recorder: endpoint.recorder.clone(),
        completion,
    })))
}

fn handle_pty_output(
    id: TabId,
    bytes: &[u8],
    recorder: &RecorderControl,
    #[cfg(target_os = "linux")] events: &WindowEventSender,
) {
    #[cfg(target_os = "linux")]
    if bytes.len() >= 1024 {
        // Only larger writes need the X11 event loop to poll during drawing.
        events.note_output();
    }
    crate::perf_ctrl_c::observe_pty_output(id, bytes);
    recorder.write_chunk(bytes);
}

struct PtyEffects {
    id: TabId,
    events: WindowEventSender,
    route: Arc<SessionRoute>,
    terminal: Arc<Mutex<Terminal>>,
    foreground: pty_pipe41::PtyForeground,
    replies: pty_pipe41::PtyReplyWriter,
    pending: PendingEffects,
}

fn handle_terminal_effects(
    state: &PtyEffects,
    resize: &pty_pipe41::PtyResize,
    mut effects: TerminalEffects,
) {
    if std::mem::take(&mut effects.text_area_changed) {
        // Read under the same lock as window-driven resizes so an older VT
        // update cannot overwrite newer PTY dimensions.
        let mut terminal = state.terminal.lock();
        match resize.resize_to(pty_geometry(&terminal)) {
            Ok(()) => terminal.queue_resize_report(),
            Err(error) => warn!("could not resize PTY for tab {}: {error}", state.id.0),
        }
    }
    let process_group = (!effects.clipboard_requests.is_empty())
        .then(|| state.foreground.process_group())
        .flatten();
    let notify_permissions = queue_permission_requests(
        &state.route.pending_permissions,
        &state.terminal,
        &mut effects,
        process_group,
    );
    if let Some(message) = state.pending.publish(&state.replies, effects) {
        state.events.send(AppEvent::Tab(state.id, message));
    }
    if notify_permissions {
        state
            .events
            .send(AppEvent::Tab(state.id, TabMessage::PermissionRequestsReady));
    }
}

fn handle_terminal_shutdown(
    id: TabId,
    input: &pty_pipe41::InputShutdown,
    route: &SessionRoute,
    recorder: &RecorderControl,
    end: TerminalOutputEnd,
) {
    input.stop();
    crate::perf_ctrl_c::forget_tab(id);
    route.finish_output(recorder, end);
}

fn resolve_command_palette_working_directory(
    home: Option<&std::path::Path>,
    argument: &str,
) -> Option<PathBuf> {
    if argument.is_empty() {
        return None;
    }
    let path = if argument == "~" {
        home?.to_owned()
    } else if let Some(rest) = argument
        .strip_prefix('~')
        .filter(|rest| rest.starts_with(std::path::is_separator))
    {
        let rest = std::path::Path::new(rest.trim_start_matches(std::path::is_separator));
        if matches!(
            rest.components().next(),
            Some(std::path::Component::Prefix(_))
        ) {
            return None;
        }
        home?.join(rest)
    } else {
        PathBuf::from(argument)
    };
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_command_precedes_the_first_prompt() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        let command = LaunchCommand::Argv(vec!["sh".into(), "-c".into(), "sleep 3".into()]);
        display_launch_command(&mut term.inner, launch_command_line(&command));
        assert_eq!(term.row_text(0).trim_end(), r#"sh -c "sleep 3""#);
        assert_eq!(term.cursor(), (1, 0));
        term.process(b"$ ");
        assert_eq!(term.row_text(1).trim_end(), "$");
    }

    #[test]
    fn launch_arguments_cannot_send_terminal_controls() {
        let command = LaunchCommand::Argv(vec!["echo".into(), "".into(), "\x1b[2J\r\n".into()]);
        let line = launch_command_line(&command);
        assert!(line.starts_with("echo \"\" \""));
        assert!(line.contains("[2J"));
        assert!(!line.chars().any(char::is_control));
    }

    #[test]
    fn explicit_command_completion_reports_an_unknown_exit_status() {
        use std::sync::mpsc;

        for endpoint_ready in [false, true] {
            let (send, events) = mpsc::channel();
            let id = TabId(1);
            let completion = LaunchCommandCompletion {
                id,
                events: WindowEventSender::Headless(send),
                state: Arc::new(Mutex::new(CompletionState::WaitingForEndpoint)),
            };
            if endpoint_ready {
                completion.endpoint_ready();
            }
            notify_launch_command_exit(Some(&completion), None);
            if !endpoint_ready {
                assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
                completion.endpoint_ready();
            }
            assert!(matches!(
                events.try_recv(),
                Ok(AppEvent::Tab(tab, TabMessage::LaunchCommandFinished(None))) if tab == id
            ));
            assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
    }

    #[test]
    fn identical_clipboard_reads_stay_separate_in_the_bounded_session_queue() {
        use config41::PermissionPolicy;
        use terminal41::test_support::TestTerm;

        let mut pending = PendingPermissions::default();
        for (index, group) in [3, 3, 9, 9, 3].into_iter().enumerate() {
            let mut term = TestTerm::new_80x24();
            let mut config = config41::Config::default();
            config.feature_permissions.clipboard.read = PermissionPolicy::Ask;
            term.apply_settings((&config).into());
            term.process(b"\x1b]52;c;?\x07");
            assert_eq!(
                pending.extend(term.effects, Some(group)),
                index >= terminal41::MAX_PERMISSION_REQUESTS
            );
        }
        assert_eq!(
            pending
                .clipboard
                .iter()
                .map(|(_, group)| *group)
                .collect::<Vec<_>>(),
            [Some(3), Some(3), Some(9), Some(9)]
        );
    }

    #[test]
    fn session_kitty_file_overflow_waits_behind_clipboard_read() {
        use terminal41::TerminalProcessor;
        use terminal41::test_support::TestTerm;

        let mut terminal = TestTerm::new_80x24().inner;
        let mut config = Config::default();
        config.feature_permissions.clipboard.read = config41::PermissionPolicy::Ask;
        terminal.apply_settings((&config).into());
        let terminal = Mutex::new(terminal);
        let pending = Mutex::new(PendingPermissions::default());
        let mut processor = TerminalProcessor::new();

        // These encode absolute paths on their respective platforms. The
        // requests stay unapproved, so no file is opened.
        let encoded = if cfg!(windows) {
            "QzpcdG1wXGltYWdlLnJnYmE=" // C:\tmp\image.rgba
        } else {
            "L3RtcC9pbWFnZS5yZ2Jh" // /tmp/image.rgba
        };
        let file_query = |id| format!("\x1b_Ga=q,t=f,f=32,s=1,v=1,i={id};{encoded}\x1b\\");

        let mut first_batch = b"\x1b[5n\x1b]52;c;?\x07\x1b[6n".to_vec();
        for id in 1..=terminal41::MAX_PERMISSION_REQUESTS {
            first_batch.extend_from_slice(file_query(id).as_bytes());
        }
        let mut first = processor.process_bytes(&mut terminal.lock(), &first_batch);
        assert!(queue_permission_requests(
            &pending,
            &terminal,
            &mut first,
            Some(3)
        ));
        assert_eq!(first.host_bytes, b"\x1b[0n");

        let mut second = processor.process_bytes(&mut terminal.lock(), file_query(5).as_bytes());
        assert!(!queue_permission_requests(
            &pending,
            &terminal,
            &mut second,
            None
        ));
        assert!(second.is_empty());
        assert_eq!(
            pending.lock().files.kitty_file_requests.len(),
            terminal41::MAX_PERMISSION_REQUESTS
        );

        // Drop the unapproved read as the permission UI would on denial.
        pending.lock().clipboard.clear();
        let released = processor.process_bytes(&mut terminal.lock(), b"\x1b[5n");
        assert_eq!(
            released.host_bytes,
            b"\x1b[1;1R\x1b_Gi=5;EPERM\x1b\\\x1b[0n"
        );
    }

    #[test]
    fn palette_tilde_paths_keep_the_home_directory() {
        let home = std::path::Path::new(if cfg!(windows) {
            r"C:\Users\term41"
        } else {
            "/home/term41"
        });
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~//tmp"),
            Some(home.join("tmp"))
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~///"),
            Some(home.to_owned())
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~/tmp  "),
            Some(home.join("tmp  "))
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~ "),
            Some(PathBuf::from("~ "))
        );
        #[cfg(windows)]
        {
            assert_eq!(
                resolve_command_palette_working_directory(Some(home), r"~\/tmp"),
                Some(home.join("tmp"))
            );
            assert_eq!(
                resolve_command_palette_working_directory(Some(home), "~/D:/tmp"),
                None
            );
        }
    }
}

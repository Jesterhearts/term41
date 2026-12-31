use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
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
use terminal41::TerminalOutputEnd;
use terminal41::TerminalThread;
use terminal41::settings;

use super::effects::PendingEffects;
use super::effects::PtyEffects;
use super::effects::handle_terminal_effects;
use super::route::SessionRoute;
use crate::app_events::AppEvent;
use crate::app_events::WindowEventSender;
use crate::output_recording::RecorderControl;
use crate::window_host::PaneSession;
use crate::window_host::SessionLaunchData;
use crate::window_host::TabId;
use crate::window_host::TabMessage;
use crate::window_host::ViewId;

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

pub(crate) struct SessionSpawnGuard {
    pub(crate) spawn: Arc<SessionSpawn>,
    pub(crate) deadline: Instant,
}

impl SessionSpawnGuard {
    pub(crate) fn new(deadline: Instant) -> Self {
        Self {
            spawn: Arc::default(),
            deadline,
        }
    }
}

impl Drop for SessionSpawnGuard {
    fn drop(&mut self) {
        self.spawn.cancel();
    }
}

/// Returns no result when the caller has canceled setup or its deadline has
/// passed.
pub(crate) fn run_guarded_spawn<T>(
    spawn: &SessionSpawn,
    deadline: Instant,
    work: impl FnOnce() -> Result<T, LaunchFailure>,
) -> Option<Result<T, LaunchFailure>> {
    spawn.check_running(deadline).ok()?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    spawn.check_running(deadline).ok()?;
    Some(result.unwrap_or_else(|_| {
        Err(LaunchFailure::classify(
            "Session setup panicked".into(),
            spawn.cancel(),
        ))
    }))
}

pub(crate) fn reconcile_pty_launch_config(config: &mut Config) {
    refresh_pty_launch_settings(config, &config41::config());
}

pub(crate) fn reconcile_shared_pty_launch_config(config: &mut Arc<Config>) {
    let current = config41::config();
    if config.feature_permissions != current.feature_permissions
        || config.shell_integration.hooks != current.shell_integration.hooks
        || config.command_editor.enabled != current.command_editor.enabled
    {
        refresh_pty_launch_settings(Arc::make_mut(config), &current);
    }
}

fn refresh_pty_launch_settings(
    config: &mut Config,
    current: &Config,
) {
    config.feature_permissions = current.feature_permissions.clone();
    config.shell_integration.hooks = current.shell_integration.hooks;
    config.command_editor.enabled = current.command_editor.enabled;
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

pub(crate) fn next_view_id() -> ViewId {
    static NEXT_VIEW_ID: AtomicU64 = AtomicU64::new(0);
    ViewId(NEXT_VIEW_ID.fetch_add(1, Ordering::Relaxed))
}

/// Everything that differs between one session and the next.
pub(crate) struct SessionRequest {
    pub(crate) id: ViewId,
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

/// A newly constructed pane session and its deferred terminal worker.
pub(crate) struct Session {
    pub(crate) pane: PaneSession,
    /// Start processing once the window thread can route replies and the
    /// terminal has its initial view visibility.
    pub(crate) start_terminal: PendingTerminalWorker,
}

impl Session {
    /// Apply a settled window grid directly to a provisional session before
    /// its terminal worker task spawns, updating the PTY, input mirror, and
    /// initial snapshot immediately.
    pub(crate) fn resize_before_start(
        &mut self,
        cols: u32,
        rows: u32,
        fonts: &font41::FontSystem,
    ) {
        let Some(pending) = self.start_terminal.terminal_worker_mut() else {
            #[cfg(test)]
            crate::renderer::grid::resize_tab_to_grid(&self.pane, cols, rows, fonts);
            return;
        };
        let pty = self.pane.pty.resize_handle();
        let _ = terminal41::apply_host_command_sync(
            &mut pending.task.terminal,
            Some(&pty),
            terminal41::HostCommand::ResizeGrid {
                cols,
                rows,
                cell_width: fonts.cell_width(),
                cell_height: fonts.cell_height(),
                coverage: Arc::new(fonts.glyph_coverage()),
                resize_epoch: None,
            },
        );
        pending
            .task
            .input_mirror_publisher
            .publish(&pending.task.terminal);
        terminal41::publish_terminal_snapshot(
            &mut pending.task.terminal,
            &mut pending.task.snapshot_publisher,
        );
        self.pane.synced_grid = Some((cols, rows));
    }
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
    OpenSearch(crate::window_host::SyncedTerminal),
}

impl PendingTerminalWorker {
    #[cfg(test)]
    pub(crate) fn for_test(start: TestTerminalStart) -> Self {
        Self(PendingWorker::Test(start))
    }

    fn terminal_worker_mut(&mut self) -> Option<&mut TerminalWorker> {
        match &mut self.0 {
            PendingWorker::Terminal(pending) => Some(pending),
            #[cfg(test)]
            PendingWorker::Test(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn terminal_for_test(&self) -> Option<&Terminal> {
        match &self.0 {
            PendingWorker::Terminal(pending) => Some(&pending.task.terminal),
            PendingWorker::Test(_) => None,
        }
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

pub(super) enum CompletionState {
    WaitingForEndpoint,
    Pending(Option<u32>),
    EndpointReady,
}

#[derive(Clone)]
pub(super) struct LaunchCommandCompletion {
    pub(super) id: ViewId,
    pub(super) events: WindowEventSender,
    pub(super) state: Arc<Mutex<CompletionState>>,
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

    pub(super) fn endpoint_ready(&self) {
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

pub(super) fn notify_launch_command_exit(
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
    view41::pty_geometry(terminal)
}

pub(super) fn launch_command_line(command: &LaunchCommand) -> String {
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

pub(super) fn display_launch_command(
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
    terminal.defer_kitty_file_denials();
    terminal.with_pane_mut(|pane| {
        pane.protocol.notification_support = match notify41::capabilities() {
            notify41::Capabilities::Text => terminal41::NotificationSupport::Text,
            notify41::Capabilities::ImagesAndClose => {
                terminal41::NotificationSupport::ImagesAndClose
            }
            notify41::Capabilities::Interactive => terminal41::NotificationSupport::Interactive,
        };
    });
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
                child_route.view.lock().host_wake.notify();
            },
        )
    })?;
    let write_events = events.clone();
    writer.notify_write_failure(move |error| {
        write_events.send(AppEvent::Tab(id, TabMessage::PtyWriteFailed(error)));
    });

    terminal.apply_settings(settings::RuntimeSettings::from(config));
    terminal.set_shell_prompt_token(pty.shell_prompt_token());
    view41::sync::sync_font_coverage(&mut terminal, fonts);

    // Seed the first snapshot before the worker can consume any child output.
    if let Some(line) = launch_line {
        display_launch_command(&mut terminal, line);
    }
    let (snapshot_publisher, snapshot_output) = terminal41::terminal_snapshot_buffer(&mut terminal);
    let snapshot_output = Arc::new(Mutex::new(snapshot_output));
    let (handles, input_mirror_publisher) =
        crate::window_host::PaneTerminalHandles::from_terminal(&terminal);
    let recorder = RecorderControl::new();

    let pane = PaneSession::new(
        id,
        handles,
        snapshot_output,
        terminal_thread,
        pty,
        writer,
        window_sync_epoch,
        recorder,
        SessionLaunchData {
            environment,
            directory: launch_directory,
            umask,
        },
        route,
    );
    let start_terminal = prepare_terminal_worker(
        id,
        events,
        &pane,
        terminal,
        pty_reader,
        snapshot_publisher,
        input_mirror_publisher,
        completion,
    );
    Ok(Session {
        pane,
        start_terminal,
    })
}

#[allow(clippy::too_many_arguments)]
fn prepare_terminal_worker(
    id: ViewId,
    events: WindowEventSender,
    pane: &PaneSession,
    terminal: Terminal,
    pty_reader: pty_pipe41::PtyReader,
    snapshot_publisher: terminal41::TermSnapshotPublisher,
    input_mirror_publisher: terminal41::InputMirrorPublisher,
    completion: Option<LaunchCommandCompletion>,
) -> PendingTerminalWorker {
    let snapshots = pane.snapshot_output.clone();
    let snapshot_route = pane.route.clone();
    let output = pane.recorder.clone();
    #[cfg(target_os = "linux")]
    let output_events = events.clone();
    let resize = pane.pty.resize_handle();
    let effects = PtyEffects {
        id,
        events,
        route: pane.route.clone(),
        foreground: pane.foreground.clone(),
        replies: pane.writer.reply_writer(),
        pending: PendingEffects::default(),
    };
    let shutdown_input = pane.writer.input_shutdown_handle();
    let drained_input = shutdown_input.clone();
    let drain_route = pane.route.clone();
    let drain_recorder = pane.recorder.clone();
    let task = terminal41::TerminalTaskSpec {
        name: format!("terminal-{}", id.0),
        terminal,
        pty_reader,
        pty_resize: Some(resize),
        snapshot_publisher,
        input_mirror_publisher,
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
        deliver_effects: Box::new(move |batch| handle_terminal_effects(&effects, batch)),
        output_drained: Box::new(move |end| {
            handle_terminal_shutdown(id, &drained_input, &drain_route, &drain_recorder, end);
        }),
    };
    PendingTerminalWorker(PendingWorker::Terminal(Box::new(TerminalWorker {
        worker: Arc::downgrade(&pane.terminal_worker),
        task,
        input: shutdown_input,
        recorder: pane.recorder.clone(),
        completion,
    })))
}

fn handle_pty_output(
    id: ViewId,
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

fn handle_terminal_shutdown(
    id: ViewId,
    input: &pty_pipe41::InputShutdown,
    route: &SessionRoute,
    recorder: &RecorderControl,
    end: TerminalOutputEnd,
) {
    input.stop();
    crate::perf_ctrl_c::forget_tab(id);
    route.finish_output(recorder, end);
}

pub(super) fn resolve_command_palette_working_directory(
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
mod guard_tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn guarded_spawns_classify_panics_on_each_side_of_the_spawn_boundary() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let before = SessionSpawnGuard::new(deadline);
        let result = run_guarded_spawn::<()>(&before.spawn, deadline, || panic!("before spawn"));
        assert!(matches!(result, Some(Err(LaunchFailure::NotStarted(_)))));
        assert!(before.spawn.check_running(deadline).is_err());

        let after = SessionSpawnGuard::new(deadline);
        let result = run_guarded_spawn::<()>(&after.spawn, deadline, || {
            after.spawn.begin(deadline).unwrap();
            panic!("after spawn");
        });
        assert!(matches!(
            result,
            Some(Err(LaunchFailure::PossiblyStarted(_)))
        ));
    }

    #[test]
    fn dropping_the_guard_prevents_queued_work_from_running() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let guard = SessionSpawnGuard::new(deadline);
        let spawn = guard.spawn.clone();
        drop(guard);
        let result = run_guarded_spawn::<()>(&spawn, deadline, || unreachable!("canceled spawn"));
        assert!(result.is_none());
    }
}

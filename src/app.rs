use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
#[cfg(any(target_os = "linux", windows, test))]
use std::ffi::OsString;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use font41::FontSystem;
use parking_lot::Mutex;
use pty_pipe41::LaunchCommand;
use renderer_sw41::StartupPresenter;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::ControlFlow;
use winit::event_loop::EventLoop;
use winit::event_loop::EventLoopProxy;
use winit::window::Window;
use winit::window::WindowId;

use crate::command_catalog::CommandCatalog;
use crate::history_runtime;
use crate::history_runtime::HistoryWriter;
use crate::instance::Launch;
use crate::instance::LaunchId;
use crate::instance::LaunchReply;
use crate::instance::LaunchStage;
use crate::instance::Master;
use crate::instance::Server;
use crate::renderer::RenderEvent;
use crate::renderer::RenderHost;
use crate::renderer::compute_gutter_width;
use crate::session;
use crate::session::LaunchEnvironment;
use crate::unpark_thread_if_started;
use crate::window_host::CommandRuntime;
use crate::window_host::DetachedTab;
use crate::window_host::InputRuntime;
use crate::window_host::InputState;
use crate::window_host::KeyboardRuntime;
use crate::window_host::ModalRuntime;
use crate::window_host::MouseRuntime;
use crate::window_host::RenderRuntime;
use crate::window_host::StartupState;
use crate::window_host::Tab;
use crate::window_host::TabDestination;
use crate::window_host::TabId;
use crate::window_host::TabMessage;
use crate::window_host::WindowHost;
use crate::window_host::WindowMessage;
use crate::window_host::WindowMetrics;
use crate::window_host::create_window;

mod lock_keys;
#[cfg(target_os = "macos")]
mod macos_quit;
mod tab_drop;
mod tab_move;
mod tab_preview;
#[cfg(target_os = "linux")]
mod wayland_tab_drag;

use tab_drop::WindowPosition;
use tab_move::MoveDestination;

pub(crate) enum AppEvent {
    #[cfg(target_os = "macos")]
    QuitRequested,
    Launch(LaunchId, Launch),
    LaunchPrepared(
        WindowPreparation,
        Instant,
        Result<Box<PreparedWindow>, LaunchReply>,
    ),
    SessionPrepared(WindowAddress, Result<Box<SpawnedSession>, LaunchReply>),
    Window(WindowAddress, WindowMessage),
    WindowLifecycle(WindowAddress, WindowLifecycleEvent),
    Tab(TabId, TabMessage),
    ConfigChanged(config41::ConfigChange),
    HistoryChanged,
    PastedBackgroundCleared,
    LogToast,
}

/// Events addressed to the application that affect a window's lifecycle or tab
/// ownership.
pub(crate) enum WindowLifecycleEvent {
    LaunchPresented,
    OpenWindow(session::SessionLaunch),
    MoveTab(TabId, TabDestination),
    DropTab(TabId, (f64, f64)),
    PickTabDestination(TabId),
    TabDetached(TabId, Option<DetachedTab>),
    TabAttached {
        id: TabId,
        activated_at: Option<u64>,
    },
    RenderStopped(Result<(), &'static str>),
    #[cfg(any(target_os = "macos", test))]
    QuitWindowCanceled,
    #[cfg(any(target_os = "macos", test))]
    QuitWindowApproved,
}

pub(crate) enum WindowPreparation {
    Broker(LaunchId),
    Local(u64),
}

#[derive(Clone)]
pub(crate) enum WindowRequester {
    Broker(LaunchId),
    Local(WindowProxy),
}

impl WindowRequester {
    fn broker(&self) -> Option<LaunchId> {
        match self {
            Self::Broker(id) => Some(*id),
            Self::Local(_) => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct WindowAddress {
    id: WindowId,
    // A queued timer or worker reply can outlive a window and its native ID.
    generation: u64,
}

#[derive(Clone)]
pub(crate) struct WindowProxy {
    address: WindowAddress,
    proxy: WindowEventSender,
}

#[derive(Clone)]
pub(crate) enum WindowEventSender {
    Native(EventLoopProxy<AppEvent>),
    #[cfg(test)]
    Headless(mpsc::Sender<AppEvent>),
}

impl WindowProxy {
    #[cfg(test)]
    pub(crate) fn headless(sender: mpsc::Sender<AppEvent>) -> Self {
        Self {
            address: WindowAddress {
                id: WindowId::dummy(),
                generation: 0,
            },
            proxy: WindowEventSender::Headless(sender),
        }
    }

    pub(crate) fn event_sender(&self) -> WindowEventSender {
        self.proxy.clone()
    }

    #[cfg(test)]
    pub(crate) fn address(&self) -> WindowAddress {
        self.address
    }

    pub(crate) fn send_event(
        &self,
        message: WindowMessage,
    ) {
        self.proxy.send(AppEvent::Window(self.address, message));
    }

    pub(crate) fn send_lifecycle_event(
        &self,
        event: WindowLifecycleEvent,
    ) {
        self.proxy
            .send(AppEvent::WindowLifecycle(self.address, event));
    }

    pub(crate) fn send_tab_event(
        &self,
        id: TabId,
        message: TabMessage,
    ) {
        self.proxy.send(AppEvent::Tab(id, message));
    }

    pub(crate) fn pasted_background_cleared(&self) {
        self.proxy.send(AppEvent::PastedBackgroundCleared);
    }

    pub(crate) fn history_changed(&self) {
        self.proxy.send(AppEvent::HistoryChanged);
    }
}

impl WindowEventSender {
    pub(crate) fn send(
        &self,
        event: AppEvent,
    ) {
        match self {
            Self::Native(proxy) => {
                let _ = proxy.send_event(event);
            }
            #[cfg(test)]
            Self::Headless(sender) => {
                let _ = sender.send(event);
            }
        }
    }
}

enum WindowStart {
    Session(Option<LaunchCommand>),
    Transfer {
        id: TabId,
        position: Option<WindowPosition>,
    },
}

pub(crate) struct PreparedWindow {
    cwd: Option<PathBuf>,
    environment: Option<LaunchEnvironment>,
    umask: Option<u16>,
    config: config41::Config,
    font_system: FontSystem,
    render_thread_handle: Arc<OnceLock<thread::Thread>>,
    tab_id: TabId,
    position: Option<WindowPosition>,
    command: Option<Option<LaunchCommand>>,
    #[cfg(target_os = "linux")]
    activation: DesktopActivation,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct DesktopActivation {
    wayland: Option<String>,
    x11: Option<String>,
}

#[cfg(target_os = "linux")]
impl DesktopActivation {
    fn take_from(environment: &mut Vec<(OsString, OsString)>) -> Self {
        let mut tokens = Self::default();
        environment.retain(|(key, value)| {
            let slot = match key.to_str() {
                Some("XDG_ACTIVATION_TOKEN") => &mut tokens.wayland,
                Some("DESKTOP_STARTUP_ID") => &mut tokens.x11,
                _ => return true,
            };
            *slot = value
                .to_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            false
        });
        tokens
    }

    fn for_window(
        self,
        event_loop: &ActiveEventLoop,
    ) -> Option<winit::window::ActivationToken> {
        use winit::platform::wayland::ActiveEventLoopExtWayland;
        let token = if event_loop.is_wayland() {
            self.wayland
        } else {
            self.x11
        };
        token.map(winit::window::ActivationToken::from_raw)
    }
}

struct PendingWindow {
    prepared: Option<PreparedWindow>,
    spawning: Option<SessionSetup>,
    window: Arc<Window>,
    presenter: Option<StartupPresenter>,
    requester: Option<WindowRequester>,
    start_time: Instant,
    size: PhysicalSize<u32>,
    scale_factor: Option<f64>,
    input_events: Vec<WindowEvent>,
    pointer: Option<PhysicalPosition<f64>>,
    deadline: Instant,
    latest: Instant,
}

struct SessionSetup {
    address: WindowAddress,
    canceled: Arc<AtomicBool>,
    deadline: Instant,
}

impl SessionSetup {
    fn new(
        address: WindowAddress,
        launch: Option<LaunchId>,
        now: Instant,
    ) -> Self {
        Self {
            address,
            canceled: Arc::default(),
            deadline: launch.map_or(now + LOCAL_SESSION_SETUP_TIMEOUT, |id| id.deadline),
        }
    }

    fn expired(
        &self,
        now: Instant,
    ) -> bool {
        now >= self.deadline
    }
}

pub(crate) struct SpawnedSession {
    prepared: PreparedWindow,
    session: Option<session::Session>,
}

fn presentation_failure(startup: &StartupState) -> Option<&'static str> {
    (!startup.launch_presented
        && startup.software_only
        && startup.present_failures >= crate::window_host::MAX_PRESENT_FAILURES)
        .then_some("software: could not present the first frame")
}

impl PreparedWindow {
    fn reconcile_config(
        &mut self,
        current: config41::Config,
    ) {
        if current.fonts != self.config.fonts
            || current.font_size != self.config.font_size
            || current.font_supersampling != self.config.font_supersampling
        {
            self.font_system.reload(
                current.fonts.clone(),
                current.font_size,
                current.font_supersampling,
            );
        }
        self.config = current;
    }
}

fn prepare_window(
    cwd: Option<PathBuf>,
    start: WindowStart,
    environment: Option<LaunchEnvironment>,
    umask: Option<u16>,
) -> PreparedWindow {
    let config = config41::config();
    let mut font_system = tracing::debug_span!("init_font_system").in_scope(|| {
        FontSystem::new(
            config.fonts.clone(),
            config.font_size,
            config.font_supersampling,
        )
    });
    if matches!(start, WindowStart::Session(_)) {
        font_system.wait_for_initial_fonts(Duration::from_millis(250));
    }
    let render_thread_handle = Arc::new(OnceLock::new());
    let (tab_id, position, command) = match start {
        WindowStart::Transfer { id, position } => (id, position, None),
        WindowStart::Session(command) => (session::next_tab_id(), None, Some(command)),
    };
    PreparedWindow {
        cwd,
        environment,
        umask,
        config,
        font_system,
        render_thread_handle,
        tab_id,
        position,
        command,
        #[cfg(target_os = "linux")]
        activation: DesktopActivation::default(),
    }
}

fn prepare_forwarded_window(launch: Launch) -> PreparedWindow {
    #[cfg(target_os = "linux")]
    let mut launch = launch;
    #[cfg(target_os = "linux")]
    let activation = {
        launch
            .environment
            .retain(|(key, _)| key != "WAYLAND_SOCKET");
        DesktopActivation::take_from(&mut launch.environment)
    };
    let cwd = launch.cwd.map(PathBuf::from);
    #[cfg(windows)]
    let cwd = cwd.or_else(|| {
        launch
            .environment
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("USERPROFILE"))
            .map(|(_, value)| PathBuf::from(value))
            .filter(|dir| dir.is_dir())
            .or_else(dirs::home_dir)
    });
    let prepared = prepare_window(
        cwd,
        WindowStart::Session(launch.command.map(LaunchCommand::Argv)),
        Some(launch.environment.into()),
        launch.umask,
    );
    #[cfg(target_os = "linux")]
    let prepared = PreparedWindow {
        activation,
        ..prepared
    };
    prepared
}

fn prepare_local_window(
    launch: session::SessionLaunch,
    stopped: &dyn Fn() -> bool,
) -> io::Result<PreparedWindow> {
    let launch = launch.prepare()?;
    if stopped() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(prepare_window(
        launch.cwd,
        WindowStart::Session(None),
        launch.environment,
        launch.umask,
    ))
}

const LOCAL_PREPARATION_TIMEOUT: Duration = Duration::from_secs(10);
const LOCAL_SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LOCAL_PREPARATION_WORKERS: usize = 8;
const MAX_LOCAL_SESSION_WORKERS: usize = 8;
const CONFIGURE_SETTLE_TIME: Duration = Duration::from_millis(50);

fn create_pending_window(
    event_loop: &ActiveEventLoop,
    mut prepared: PreparedWindow,
    requester: Option<WindowRequester>,
    start_time: Instant,
    app_started: Instant,
) -> Result<PendingWindow, LaunchReply> {
    prepared.reconcile_config(config41::config());
    let config = &prepared.config;
    let fonts = &prepared.font_system;
    let fixed_metrics = config.dpi_scale.map(|scale| {
        let mut fonts = fonts.fork();
        fonts.set_scale_factor(scale);
        (fonts.cell_width, fonts.cell_height)
    });
    let (cell_width, cell_height) = fixed_metrics.unwrap_or((fonts.cell_width, fonts.cell_height));
    let window = create_window(
        event_loop,
        cell_width,
        cell_height,
        config.opacity,
        config.gutter,
        fixed_metrics.is_some(),
        #[cfg(target_os = "linux")]
        std::mem::take(&mut prepared.activation).for_window(event_loop),
    )
    .map_err(|error| LaunchReply::Failed(error.to_string()))?;
    #[cfg(target_os = "macos")]
    if let Some(WindowPosition::AppKit(point)) = prepared.position {
        tab_drop::position_macos_window(&window, point);
    }
    let size = window.inner_size();
    let scale = config
        .dpi_scale
        .map_or_else(|| window.scale_factor(), f64::from);
    let mut presenter = StartupPresenter::new(
        window.clone(),
        fonts.fork(),
        scale,
        config.gutter,
        app_started,
    );
    let ready = match &mut presenter {
        None => Err("software: cannot create a drawing surface".into()),
        Some(presenter) if prepared.command.is_some() => presenter
            .present_initial_surface(&window)
            .map_err(|error| format!("software: cannot present the initial surface: {error}")),
        Some(_) => Ok(()),
    };
    check_launch_surface(ready, cfg!(feature = "hardware-accelerated"), false)?;
    let now = Instant::now();
    // Wayland can send the tiled size after the first buffer is mapped.
    // Give that configure a chance to arrive before the child reads its PTY.
    Ok(PendingWindow {
        prepared: Some(prepared),
        spawning: None,
        window,
        presenter,
        requester,
        start_time,
        size,
        scale_factor: None,
        input_events: Vec::new(),
        pointer: None,
        deadline: now + CONFIGURE_SETTLE_TIME,
        latest: now + Duration::from_millis(250),
    })
}

fn check_launch_surface(
    software_result: Result<(), String>,
    hardware_available: bool,
    child_started: bool,
) -> Result<(), LaunchReply> {
    if hardware_available {
        return Ok(());
    }
    software_result.map_err(|error| {
        if child_started {
            LaunchReply::PossiblyStarted(error)
        } else {
            LaunchReply::Failed(error)
        }
    })
}

fn spawn_prepared_session(
    prepared: &mut PreparedWindow,
    (cols, rows): (u32, u32),
    events: WindowEventSender,
) -> io::Result<Option<session::Session>> {
    let config = &prepared.config;
    prepared
        .command
        .take()
        .map(|command| {
            session::spawn_session(
                session::SessionRequest {
                    id: prepared.tab_id,
                    cols,
                    rows,
                    scrollback_lines: config.scrollback_lines,
                    cwd: prepared.cwd.clone(),
                    command,
                    environment: prepared.environment.clone(),
                    umask: prepared.umask,
                    window_sync_epoch: 0,
                },
                config,
                &prepared.font_system,
                prepared.render_thread_handle.clone(),
                events,
            )
        })
        .transpose()
}

fn settle_window_geometry(
    pending: &PendingWindow,
    prepared: &mut PreparedWindow,
) -> (u32, u32) {
    prepared.reconcile_config(config41::config());
    let scale = prepared
        .config
        .dpi_scale
        .map(f64::from)
        .or(pending.scale_factor)
        .unwrap_or_else(|| pending.window.scale_factor());
    prepared.font_system.set_scale_factor(scale as f32);
    prepared.font_system.sync_loaded_fonts();
    renderer_sw41::startup_grid_dimensions(
        &prepared.font_system,
        prepared.config.gutter,
        pending.size,
    )
}

fn pty_launch_error(error: io::Error) -> LaunchReply {
    if error
        .get_ref()
        .is_some_and(|error| error.is::<pty_pipe41::ChildStartedError>())
    {
        LaunchReply::PossiblyStarted(error.to_string())
    } else {
        LaunchReply::Failed(error.to_string())
    }
}

fn start_session_worker(
    address: WindowAddress,
    canceled: Arc<AtomicBool>,
    deadline: Instant,
    events: WindowEventSender,
    workers: &Arc<AtomicUsize>,
    spawn: impl FnOnce() -> Result<Box<SpawnedSession>, LaunchReply> + Send + 'static,
) -> io::Result<()> {
    workers.fetch_add(1, Ordering::AcqRel);
    let lifetime = WindowWorkerLifetime(workers.clone());
    thread::Builder::new()
        .name("window-session".into())
        .spawn(move || {
            let _lifetime = lifetime;
            let stopped = || canceled.load(Ordering::Acquire) || Instant::now() >= deadline;
            if stopped() {
                return;
            }
            let result = catch_unwind(AssertUnwindSafe(spawn)).unwrap_or_else(|_| {
                Err(LaunchReply::PossiblyStarted(
                    "Session setup panicked".into(),
                ))
            });
            if !stopped() {
                events.send(AppEvent::SessionPrepared(address, result));
            }
        })?;
    Ok(())
}

struct WindowWorkerLifetime(Arc<AtomicUsize>);

impl Drop for WindowWorkerLifetime {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn wait_for_child_cleanup(
    deadline: &mut Option<Instant>,
    finishing_windows: bool,
    children_pending: bool,
    now: Instant,
) -> bool {
    if !finishing_windows || !children_pending {
        *deadline = None;
        return false;
    }
    now < *deadline.get_or_insert(now + Duration::from_secs(2))
}

struct PendingMove {
    source: WindowAddress,
    destination: MoveDestination,
    restore: Option<crate::window_host::TabRestore>,
    source_focus: Option<u64>,
    target_focus: Option<u64>,
    // The destination renderer returns the tab here if it stops before commit.
    attachment: Option<(WindowAddress, Arc<Mutex<Option<Tab>>>)>,
    waiting_for_presentation: bool,
}

struct LocalWindowPreparation {
    requester: WindowProxy,
    deadline: Instant,
    canceled: Arc<AtomicBool>,
}

impl Drop for LocalWindowPreparation {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
    }
}

struct AppHost {
    next_local_preparation: u64,
    preparing_local_windows: HashMap<u64, LocalWindowPreparation>,
    local_preparation_workers: Arc<AtomicUsize>,
    preparing_launches: HashSet<LaunchId>,
    configuring_windows: HashMap<WindowId, PendingWindow>,
    pending_presentations: HashMap<WindowAddress, Option<WindowRequester>>,
    server: Option<Server>,
    proxy: WindowEventSender,
    windows: HashMap<WindowId, WindowHost>,
    running_renderers: HashSet<WindowAddress>,
    pending_moves: HashMap<TabId, PendingMove>,
    #[cfg(target_os = "linux")]
    move_focus_checks: HashMap<WindowAddress, (WindowAddress, Instant)>,
    drag_preview_fonts: Option<FontSystem>,
    desktop_tab_drag: Option<tab_preview::DesktopTabDrag>,
    drop_slot_window: Option<WindowAddress>,
    #[cfg(target_os = "linux")]
    wayland_tab_drag: Option<wayland_tab_drag::WaylandTabDrag>,
    #[cfg(target_os = "linux")]
    wayland_lock_keys: Option<lock_keys::WaylandLockKeys>,
    next_window_generation: u64,
    last_focused: Option<WindowId>,
    #[cfg(any(target_os = "macos", test))]
    quit: Option<Quit>,
    recording_warnings: VecDeque<String>,
    recording_shutdown_deadline: Option<Instant>,
    download_shutdown_deadline: Option<Instant>,
    child_shutdown_deadline: Option<Instant>,
    local_session_workers: Arc<AtomicUsize>,
    forwarded_session_workers: Arc<AtomicUsize>,
    initial_launch: Option<Launch>,
    #[cfg(windows)]
    initial_cmd: Option<OsString>,
    initial_command_requested: bool,
    start_time: Instant,
    history_writer: Rc<RefCell<Option<HistoryWriter>>>,
    exit_status: ExitCode,
    window_failure_diagnostic: Option<&'static str>,
}

pub(crate) fn run(
    launch: Launch,
    start_time: Instant,
    master: Option<Master>,
    #[cfg(windows)] initial_cmd: Option<OsString>,
) -> io::Result<ExitCode> {
    let event_loop = tracing::debug_span!("create_event_loop")
        .in_scope(|| EventLoop::with_user_event().build())
        .map_err(io::Error::other)?;
    let proxy = event_loop.create_proxy();
    #[cfg(target_os = "macos")]
    let _native_quit = {
        let proxy = proxy.clone();
        macos_quit::NativeQuit::install(move || proxy.send_event(AppEvent::QuitRequested).is_ok())?
    };
    let launch_proxy = proxy.clone();
    let server = master.and_then(|elected| {
        elected.listen_or_release(move |id, launch| {
            launch_proxy
                .send_event(AppEvent::Launch(id, launch))
                .is_ok()
        })
    });
    crate::install_log_toast_forwarder(proxy.clone());
    let config_proxy = proxy.clone();
    let (_, startup_change) = config41::init_config(move |change| {
        let _ = config_proxy.send_event(AppEvent::ConfigChanged(change));
    });

    let mut host = AppHost::new(
        WindowEventSender::Native(proxy),
        server,
        Some(launch),
        start_time,
    );
    host.apply_history_config(startup_change);
    #[cfg(windows)]
    if initial_cmd.is_some() {
        host.initial_cmd = initial_cmd;
        host.initial_command_requested = true;
    }
    event_loop.run_app(&mut host).map_err(io::Error::other)?;
    #[cfg(windows)]
    if let Some(error) = host.window_failure_diagnostic {
        use std::io::Write;
        let _ = writeln!(io::stderr().lock(), "term41: window failed: {error}");
    }
    Ok(host.exit_status)
}

impl AppHost {
    fn new(
        proxy: WindowEventSender,
        server: Option<Server>,
        initial_launch: Option<Launch>,
        start_time: Instant,
    ) -> Self {
        Self {
            next_local_preparation: 0,
            preparing_local_windows: HashMap::new(),
            local_preparation_workers: Arc::default(),
            preparing_launches: HashSet::new(),
            configuring_windows: HashMap::new(),
            pending_presentations: HashMap::new(),
            server,
            proxy,
            windows: HashMap::new(),
            running_renderers: HashSet::new(),
            pending_moves: HashMap::new(),
            #[cfg(target_os = "linux")]
            move_focus_checks: HashMap::new(),
            drag_preview_fonts: None,
            desktop_tab_drag: None,
            drop_slot_window: None,
            #[cfg(target_os = "linux")]
            wayland_tab_drag: None,
            #[cfg(target_os = "linux")]
            wayland_lock_keys: None,
            next_window_generation: 0,
            last_focused: None,
            #[cfg(any(target_os = "macos", test))]
            quit: None,
            recording_warnings: VecDeque::new(),
            recording_shutdown_deadline: None,
            download_shutdown_deadline: None,
            child_shutdown_deadline: None,
            local_session_workers: Arc::default(),
            forwarded_session_workers: Arc::default(),
            initial_command_requested: initial_launch
                .as_ref()
                .is_some_and(|launch| launch.command.is_some()),
            initial_launch,
            #[cfg(windows)]
            initial_cmd: None,
            start_time,
            history_writer: Rc::new(RefCell::new(None)),
            exit_status: ExitCode::SUCCESS,
            window_failure_diagnostic: None,
        }
    }

    fn apply_history_config(
        &self,
        change: config41::ConfigChange,
    ) {
        if let Some(limit) = change.persistent_history_trim
            && let Some(path) = history_runtime::history_db_path()
        {
            let proxy = self.proxy.clone();
            history_runtime::schedule_retention_trim(
                &mut self.history_writer.borrow_mut(),
                path,
                limit,
                move || {
                    proxy.send(AppEvent::HistoryChanged);
                },
            );
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn request_quit(&mut self) {
        self.quit.get_or_insert_with(|| Quit::Reviewing {
            current: None,
            approved: VecDeque::new(),
        });
    }

    #[cfg(any(target_os = "macos", test))]
    fn advance_quit(&mut self) {
        let Some(quit) = &mut self.quit else {
            return;
        };
        let live = |address: WindowAddress| {
            self.windows
                .get(&address.id)
                .is_some_and(|host| host.render.event_proxy.address == address)
        };
        match quit {
            Quit::Reviewing { current, approved } => {
                if current.is_some_and(live) || !self.pending_moves.is_empty() {
                    return;
                }
                let next = self
                    .windows
                    .values()
                    .map(|host| host.render.event_proxy.address)
                    .filter(|address| !approved.contains(address))
                    .max_by_key(|address| {
                        (Some(address.id) == self.last_focused, address.generation)
                    });
                if let Some(address) = next {
                    *current = Some(address);
                    self.send_quit_step(address, RenderEvent::ReviewQuitWindow);
                    return;
                }
                self.quit = Some(Quit::Closing {
                    current: None,
                    remaining: std::mem::take(approved),
                });
                self.cancel_pending_windows_for_quit();
                self.advance_quit();
            }
            Quit::Closing { current, remaining } => {
                if current.is_some_and(live) {
                    return;
                }
                if let Some(address) =
                    std::iter::from_fn(|| remaining.pop_front()).find(|address| live(*address))
                {
                    *current = Some(address);
                    self.send_quit_step(address, RenderEvent::CommitQuitWindow);
                } else {
                    self.quit = Some(Quit::Finishing);
                }
            }
            Quit::Finishing => {}
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn send_quit_step(
        &mut self,
        address: WindowAddress,
        event: RenderEvent,
    ) {
        let host = &mut self.windows.get_mut(&address.id).unwrap();
        if let Some(window) = &host.window {
            if window.is_minimized() == Some(true) {
                window.set_minimized(false);
            }
            window.focus_window();
        }
        crate::window_host::send(&mut host.render, event);
    }

    #[cfg(any(target_os = "macos", test))]
    fn cancel_pending_windows_for_quit(&mut self) {
        self.initial_launch = None;
        self.preparing_local_windows.clear();
        for id in self.preparing_launches.drain() {
            if let Some(server) = &self.server {
                server.complete(id, LaunchReply::Retry);
            }
        }
        let pending = std::mem::take(&mut self.configuring_windows);
        for pending in pending.into_values() {
            self.cancel_window_launch(
                pending.requester.as_ref(),
                pending
                    .spawning
                    .as_ref()
                    .map(|setup| setup.canceled.as_ref()),
            );
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn approve_quit_window(
        &mut self,
        address: WindowAddress,
    ) {
        if let Some(Quit::Reviewing { current, approved }) = &mut self.quit
            && *current == Some(address)
        {
            *current = None;
            approved.push_back(address);
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn cancel_quit(
        &mut self,
        address: WindowAddress,
    ) -> bool {
        if !matches!(self.quit, Some(Quit::Reviewing { current: Some(current), .. }) if current == address)
        {
            return false;
        }
        let Some(Quit::Reviewing { approved, .. }) = self.quit.take() else {
            unreachable!();
        };
        for address in approved.into_iter().chain(std::iter::once(address)) {
            if let Some(host) = self
                .windows
                .get_mut(&address.id)
                .filter(|host| host.render.event_proxy.address == address)
            {
                host.modals.quit_recording_review = false;
                crate::window_host::send(&mut host.render, RenderEvent::CancelQuitWindow);
            }
        }
        true
    }

    #[cfg(target_os = "macos")]
    fn quit_committed(&self) -> bool {
        matches!(self.quit, Some(Quit::Closing { .. } | Quit::Finishing))
    }

    fn show_pending_toast(&mut self) -> Option<Instant> {
        show_pending_toast(
            self.windows
                .values_mut()
                .filter(|host| host.window.is_some()),
            self.last_focused,
            &mut self.recording_warnings,
        )
    }

    fn open_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        cwd: Option<PathBuf>,
        start: WindowStart,
        environment: Option<LaunchEnvironment>,
        umask: Option<u16>,
        start_time: Instant,
    ) -> Result<WindowAddress, Box<dyn std::error::Error>> {
        let prepared = prepare_window(cwd, start, environment, umask);
        create_pending_window(event_loop, prepared, None, start_time, self.start_time)
            .and_then(|mut pending| {
                let mut prepared = pending.prepared.take().expect("new window preparation");
                let _grid = settle_window_geometry(&pending, &mut prepared);
                debug_assert!(
                    prepared.command.is_none(),
                    "tab transfers already have a PTY"
                );
                let address = self.allocate_window_address(pending.window.id());
                self.open_prepared_window(
                    event_loop,
                    pending,
                    address,
                    SpawnedSession {
                        prepared,
                        session: None,
                    },
                )
            })
            .map_err(|reply| match reply {
                LaunchReply::Failed(error) | LaunchReply::PossiblyStarted(error) => {
                    io::Error::other(error).into()
                }
                _ => unreachable!("opening a window only returns failure replies as errors"),
            })
    }

    fn open_prepared_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        pending: PendingWindow,
        address: WindowAddress,
        spawned: SpawnedSession,
    ) -> Result<WindowAddress, LaunchReply> {
        let PendingWindow {
            window,
            mut presenter,
            size,
            input_events,
            pointer,
            start_time,
            ..
        } = pending;
        let SpawnedSession {
            mut prepared,
            session,
        } = spawned;
        // Configuration can change while the worker is opening the PTY.
        // Apply it before the terminal starts interpreting child output.
        prepared.reconcile_config(config41::config());
        if let Some(session) = &session {
            crate::renderer::grid::apply_tab_settings(&session.tab, &prepared.config);
        }
        let initial_size = session.is_some().then(|| size.into());
        let PreparedWindow {
            cwd,
            environment,
            umask,
            config,
            font_system,
            render_thread_handle,
            tab_id,
            position,
            ..
        } = prepared;
        let (cell_width, cell_height) = (font_system.cell_width, font_system.cell_height);
        if let Some(presenter) = &mut presenter {
            presenter.set_layout(font_system.fork(), config.gutter);
        }
        if let Some(WindowPosition::Physical(position)) = position {
            window.set_outer_position(position);
        }
        let id = window.id();
        let proxy = WindowProxy {
            address,
            proxy: self.proxy.clone(),
        };

        let (event_tx, event_rx) = mpsc::channel::<RenderEvent>();
        let (startup_release_tx, startup_release_rx) = mpsc::sync_channel(1);
        let (transfer_tx, transfer_rx) = mpsc::channel();
        let config_reload = Arc::new(AtomicBool::new(false));
        let active_tab = session.as_ref().map(|session| session.tab.id);
        let (tabs, endpoints, start_terminal) = match session {
            Some(session) => {
                session.tab.route.view.lock().startup_redraw = Some(proxy.clone());
                (
                    vec![session.tab],
                    HashMap::from([(tab_id, session.endpoint)]),
                    Some(session.start_terminal),
                )
            }
            None => (Vec::new(), HashMap::new(), None),
        };

        let input_state = Arc::new(Mutex::new(InputState {
            keybindings: config.keybindings.clone(),
            command_editor_config: config.command_editor.clone(),
            tab_count: tabs.len(),
            tab_order: active_tab.into_iter().collect(),
            cell_width,
            cell_height,
            gutter_width: if config.gutter {
                compute_gutter_width(cell_width)
            } else {
                0
            },
            ..Default::default()
        }));
        let mut host = WindowHost {
            window: Some(window.clone()),
            window_occluded: false,
            startup: StartupState {
                launch_presented: false,
                software_only: !cfg!(feature = "hardware-accelerated"),
                presenter,
                present_failures: 0,
                tabs,
                next_redraw: None,
                release_tx: Some(startup_release_tx),
                script_output: None,
                #[cfg(feature = "hardware-accelerated")]
                start_time,
                #[cfg(feature = "hardware-accelerated")]
                app_started: self.start_time,
            },
            input: InputRuntime {
                pending_tab_focus: None,
                new_tab_input: active_tab
                    .is_none()
                    .then(|| crate::window_host::NewTabInput {
                        transferring_tab: Some(tab_id),
                        ..Default::default()
                    }),
                endpoints,
                closing_tabs: Default::default(),
                active_tab,
                window_hidden: false,
                window_focused: false,
                launch_environment: environment.clone(),
                launch_umask: umask,
            },
            command: CommandRuntime {
                path_completions: Default::default(),
                catalog: CommandCatalog::default(),
                catalog_updated: None,
                catalog_loading: false,
                history_writer: self.history_writer.clone(),
                recent_history: None,
                recent_history_loading: false,
                recent_history_retry: None,
            },
            render: RenderRuntime {
                input_state: input_state.clone(),
                event_tx,
                transfer_tx,
                thread_handle: render_thread_handle.clone(),
                event_proxy: proxy.clone(),
                config_reload: config_reload.clone(),
            },
            keyboard: KeyboardRuntime::default(),
            mouse: MouseRuntime {
                pos: pointer.map(Into::into).unwrap_or_default(),
                position_known: pointer.is_some(),
                ..MouseRuntime::default()
            },
            metrics: WindowMetrics {
                window_size: window.inner_size().into(),
                initial_size,
                new_tab_text: config.new_tab_text.clone(),
            },
            modals: ModalRuntime {
                history_lookup_generation: 0,
                history_deletion_opening: false,
                recording_popup: None,
                permission_modal: None,
                pending_download: None,
                confirmation: None,
                pending_close_confirmation: None,
                recording_close_tabs: None,
                #[cfg(any(target_os = "macos", test))]
                quit_recording_review: false,
                queued_permission_requests: VecDeque::new(),
                toast_deadline: None,
            },
        };
        if let Some(start_terminal) = start_terminal {
            start_terminal().map_err(|error| LaunchReply::PossiblyStarted(error.to_string()))?;
        }
        if crate::window_host::present_startup_frame(&mut host, &window) {
            window.request_redraw();
        }
        let focused = window.has_focus();
        let display = event_loop.owned_display_handle();
        let app_started = self.start_time;
        thread::Builder::new()
            .name("renderer".into())
            .spawn(move || {
                render_thread_handle
                    .set(thread::current())
                    .expect("set render thread handle");
                // Teardown must complete before the event loop can exit, even
                // if this window's renderer panics or its native surface is
                // gone.
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let mut config = config;
                    config.script_permissions = config41::config().script_permissions;
                    let mut renderer = RenderHost::new(
                        event_rx,
                        transfer_rx,
                        config_reload,
                        proxy.clone(),
                        font_system,
                        config,
                        input_state,
                        render_thread_handle,
                        tab_id,
                        cwd,
                    );
                    renderer.run(window, display, startup_release_rx, start_time, app_started)
                }))
                .unwrap_or(Err("render thread panicked"));
                proxy.send_lifecycle_event(WindowLifecycleEvent::RenderStopped(result));
            })
            .map_err(|error| LaunchReply::PossiblyStarted(error.to_string()))?;
        self.running_renderers.insert(address);
        self.windows.insert(id, host);
        if focused
            && !input_events
                .iter()
                .any(|event| matches!(event, WindowEvent::Focused(_)))
        {
            self.window_event(event_loop, id, WindowEvent::Focused(true));
        }
        for event in input_events {
            self.window_event(event_loop, id, event);
        }
        Ok(address)
    }

    fn allocate_window_address(
        &mut self,
        id: WindowId,
    ) -> WindowAddress {
        let address = WindowAddress {
            id,
            generation: self.next_window_generation,
        };
        self.next_window_generation += 1;
        address
    }

    fn spawn_window_session(
        &mut self,
        id: WindowId,
    ) {
        let address = self.allocate_window_address(id);
        let pending = self
            .configuring_windows
            .get_mut(&id)
            .expect("settled window");
        let launch = pending.requester.as_ref().and_then(WindowRequester::broker);
        let workers = if launch.is_some() {
            &self.forwarded_session_workers
        } else {
            if self.local_session_workers.load(Ordering::Acquire) >= MAX_LOCAL_SESSION_WORKERS {
                let pending = self.configuring_windows.remove(&id).unwrap();
                self.finish_window_launch(
                    pending.requester.as_ref(),
                    LaunchReply::Failed("Too many window session setups are still running".into()),
                );
                return;
            }
            &self.local_session_workers
        };
        let mut prepared = pending.prepared.take().expect("settled window preparation");
        let grid = settle_window_geometry(pending, &mut prepared);
        if let Some(launch) = launch
            && !self.server.as_ref().is_some_and(|server| {
                server.advance(
                    launch,
                    LaunchStage::Configuring,
                    LaunchStage::StartingSession,
                )
            })
        {
            self.configuring_windows.remove(&id);
            return;
        }
        let setup = SessionSetup::new(address, launch, Instant::now());
        let proxy = self.proxy.clone();
        let spawned = start_session_worker(
            address,
            setup.canceled.clone(),
            setup.deadline,
            self.proxy.clone(),
            workers,
            move || {
                let session =
                    spawn_prepared_session(&mut prepared, grid, proxy).map_err(pty_launch_error)?;
                Ok(Box::new(SpawnedSession { prepared, session }))
            },
        );
        match spawned {
            Ok(()) => pending.spawning = Some(setup),
            Err(error) => {
                let pending = self.configuring_windows.remove(&id).unwrap();
                self.finish_window_launch(
                    pending.requester.as_ref(),
                    LaunchReply::Failed(error.to_string()),
                );
            }
        }
    }

    fn begin_window_launch(
        &mut self,
        event_loop: &ActiveEventLoop,
        prepared: PreparedWindow,
        requester: Option<WindowRequester>,
        start_time: Instant,
    ) {
        match create_pending_window(
            event_loop,
            prepared,
            requester.clone(),
            start_time,
            self.start_time,
        ) {
            Ok(pending) => {
                self.configuring_windows
                    .insert(pending.window.id(), pending);
            }
            Err(reply) => self.finish_window_launch(requester.as_ref(), reply),
        }
    }

    fn finish_window_launch(
        &mut self,
        requester: Option<&WindowRequester>,
        reply: LaunchReply,
    ) {
        if let Some(requester) = requester {
            self.reply_to_window_request(requester, reply);
        } else if let LaunchReply::Failed(error) | LaunchReply::PossiblyStarted(error) = reply {
            #[cfg(windows)]
            {
                use std::io::Write;
                let _ = writeln!(
                    io::stderr().lock(),
                    "term41: failed to open initial window: {error}"
                );
            }
            #[cfg(not(windows))]
            error!("failed to open initial window: {error}");
            self.exit_status = ExitCode::FAILURE;
        }
    }

    fn cancel_window_launch(
        &mut self,
        requester: Option<&WindowRequester>,
        spawning: Option<&AtomicBool>,
    ) {
        let reply = if let Some(canceled) = spawning {
            canceled.store(true, Ordering::Release);
            LaunchReply::PossiblyStarted("Window closed during session setup".into())
        } else {
            LaunchReply::Failed("Window closed before the command started".into())
        };
        if requester.is_some() || self.initial_command_requested {
            self.finish_window_launch(requester, reply);
        }
    }

    fn window_presented(
        &mut self,
        address: WindowAddress,
    ) {
        self.finish_presented_moves(address);
        if let Some(requester) = self.pending_presentations.remove(&address) {
            self.finish_window_launch(requester.as_ref(), LaunchReply::Opened);
        }
    }

    fn advance_window_launch(
        &self,
        requester: Option<&WindowRequester>,
        from: LaunchStage,
        to: LaunchStage,
    ) -> bool {
        requester
            .and_then(WindowRequester::broker)
            .is_none_or(|id| {
                self.server
                    .as_ref()
                    .is_some_and(|server| server.advance(id, from, to))
            })
    }

    fn expire_forwarded_windows(
        &mut self,
        now: Instant,
    ) {
        let server = self.server.as_ref();
        self.preparing_launches.retain(|&id| {
            if now < id.deadline {
                return true;
            }
            if let Some(server) = server {
                server.expire(id, now);
            }
            false
        });
        self.configuring_windows.retain(|_, pending| {
            if pending.spawning.is_some() {
                return true;
            }
            let Some(id) = expired_launch(pending.requester.as_ref(), now) else {
                return true;
            };
            if let Some(server) = server {
                server.expire(id, now);
            }
            false
        });
        for requester in self.pending_presentations.values_mut() {
            if let Some(id) = expired_launch(requester.as_ref(), now) {
                *requester = None;
                if let Some(server) = server {
                    server.expire(id, now);
                }
            }
        }
    }

    fn expire_window_sessions(
        &mut self,
        now: Instant,
    ) {
        let expired: Vec<_> = self
            .configuring_windows
            .iter()
            .filter_map(|(&id, pending)| {
                pending
                    .spawning
                    .as_ref()
                    .filter(|setup| setup.expired(now))
                    .map(|_| id)
            })
            .collect();
        for id in expired {
            let pending = self.configuring_windows.remove(&id).unwrap();
            self.finish_expired_session(
                pending.spawning.as_ref().unwrap(),
                pending.requester.as_ref(),
                now,
            );
        }
    }

    fn finish_expired_session(
        &mut self,
        setup: &SessionSetup,
        requester: Option<&WindowRequester>,
        now: Instant,
    ) {
        setup.canceled.store(true, Ordering::Release);
        match requester.and_then(WindowRequester::broker) {
            Some(id) => {
                if let Some(server) = &self.server {
                    server.expire(id, now);
                }
            }
            None => self.finish_window_launch(
                requester,
                LaunchReply::PossiblyStarted("Timed out during session setup".into()),
            ),
        }
    }

    fn next_forwarded_window_deadline(&self) -> Option<Instant> {
        self.configuring_windows
            .values()
            .filter(|pending| pending.spawning.is_none())
            .map(|pending| pending.requester.as_ref())
            .chain(self.pending_presentations.values().map(Option::as_ref))
            .flatten()
            .filter_map(WindowRequester::broker)
            .chain(self.preparing_launches.iter().copied())
            .map(|id| id.deadline)
            .min()
    }

    fn prepare_local_window_async(
        &mut self,
        requester: WindowProxy,
        prepare: impl FnOnce(&dyn Fn() -> bool) -> io::Result<PreparedWindow> + Send + 'static,
    ) {
        #[cfg(target_os = "macos")]
        if self.quit_committed() {
            return;
        }
        let workers = &self.local_preparation_workers;
        if workers.load(Ordering::Acquire) >= MAX_LOCAL_PREPARATION_WORKERS {
            self.reply_to_window_request(
                &WindowRequester::Local(requester),
                LaunchReply::Failed("Too many window preparations are still running".into()),
            );
            return;
        }
        let id = self.next_local_preparation;
        self.next_local_preparation += 1;
        let start_time = Instant::now();
        let pending = LocalWindowPreparation {
            requester: requester.clone(),
            deadline: start_time + LOCAL_PREPARATION_TIMEOUT,
            canceled: Arc::default(),
        };
        let canceled = pending.canceled.clone();
        workers.fetch_add(1, Ordering::AcqRel);
        let lifetime = WindowWorkerLifetime(workers.clone());
        match start_window_preparation(
            WindowPreparation::Local(id),
            start_time,
            pending.deadline,
            move || canceled.load(Ordering::Acquire),
            self.proxy.clone(),
            move |stopped| {
                let _lifetime = lifetime;
                prepare(stopped)
            },
        ) {
            Ok(()) => {
                self.preparing_local_windows.insert(id, pending);
            }
            Err(error) => self.reply_to_window_request(
                &WindowRequester::Local(requester),
                LaunchReply::Failed(error.to_string()),
            ),
        }
    }

    fn finish_local_preparation(
        &mut self,
        id: u64,
        now: Instant,
    ) -> Option<WindowRequester> {
        let pending = self.preparing_local_windows.remove(&id)?;
        let requester = WindowRequester::Local(pending.requester.clone());
        if now < pending.deadline {
            Some(requester)
        } else {
            self.reply_to_window_request(
                &requester,
                LaunchReply::Failed("Timed out preparing the window".into()),
            );
            None
        }
    }

    fn expire_local_window_preparations(
        &mut self,
        now: Instant,
    ) {
        let expired: Vec<_> = self
            .preparing_local_windows
            .iter()
            .filter_map(|(&id, pending)| (now >= pending.deadline).then_some(id))
            .collect();
        for id in expired {
            self.finish_local_preparation(id, now);
        }
    }

    fn windows_finished(&self) -> bool {
        self.initial_launch.is_none()
            && self.running_renderers.is_empty()
            && self.configuring_windows.is_empty()
            && self.preparing_local_windows.is_empty()
    }

    fn reply_to_window_request(
        &self,
        requester: &WindowRequester,
        reply: LaunchReply,
    ) {
        match requester {
            WindowRequester::Broker(id) => {
                if let Some(server) = &self.server {
                    server.complete(*id, reply);
                }
            }
            WindowRequester::Local(proxy) => {
                let message = match reply {
                    LaunchReply::Failed(error) => format!("Could not open window: {error}"),
                    LaunchReply::PossiblyStarted(error) => {
                        format!("The shell may have started, but the window failed: {error}")
                    }
                    LaunchReply::Opened | LaunchReply::Retry => return,
                };
                proxy.send_event(WindowMessage::ShowToast(message));
            }
        }
    }

    fn close_window(
        &mut self,
        id: WindowId,
        result: Result<(), &'static str>,
    ) {
        let mut handled_by_launch = false;
        if let Some(mut host) = self.windows.remove(&id) {
            let address = host.render.event_proxy.address;
            if let Some(requester) = self.pending_presentations.remove(&address)
                && (requester.is_some() || result.is_err())
            {
                let message = result
                    .err()
                    .unwrap_or("Window closed before its first frame");
                self.finish_window_launch(
                    requester.as_ref(),
                    LaunchReply::PossiblyStarted(message.into()),
                );
                handled_by_launch = true;
            }
            #[cfg(target_os = "linux")]
            if let Some(dnd) = &mut self.wayland_tab_drag {
                dnd.cancel_from(address);
            }
            self.clear_desktop_tab_drag(id);
            if self.drop_slot_window == Some(address) {
                self.drop_slot_window = None;
            }
            let thread_handle = host.render.thread_handle.clone();
            self.recover_transfer_endpoints(address, &mut host);
            drop(host);
            unpark_thread_if_started(&thread_handle);
            self.recover_transfers_to(address);
            self.pending_moves
                .retain(|_, pending| pending.source != address || pending.attachment.is_some());
        }
        if self.last_focused == Some(id) {
            self.last_focused = None;
        }
        if let Err(error) = result {
            warn!("window closed: {error}");
            self.exit_status = ExitCode::FAILURE;
            if !handled_by_launch {
                self.window_failure_diagnostic.get_or_insert(error);
            }
        }
    }

    fn live_window_mut(
        &mut self,
        address: WindowAddress,
    ) -> Option<&mut WindowHost> {
        self.windows
            .get_mut(&address.id)
            .filter(|host| host.render.event_proxy.address == address)
    }

    fn handle_window_lifecycle(
        &mut self,
        event_loop: &ActiveEventLoop,
        address: WindowAddress,
        event: WindowLifecycleEvent,
    ) {
        use WindowLifecycleEvent::*;

        match (event, self.live_window_mut(address)) {
            #[cfg(any(target_os = "macos", test))]
            (QuitWindowApproved, _) => self.approve_quit_window(address),
            #[cfg(any(target_os = "macos", test))]
            (QuitWindowCanceled, _) => {
                if self.cancel_quit(address) {
                    #[cfg(target_os = "macos")]
                    macos_quit::NativeQuit::reply(false);
                }
            }
            (RenderStopped(result), _) => self.renderer_stopped(address, result),
            (LaunchPresented, Some(host)) => {
                host.startup.launch_presented = true;
                self.window_presented(address);
            }
            (OpenWindow(launch), Some(host)) => {
                let proxy = host.render.event_proxy.clone();
                self.prepare_local_window_async(proxy, move |stopped| {
                    prepare_local_window(launch, stopped)
                });
            }
            (MoveTab(tab, destination), Some(_)) => {
                self.begin_tab_move(address, tab, destination.into());
            }
            (DropTab(tab, position), Some(_)) => self.drop_tab(address, tab, position),
            (TabDetached(id, tab), Some(_)) => self.finish_tab_detach(event_loop, address, id, tab),
            (TabAttached { id, activated_at }, Some(_)) => {
                self.finish_tab_attach(address, id, activated_at);
            }
            (PickTabDestination(tab), Some(_)) => self.pick_tab_destination(address, tab),
            (_, None) => {}
        }
    }

    fn renderer_stopped(
        &mut self,
        address: WindowAddress,
        result: Result<(), &'static str>,
    ) {
        if !self.running_renderers.remove(&address) {
            return;
        }
        // A native ID can be reused while a destroyed window's renderer
        // is still finishing. Only close the host for this address.
        if self
            .windows
            .get(&address.id)
            .is_some_and(|host| host.render.event_proxy.address == address)
        {
            self.close_window(address.id, result);
        } else {
            self.recover_transfers_to(address);
            if let Err(error) = result {
                warn!("window renderer stopped: {error}");
                self.exit_status = ExitCode::FAILURE;
                self.window_failure_diagnostic.get_or_insert(error);
            }
        }
    }
}

fn start_window_preparation(
    preparation: WindowPreparation,
    start_time: Instant,
    deadline: Instant,
    canceled: impl Fn() -> bool + Send + 'static,
    events: WindowEventSender,
    prepare: impl FnOnce(&dyn Fn() -> bool) -> io::Result<PreparedWindow> + Send + 'static,
) -> io::Result<()> {
    thread::Builder::new()
        .name("window-prepare".into())
        .spawn(move || {
            let stopped = || Instant::now() >= deadline || canceled();
            if stopped() {
                return;
            }
            let prepared = match catch_unwind(AssertUnwindSafe(|| prepare(&stopped))) {
                Ok(result) => result
                    .map(Box::new)
                    .map_err(|error| LaunchReply::Failed(error.to_string())),
                Err(_) => Err(LaunchReply::Failed("window preparation failed".into())),
            };
            if !stopped() {
                events.send(AppEvent::LaunchPrepared(preparation, start_time, prepared));
            }
        })?;
    Ok(())
}

fn expired_launch(
    requester: Option<&WindowRequester>,
    now: Instant,
) -> Option<LaunchId> {
    requester
        .and_then(WindowRequester::broker)
        .filter(|id| now >= id.deadline)
}

fn show_pending_toast<'a>(
    windows: impl Iterator<Item = &'a mut WindowHost>,
    last_focused: Option<WindowId>,
    recording_warnings: &mut VecDeque<String>,
) -> Option<Instant> {
    let host = windows
        .filter(|host| host.modals.toast_deadline.is_none())
        .max_by_key(|host| {
            let address = host.render.event_proxy.address;
            (Some(address.id) == last_focused, address.generation)
        })?;
    let message = recording_warnings
        .pop_front()
        .or_else(crate::take_log_toast)?;
    let _ = host.handle_message(WindowMessage::ShowToast(message));
    host.modals.toast_deadline
}

#[cfg(any(target_os = "macos", test))]
enum Quit {
    Reviewing {
        current: Option<WindowAddress>,
        approved: VecDeque<WindowAddress>,
    },
    Closing {
        current: Option<WindowAddress>,
        remaining: VecDeque<WindowAddress>,
    },
    Finishing,
}

impl ApplicationHandler<AppEvent> for AppHost {
    fn resumed(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        #[cfg(target_os = "linux")]
        if self.initial_launch.is_some() {
            self.wayland_tab_drag = wayland_tab_drag::WaylandTabDrag::new(event_loop);
            self.wayland_lock_keys = lock_keys::WaylandLockKeys::new(event_loop);
        }
        if let Some(launch) = self.initial_launch.take() {
            #[cfg(any(windows, target_os = "linux"))]
            let prepared = prepare_forwarded_window(launch);
            #[cfg(windows)]
            let prepared = if let Some(command) = self.initial_cmd.take() {
                PreparedWindow {
                    command: Some(Some(LaunchCommand::Cmd(command))),
                    ..prepared
                }
            } else {
                prepared
            };
            #[cfg(not(any(windows, target_os = "linux")))]
            let prepared = prepare_window(
                launch.cwd.map(PathBuf::from),
                WindowStart::Session(launch.command.map(LaunchCommand::Argv)),
                None,
                launch.umask,
            );
            self.begin_window_launch(event_loop, prepared, None, self.start_time);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: WindowEvent,
    ) {
        if let Some(pending) = self.configuring_windows.get_mut(&id) {
            match event {
                WindowEvent::Focused(_)
                | WindowEvent::ModifiersChanged(_)
                | WindowEvent::KeyboardInput { .. }
                | WindowEvent::Ime(_)
                | WindowEvent::Occluded(_) => pending.input_events.push(event),
                WindowEvent::CursorMoved { position, .. } => pending.pointer = Some(position),
                WindowEvent::CursorLeft { .. } => pending.pointer = None,
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    if pending.spawning.is_some() {
                        pending.input_events.push(event);
                    } else {
                        pending.scale_factor = Some(scale_factor);
                        pending.deadline =
                            (Instant::now() + CONFIGURE_SETTLE_TIME).min(pending.latest);
                    }
                }
                WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                    if pending.spawning.is_some() {
                        pending.input_events.push(event);
                    } else if size != pending.size {
                        pending.size = size;
                        pending.deadline =
                            (Instant::now() + CONFIGURE_SETTLE_TIME).min(pending.latest);
                    }
                }
                WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                    let pending = self.configuring_windows.remove(&id).unwrap();
                    self.cancel_window_launch(
                        pending.requester.as_ref(),
                        pending
                            .spawning
                            .as_ref()
                            .map(|setup| setup.canceled.as_ref()),
                    );
                }
                _ => {}
            }
            return;
        }
        #[cfg(target_os = "linux")]
        self.dispatch_wayland_tab_drag();
        #[cfg(target_os = "linux")]
        if self.handle_wayland_drag_input(id, &event) {
            return;
        }
        let Some(host) = self.windows.get(&id) else {
            return;
        };
        let overlapping_bar = match &event {
            WindowEvent::CursorMoved { position, .. } => {
                self.overlapping_tab_bar(id, (*position).into())
            }
            WindowEvent::MouseInput {
                state: winit::event::ElementState::Released,
                button: winit::event::MouseButton::Left,
                ..
            } => self.overlapping_tab_bar(id, host.mouse.pos),
            _ => None,
        };
        match event {
            WindowEvent::Focused(true) => self.last_focused = Some(id),
            WindowEvent::Destroyed => {
                self.close_window(id, Ok(()));
                return;
            }
            _ => {}
        }
        let moved = matches!(event, WindowEvent::CursorMoved { .. });
        let host = self.windows.get_mut(&id).unwrap();
        if matches!(
            event,
            WindowEvent::Focused(true) | WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_)
        ) && let Some(window) = host.window.as_deref()
        {
            let keys = lock_keys::native(window);
            #[cfg(target_os = "linux")]
            let keys = self
                .wayland_lock_keys
                .as_mut()
                .map_or(keys, |keyboard| keyboard.read(window));
            host.keyboard.lock_keys = keys;
        }
        host.handle_window_event(event, overlapping_bar.is_some());
        #[cfg(target_os = "linux")]
        if moved {
            self.maybe_start_wayland_tab_drag(id);
        }
        if moved {
            self.update_desktop_tab_drag(event_loop, id, overlapping_bar);
        } else if self
            .desktop_tab_drag
            .as_ref()
            .is_some_and(|drag| drag.source.id == id)
            && self.windows[&id]
                .render
                .input_state
                .lock()
                .tab_drag
                .is_none()
        {
            self.clear_desktop_tab_drag(id);
        }
    }

    fn user_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: AppEvent,
    ) {
        match event {
            #[cfg(target_os = "macos")]
            AppEvent::QuitRequested => {
                let mtm = objc2::MainThreadMarker::new().unwrap();
                let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
                if app.isHidden() {
                    app.unhide(None);
                }
                self.request_quit();
            }
            AppEvent::Launch(id, launch) => {
                #[cfg(target_os = "macos")]
                self.advance_quit();
                #[cfg(target_os = "macos")]
                if self.quit_committed() {
                    self.reply_to_window_request(&WindowRequester::Broker(id), LaunchReply::Retry);
                    return;
                }
                let requester = WindowRequester::Broker(id);
                if self.advance_window_launch(
                    Some(&requester),
                    LaunchStage::Queued,
                    LaunchStage::Preparing,
                ) {
                    match start_window_preparation(
                        WindowPreparation::Broker(id),
                        Instant::now(),
                        id.deadline,
                        || false,
                        self.proxy.clone(),
                        move |_| Ok(prepare_forwarded_window(launch)),
                    ) {
                        Ok(()) => {
                            self.preparing_launches.insert(id);
                        }
                        Err(error) => self.reply_to_window_request(
                            &requester,
                            LaunchReply::Failed(error.to_string()),
                        ),
                    }
                }
            }
            AppEvent::LaunchPrepared(preparation, start_time, prepared) => {
                #[cfg(target_os = "macos")]
                self.advance_quit();
                let requester = match preparation {
                    WindowPreparation::Broker(id) if self.preparing_launches.remove(&id) => {
                        WindowRequester::Broker(id)
                    }
                    WindowPreparation::Local(id) => {
                        let Some(requester) = self.finish_local_preparation(id, Instant::now())
                        else {
                            return;
                        };
                        requester
                    }
                    _ => return,
                };
                if self.advance_window_launch(
                    Some(&requester),
                    LaunchStage::Preparing,
                    LaunchStage::Configuring,
                ) {
                    match prepared {
                        Ok(prepared) => self.begin_window_launch(
                            event_loop,
                            *prepared,
                            Some(requester),
                            start_time,
                        ),
                        Err(reply) => self.reply_to_window_request(&requester, reply),
                    }
                }
            }
            AppEvent::SessionPrepared(address, spawned) => {
                #[cfg(target_os = "macos")]
                self.advance_quit();
                let Some(setup) = self
                    .configuring_windows
                    .get(&address.id)
                    .and_then(|pending| pending.spawning.as_ref())
                    .filter(|setup| setup.address == address)
                else {
                    return;
                };
                let now = Instant::now();
                let expired = setup.expired(now);
                let pending = self.configuring_windows.remove(&address.id).unwrap();
                if expired {
                    self.finish_expired_session(
                        pending.spawning.as_ref().unwrap(),
                        pending.requester.as_ref(),
                        now,
                    );
                    return;
                }
                let requester = pending.requester.clone();
                if self.advance_window_launch(
                    requester.as_ref(),
                    LaunchStage::StartingSession,
                    LaunchStage::Presenting,
                ) {
                    match spawned.and_then(|spawned| {
                        self.open_prepared_window(event_loop, pending, address, *spawned)
                    }) {
                        Ok(address) => {
                            self.pending_presentations.insert(address, requester);
                        }
                        Err(reply) => self.finish_window_launch(requester.as_ref(), reply),
                    }
                }
            }
            AppEvent::WindowLifecycle(address, event) => {
                self.handle_window_lifecycle(event_loop, address, event);
            }
            AppEvent::Window(address, message) => {
                if let Some(host) = self.live_window_mut(address)
                    && let Err(error) = host.handle_message(message)
                {
                    self.close_window(address.id, Err(error));
                }
            }
            AppEvent::Tab(id, message) => {
                if let TabMessage::RecordingFinished(result) = &message {
                    for host in self.windows.values_mut() {
                        crate::window_host::settle_close_recording(host, result);
                    }
                    if !matches!(result.end, crate::output_recording::RecordingEnd::Complete) {
                        warn!("{}", crate::window_host::recording_result_message(result));
                    }
                }
                if let Some(host) = self
                    .windows
                    .values_mut()
                    .find(|host| host.input.endpoints.contains_key(&id))
                {
                    host.handle_tab_message(id, message);
                } else if let TabMessage::RecordingFinished(result) = message {
                    let message = crate::window_host::recording_result_message(&result);
                    if matches!(result.end, crate::output_recording::RecordingEnd::Complete) {
                        info!("{message}");
                    } else {
                        self.recording_warnings.push_back(message);
                    }
                }
            }
            AppEvent::ConfigChanged(change) => {
                self.apply_history_config(change);
                for host in self.windows.values() {
                    host.render.config_reload.store(true, Ordering::Release);
                    unpark_thread_if_started(&host.render.thread_handle);
                }
            }
            AppEvent::HistoryChanged => {
                for host in self.windows.values_mut() {
                    host.invalidate_persistent_history();
                }
            }
            AppEvent::PastedBackgroundCleared => {
                for host in self.windows.values_mut() {
                    crate::window_host::send(
                        &mut host.render,
                        RenderEvent::RestoreConfiguredBackground,
                    );
                }
            }
            AppEvent::LogToast => {
                self.show_pending_toast();
            }
        }
    }

    fn about_to_wait(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        #[cfg(target_os = "linux")]
        self.dispatch_wayland_tab_drag();
        #[cfg(target_os = "linux")]
        if let Some(keyboard) = &mut self.wayland_lock_keys {
            keyboard.dispatch();
        }
        #[cfg(target_os = "macos")]
        self.advance_quit();
        let now = Instant::now();
        self.expire_forwarded_windows(now);
        self.expire_local_window_preparations(now);
        self.expire_window_sessions(now);
        let ready: Vec<_> = self
            .configuring_windows
            .iter()
            .filter_map(|(&id, pending)| {
                (pending.spawning.is_none() && pending.deadline <= now).then_some(id)
            })
            .collect();
        for id in ready {
            self.spawn_window_session(id);
        }
        let failed: Vec<_> = self
            .pending_presentations
            .keys()
            .filter_map(|address| {
                let startup = &self.windows.get(&address.id)?.startup;
                presentation_failure(startup).map(|error| (address.id, error))
            })
            .collect();
        for (id, error) in failed {
            self.close_window(id, Err(error));
        }
        self.recover_unpresented_moves();
        let finishing_windows = self.windows_finished();
        let recording_pending = if finishing_windows
            && crate::output_recording::recordings_in_progress()
        {
            // A previously closed tab cannot present the finalization dialog.
            let deadline = self
                .recording_shutdown_deadline
                .get_or_insert(now + Duration::from_secs(2));
            now < *deadline
        } else {
            self.recording_shutdown_deadline = None;
            false
        };
        let clipboard_pending =
            clip41::pending_write_deadline().is_some_and(|at| Instant::now() < at);
        if !finishing_windows {
            self.download_shutdown_deadline = None;
        }
        let download_pending = finishing_windows
            && crate::window_host::download_cleanup_pending(
                &mut self.download_shutdown_deadline,
                now,
            );
        let children_pending = self.local_session_workers.load(Ordering::Acquire) != 0
            || self.forwarded_session_workers.load(Ordering::Acquire) != 0
            || crate::renderer::tab_launch::tab_launch_cleanup_pending()
            || pty_pipe41::child_cleanup_pending()
            || crate::scripting::script_cleanup_pending();
        let child_cleanup_pending = wait_for_child_cleanup(
            &mut self.child_shutdown_deadline,
            finishing_windows,
            children_pending,
            now,
        );
        let cleanup_pending =
            child_cleanup_pending || recording_pending || download_pending || clipboard_pending;
        if finishing_windows
            && !cleanup_pending
            && self.server.as_ref().is_none_or(Server::close_if_idle)
        {
            if self.recording_shutdown_deadline.is_some() {
                warn!("Closing with unfinished recordings; their files may be partial");
            }
            if self.download_shutdown_deadline.is_some() {
                warn!("Closing with an unfinished file save");
            }
            if children_pending {
                warn!("Closing before all child processes could be reaped");
            }
            clip41::shutdown_platform_workers();
            #[cfg(target_os = "macos")]
            if matches!(self.quit, Some(Quit::Finishing)) {
                drop(self.history_writer.borrow_mut().take());
                drop(self.server.take());
                if macos_quit::NativeQuit::reply(true) {
                    return;
                }
            }
            event_loop.exit();
            return;
        }
        #[cfg(target_os = "linux")]
        let focus_deadline = self.check_move_focus(Instant::now());
        let deadline = self.windows.values_mut().filter_map(WindowHost::tick).min();
        #[cfg(target_os = "linux")]
        let deadline = deadline.into_iter().chain(focus_deadline).min();
        let deadline = deadline
            .into_iter()
            .chain(self.show_pending_toast())
            .chain(self.next_forwarded_window_deadline())
            .chain(
                self.preparing_local_windows
                    .values()
                    .map(|pending| pending.deadline),
            )
            .chain(self.configuring_windows.values().map(|pending| {
                pending
                    .spawning
                    .as_ref()
                    .map_or(pending.deadline, |setup| setup.deadline)
            }))
            .min();
        let deadline = deadline
            .into_iter()
            .chain(
                (finishing_windows && cleanup_pending)
                    .then(|| Instant::now() + Duration::from_millis(20)),
            )
            .min();
        #[cfg(target_os = "linux")]
        let deadline = deadline
            .into_iter()
            .chain(
                self.wayland_tab_drag
                    .as_ref()
                    .and_then(wayland_tab_drag::WaylandTabDrag::dispatch_deadline),
            )
            .min();
        event_loop.set_control_flow(deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_reviews_every_window_before_closing_any_and_restarts_after_cancel() {
        let (send, _) = mpsc::channel();
        let mut app = AppHost::new(
            WindowEventSender::Headless(send),
            None,
            None,
            Instant::now(),
        );
        let (first, first_events) = add_quit_test_window(&mut app, 1);
        let (second, second_events) = add_quit_test_window(&mut app, 2);
        app.last_focused = Some(first.id);

        app.request_quit();
        app.advance_quit();
        assert!(matches!(
            first_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        app.approve_quit_window(second);
        app.request_quit();
        app.advance_quit();
        assert!(second_events.try_recv().is_err());

        app.approve_quit_window(first);
        app.advance_quit();
        assert!(matches!(
            second_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        assert!(first_events.try_recv().is_err());
        assert!(!app.cancel_quit(first));
        assert!(app.cancel_quit(second));
        assert_eq!(app.windows.len(), 2);
        assert!(matches!(
            first_events.try_recv(),
            Ok(RenderEvent::CancelQuitWindow)
        ));
        assert!(matches!(
            second_events.try_recv(),
            Ok(RenderEvent::CancelQuitWindow)
        ));
        app.advance_quit();
        assert!(first_events.try_recv().is_err());
        assert!(second_events.try_recv().is_err());

        app.request_quit();
        app.advance_quit();
        assert!(matches!(
            first_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        app.approve_quit_window(first);
        app.advance_quit();
        assert!(matches!(
            second_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        let (third, third_events) = add_quit_test_window(&mut app, 3);
        app.approve_quit_window(second);
        app.advance_quit();
        assert!(matches!(
            third_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        assert!(first_events.try_recv().is_err());
        assert!(second_events.try_recv().is_err());
        app.approve_quit_window(third);
        app.advance_quit();
        assert!(matches!(
            first_events.try_recv(),
            Ok(RenderEvent::CommitQuitWindow)
        ));
        assert!(!app.cancel_quit(first));
        assert!(second_events.try_recv().is_err());
        app.close_window(first.id, Ok(()));
        app.advance_quit();
        assert!(matches!(
            second_events.try_recv(),
            Ok(RenderEvent::CommitQuitWindow)
        ));
        app.close_window(second.id, Ok(()));
        app.advance_quit();
        assert!(matches!(
            third_events.try_recv(),
            Ok(RenderEvent::CommitQuitWindow)
        ));
        app.close_window(third.id, Ok(()));
        app.advance_quit();
        assert!(matches!(app.quit, Some(Quit::Finishing)));
    }

    #[test]
    fn closing_the_last_window_preserves_an_on_time_local_launch() {
        let (events, _) = mpsc::channel();
        let now = Instant::now();
        let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
        let (source, _) = add_quit_test_window(&mut app, 1);
        let requester = app.windows[&source.id].render.event_proxy.clone();
        let canceled = Arc::new(AtomicBool::new(false));
        app.preparing_local_windows.insert(
            0,
            LocalWindowPreparation {
                requester,
                deadline: now + LOCAL_PREPARATION_TIMEOUT,
                canceled: canceled.clone(),
            },
        );

        app.close_window(source.id, Ok(()));
        app.advance_quit();
        app.expire_local_window_preparations(now);
        assert!(!app.windows_finished());
        assert!(!canceled.load(Ordering::Acquire));
        assert!(matches!(
            app.finish_local_preparation(0, now),
            Some(WindowRequester::Local(proxy)) if proxy.address == source
        ));
        assert!(app.finish_local_preparation(0, now).is_none());
    }

    #[test]
    fn an_expired_local_launch_releases_shutdown_and_discards_queued_results() {
        let (events, replies) = mpsc::channel();
        let now = Instant::now();
        let mut app = AppHost::new(WindowEventSender::Headless(events.clone()), None, None, now);
        let requester = WindowProxy::headless(events);
        let canceled = Arc::new(AtomicBool::new(false));
        app.preparing_local_windows.insert(
            0,
            LocalWindowPreparation {
                requester,
                deadline: now,
                canceled: canceled.clone(),
            },
        );
        assert!(!app.windows_finished());

        app.expire_local_window_preparations(now);
        assert!(app.windows_finished());
        assert!(canceled.load(Ordering::Acquire));
        assert!(app.finish_local_preparation(0, now).is_none());
        assert!(matches!(
            replies.try_recv(),
            Ok(AppEvent::Window(_, WindowMessage::ShowToast(message)))
                if message.contains("Timed out preparing the window")
        ));
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn native_quit_releases_blocked_preparation_and_the_worker_discards_its_result() {
        let (events, replies) = mpsc::channel();
        let requester = WindowProxy::headless(events.clone());
        let now = Instant::now();
        let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
        let (release, blocked) = mpsc::channel();
        let (started, running) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        app.prepare_local_window_async(requester, move |stopped| {
            started.send(()).unwrap();
            blocked.recv_timeout(timeout).unwrap();
            assert!(stopped());
            Err(io::Error::other("late preparation result"))
        });
        running.recv_timeout(timeout).unwrap();
        app.preparing_launches
            .insert(LaunchId::with_deadline(now + LOCAL_PREPARATION_TIMEOUT));

        app.request_quit();
        app.advance_quit();
        assert!(matches!(app.quit, Some(Quit::Finishing)));
        assert!(app.preparing_launches.is_empty());
        assert!(app.windows_finished());
        assert_eq!(app.local_preparation_workers.load(Ordering::Acquire), 1);
        assert!(app.finish_local_preparation(0, now).is_none());
        drop(app);
        release.send(()).unwrap();
        assert!(matches!(
            replies.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    fn add_quit_test_window(
        app: &mut AppHost,
        generation: u64,
    ) -> (WindowAddress, mpsc::Receiver<RenderEvent>) {
        let (mut host, _) = crate::window_host::headless_host();
        let (send, receive) = mpsc::channel();
        let address = WindowAddress {
            id: generation.into(),
            generation,
        };
        host.render.event_proxy.address = address;
        host.render.event_tx = send;
        app.windows.insert(address.id, host);
        (address, receive)
    }

    #[test]
    fn a_launch_waits_for_a_first_frame_and_consumes_presentation_once() {
        let (mut window, replies) = crate::window_host::headless_host();
        let address = window.render.event_proxy.address;
        let now = Instant::now();
        window.startup.software_only = true;
        window.startup.present_failures = 1;
        assert_eq!(presentation_failure(&window.startup), None);
        window.startup.present_failures = crate::window_host::MAX_PRESENT_FAILURES;
        assert!(presentation_failure(&window.startup).is_some());
        window.startup.launch_presented = true;
        assert_eq!(presentation_failure(&window.startup), None);

        window.startup.launch_presented = false;
        window.startup.software_only = false;
        assert_eq!(presentation_failure(&window.startup), None);
        assert!(
            window
                .handle_message(WindowMessage::UseSoftwareRenderer)
                .is_err()
        );

        let proxy = window.render.event_proxy.clone();
        let mut app = AppHost::new(proxy.event_sender(), None, None, now);
        app.windows.insert(address.id, window);
        app.pending_presentations
            .insert(address, Some(WindowRequester::Local(proxy)));
        app.window_presented(address);
        app.window_presented(address);
        app.close_window(address.id, Ok(()));
        assert!(app.pending_presentations.is_empty());
        assert!(
            !replies
                .try_iter()
                .any(|event| matches!(event, AppEvent::Window(_, WindowMessage::ShowToast(_))))
        );
    }

    #[cfg(feature = "hardware-accelerated")]
    #[test]
    fn software_restoration_failure_is_reported_after_the_first_frame() {
        let (mut window, _) = crate::window_host::headless_host();
        let address = window.render.event_proxy.address;
        let mut app = AppHost::new(
            window.render.event_proxy.event_sender(),
            None,
            None,
            Instant::now(),
        );
        app.pending_presentations.insert(address, None);
        window.startup.launch_presented = true;
        app.window_presented(address);
        let result = window.handle_message(WindowMessage::RestoreSoftwareRenderer(Box::new(
            FontSystem::new(None, 14.0, 1),
        )));
        app.windows.insert(address.id, window);
        app.close_window(address.id, result);

        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert_eq!(
            app.window_failure_diagnostic,
            Some("software: cannot restore a drawing surface")
        );
    }

    #[test]
    fn failure_before_the_first_frame_uses_the_launch_reply() {
        let (window, replies) = crate::window_host::headless_host();
        let proxy = window.render.event_proxy.clone();
        let address = proxy.address;
        let mut app = AppHost::new(proxy.event_sender(), None, None, Instant::now());
        app.windows.insert(address.id, window);
        app.pending_presentations
            .insert(address, Some(WindowRequester::Local(proxy)));
        app.close_window(
            address.id,
            Err("software: could not present the first frame"),
        );

        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert!(app.window_failure_diagnostic.is_none());
        assert!(replies.try_iter().any(|event| matches!(
            event,
            AppEvent::Window(_, WindowMessage::ShowToast(message))
                if message.contains("software: could not present the first frame")
        )));
    }

    #[test]
    fn a_late_first_frame_does_not_complete_the_expired_request_or_close_the_window() {
        let (window, _) = crate::window_host::headless_host();
        let address = window.render.event_proxy.address;
        let proxy = window.render.event_proxy.event_sender();
        let before = Instant::now();
        let deadline = before + Duration::from_secs(1);
        let launch = LaunchId::with_deadline(deadline);
        let mut app = AppHost::new(proxy, None, None, before);
        app.windows.insert(address.id, window);
        app.pending_presentations
            .insert(address, Some(WindowRequester::Broker(launch)));

        app.expire_forwarded_windows(before);
        assert_eq!(app.next_forwarded_window_deadline(), Some(deadline));
        app.expire_forwarded_windows(deadline);
        assert!(matches!(
            app.pending_presentations.get(&address),
            Some(None)
        ));
        assert_eq!(app.next_forwarded_window_deadline(), None);
        app.window_presented(address);
        assert!(app.windows.contains_key(&address.id));
        assert!(app.pending_presentations.is_empty());
    }

    #[test]
    fn dismissing_the_initial_window_during_setup_only_fails_an_explicit_command() {
        for (command, expected) in [
            (None, ExitCode::SUCCESS),
            (Some(vec![OsString::from("command")]), ExitCode::FAILURE),
        ] {
            let launch = Launch {
                cwd: None,
                command,
                environment: vec![],
                umask: None,
            };
            for spawning in [false, true] {
                let (events, _) = mpsc::channel();
                let mut app = AppHost::new(
                    WindowEventSender::Headless(events),
                    None,
                    Some(launch.clone()),
                    Instant::now(),
                );
                assert!(app.initial_launch.take().is_some());
                let canceled = AtomicBool::new(false);
                app.cancel_window_launch(None, spawning.then_some(&canceled));
                assert_eq!(app.exit_status, expected);
                assert_eq!(canceled.load(Ordering::Acquire), spawning);
            }
        }
    }

    #[test]
    fn session_setup_uses_a_fresh_local_deadline_and_keeps_the_forwarded_deadline() {
        let started = Instant::now();
        let prepared = started + LOCAL_PREPARATION_TIMEOUT - Duration::from_millis(1);
        let address = WindowAddress {
            id: WindowId::dummy(),
            generation: 0,
        };
        let setup = SessionSetup::new(address, None, prepared);
        assert!(!setup.expired(started + LOCAL_PREPARATION_TIMEOUT));
        assert!(setup.expired(prepared + LOCAL_SESSION_SETUP_TIMEOUT));

        let forwarded_deadline = prepared + Duration::from_millis(10);
        let forwarded = LaunchId::with_deadline(forwarded_deadline);
        let setup = SessionSetup::new(address, Some(forwarded), prepared);
        assert!(!setup.expired(prepared));
        assert!(setup.expired(forwarded_deadline));
    }

    #[test]
    fn local_session_timeout_cancels_the_worker_and_reports_the_possible_start() {
        let (events, replies) = mpsc::channel();
        let now = Instant::now();
        let mut app = AppHost::new(WindowEventSender::Headless(events.clone()), None, None, now);
        let requester = WindowProxy::headless(events);
        let setup = SessionSetup::new(requester.address, None, now);
        app.finish_expired_session(
            &setup,
            Some(&WindowRequester::Local(requester)),
            setup.deadline,
        );
        assert!(setup.canceled.load(Ordering::Acquire));
        assert!(matches!(
            replies.try_recv(),
            Ok(AppEvent::Window(_, WindowMessage::ShowToast(message)))
                if message.contains("shell may have started")
                    && message.contains("Timed out during session setup")
        ));
        assert_eq!(app.exit_status, ExitCode::SUCCESS);
        app.finish_expired_session(&setup, None, setup.deadline);
        assert_eq!(app.exit_status, ExitCode::FAILURE);
    }

    #[test]
    fn a_session_worker_queued_past_the_setup_deadline_never_spawns() {
        let (events, replies) = mpsc::channel();
        let (spawned, entered) = mpsc::channel();
        let address = WindowAddress {
            id: WindowId::dummy(),
            generation: 0,
        };
        start_session_worker(
            address,
            Arc::default(),
            Instant::now(),
            WindowEventSender::Headless(events),
            &Arc::default(),
            move || {
                spawned.send(()).unwrap();
                Err(LaunchReply::Failed("test worker".into()))
            },
        )
        .unwrap();
        assert_eq!(
            entered.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(matches!(
            replies.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn a_canceled_session_worker_discards_its_late_result() {
        let (events, replies) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (started, running) = mpsc::channel();
        let canceled = Arc::<AtomicBool>::default();
        let timeout = Duration::from_secs(5);
        start_session_worker(
            WindowAddress {
                id: WindowId::dummy(),
                generation: 0,
            },
            canceled.clone(),
            Instant::now() + LOCAL_SESSION_SETUP_TIMEOUT,
            WindowEventSender::Headless(events),
            &Arc::default(),
            move || {
                started.send(()).unwrap();
                blocked.recv_timeout(timeout).unwrap();
                Err(LaunchReply::Failed("late session result".into()))
            },
        )
        .unwrap();
        running.recv_timeout(timeout).unwrap();
        canceled.store(true, Ordering::Release);
        release.send(()).unwrap();
        assert!(matches!(
            replies.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_blocked_session_worker_does_not_hold_input_in_another_window() {
        use crate::window_host::headless_host;
        use crate::window_host::read_pty_until;
        use crate::window_host::test_pty;

        let (mut open_window, _) = headless_host();
        let id = TabId(1);
        let (endpoint, _pty, mut reader) = test_pty(
            id,
            terminal41::test_support::TestTerm::new_80x24().inner,
            "stty raw -echo; printf ready; exec cat",
        );
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        open_window.input.endpoints.insert(id, endpoint);
        open_window.input.active_tab = Some(id);
        let address = WindowAddress {
            generation: 1,
            ..open_window.render.event_proxy.address
        };
        let (release, blocked) = mpsc::channel();
        let (started, running) = mpsc::channel();
        let (events, replies) = mpsc::channel();
        start_session_worker(
            address,
            Arc::default(),
            Instant::now() + LOCAL_SESSION_SETUP_TIMEOUT,
            WindowEventSender::Headless(events),
            &Arc::default(),
            move || {
                started.send(()).unwrap();
                blocked.recv_timeout(timeout).unwrap();
                Err(LaunchReply::Failed("injected PTY failure".into()))
            },
        )
        .unwrap();
        running.recv_timeout(timeout).unwrap();
        crate::window_host::input::handle_ime_commit(&mut open_window, "x");
        assert_eq!(read_pty_until(&mut reader, b"x", timeout), b"x");
        assert!(matches!(replies.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release.send(()).unwrap();
        assert!(matches!(
            replies.recv_timeout(timeout).unwrap(),
            AppEvent::SessionPrepared(result_address, Err(LaunchReply::Failed(_))) if result_address == address
        ));
    }

    #[test]
    fn software_surface_failure_reports_whether_the_child_started() {
        let fail = || Err("injected presenter failure".to_owned());
        assert!(
            matches!(check_launch_surface(fail(), false, false), Err(LaunchReply::Failed(message)) if message.contains("presenter"))
        );
        assert!(
            matches!(check_launch_surface(fail(), false, true), Err(LaunchReply::PossiblyStarted(message)) if message.contains("presenter"))
        );
        assert!(check_launch_surface(fail(), true, false).is_ok());
    }

    #[test]
    fn unfinished_child_cleanup_cannot_extend_the_shutdown_deadline() {
        let mut deadline = None;
        let now = Instant::now();
        assert!(wait_for_child_cleanup(&mut deadline, true, true, now));
        assert!(wait_for_child_cleanup(
            &mut deadline,
            true,
            true,
            now + Duration::from_secs(1)
        ));
        assert!(!wait_for_child_cleanup(
            &mut deadline,
            true,
            true,
            now + Duration::from_secs(2)
        ));
        assert!(!wait_for_child_cleanup(
            &mut deadline,
            false,
            true,
            now + Duration::from_secs(3)
        ));
        assert!(deadline.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn preparing_a_forwarded_window_does_not_start_its_command() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let prepared = prepare_forwarded_window(Launch {
            cwd: Some(dir.path().as_os_str().to_owned()),
            command: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf started > started".into(),
            ]),
            environment: Vec::new(),
            umask: Some(0o077),
        });
        assert_eq!(prepared.umask, Some(0o077));
        assert!(prepared.command.flatten().is_some());
        assert!(!marker.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_environment_keeps_the_wayland_display_but_not_the_inherited_socket() {
        let prepared = prepare_forwarded_window(Launch {
            cwd: None,
            command: None,
            environment: vec![
                ("WAYLAND_SOCKET".into(), "42".into()),
                ("WAYLAND_DISPLAY".into(), "wayland-2".into()),
            ],
            umask: None,
        });
        assert_eq!(
            prepared.environment.unwrap().as_ref(),
            &[(
                OsString::from("WAYLAND_DISPLAY"),
                OsString::from("wayland-2")
            )]
        );
    }

    #[cfg(unix)]
    #[test]
    fn forwarded_sessions_create_files_with_their_requesting_launchers_mask() {
        use std::os::unix::fs::PermissionsExt;

        fn wait_for_exit(route: &session::SessionRoute) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !route.exited.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "forwarded child did not exit");
                thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        for (umask, mode) in [(0o022, 0o644), (0o077, 0o600)] {
            let command = |path: &std::path::Path| {
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf ok > \"$1\"".into(),
                    "sh".into(),
                    path.as_os_str().to_owned(),
                ]
            };
            let forwarded_path = dir.path().join(format!("forwarded-{umask:o}"));
            let mut prepared = prepare_forwarded_window(Launch {
                cwd: Some(dir.path().as_os_str().to_owned()),
                command: Some(command(&forwarded_path)),
                environment: Vec::new(),
                umask: Some(umask),
            });
            prepared
                .render_thread_handle
                .set(thread::current())
                .unwrap();
            let (send, _events) = mpsc::channel();
            let send = WindowEventSender::Headless(send);
            let session = spawn_prepared_session(&mut prepared, (80, 24), send.clone())
                .unwrap()
                .unwrap();
            wait_for_exit(&session.tab.route);
            let (mut host, requests) = crate::window_host::headless_host();
            let id = session.tab.id;
            host.input.endpoints.insert(id, session.endpoint);
            host.input.active_tab = Some(id);
            assert!(crate::window_host::input::run_local_action(
                &mut host,
                config41::keybindings::Action::OpenWindow,
                id,
            ));
            let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(launch)) =
                requests.try_recv().unwrap()
            else {
                panic!("expected follow-up window launch");
            };
            let mut follow_up = prepare_local_window(launch, &|| false).unwrap();
            follow_up
                .render_thread_handle
                .set(thread::current())
                .unwrap();
            // Use a one-shot shell to check the file mode without sending
            // interactive input.
            let follow_up_path = dir.path().join(format!("follow-up-{umask:o}"));
            follow_up.command = Some(Some(LaunchCommand::Argv(command(&follow_up_path))));
            let follow_up = spawn_prepared_session(&mut follow_up, (80, 24), send)
                .unwrap()
                .unwrap();
            wait_for_exit(&follow_up.tab.route);
            for path in [forwarded_path, follow_up_path] {
                assert_eq!(
                    std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    mode
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn prepared_sessions_apply_current_permissions_before_processing_output() {
        let mut prepared = prepare_window(
            None,
            WindowStart::Session(Some(LaunchCommand::Argv(vec!["/bin/cat".into()]))),
            None,
            None,
        );
        let mut permitted = config41::Config::default();
        permitted.feature_permissions.macros = config41::ProgramAllowlist::AllowAll;
        permitted.script_permissions.insert(
            "status".into(),
            config41::ScriptPermissions {
                shell: true,
                ..Default::default()
            },
        );
        prepared.reconcile_config(permitted);
        assert_eq!(
            prepared.config.feature_permissions.macros,
            config41::ProgramAllowlist::AllowAll
        );
        let (send, _events) = mpsc::channel();
        let session =
            spawn_prepared_session(&mut prepared, (80, 24), WindowEventSender::Headless(send))
                .unwrap()
                .unwrap();
        assert!(session.tab.terminal.lock().macro_feature_enabled());

        prepared.reconcile_config(config41::Config::default());
        assert_eq!(
            prepared.config.feature_permissions.macros,
            config41::ProgramAllowlist::DenyAll
        );
        assert!(prepared.config.script_permissions.is_empty());
    }

    #[test]
    fn a_destroyed_windows_renderer_can_fail_without_closing_its_replacement() {
        let (send, _) = mpsc::channel();
        let mut app = AppHost::new(
            WindowEventSender::Headless(send),
            None,
            None,
            Instant::now(),
        );
        let id = WindowId::dummy();
        let old = WindowAddress { id, generation: 0 };
        let replacement = WindowAddress { id, generation: 1 };
        let mut host = crate::window_host::headless_host().0;
        app.running_renderers.insert(old);
        app.windows
            .insert(id, crate::window_host::headless_host().0);
        app.close_window(id, Ok(()));
        host.render.event_proxy.address = replacement;
        app.running_renderers.insert(replacement);
        app.windows.insert(id, host);

        app.renderer_stopped(old, Err("renderer failed"));
        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert_eq!(app.window_failure_diagnostic, Some("renderer failed"));
        assert!(app.windows[&id].render.event_proxy.address == replacement);
        assert!(app.running_renderers.contains(&replacement));
    }

    #[test]
    fn pending_recording_warning_waits_for_the_current_toast() {
        let (mut host, _) = crate::window_host::headless_host();
        host.handle_message(WindowMessage::ShowToast("already visible".to_owned()))
            .unwrap();
        let mut pending = VecDeque::from(["Partial recording: session.rec".to_owned()]);
        assert!(show_pending_toast(std::iter::once(&mut host), None, &mut pending).is_none());
        assert_eq!(pending.len(), 1);

        host.modals.toast_deadline = Some(Instant::now());
        host.tick();
        assert!(show_pending_toast(std::iter::once(&mut host), None, &mut pending).is_some());
        assert!(pending.is_empty());
        let state = host.render.input_state.lock();
        assert_eq!(
            state.toast.as_ref().unwrap().text,
            "Partial recording: session.rec"
        );
    }
}

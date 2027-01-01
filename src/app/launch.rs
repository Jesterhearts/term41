pub(super) struct LaunchState {
    next_window_preparation: u64,
    pub(super) preparing_local_windows: HashMap<u64, LocalWindowPreparation>,
    local_preparation_workers: Arc<BoundedSlots>,
    pub(super) preparing_launches: HashMap<LaunchId, PreparationDeadline>,
    pub(super) broker_preparation_workers: Arc<BoundedSlots>,
    pub(super) pending_windows: HashMap<WindowId, PendingWindow>,
    pub(super) pending_presentations: HashMap<WindowAddress, PendingPresentation>,
    pub(super) local_session_workers: Arc<BoundedSlots>,
    pub(super) forwarded_session_workers: Arc<BoundedSlots>,
    pub(super) initial_launch: Option<InitialLaunch>,
    pub(super) initial_command_requested: bool,
    #[cfg(test)]
    local_preparation_pause: Option<PreparationPause>,
}

mod assemble;
mod pending;
mod sizing;
mod startup_input;

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::PathBuf;
#[cfg(test)]
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc;
#[cfg(test)]
use std::thread;
use std::time::Duration;
use std::time::Instant;

pub(super) use assemble::assemble_window;
use font41::FontSystem;
pub(super) use pending::LaunchNotice;
pub(super) use pending::PendingSurface;
pub(super) use pending::PendingWindow;
#[cfg(test)]
use pending::SessionSetup;
#[cfg(test)]
use pending::SettledWindow;
use pending::StartingShell;
#[cfg(test)]
use pending::WindowLaunchPhase;
use pending::WindowWorkerLifetime;
pub(super) use pending::advance_window_launch;
pub(super) use pending::finish_window_launch;
pub(super) use pending::settle_transfer_window;
#[cfg(test)]
pub(in crate::app) use pending::spawn_prepared_session;
#[cfg(test)]
use pending::start_session_worker;
#[cfg(test)]
use pending::start_shell;
#[cfg(test)]
use pending::start_shell_worker;
use pty_pipe41::LaunchCommand;
use runtime41::BoundedSlots;
pub(super) use startup_input::StartupInput;
#[cfg(test)]
use winit::dpi::PhysicalSize;
#[cfg(test)]
use winit::event::Ime;
#[cfg(test)]
use winit::event::WindowEvent;
#[cfg(target_os = "linux")]
use winit::event_loop::ActiveEventLoop;
#[cfg(target_os = "linux")]
use winit::platform::wayland::ActiveEventLoopExtWayland;
use winit::window::WindowId;

#[cfg(test)]
use self::sizing::ConfigureWait;
#[cfg(test)]
use self::sizing::WindowConfiguration;
#[cfg(test)]
use super::AppHost;
#[cfg(test)]
use super::CapturedWindowEvent;
use super::InitialLaunch;
use crate::app_events::AppEvent;
#[cfg(target_os = "linux")]
use crate::app_events::DesktopActivation;
use crate::app_events::PreparedWindow;
#[cfg(test)]
use crate::app_events::SpawnedSession;
use crate::app_events::WindowAddress;
use crate::app_events::WindowEventSender;
use crate::app_events::WindowGeometryOverride;
#[cfg(test)]
use crate::app_events::WindowLifecycleEvent;
use crate::app_events::WindowPosition;
use crate::app_events::WindowPreparation;
use crate::app_events::WindowProxy;
use crate::app_events::WindowSetup;
use crate::app_events::WindowStart;
use crate::instance::LaunchId;
use crate::instance::ShellLaunch;
use crate::renderer::startup_background::StartupWallpaper;
use crate::session;
use crate::session::LaunchEnvironment;
use crate::session::LaunchFailure;
#[cfg(test)]
use crate::session::SessionSpawnGuard;
use crate::window_host::SessionLaunchData;
use crate::window_host::TabId;
#[cfg(all(test, feature = "hardware-accelerated"))]
use crate::window_host::WindowMessage;

pub(super) enum WindowRequester {
    Broker(LaunchId),
    Local(WindowProxy),
    Workspace {
        restore_id: u64,
        requester: Option<WindowProxy>,
    },
}

impl WindowRequester {
    fn broker(&self) -> Option<LaunchId> {
        match self {
            Self::Broker(id) => Some(*id),
            Self::Local(_) | Self::Workspace { .. } => None,
        }
    }
}

pub(in crate::app) enum PendingPresentation {
    Initial,
    Requested(WindowRequester),
    ExpiredBroker,
}

impl PendingPresentation {
    fn broker(&self) -> Option<LaunchId> {
        match self {
            Self::Requested(requester) => requester.broker(),
            Self::Initial | Self::ExpiredBroker => None,
        }
    }
}

impl WindowStart {
    fn from_command(command: Option<LaunchCommand>) -> Self {
        command.map_or(Self::Shell, Self::Command)
    }

    fn needs_session(&self) -> bool {
        matches!(self, Self::Shell | Self::Command(_) | Self::Workspace(_))
    }

    fn position(&self) -> Option<WindowPosition> {
        match self {
            Self::Transfer { position, .. } => *position,
            Self::Shell | Self::Command(_) | Self::Workspace(_) => None,
        }
    }
}

#[cfg(target_os = "linux")]
impl DesktopActivation {
    fn take_from(environment: &mut Vec<(OsString, OsString)>) -> Self {
        let mut tokens = Self::default();
        environment.retain(|(key, value)| {
            let slot = match key.to_str() {
                Some("WAYLAND_SOCKET") => return false,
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
        let token = if event_loop.is_wayland() {
            self.wayland
        } else {
            self.x11
        };
        token.map(winit::window::ActivationToken::from_raw)
    }
}

impl WindowSetup {
    fn reconcile_config(
        &mut self,
        mut current: Arc<config41::Config>,
    ) -> bool {
        self.geometry_override.apply(&mut current);
        let fonts_changed = current.fonts != self.config.fonts
            || current.font_size != self.config.font_size
            || current.font_supersampling != self.config.font_supersampling;
        if fonts_changed {
            self.font_system.reload(
                current.fonts.clone(),
                current.font_size,
                current.font_supersampling,
            );
        }
        self.config = current;
        fonts_changed
    }

    fn reconcile_window_config(
        &mut self,
        mut current: Arc<config41::Config>,
        native_scale: f64,
    ) -> bool {
        // A reload during font discovery must not change an existing window's
        // target.
        if current.dimensions.grid() != self.config.dimensions.grid()
            || current.fullscreen != self.config.fullscreen
        {
            let current = Arc::make_mut(&mut current);
            current.dimensions = self.config.dimensions;
            current.fullscreen = self.config.fullscreen;
        }
        let fonts_changed = self.reconcile_config(current);
        let scale = self.config.dpi_scale.unwrap_or(native_scale as f32);
        self.font_system.set_scale_factor(scale);
        fonts_changed
    }
}

pub(super) const LOCAL_PREPARATION_TIMEOUT: Duration = Duration::from_secs(10);
const LOCAL_SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LOCAL_PREPARATION_WORKERS: usize = 8;
const MAX_BROKER_PREPARATION_WORKERS: usize = 8;
const MAX_SESSION_WORKERS_PER_ORIGIN: usize = 8;
const PREPARATION_WORKERS_BUSY: &str = "Too many window preparations are still running";

pub(super) fn report_initial_launch_failure(
    mut diagnostic: impl io::Write,
    failure: LaunchFailure,
) {
    let error = failure.user_message();
    let _ = writeln!(diagnostic, "term41: failed to open initial window: {error}");
}

fn check_launch_surface(
    software_result: Result<(), String>,
    hardware_available: bool,
    child_started: bool,
) -> Result<(), LaunchFailure> {
    if hardware_available {
        return Ok(());
    }
    software_result.map_err(|error| LaunchFailure::classify(error, child_started))
}

fn prepare_window(
    cwd: Option<PathBuf>,
    start: WindowStart,
    environment: Option<LaunchEnvironment>,
    umask: Option<u16>,
    events: WindowEventSender,
) -> PreparedWindow {
    // Keep filesystem wallpaper discovery off every window launch critical path
    // so a slow data directory or busy wallpaper lock never delays or times out
    // window creation or tab transfers.
    crate::renderer::pasted_background::spawn_discover_pasted_background(events.clone());
    let mut config = config41::config();
    let geometry_override = match &start {
        WindowStart::Workspace(plan) => WindowGeometryOverride {
            dimensions: plan.dimensions,
            fullscreen: Some(plan.fullscreen),
        },
        WindowStart::Shell | WindowStart::Command(_) | WindowStart::Transfer { .. } => {
            WindowGeometryOverride::default()
        }
    };
    geometry_override.apply(&mut config);
    let wallpaper = StartupWallpaper::new(&config, events);
    let font_system = tracing::debug_span!("init_font_system").in_scope(|| {
        FontSystem::new(
            config.fonts.clone(),
            config.font_size,
            config.font_supersampling,
        )
    });
    let render_thread_handle = Arc::default();
    let (tab_id, view_id) = match &start {
        WindowStart::Transfer { id, .. } => (*id, session::next_view_id()),
        WindowStart::Workspace(plan) => (
            plan.splits
                .tabs()
                .first()
                .map_or_else(session::next_tab_id, |tab| tab.tab_id),
            plan.active_pane,
        ),
        WindowStart::Shell | WindowStart::Command(_) => {
            (session::next_tab_id(), session::next_view_id())
        }
    };
    PreparedWindow {
        window: WindowSetup {
            wallpaper: Some(wallpaper),
            cwd,
            environment,
            umask,
            config,
            geometry_override,
            font_system,
            render_thread_handle,
            tab_id,
            view_id,
            #[cfg(target_os = "linux")]
            activation: DesktopActivation::default(),
        },
        start,
    }
}

fn prepare_forwarded_window(
    launch: ShellLaunch,
    events: WindowEventSender,
) -> PreparedWindow {
    prepare_window_with_environment(
        launch.cwd.map(PathBuf::from),
        WindowStart::Shell,
        launch.environment,
        launch.umask,
        events,
    )
}

fn prepare_window_with_environment(
    cwd: Option<PathBuf>,
    start: WindowStart,
    environment: Vec<(OsString, OsString)>,
    umask: Option<u16>,
    events: WindowEventSender,
) -> PreparedWindow {
    #[cfg(target_os = "linux")]
    let mut environment = environment;
    #[cfg(target_os = "linux")]
    let activation = DesktopActivation::take_from(&mut environment);
    #[cfg(windows)]
    let cwd = cwd.or_else(|| {
        utils41::lookup_env(&environment, "USERPROFILE")
            .map(PathBuf::from)
            .filter(|dir| dir.is_dir())
            .or_else(dirs::home_dir)
    });
    let prepared = prepare_window(cwd, start, Some(environment.into()), umask, events);
    #[cfg(target_os = "linux")]
    let prepared = {
        let mut prepared = prepared;
        prepared.window.activation = activation;
        prepared
    };
    prepared
}

pub(super) struct StartupLaunchContext {
    pub(super) cwd: Option<PathBuf>,
    pub(super) environment: Option<LaunchEnvironment>,
    pub(super) umask: Option<u16>,
    #[cfg(target_os = "linux")]
    pub(super) activation: Option<DesktopActivation>,
}

pub(super) fn prepare_startup_launch_context(launch: &InitialLaunch) -> StartupLaunchContext {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let mut environment = launch.environment.clone().unwrap_or_default();
        #[cfg(target_os = "linux")]
        let activation = Some(DesktopActivation::take_from(&mut environment));
        #[cfg(windows)]
        let cwd = launch.cwd.clone().or_else(|| {
            utils41::lookup_env(&environment, "USERPROFILE")
                .map(PathBuf::from)
                .filter(|dir| dir.is_dir())
                .or_else(dirs::home_dir)
        });
        #[cfg(not(windows))]
        let cwd = launch.cwd.clone();
        StartupLaunchContext {
            cwd,
            environment: Some(environment.into()),
            umask: launch.umask,
            #[cfg(target_os = "linux")]
            activation,
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        StartupLaunchContext {
            cwd: launch.cwd.clone(),
            environment: None,
            umask: launch.umask,
        }
    }
}

pub(super) fn prepare_initial_window(
    launch: InitialLaunch,
    events: WindowEventSender,
) -> PreparedWindow {
    #[cfg(any(windows, target_os = "linux"))]
    {
        prepare_window_with_environment(
            launch.cwd,
            WindowStart::from_command(launch.command),
            launch.environment.unwrap_or_default(),
            launch.umask,
            events,
        )
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        prepare_window(
            launch.cwd,
            WindowStart::from_command(launch.command),
            None,
            launch.umask,
            events,
        )
    }
}

fn prepare_local_window(
    launch: session::SessionLaunch,
    start: WindowStart,
    cancellation: &PreparationCancellation,
    events: WindowEventSender,
) -> io::Result<PreparedWindow> {
    let launch = launch.prepare()?;
    if cancellation.is_stopped() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(prepare_window(
        launch.cwd,
        start,
        launch.environment,
        launch.umask,
        events,
    ))
}

pub(super) fn prepare_workspace_window(
    plan: Box<crate::workspace::WorkspaceWindowPlan>,
    fallback_cwd: Option<PathBuf>,
    environment: Option<LaunchEnvironment>,
    umask: Option<u16>,
    #[cfg(target_os = "linux")] activation: Option<DesktopActivation>,
    events: WindowEventSender,
) -> PreparedWindow {
    #[cfg(target_os = "linux")]
    let mut prepared = prepare_window(
        fallback_cwd,
        WindowStart::Workspace(plan),
        environment,
        umask,
        events,
    );
    #[cfg(target_os = "linux")]
    if let Some(activation) = activation {
        prepared.window.activation = activation;
    }
    #[cfg(not(target_os = "linux"))]
    let prepared = prepare_window(
        fallback_cwd,
        WindowStart::Workspace(plan),
        environment,
        umask,
        events,
    );
    prepared
}

impl LaunchState {
    pub(super) fn new(initial_launch: Option<super::InitialLaunch>) -> Self {
        Self {
            next_window_preparation: 0,
            preparing_local_windows: HashMap::new(),
            local_preparation_workers: Arc::new(runtime41::BoundedSlots::new(
                MAX_LOCAL_PREPARATION_WORKERS,
            )),
            preparing_launches: HashMap::new(),
            broker_preparation_workers: Arc::new(runtime41::BoundedSlots::new(
                MAX_BROKER_PREPARATION_WORKERS,
            )),
            pending_windows: HashMap::new(),
            pending_presentations: HashMap::new(),
            local_session_workers: Arc::new(runtime41::BoundedSlots::new(
                MAX_SESSION_WORKERS_PER_ORIGIN,
            )),
            forwarded_session_workers: Arc::new(runtime41::BoundedSlots::new(
                MAX_SESSION_WORKERS_PER_ORIGIN,
            )),
            initial_command_requested: initial_launch
                .as_ref()
                .is_some_and(|launch| launch.command.is_some()),
            initial_launch,
            #[cfg(test)]
            local_preparation_pause: None,
        }
    }
}

pub(super) struct LocalWindowPreparation {
    pub(super) requester: WindowProxy,
    pub(super) task: PreparationDeadline,
}

pub(super) struct PreparationDeadline {
    cancellation: Arc<PreparationCancellation>,
}

impl PreparationDeadline {
    pub(super) fn new(deadline: Instant) -> Self {
        Self {
            cancellation: Arc::new(PreparationCancellation {
                deadline,
                canceled: AtomicBool::new(false),
            }),
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.cancellation.deadline
    }
}

impl Drop for PreparationDeadline {
    fn drop(&mut self) {
        self.cancellation.canceled.store(true, Ordering::Release);
    }
}

struct PreparationCancellation {
    deadline: Instant,
    canceled: AtomicBool,
}

impl PreparationCancellation {
    fn is_stopped(&self) -> bool {
        Instant::now() >= self.deadline || self.canceled.load(Ordering::Acquire)
    }
}

enum WindowPreparationRequest {
    Broker {
        id: LaunchId,
        launch: ShellLaunch,
    },
    Local {
        id: u64,
        launch: session::SessionLaunch,
    },
    Transfer {
        request: u64,
        tab: TabId,
        position: Option<WindowPosition>,
        launch: SessionLaunchData,
    },
}

impl WindowPreparationRequest {
    fn event_kind(&self) -> WindowPreparation {
        match *self {
            Self::Broker { id, .. } => WindowPreparation::Broker(id),
            Self::Local { id, .. } => WindowPreparation::Local(id),
            Self::Transfer { request, tab, .. } => WindowPreparation::Transfer { tab, request },
        }
    }
}

fn prepare_window_request(
    request: WindowPreparationRequest,
    cancellation: &PreparationCancellation,
    events: WindowEventSender,
) -> io::Result<PreparedWindow> {
    match request {
        WindowPreparationRequest::Broker { launch, .. } => {
            Ok(prepare_forwarded_window(launch, events))
        }
        WindowPreparationRequest::Local { launch, .. } => {
            prepare_local_window(launch, WindowStart::Shell, cancellation, events)
        }
        WindowPreparationRequest::Transfer {
            tab,
            position,
            launch,
            ..
        } => Ok(prepare_window(
            launch.directory,
            WindowStart::Transfer { id: tab, position },
            launch.environment,
            launch.umask,
            events,
        )),
    }
}

#[cfg(test)]
struct PreparationPause {
    started: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

fn start_window_preparation(
    request: WindowPreparationRequest,
    start_time: Instant,
    cancellation: Arc<PreparationCancellation>,
    lifetime: WindowWorkerLifetime,
    events: WindowEventSender,
    #[cfg(test)] pause: Option<PreparationPause>,
) -> io::Result<()> {
    runtime41::spawn_blocking(move || {
        // The request can expire while the worker is blocked. Only the worker
        // can release its slot.
        let _lifetime = lifetime;
        if cancellation.is_stopped() {
            return;
        }
        let preparation = request.event_kind();
        let result = catch_unwind(AssertUnwindSafe(|| {
            #[cfg(test)]
            if let Some(pause) = pause {
                pause.started.send(()).unwrap();
                pause.release.recv_timeout(Duration::from_secs(5)).unwrap();
                if cancellation.is_stopped() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
            }
            prepare_window_request(request, &cancellation, events.clone())
        }));
        let prepared = match result {
            Ok(result) => result
                .map(Box::new)
                .map_err(|error| LaunchFailure::NotStarted(error.to_string())),
            Err(_) => Err(LaunchFailure::NotStarted(
                "window preparation failed".into(),
            )),
        };
        if !cancellation.is_stopped() {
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

#[cfg(test)]
mod tests;

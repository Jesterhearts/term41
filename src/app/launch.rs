use std::collections::HashMap;
#[cfg(any(target_os = "linux", test))]
use std::ffi::OsString;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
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
use winit::dpi::PhysicalSize;
use winit::dpi::Size;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;
use winit::window::WindowId;

use super::AppEvent;
use super::AppHost;
use super::CapturedWindowEvent;
use super::WindowAddress;
use super::WindowEventSender;
use super::WindowLifecycleEvent;
use super::WindowProxy;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use super::tab_drop;
use super::tab_drop::WindowPosition;
use crate::instance::Launch;
use crate::instance::LaunchId;
use crate::instance::LaunchReply;
use crate::instance::LaunchStage;
use crate::renderer::RenderEvent;
use crate::renderer::RenderHost;
use crate::renderer::RenderRestartSettings;
use crate::renderer::compute_gutter_width;
use crate::renderer::startup_background::StartupWallpaper;
use crate::session;
use crate::session::LaunchEnvironment;
use crate::window_host::CommandRuntime;
use crate::window_host::InputRuntime;
use crate::window_host::InputState;
use crate::window_host::KeyboardRuntime;
use crate::window_host::ModalRuntime;
use crate::window_host::MouseRuntime;
use crate::window_host::RenderRuntime;
use crate::window_host::StartupState;
use crate::window_host::TabId;
use crate::window_host::WindowHost;
use crate::window_host::WindowMessage;
use crate::window_host::WindowMetrics;
use crate::window_host::create_window;
use crate::window_host::initial_window_size;

pub(crate) enum WindowPreparation {
    Broker(LaunchId),
    Local(u64),
    Transfer { tab: TabId, request: u64 },
}

pub(super) enum WindowRequester {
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

pub(super) enum PendingPresentation {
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

pub(super) enum WindowStart {
    Session(Option<LaunchCommand>),
    Transfer {
        id: TabId,
        position: Option<WindowPosition>,
    },
}

pub(crate) struct PreparedWindow {
    wallpaper: Option<StartupWallpaper>,
    cwd: Option<PathBuf>,
    environment: Option<LaunchEnvironment>,
    umask: Option<u16>,
    config: config41::Config,
    font_system: FontSystem,
    render_thread_handle: Arc<term41::RenderWake>,
    tab_id: TabId,
    pub(super) position: Option<WindowPosition>,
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

pub(super) struct PendingWindow {
    surface: PendingSurface,
    requester: Option<WindowRequester>,
    phase: WindowLaunchPhase,
}

enum WindowLaunchPhase {
    Configuring(Box<WindowConfiguration>),
    StartingSession(SessionSetup),
}

struct PendingSurface {
    window: Arc<Window>,
    presenter: Option<StartupPresenter>,
    wallpaper: StartupWallpaper,
    render_settings: RenderRestartSettings,
    start_time: Instant,
    size: StartupSize,
    focus_serial: u64,
    input: StartupInput,
}

struct StartupSize {
    current: PhysicalSize<u32>,
    can_fit_fonts: bool,
}

impl StartupSize {
    fn new(
        current: PhysicalSize<u32>,
        requested: PhysicalSize<u32>,
    ) -> Self {
        Self {
            current,
            can_fit_fonts: current == requested,
        }
    }

    fn resize(
        &mut self,
        size: PhysicalSize<u32>,
        font_resize_target: Option<PhysicalSize<u32>>,
    ) -> bool {
        if size == self.current {
            return false;
        }
        self.current = size;
        // Only our own font fit can change the size without disabling fitting.
        // Returning to the launch dimensions does not undo a resize.
        self.can_fit_fonts &= font_resize_target == Some(size);
        true
    }
}

impl PendingSurface {
    fn refresh_wallpaper(
        &mut self,
        config: &config41::Config,
    ) {
        let changed = self.wallpaper.reconcile(config);
        if self.wallpaper.update(self.presenter.as_mut(), changed) {
            self.repaint();
        }
    }

    fn repaint(&mut self) {
        let Some(presenter) = &mut self.presenter else {
            return;
        };
        // With both startup buffers submitted, the first content frame
        // would block until Wayland releases the original buffer.
        if WindowHost::uses_whole_logical_pixels(&self.window)
            && let Err(error) = presenter.recreate_surface(self.window.clone())
        {
            tracing::warn!("Could not replace the startup buffers: {error}");
        }
        if let Err(error) = presenter.present_initial_surface(&self.window) {
            tracing::warn!("Could not repaint the startup surface: {error}");
        }
    }
}

struct WindowConfiguration {
    prepared: PreparedWindow,
    shell: Option<StartingShell>,
    sizing: InitialSizing,
    scale_factor: f64,
    scale_resize: Option<PhysicalSize<u32>>,
    settle_at: Instant,
    settle_by: Instant,
}

enum InitialSizing {
    WaitingForFonts,
    WaitingForResize(PhysicalSize<u32>),
    Complete,
}

impl WindowConfiguration {
    fn new(
        prepared: PreparedWindow,
        sizing: InitialSizing,
        scale_factor: f64,
        now: Instant,
    ) -> Self {
        // Wayland can send the tiled size after the first buffer is mapped.
        // Settle before starting explicit commands or parsing shell output.
        Self {
            prepared,
            shell: None,
            sizing,
            scale_factor,
            scale_resize: None,
            settle_at: now + CONFIGURE_SETTLE_TIME,
            settle_by: now + Duration::from_millis(250),
        }
    }

    fn extend_settle_time(
        &mut self,
        now: Instant,
    ) {
        self.settle_at = (now + CONFIGURE_SETTLE_TIME).min(self.settle_by);
        if matches!(self.sizing, InitialSizing::WaitingForResize(_)) {
            self.sizing = InitialSizing::Complete;
        }
    }

    fn resized(
        &mut self,
        size: PhysicalSize<u32>,
        now: Instant,
    ) {
        let confirmed_scale_resize = self.scale_resize.take() == Some(size);
        // X11 confirms our own resize asynchronously. The window already
        // settled before we requested it, so only other changes need a delay.
        if self.font_resize_target() == Some(size) {
            self.sizing = InitialSizing::Complete;
            self.settle_at = now;
        } else if !confirmed_scale_resize {
            self.extend_settle_time(now);
        }
    }

    fn font_resize_target(&self) -> Option<PhysicalSize<u32>> {
        match self.sizing {
            InitialSizing::WaitingForResize(target) => Some(target),
            _ => None,
        }
    }

    fn scale_changed(
        &mut self,
        surface: &PendingSurface,
        scale_factor: f64,
        mut writer: winit::event::InnerSizeWriter,
        now: Instant,
    ) {
        let current = surface.size.current;
        let scaled = if WindowHost::uses_whole_logical_pixels(&surface.window) {
            current
                .to_logical::<u32>(self.scale_factor)
                .to_physical::<u32>(scale_factor)
        } else {
            current
                .to_logical::<f64>(self.scale_factor)
                .to_physical::<u32>(scale_factor)
        };
        self.scale_factor = scale_factor;
        self.extend_settle_time(now);
        self.scale_resize = None;
        let window = &surface.window;
        if !surface.size.can_fit_fonts || window.is_maximized() || window.fullscreen().is_some() {
            return;
        }
        // On Wayland the new scale can already be in use when we get the
        // callback. Preserve a different size chosen by the compositor.
        let size = window.inner_size();
        if size == current || size == scaled {
            let target = fitted_window_size(&self.prepared, window, scale_factor);
            if writer.request_inner_size(target).is_ok() {
                self.scale_resize = Some(target);
            }
        }
    }

    fn ready(
        &mut self,
        surface: &mut PendingSurface,
        now: Instant,
    ) -> bool {
        if now < self.settle_at {
            return false;
        }
        let InitialSizing::WaitingForFonts = self.sizing else {
            return true;
        };
        // Only slow scans need another wakeup. Keep processing window events
        // and share the configuration deadline rather than starting a new wait.
        let fonts = &mut self.prepared.font_system;
        fonts.sync_loaded_fonts();
        if !fonts.has_loaded_fonts() {
            self.settle_at = (now + Duration::from_millis(5)).min(self.settle_by);
            return now >= self.settle_by;
        }
        self.sizing = InitialSizing::Complete;
        let window = &surface.window;
        let target = fitted_window_size(&self.prepared, window, self.scale_factor);
        if target != surface.size.current
            && surface.size.can_fit_fonts
            && window.inner_size() == surface.size.current
            && !window.is_maximized()
            && window.fullscreen().is_none()
        {
            // Preserve the requested grid only if the compositor or user has
            // not already chosen a different window size.
            if let Some(size) = window.request_inner_size(target) {
                surface.size.resize(size, Some(target));
            } else {
                self.extend_settle_time(now);
                self.sizing = InitialSizing::WaitingForResize(target);
                return now >= self.settle_at;
            }
        }
        true
    }

    fn settle(
        mut self,
        surface: &mut PendingSurface,
    ) -> (PreparedWindow, (u32, u32)) {
        self.settle_fonts(&mut surface.size, config41::config());
        let grid = renderer_sw41::startup_grid_dimensions(
            &self.prepared.font_system,
            self.prepared.config.gutter,
            surface.size.current,
        );
        (self.prepared, grid)
    }

    fn settle_fonts(
        &mut self,
        size: &mut StartupSize,
        config: config41::Config,
    ) {
        let prepared = &mut self.prepared;
        let fonts_changed = prepared.reconcile_window_config(config, self.scale_factor);
        // A cached set can settle the initial window while discovery continues.
        size.can_fit_fonts &= prepared.command.is_some()
            && prepared.font_system.font_discovery_pending()
            && !fonts_changed;
        // If discovery can still fit the window, leave the result for the
        // renderer to install so it can observe the pitch change.
        if !size.can_fit_fonts {
            prepared.font_system.sync_loaded_fonts();
        }
    }
}

impl WindowLaunchPhase {
    fn next_deadline(
        &self,
        requester: Option<&WindowRequester>,
    ) -> Instant {
        match self {
            WindowLaunchPhase::Configuring(config) => requester
                .and_then(WindowRequester::broker)
                .map_or(config.settle_at, |id| id.deadline.min(config.settle_at)),
            WindowLaunchPhase::StartingSession(setup) => setup.deadline,
        }
    }
}

fn can_replay_startup_input(event: &WindowEvent) -> bool {
    // The pending surface only paints a background. Replaying clicks or
    // scrolling would target controls or terminal content that was not visible.
    matches!(
        event,
        WindowEvent::Focused(_)
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::KeyboardInput { .. }
            | WindowEvent::Ime(_)
            | WindowEvent::Occluded(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::CursorLeft { .. }
    )
}

#[derive(Default)]
struct StartupInput {
    events: Vec<CapturedWindowEvent>,
    last_was_cursor_move: bool,
}

impl StartupInput {
    fn record(
        &mut self,
        event: CapturedWindowEvent,
        replay: bool,
    ) {
        let cursor_move = matches!(event.event, WindowEvent::CursorMoved { .. });
        if replay {
            if cursor_move && self.last_was_cursor_move {
                self.events.pop();
            }
            self.events.push(event);
        }
        self.last_was_cursor_move = replay && cursor_move;
    }
}

impl PendingWindow {
    pub(super) fn window(&self) -> &Window {
        &self.surface.window
    }

    fn handle_event(
        &mut self,
        event: CapturedWindowEvent,
        now: Instant,
    ) {
        let replay = match event.event {
            _ if can_replay_startup_input(&event.event) => true,
            WindowEvent::ScaleFactorChanged {
                scale_factor,
                inner_size_writer: ref writer,
            } => match &mut self.phase {
                WindowLaunchPhase::Configuring(config) => {
                    config.scale_changed(&self.surface, scale_factor, writer.clone(), now);
                    false
                }
                WindowLaunchPhase::StartingSession(_) => true,
            },
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                match &mut self.phase {
                    WindowLaunchPhase::Configuring(config) => {
                        let target = config.font_resize_target().or(config.scale_resize);
                        if self.surface.size.resize(size, target) {
                            // Keep the existing startup buffer until there is
                            // content to paint at our requested size.
                            if target != Some(size) {
                                self.surface
                                    .wallpaper
                                    .update(self.surface.presenter.as_mut(), false);
                                self.surface.repaint();
                            }
                            config.resized(size, now);
                        }
                        false
                    }
                    WindowLaunchPhase::StartingSession(_) => {
                        self.surface
                            .wallpaper
                            .update(self.surface.presenter.as_mut(), false);
                        self.surface.size.resize(size, None);
                        self.surface.repaint();
                        true
                    }
                }
            }
            _ => false,
        };
        self.surface.input.record(event, replay);
    }
}

#[derive(Clone)]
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

    fn cancel(&self) {
        self.canceled.store(true, Ordering::Release);
    }

    fn stopped(&self) -> bool {
        self.canceled.load(Ordering::Acquire) || self.expired(Instant::now())
    }
}

pub(crate) struct SpawnedSession {
    prepared: PreparedWindow,
    session: Option<session::Session>,
}

pub(super) fn presentation_failure(startup: &StartupState) -> Option<&'static str> {
    (!startup.launch_presented
        && startup.software_only
        && startup.present_failures >= crate::window_host::MAX_PRESENT_FAILURES)
        .then_some("software: could not present the first frame")
}

impl PreparedWindow {
    fn reconcile_config(
        &mut self,
        current: config41::Config,
    ) -> bool {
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
        mut current: config41::Config,
        native_scale: f64,
    ) -> bool {
        // A reload during font discovery must not change an existing window's
        // target.
        current.dimensions = self.config.dimensions;
        current.fullscreen = self.config.fullscreen;
        let fonts_changed = self.reconcile_config(current);
        let scale = self.config.dpi_scale.unwrap_or(native_scale as f32);
        self.font_system.set_scale_factor(scale);
        fonts_changed
    }
}

fn prepare_window(
    cwd: Option<PathBuf>,
    start: WindowStart,
    environment: Option<LaunchEnvironment>,
    umask: Option<u16>,
    events: WindowEventSender,
) -> PreparedWindow {
    let config = config41::config();
    let wallpaper = StartupWallpaper::new(&config, events);
    let font_system = tracing::debug_span!("init_font_system").in_scope(|| {
        FontSystem::new(
            config.fonts.clone(),
            config.font_size,
            config.font_supersampling,
        )
    });
    let render_thread_handle = Arc::default();
    let (tab_id, position, command) = match start {
        WindowStart::Transfer { id, position } => (id, position, None),
        WindowStart::Session(command) => (session::next_tab_id(), None, Some(command)),
    };
    PreparedWindow {
        wallpaper: Some(wallpaper),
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

fn prepare_forwarded_window(
    launch: Launch,
    events: WindowEventSender,
) -> PreparedWindow {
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
        events,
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
    start: WindowStart,
    stopped: &dyn Fn() -> bool,
    events: WindowEventSender,
) -> io::Result<PreparedWindow> {
    let launch = launch.prepare()?;
    if stopped() {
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

pub(super) const LOCAL_PREPARATION_TIMEOUT: Duration = Duration::from_secs(10);
const LOCAL_SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LOCAL_PREPARATION_WORKERS: usize = 8;
const MAX_BROKER_PREPARATION_WORKERS: usize = 8;
const MAX_SESSION_WORKERS_PER_ORIGIN: usize = 8;
const CONFIGURE_SETTLE_TIME: Duration = Duration::from_millis(50);
const PREPARATION_WORKERS_BUSY: &str = "Too many window preparations are still running";

fn requested_window_size(
    prepared: &PreparedWindow,
    native_scale: Option<f64>,
) -> Size {
    let config = &prepared.config;
    let fonts = &prepared.font_system;
    let pixel_scale = config.dpi_scale.or(native_scale.map(|scale| scale as f32));
    let fixed_metrics = pixel_scale.map(|scale| {
        let mut fonts = fonts.fork();
        fonts.set_scale_factor(scale);
        (fonts.cell_width, fonts.cell_height)
    });
    let (cell_width, cell_height) = fixed_metrics.unwrap_or((fonts.cell_width, fonts.cell_height));
    initial_window_size(
        config.dimensions,
        cell_width,
        cell_height,
        config.gutter,
        fixed_metrics.is_some(),
    )
}

fn fitted_window_size(
    prepared: &PreparedWindow,
    window: &Window,
    scale: f64,
) -> PhysicalSize<u32> {
    let target = requested_window_size(prepared, Some(scale)).to_physical(scale);
    WindowHost::fit_window_size(window, target, scale)
}

fn create_pending_surface(
    event_loop: &ActiveEventLoop,
    mut prepared: PreparedWindow,
    shell: Option<StartingShell>,
    start_time: Instant,
    app_started: Instant,
    focus_serial: u64,
) -> Result<(PendingSurface, WindowConfiguration), LaunchReply> {
    prepared.reconcile_config(config41::config());
    let config = &prepared.config;
    let render_settings = RenderRestartSettings::from_config(config);
    prepared.font_system.sync_loaded_fonts();
    let requested = requested_window_size(&prepared, None);
    let sizing = if !prepared.font_system.has_loaded_fonts() && prepared.command.is_some() {
        InitialSizing::WaitingForFonts
    } else {
        InitialSizing::Complete
    };
    let window = create_window(
        event_loop,
        requested,
        config.fullscreen,
        render_settings.opacity,
        #[cfg(target_os = "linux")]
        std::mem::take(&mut prepared.activation).for_window(event_loop),
    )
    .map_err(|error| surface_failure(error.to_string(), shell.is_some()))?;
    #[cfg(target_os = "macos")]
    if let Some(WindowPosition::AppKit(point)) = prepared.position {
        tab_drop::position_macos_window(&window, point);
    }
    #[cfg(windows)]
    if let Some(WindowPosition::Physical(point)) = prepared.position {
        tab_drop::position_windows_window(&window, point);
    }
    let native_scale = window.scale_factor();
    let mut initial_pixels = requested.to_physical(native_scale);
    if matches!(requested, Size::Physical(_)) && WindowHost::uses_whole_logical_pixels(&window) {
        initial_pixels = initial_pixels
            .to_logical::<u32>(native_scale)
            .to_physical(native_scale);
    }
    let mut size = StartupSize::new(window.inner_size(), initial_pixels);
    size.can_fit_fonts &= !config.fullscreen;
    let mut scale_resize = None;
    if prepared.command.is_some() && size.can_fit_fonts {
        // Round each scaled cell before calculating the window extent, and
        // do it before the first startup buffer when the DPI is already known.
        let target = fitted_window_size(&prepared, &window, native_scale);
        if target != size.current && !window.is_maximized() && window.fullscreen().is_none() {
            if let Some(actual) = window.request_inner_size(target) {
                size.resize(actual, Some(target));
            } else {
                scale_resize = Some(target);
            }
        }
    }
    let scale = config.dpi_scale.map_or(native_scale, f64::from);
    let mut presenter = StartupPresenter::new(
        window.clone(),
        prepared.font_system.fork(),
        scale,
        config.gutter,
        app_started,
    );
    let mut wallpaper = prepared.wallpaper.take().expect("initial wallpaper setup");
    let changed = wallpaper.reconcile(config);
    wallpaper.update(presenter.as_mut(), changed);
    let ready = match &mut presenter {
        None => Err("software: cannot create a drawing surface".into()),
        Some(presenter) if prepared.command.is_some() => presenter
            .present_initial_surface(&window)
            .map_err(|error| format!("software: cannot present the initial surface: {error}")),
        Some(_) => Ok(()),
    };
    check_launch_surface(
        ready,
        cfg!(feature = "hardware-accelerated"),
        shell.is_some(),
    )?;
    let surface = PendingSurface {
        window,
        presenter,
        wallpaper,
        render_settings,
        start_time,
        size,
        focus_serial,
        input: StartupInput::default(),
    };
    let mut configuration =
        WindowConfiguration::new(prepared, sizing, native_scale, Instant::now());
    configuration.shell = shell;
    configuration.scale_resize = scale_resize;
    Ok((surface, configuration))
}

fn surface_failure(
    error: String,
    child_started: bool,
) -> LaunchReply {
    if child_started {
        LaunchReply::PossiblyStarted(error)
    } else {
        LaunchReply::Failed(error)
    }
}

fn report_initial_launch_failure(
    mut diagnostic: impl io::Write,
    reply: LaunchReply,
) -> bool {
    let error = match reply {
        LaunchReply::Failed(error) => error,
        LaunchReply::PossiblyStarted(error) => format!(
            "The requested process may have run. Check its effects before retrying: {error}"
        ),
        LaunchReply::Opened | LaunchReply::Retry => return false,
    };
    let _ = writeln!(diagnostic, "term41: failed to open initial window: {error}");
    true
}

fn check_launch_surface(
    software_result: Result<(), String>,
    hardware_available: bool,
    child_started: bool,
) -> Result<(), LaunchReply> {
    if hardware_available {
        return Ok(());
    }
    software_result.map_err(|error| surface_failure(error, child_started))
}

fn session_request(
    prepared: &PreparedWindow,
    (cols, rows): (u32, u32),
    command: Option<LaunchCommand>,
) -> session::SessionRequest {
    session::SessionRequest {
        id: prepared.tab_id,
        cols,
        rows,
        cwd: prepared.cwd.clone(),
        command,
        environment: prepared.environment.clone(),
        umask: prepared.umask,
        window_sync_epoch: 0,
    }
}

fn spawn_prepared_session(
    prepared: &mut PreparedWindow,
    grid: (u32, u32),
    events: WindowEventSender,
) -> io::Result<Option<session::Session>> {
    prepared
        .command
        .take()
        .map(|command| {
            session::spawn_session(
                session_request(prepared, grid, command),
                &prepared.config,
                &prepared.font_system,
                prepared.render_thread_handle.clone(),
                events,
            )
        })
        .transpose()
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

fn run_session_worker(
    lifetime: WindowWorkerLifetime,
    work: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    runtime41::spawn_blocking(move || {
        let _lifetime = lifetime;
        work();
    })?;
    Ok(())
}

fn session_result<T>(spawn: impl FnOnce() -> Result<T, LaunchReply>) -> Result<T, LaunchReply> {
    catch_unwind(AssertUnwindSafe(spawn)).unwrap_or_else(|_| {
        Err(LaunchReply::PossiblyStarted(
            "Session setup panicked".into(),
        ))
    })
}

fn start_session_worker(
    setup: SessionSetup,
    events: WindowEventSender,
    lifetime: WindowWorkerLifetime,
    spawn: impl FnOnce() -> Result<Box<SpawnedSession>, LaunchReply> + Send + 'static,
) -> io::Result<()> {
    run_session_worker(lifetime, move || {
        if setup.stopped() {
            return;
        }
        let result = session_result(spawn);
        if !setup.stopped() {
            events.send(AppEvent::SessionPrepared(setup.address, result));
        }
    })
}

struct SettledWindow {
    setup: SessionSetup,
    prepared: PreparedWindow,
    grid: (u32, u32),
}

struct StartingShell {
    settled: mpsc::Sender<SettledWindow>,
    deadline: Instant,
}

// Only the worker waits. Dropping the sender on a failed or canceled window
// releases the session even if the window never acquired an address.
fn start_shell(
    prepared: &PreparedWindow,
    deadline: Instant,
    events: WindowEventSender,
    lifetime: WindowWorkerLifetime,
) -> io::Result<StartingShell> {
    // Fullscreen has no known grid until the compositor reports the display
    // size.
    let dimensions = if prepared.config.fullscreen {
        config41::WindowDimensions::default()
    } else {
        prepared.config.dimensions
    };
    let request = session_request(prepared, dimensions.grid(), None);
    let config = prepared.config.clone();
    let fonts = prepared.font_system.fork();
    let renderer = prepared.render_thread_handle.clone();
    let (settled, window) = mpsc::channel::<SettledWindow>();
    run_session_worker(lifetime, move || {
        let spawn = || {
            session::spawn_session(request, &config, &fonts, renderer, events.clone())
                .map_err(pty_launch_error)
        };
        if Instant::now() >= deadline {
            return;
        }
        let (session, window) = match window.try_recv() {
            Err(mpsc::TryRecvError::Disconnected) => return,
            Ok(window) => {
                if window.setup.stopped() {
                    return;
                }
                (session_result(spawn), window)
            }
            Err(mpsc::TryRecvError::Empty) => {
                let session = session_result(spawn);
                let Ok(window) = window.recv() else { return };
                (session, window)
            }
        };
        let SettledWindow {
            setup,
            prepared,
            grid,
        } = window;
        if setup.stopped() {
            return;
        }
        let result = session_result(|| {
            let session = session?;
            crate::renderer::grid::resize_tab_to_grid(
                &session.tab,
                grid.0,
                grid.1,
                &prepared.font_system,
            );
            Ok(Box::new(SpawnedSession {
                prepared,
                session: Some(session),
            }))
        });
        if !setup.stopped() {
            events.send(AppEvent::SessionPrepared(setup.address, result));
        }
    })?;
    Ok(StartingShell { settled, deadline })
}

struct WindowWorkerLifetime(Arc<AtomicUsize>);

impl WindowWorkerLifetime {
    fn reserve_session(workers: &Arc<AtomicUsize>) -> Option<Self> {
        Self::reserve(workers, MAX_SESSION_WORKERS_PER_ORIGIN)
    }

    fn reserve(
        workers: &Arc<AtomicUsize>,
        limit: usize,
    ) -> Option<Self> {
        workers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < limit).then_some(count + 1)
            })
            .ok()?;
        Some(Self(workers.clone()))
    }
}

impl Drop for WindowWorkerLifetime {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct LocalWindowPreparation {
    requester: WindowProxy,
    task: PreparationDeadline,
}

pub(super) struct PreparationDeadline {
    pub(super) deadline: Instant,
    canceled: Arc<AtomicBool>,
}

impl PreparationDeadline {
    pub(super) fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            canceled: Arc::default(),
        }
    }
}

impl Drop for PreparationDeadline {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
    }
}

fn start_window_preparation(
    preparation: WindowPreparation,
    start_time: Instant,
    task: &PreparationDeadline,
    lifetime: WindowWorkerLifetime,
    events: WindowEventSender,
    prepare: impl FnOnce(&dyn Fn() -> bool) -> io::Result<PreparedWindow> + Send + 'static,
) -> io::Result<()> {
    let deadline = task.deadline;
    let canceled = task.canceled.clone();
    runtime41::spawn_blocking(move || {
        // The request can expire while the worker is blocked. Only the worker
        // can release its slot.
        let _lifetime = lifetime;
        let stopped = || Instant::now() >= deadline || canceled.load(Ordering::Acquire);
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

impl AppHost {
    pub(super) fn refresh_pending_wallpapers(&mut self) {
        if !self.pending_windows.is_empty() {
            let config = config41::config();
            for pending in self.pending_windows.values_mut() {
                pending.surface.refresh_wallpaper(&config);
            }
        }
    }

    pub(super) fn start_initial_window(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        if let Some(launch) = self.initial_launch.take() {
            #[cfg(any(windows, target_os = "linux"))]
            let prepared = prepare_forwarded_window(launch, self.proxy.clone());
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
                self.proxy.clone(),
            );
            self.begin_window_launch(event_loop, prepared, None, self.start_time);
        }
    }

    pub(super) fn prepare_broker_window_async(
        &mut self,
        id: LaunchId,
        launch: Launch,
    ) {
        #[cfg(target_os = "macos")]
        self.advance_quit();
        #[cfg(target_os = "macos")]
        if self.quit.committed() {
            self.reply_to_window_request(&WindowRequester::Broker(id), LaunchReply::Retry);
            return;
        }
        let requester = WindowRequester::Broker(id);
        if self.advance_window_launch(
            Some(&requester),
            LaunchStage::Queued,
            LaunchStage::Preparing,
        ) {
            let Some(lifetime) = WindowWorkerLifetime::reserve(
                &self.broker_preparation_workers,
                MAX_BROKER_PREPARATION_WORKERS,
            ) else {
                self.reply_to_window_request(
                    &requester,
                    LaunchReply::Failed(PREPARATION_WORKERS_BUSY.into()),
                );
                return;
            };
            let events = self.proxy.clone();
            let task = PreparationDeadline::new(id.deadline);
            match start_window_preparation(
                WindowPreparation::Broker(id),
                Instant::now(),
                &task,
                lifetime,
                self.proxy.clone(),
                move |_| Ok(prepare_forwarded_window(launch, events)),
            ) {
                Ok(()) => {
                    self.preparing_launches.insert(id, task);
                }
                Err(error) => {
                    self.reply_to_window_request(&requester, LaunchReply::Failed(error.to_string()))
                }
            }
        }
    }

    pub(super) fn handle_launch_prepared(
        &mut self,
        event_loop: &ActiveEventLoop,
        preparation: WindowPreparation,
        start_time: Instant,
        prepared: Result<Box<PreparedWindow>, LaunchReply>,
    ) {
        #[cfg(target_os = "macos")]
        self.advance_quit();
        let requester = match preparation {
            WindowPreparation::Broker(id) if self.preparing_launches.remove(&id).is_some() => {
                WindowRequester::Broker(id)
            }
            WindowPreparation::Local(id) => {
                let Some(requester) = self.finish_local_preparation(id, Instant::now()) else {
                    return;
                };
                requester
            }
            WindowPreparation::Transfer { tab, request } => {
                self.finish_move_preparation(event_loop, tab, request, start_time, prepared);
                return;
            }
            _ => return,
        };
        if self.advance_window_launch(
            Some(&requester),
            LaunchStage::Preparing,
            LaunchStage::Configuring,
        ) {
            match prepared {
                Ok(prepared) => {
                    self.begin_window_launch(event_loop, *prepared, Some(requester), start_time)
                }
                Err(reply) => self.reply_to_window_request(&requester, reply),
            }
        }
    }

    fn close_failed_presentations(&mut self) {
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
    }

    pub(super) fn handle_pending_window_event(
        &mut self,
        id: WindowId,
        event: CapturedWindowEvent,
    ) {
        if matches!(
            event.event,
            WindowEvent::CloseRequested | WindowEvent::Destroyed
        ) {
            let pending = self
                .pending_windows
                .remove(&id)
                .expect("pending window event");
            self.cancel_window_launch(pending.requester.as_ref(), &pending.phase);
        } else {
            let pending = self
                .pending_windows
                .get_mut(&id)
                .expect("pending window event");
            if matches!(event.event, WindowEvent::Focused(true)) {
                self.focus_serial += 1;
                pending.surface.focus_serial = self.focus_serial;
            }
            pending.handle_event(event, Instant::now());
        }
    }

    pub(super) fn handle_session_prepared(
        &mut self,
        event_loop: &ActiveEventLoop,
        address: WindowAddress,
        spawned: Result<Box<SpawnedSession>, LaunchReply>,
    ) {
        #[cfg(target_os = "macos")]
        self.advance_quit();
        let Some(PendingWindow {
            phase: WindowLaunchPhase::StartingSession(setup),
            ..
        }) = self.pending_windows.get(&address.id)
        else {
            return;
        };
        if setup.address != address {
            return;
        }
        let now = Instant::now();
        let setup = setup.clone();
        let PendingWindow {
            surface, requester, ..
        } = self.pending_windows.remove(&address.id).unwrap();
        if setup.expired(now) {
            self.finish_expired_session(&setup, requester.as_ref(), now);
            return;
        }
        if self.advance_window_launch(
            requester.as_ref(),
            LaunchStage::StartingSession,
            LaunchStage::Presenting,
        ) {
            match spawned.and_then(|spawned| {
                self.open_prepared_window(event_loop, surface, address, *spawned)
            }) {
                Ok(address) => {
                    let presentation = requester
                        .map_or(PendingPresentation::Initial, PendingPresentation::Requested);
                    self.pending_presentations.insert(address, presentation);
                }
                Err(reply) => self.finish_window_launch(requester.as_ref(), reply),
            }
        }
    }

    pub(super) fn advance_pending_window_launches(
        &mut self,
        now: Instant,
    ) {
        self.expire_forwarded_windows(now);
        self.expire_local_window_preparations(now);
        self.expire_window_sessions(now);
        let ready: Vec<_> = self
            .pending_windows
            .iter_mut()
            .filter_map(|(&id, pending)| {
                let WindowLaunchPhase::Configuring(config) = &mut pending.phase else {
                    return None;
                };
                config.ready(&mut pending.surface, now).then_some(id)
            })
            .collect();
        for id in ready {
            self.spawn_window_session(id);
        }
        self.close_failed_presentations();
    }

    pub(super) fn prepare_local_window_launch(
        &mut self,
        requester: WindowProxy,
        launch: session::SessionLaunch,
    ) {
        let events = self.proxy.clone();
        self.prepare_local_window_async(requester, move |stopped| {
            prepare_local_window(launch, WindowStart::Session(None), stopped, events)
        });
    }

    #[cfg(any(target_os = "macos", test))]
    pub(super) fn cancel_pending_windows_for_quit(&mut self) {
        self.initial_launch = None;
        self.preparing_local_windows.clear();
        for (id, _) in self.preparing_launches.drain() {
            if let Some(server) = &self.server {
                server.complete(id, LaunchReply::Retry);
            }
        }
        let pending = std::mem::take(&mut self.pending_windows);
        for pending in pending.into_values() {
            self.cancel_window_launch(pending.requester.as_ref(), &pending.phase);
        }
    }

    pub(super) fn start_transfer_preparation(
        &self,
        request: u64,
        id: TabId,
        position: Option<WindowPosition>,
        launch: session::SessionLaunch,
        start_time: Instant,
        task: &PreparationDeadline,
    ) -> io::Result<()> {
        let lifetime = WindowWorkerLifetime::reserve(
            &self.local_preparation_workers,
            MAX_LOCAL_PREPARATION_WORKERS,
        )
        .ok_or_else(|| io::Error::other(PREPARATION_WORKERS_BUSY))?;
        let events = self.proxy.clone();
        start_window_preparation(
            WindowPreparation::Transfer { tab: id, request },
            start_time,
            task,
            lifetime,
            self.proxy.clone(),
            move |stopped| {
                prepare_local_window(
                    launch,
                    WindowStart::Transfer { id, position },
                    stopped,
                    events,
                )
            },
        )
    }

    pub(super) fn open_transfer_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        prepared: PreparedWindow,
        start_time: Instant,
    ) -> Result<WindowAddress, Box<dyn std::error::Error>> {
        create_pending_surface(
            event_loop,
            prepared,
            None,
            start_time,
            self.start_time,
            self.focus_serial,
        )
        .and_then(|(mut surface, config)| {
            #[cfg(target_os = "linux")]
            self.x11_lock_keys.watch(surface.window.as_ref());
            let (prepared, _) = config.settle(&mut surface);
            debug_assert!(
                prepared.command.is_none(),
                "tab transfers already have a PTY"
            );
            let address = self.allocate_window_address(surface.window.id());
            self.open_prepared_window(
                event_loop,
                surface,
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
        surface: PendingSurface,
        address: WindowAddress,
        spawned: SpawnedSession,
    ) -> Result<WindowAddress, LaunchReply> {
        let PendingSurface {
            window,
            mut presenter,
            mut wallpaper,
            render_settings,
            mut size,
            focus_serial,
            input:
                StartupInput {
                    events: input_events,
                    ..
                },
            start_time,
        } = surface;
        let SpawnedSession {
            mut prepared,
            session,
        } = spawned;
        // Configuration can change while the worker is opening the PTY.
        // Apply it before the terminal starts interpreting child output.
        let fonts_changed =
            prepared.reconcile_window_config(config41::config(), window.scale_factor());
        size.can_fit_fonts &= !fonts_changed;
        let changed = wallpaper.reconcile(&prepared.config);
        wallpaper.update(presenter.as_mut(), changed);
        let background = wallpaper.into_background();
        if let Some(session) = &session {
            crate::renderer::grid::apply_tab_settings(&session.tab, &prepared.config);
        }
        let initial_size = (session.is_some() && size.can_fit_fonts).then_some(size.current.into());
        let PreparedWindow {
            cwd,
            environment,
            umask,
            config,
            font_system,
            render_thread_handle,
            tab_id,
            ..
        } = prepared;
        let (cell_width, cell_height) = (font_system.cell_width, font_system.cell_height);
        if let Some(presenter) = &mut presenter {
            presenter.set_layout(font_system.fork(), config.gutter);
        }
        #[cfg(target_os = "linux")]
        if let Some(WindowPosition::Physical(position)) = prepared.position {
            tab_drop::position_x11_window(&window, position);
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        if let Some(WindowPosition::Physical(position)) = prepared.position {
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
                if presenter.is_some() {
                    session.tab.route.view.lock().startup_redraw = Some(proxy.clone());
                }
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
            command: CommandRuntime::new(self.history_writer.clone()),
            render: RenderRuntime {
                input_state: input_state.clone(),
                event_tx,
                transfer_tx,
                thread_handle: render_thread_handle.clone(),
                event_proxy: proxy.clone(),
                config_reload: config_reload.clone(),
            },
            keyboard: KeyboardRuntime::default(),
            mouse: MouseRuntime::default(),
            metrics: WindowMetrics {
                window_size: window.inner_size().into(),
                initial_size,
                initial_grid: config.dimensions,
                new_tab_text: config.new_tab_text.clone(),
            },
            modals: ModalRuntime::default(),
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
                    render_settings.apply_to(&mut config);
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
                    renderer.run(
                        window,
                        display,
                        startup_release_rx,
                        start_time,
                        app_started,
                        background,
                        initial_size.is_some(),
                    )
                }))
                .unwrap_or(Err("render thread panicked"));
                proxy.send_lifecycle_event(WindowLifecycleEvent::RenderStopped(result));
            })
            .map_err(|error| LaunchReply::PossiblyStarted(error.to_string()))?;
        self.running_renderers.insert(address);
        self.windows.insert(id, host);
        if self.reconcile_startup_focus(id, focus_serial, focused, &input_events) {
            let event = self.capture_window_event(id, WindowEvent::Focused(true));
            self.dispatch_window_event(event_loop, id, event);
        }
        for event in input_events {
            self.dispatch_window_event(event_loop, id, event);
        }
        Ok(address)
    }

    fn reconcile_startup_focus(
        &mut self,
        id: WindowId,
        focus_serial: u64,
        focused: bool,
        input_events: &[CapturedWindowEvent],
    ) -> bool {
        let synthesize_focus = focused
            && !input_events
                .iter()
                .any(|event| matches!(event.event, WindowEvent::Focused(_)));
        // Replay focus for the new host's input state, but keep app-wide focus
        // ordered by when the native events arrived.
        if focus_serial == self.focus_serial
            && (synthesize_focus
                || input_events
                    .iter()
                    .any(|event| matches!(event.event, WindowEvent::Focused(true))))
        {
            self.last_focused = Some(id);
        }
        synthesize_focus
    }

    fn spawn_window_session(
        &mut self,
        id: WindowId,
    ) {
        let address = self.allocate_window_address(id);
        let PendingWindow {
            mut surface,
            requester,
            phase,
        } = self.pending_windows.remove(&id).expect("settled window");
        let WindowLaunchPhase::Configuring(mut config) = phase else {
            unreachable!("only configuring windows can settle");
        };
        let launch = requester.as_ref().and_then(WindowRequester::broker);
        let shell = config.shell.take();
        let (mut prepared, grid) = config.settle(&mut surface);
        let mut setup = SessionSetup::new(address, launch, Instant::now());
        let spawned = if let Some(shell) = shell {
            // The worker's setup budget started before window creation.
            setup.deadline = shell.deadline;
            shell
                .settled
                .send(SettledWindow {
                    setup: setup.clone(),
                    prepared,
                    grid,
                })
                .map_err(|_| LaunchReply::PossiblyStarted("Shell setup worker stopped".into()))
        } else {
            let Some(lifetime) = self.begin_session_setup(requester.as_ref()) else {
                return;
            };
            let proxy = self.proxy.clone();
            start_session_worker(setup.clone(), self.proxy.clone(), lifetime, move || {
                let session =
                    spawn_prepared_session(&mut prepared, grid, proxy).map_err(pty_launch_error)?;
                Ok(Box::new(SpawnedSession { prepared, session }))
            })
            .map_err(|error| LaunchReply::Failed(error.to_string()))
        };
        match spawned {
            Ok(()) => {
                self.pending_windows.insert(
                    id,
                    PendingWindow {
                        surface,
                        requester,
                        phase: WindowLaunchPhase::StartingSession(setup),
                    },
                );
            }
            Err(reply) => self.finish_window_launch(requester.as_ref(), reply),
        }
    }

    fn begin_session_setup(
        &mut self,
        requester: Option<&WindowRequester>,
    ) -> Option<WindowWorkerLifetime> {
        let workers = if requester.and_then(WindowRequester::broker).is_some() {
            &self.forwarded_session_workers
        } else {
            &self.local_session_workers
        };
        let Some(lifetime) = WindowWorkerLifetime::reserve_session(workers) else {
            self.finish_window_launch(
                requester,
                LaunchReply::Failed("Too many window session setups are still running".into()),
            );
            return None;
        };
        // Mark the launch as possibly started only after reserving capacity,
        // but before any worker can run the child.
        self.advance_window_launch(
            requester,
            LaunchStage::Configuring,
            LaunchStage::StartingSession,
        )
        .then_some(lifetime)
    }

    fn begin_window_launch(
        &mut self,
        event_loop: &ActiveEventLoop,
        prepared: PreparedWindow,
        requester: Option<WindowRequester>,
        start_time: Instant,
    ) {
        // Explicit commands can inspect the PTY size once and exit. Only the
        // interactive shell can start with a provisional grid.
        let shell = if matches!(prepared.command, Some(None)) {
            let Some(lifetime) = self.begin_session_setup(requester.as_ref()) else {
                return;
            };
            let deadline = requester
                .as_ref()
                .and_then(WindowRequester::broker)
                .map_or_else(
                    || Instant::now() + LOCAL_SESSION_SETUP_TIMEOUT,
                    |id| id.deadline,
                );
            match start_shell(&prepared, deadline, self.proxy.clone(), lifetime) {
                Ok(shell) => Some(shell),
                Err(error) => {
                    self.finish_window_launch(
                        requester.as_ref(),
                        LaunchReply::Failed(error.to_string()),
                    );
                    return;
                }
            }
        } else {
            None
        };
        match create_pending_surface(
            event_loop,
            prepared,
            shell,
            start_time,
            self.start_time,
            self.focus_serial,
        ) {
            Ok((surface, config)) => {
                // The initial software buffer is already submitted.
                #[cfg(target_os = "linux")]
                self.x11_lock_keys.watch(surface.window.as_ref());
                self.pending_windows.insert(
                    surface.window.id(),
                    PendingWindow {
                        surface,
                        requester,
                        phase: WindowLaunchPhase::Configuring(Box::new(config)),
                    },
                );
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
        } else if report_initial_launch_failure(io::stderr(), reply) {
            self.exit_status = ExitCode::FAILURE;
        }
    }

    fn cancel_window_launch(
        &mut self,
        requester: Option<&WindowRequester>,
        phase: &WindowLaunchPhase,
    ) {
        let reply = match phase {
            WindowLaunchPhase::Configuring(config) if config.shell.is_some() => {
                LaunchReply::PossiblyStarted("Window closed during shell startup".into())
            }
            WindowLaunchPhase::Configuring(_) => {
                LaunchReply::Failed("Window closed before the command started".into())
            }
            WindowLaunchPhase::StartingSession(setup) => {
                setup.cancel();
                LaunchReply::PossiblyStarted("Window closed during session setup".into())
            }
        };
        if requester.is_some() || self.initial_command_requested {
            self.finish_window_launch(requester, reply);
        }
    }

    pub(super) fn window_presented(
        &mut self,
        address: WindowAddress,
    ) {
        self.finish_presented_moves(address);
        if let Some(PendingPresentation::Requested(requester)) =
            self.pending_presentations.remove(&address)
        {
            self.reply_to_window_request(&requester, LaunchReply::Opened);
        }
    }

    pub(super) fn finish_closed_presentation(
        &mut self,
        address: WindowAddress,
        result: Result<(), &'static str>,
    ) -> bool {
        let requester = match self.pending_presentations.remove(&address) {
            Some(PendingPresentation::Initial) if result.is_err() => None,
            Some(PendingPresentation::Requested(requester)) => Some(requester),
            _ => return false,
        };
        let message = result
            .err()
            .unwrap_or("Window closed before its first frame");
        self.finish_window_launch(
            requester.as_ref(),
            LaunchReply::PossiblyStarted(message.into()),
        );
        true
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
        self.preparing_launches.retain(|&id, _| {
            if now < id.deadline {
                return true;
            }
            if let Some(server) = server {
                server.expire(id, now);
            }
            false
        });
        self.pending_windows.retain(|_, pending| {
            if matches!(pending.phase, WindowLaunchPhase::StartingSession(_)) {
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
        for presentation in self.pending_presentations.values_mut() {
            if let Some(id) = presentation.broker().filter(|id| now >= id.deadline) {
                *presentation = PendingPresentation::ExpiredBroker;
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
            .pending_windows
            .iter()
            .filter_map(|(&id, pending)| match &pending.phase {
                WindowLaunchPhase::StartingSession(setup) if setup.expired(now) => Some(id),
                _ => None,
            })
            .collect();
        for id in expired {
            let pending = self.pending_windows.remove(&id).unwrap();
            let WindowLaunchPhase::StartingSession(setup) = pending.phase else {
                unreachable!("only session setups have a setup timeout");
            };
            self.finish_expired_session(&setup, pending.requester.as_ref(), now);
        }
    }

    fn finish_expired_session(
        &mut self,
        setup: &SessionSetup,
        requester: Option<&WindowRequester>,
        now: Instant,
    ) {
        setup.cancel();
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

    pub(super) fn next_window_launch_deadline(&self) -> Option<Instant> {
        self.pending_presentations
            .values()
            .filter_map(PendingPresentation::broker)
            .chain(self.preparing_launches.keys().copied())
            .map(|id| id.deadline)
            .chain(
                self.preparing_local_windows
                    .values()
                    .map(|pending| pending.task.deadline),
            )
            .chain(
                self.pending_windows
                    .values()
                    .map(|pending| pending.phase.next_deadline(pending.requester.as_ref())),
            )
            .min()
    }

    fn prepare_local_window_async(
        &mut self,
        requester: WindowProxy,
        prepare: impl FnOnce(&dyn Fn() -> bool) -> io::Result<PreparedWindow> + Send + 'static,
    ) {
        #[cfg(target_os = "macos")]
        if self.quit.committed() {
            return;
        }
        let Some(lifetime) = WindowWorkerLifetime::reserve(
            &self.local_preparation_workers,
            MAX_LOCAL_PREPARATION_WORKERS,
        ) else {
            self.reply_to_window_request(
                &WindowRequester::Local(requester),
                LaunchReply::Failed(PREPARATION_WORKERS_BUSY.into()),
            );
            return;
        };
        let id = self.next_window_preparation;
        self.next_window_preparation += 1;
        let start_time = Instant::now();
        let pending = LocalWindowPreparation {
            requester: requester.clone(),
            task: PreparationDeadline::new(start_time + LOCAL_PREPARATION_TIMEOUT),
        };
        match start_window_preparation(
            WindowPreparation::Local(id),
            start_time,
            &pending.task,
            lifetime,
            self.proxy.clone(),
            prepare,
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
        if now < pending.task.deadline {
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
            .filter_map(|(&id, pending)| (now >= pending.task.deadline).then_some(id))
            .collect();
        for id in expired {
            self.finish_local_preparation(id, now);
        }
    }

    fn reply_to_window_request(
        &mut self,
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
                self.report_local_window_failure(proxy.address, message, io::stderr());
            }
        }
    }

    fn report_local_window_failure(
        &mut self,
        address: WindowAddress,
        message: String,
        mut diagnostic: impl io::Write,
    ) {
        if let Some(host) = self.live_window_mut(address) {
            let _ = host.handle_message(WindowMessage::ShowToast(message));
        } else {
            let _ = writeln!(diagnostic, "term41: {message}");
            self.exit_status = ExitCode::FAILURE;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::quit;
    use super::super::tests::add_quit_test_window;
    use super::*;

    #[test]
    fn initial_launch_failures_write_one_diagnostic_without_tracing() {
        for (reply, expected) in [
            (
                LaunchReply::Failed("Window creation failed".into()),
                "term41: failed to open initial window: Window creation failed\n",
            ),
            (
                LaunchReply::PossiblyStarted("Timed out during session setup".into()),
                "term41: failed to open initial window: The requested process may have run. Check \
                 its effects before retrying: Timed out during session setup\n",
            ),
        ] {
            let mut diagnostic = Vec::new();
            assert!(report_initial_launch_failure(&mut diagnostic, reply));
            assert_eq!(diagnostic, expected.as_bytes());
        }
        for reply in [LaunchReply::Opened, LaunchReply::Retry] {
            let mut diagnostic = Vec::new();
            assert!(!report_initial_launch_failure(&mut diagnostic, reply));
            assert!(diagnostic.is_empty());
        }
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
                task: PreparationDeadline {
                    deadline: now + LOCAL_PREPARATION_TIMEOUT,
                    canceled: canceled.clone(),
                },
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
        let (source, _) = add_quit_test_window(&mut app, 1);
        let requester = app.windows[&source.id].render.event_proxy.clone();
        let canceled = Arc::new(AtomicBool::new(false));
        app.preparing_local_windows.insert(
            0,
            LocalWindowPreparation {
                requester,
                task: PreparationDeadline {
                    deadline: now,
                    canceled: canceled.clone(),
                },
            },
        );
        app.close_window(source.id, Ok(()));
        assert!(!app.windows_finished());

        app.expire_local_window_preparations(now);
        assert!(app.windows_finished());
        assert!(canceled.load(Ordering::Acquire));
        assert!(app.finish_local_preparation(0, now).is_none());
        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn an_expired_broker_preparation_keeps_its_worker_slot_until_it_exits() {
        let now = Instant::now();
        let (events, _) = mpsc::channel();
        let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
        let workers = app.broker_preparation_workers.clone();
        let limit = MAX_BROKER_PREPARATION_WORKERS;
        let _other_workers: Vec<_> = (1..limit)
            .map(|_| WindowWorkerLifetime::reserve(&workers, limit).unwrap())
            .collect();
        let lifetime = WindowWorkerLifetime::reserve(&workers, limit).unwrap();
        let deadline = now + LOCAL_PREPARATION_TIMEOUT;
        let id = LaunchId::with_deadline(deadline);
        let task = PreparationDeadline::new(deadline);
        let (events, replies) = mpsc::channel();
        let (started, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        start_window_preparation(
            WindowPreparation::Broker(id),
            now,
            &task,
            lifetime,
            WindowEventSender::Headless(events),
            move |_| {
                started.send(()).unwrap();
                blocked.recv_timeout(timeout).unwrap();
                Err(io::Error::other("late preparation result"))
            },
        )
        .unwrap();
        app.preparing_launches.insert(id, task);
        running.recv_timeout(timeout).unwrap();

        app.expire_forwarded_windows(deadline);
        assert!(app.preparing_launches.is_empty());
        assert_eq!(app.next_window_launch_deadline(), None);
        assert!(WindowWorkerLifetime::reserve(&workers, limit).is_none());

        release.send(()).unwrap();
        assert!(matches!(
            replies.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(WindowWorkerLifetime::reserve(&workers, limit).is_some());
    }

    #[test]
    fn local_failure_diagnostic_survives_reuse_of_the_requesting_window_id() {
        let (events, _) = mpsc::channel();
        let now = Instant::now();
        let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
        let (source, _) = add_quit_test_window(&mut app, 1);
        let address = WindowAddress {
            generation: 2,
            ..source
        };
        app.windows
            .get_mut(&source.id)
            .unwrap()
            .render
            .event_proxy
            .address = address;
        let mut diagnostic = Vec::new();

        app.report_local_window_failure(
            source,
            "Could not open window: test error".into(),
            &mut diagnostic,
        );

        assert_eq!(diagnostic, b"term41: Could not open window: test error\n");
        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert!(
            app.windows[&address.id]
                .render
                .input_state
                .lock()
                .toast
                .is_none()
        );
    }

    #[test]
    fn buffered_focus_cannot_override_newer_native_focus() {
        let (events, _) = mpsc::channel();
        let mut app = AppHost::new(
            WindowEventSender::Headless(events),
            None,
            None,
            Instant::now(),
        );
        let pending = WindowId::from(1);
        let active = WindowId::from(2);
        app.focus_serial = 2;
        app.last_focused = Some(active);
        let buffered = [
            CapturedWindowEvent::capture(WindowEvent::Focused(true), |_| None),
            CapturedWindowEvent::capture(WindowEvent::Focused(false), |_| None),
        ];

        assert!(!app.reconcile_startup_focus(pending, 1, false, &buffered));
        assert_eq!(app.last_focused, Some(active));

        assert!(!app.reconcile_startup_focus(pending, 2, false, &buffered));
        assert_eq!(app.last_focused, Some(pending));
    }

    #[test]
    fn buffered_input_replays_each_lock_key_snapshot() {
        use terminal41::KittyKeys;
        use winit::event::Ime;

        let (mut host, _) = crate::window_host::headless_host();
        let buffered = [
            CapturedWindowEvent::capture(WindowEvent::Focused(true), |_| {
                Some(KittyKeys::CAPS_LOCK)
            }),
            CapturedWindowEvent::capture(WindowEvent::Ime(Ime::Enabled), |_| {
                Some(KittyKeys::NUM_LOCK)
            }),
            CapturedWindowEvent::capture(WindowEvent::ModifiersChanged(Default::default()), |_| {
                panic!("modifier events do not sample native locks")
            }),
            CapturedWindowEvent::capture(WindowEvent::Ime(Ime::Disabled), |_| {
                Some(KittyKeys::empty())
            }),
        ];
        host.keyboard.lock_keys = KittyKeys::CAPS_LOCK | KittyKeys::NUM_LOCK;
        let expected = [
            KittyKeys::CAPS_LOCK,
            KittyKeys::NUM_LOCK,
            KittyKeys::NUM_LOCK,
            KittyKeys::empty(),
        ];
        for (event, keys) in buffered.into_iter().zip(expected) {
            event.deliver(&mut host, false);
            assert_eq!(host.keyboard.lock_keys, keys);
        }
    }

    #[test]
    fn startup_coalesces_only_consecutive_cursor_moves() {
        use winit::dpi::PhysicalPosition;
        use winit::event::DeviceId;
        use winit::event::Ime;
        use winit::keyboard::ModifiersState;

        let device_id = DeviceId::dummy();
        let move_to = |x| WindowEvent::CursorMoved {
            device_id,
            position: PhysicalPosition::new(x, 40.0),
        };
        let events = [
            move_to(1.0),
            move_to(2.0),
            WindowEvent::ModifiersChanged(ModifiersState::CONTROL.into()),
            move_to(3.0),
            move_to(4.0),
            WindowEvent::Ime(Ime::Commit("x".into())),
            move_to(5.0),
            move_to(6.0),
            WindowEvent::CursorLeft { device_id },
            move_to(7.0),
            WindowEvent::Resized(PhysicalSize::new(800, 600)),
            move_to(8.0),
            move_to(9.0),
            WindowEvent::CursorLeft { device_id },
        ];
        let mut input = StartupInput::default();
        for event in events {
            let replay = can_replay_startup_input(&event);
            input.record(CapturedWindowEvent::capture(event, |_| None), replay);
        }
        let (mut host, _) = crate::window_host::headless_host();
        let replayed: Vec<_> = input
            .events
            .into_iter()
            .map(|event| {
                event.deliver(&mut host, false);
                (
                    host.mouse.pos.0,
                    host.mouse.position_known,
                    host.keyboard.modifiers,
                )
            })
            .collect();
        let ctrl = ModifiersState::CONTROL;
        assert_eq!(
            replayed,
            [
                (2.0, true, ModifiersState::empty()),
                (2.0, true, ctrl),
                (4.0, true, ctrl),
                (4.0, true, ctrl),
                (6.0, true, ctrl),
                (6.0, false, ctrl),
                (7.0, true, ctrl),
                (9.0, true, ctrl),
                (9.0, false, ctrl),
            ]
        );
    }

    #[test]
    fn startup_click_cannot_activate_the_newly_visible_close_button() {
        use config41::keybindings::Action;
        use winit::dpi::PhysicalPosition;
        use winit::event::DeviceId;
        use winit::event::ElementState;
        use winit::event::MouseButton;

        let (mut host, _) = crate::window_host::headless_host();
        let (tx, rx) = mpsc::channel();
        host.render.event_tx = tx;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let layout = renderer41::build_tab_bar_layout(0, host.metrics.window_size.0 as f32, 8.0);
        let close = layout.buttons[2];
        let position = PhysicalPosition::new(f64::from(close.x + close.width / 2.0), 8.0);
        let device_id = DeviceId::dummy();
        let click = |state| WindowEvent::MouseInput {
            device_id,
            state,
            button: MouseButton::Left,
        };

        for event in [
            WindowEvent::CursorMoved {
                device_id,
                position,
            },
            click(ElementState::Pressed),
            click(ElementState::Released),
        ]
        .into_iter()
        .filter(can_replay_startup_input)
        {
            CapturedWindowEvent::capture(event, |_| None).deliver(&mut host, false);
        }
        assert!(host.mouse.position_known);
        assert_eq!(host.mouse.pos, (position.x, position.y));
        let is_close = |event| matches!(event, RenderEvent::Action(Action::CloseWindow));
        assert!(!rx.try_iter().any(is_close));

        CapturedWindowEvent::capture(click(ElementState::Pressed), |_| None)
            .deliver(&mut host, false);
        assert!(rx.try_iter().any(is_close));
    }

    #[cfg(unix)]
    #[test]
    fn startup_replays_text_and_pointer_position_without_mouse_actions() {
        use winit::dpi::PhysicalPosition;
        use winit::event::DeviceId;
        use winit::event::ElementState;
        use winit::event::Ime;
        use winit::event::MouseButton;
        use winit::event::MouseScrollDelta;
        use winit::event::TouchPhase;

        let (mut host, _) = crate::window_host::headless_host();
        let tab = TabId(1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b[?1049;1000;1006h");
        let (endpoint, _pty, mut reader) = crate::window_host::test_pty(
            tab,
            term.inner,
            "stty raw -echo && printf ready && exec cat",
        );
        let timeout = Duration::from_secs(5);
        assert_eq!(
            crate::window_host::read_pty_until(&mut reader, b"ready", timeout),
            b"ready"
        );
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut state = host.render.input_state.lock();
            state.tab_order = vec![tab];
            state.tab_count = 1;
            state.last_presented_tab = Some(tab);
            state.cell_width = 8;
            state.cell_height = 16;
        }
        host.mouse = MouseRuntime::default();

        let device_id = DeviceId::dummy();
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (640, tab_bar + 384);
        let y = f64::from(tab_bar + 8);
        let move_to = |x| WindowEvent::CursorMoved {
            device_id,
            position: PhysicalPosition::new(x, y),
        };
        let right_click = |state| WindowEvent::MouseInput {
            device_id,
            state,
            button: MouseButton::Right,
        };
        for event in [
            WindowEvent::Focused(true),
            move_to(12.0),
            right_click(ElementState::Pressed),
            right_click(ElementState::Released),
            move_to(28.0),
            WindowEvent::MouseWheel {
                device_id,
                delta: MouseScrollDelta::LineDelta(0.0, 1.0),
                phase: TouchPhase::Moved,
            },
            WindowEvent::Ime(Ime::Commit("text".into())),
            WindowEvent::CursorLeft { device_id },
        ]
        .into_iter()
        .filter(can_replay_startup_input)
        {
            CapturedWindowEvent::capture(event, |_| None).deliver(&mut host, false);
        }
        assert!(!host.mouse.position_known);
        assert_eq!(host.mouse.pos, (28.0, y));
        assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            crate::window_host::read_pty_until(&mut reader, b"|", timeout),
            b"text|"
        );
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
        let deadline = now + LOCAL_PREPARATION_TIMEOUT;
        app.preparing_launches.insert(
            LaunchId::with_deadline(deadline),
            PreparationDeadline::new(deadline),
        );

        app.quit.request();
        app.advance_quit();
        assert!(matches!(app.quit, quit::Quit::Finishing));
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

    #[test]
    fn a_launch_waits_for_a_first_frame_and_consumes_presentation_once() {
        let (mut window, _) = crate::window_host::headless_host();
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

        let mut app = AppHost::new(window.render.event_proxy.event_sender(), None, None, now);
        let (source, _) = add_quit_test_window(&mut app, 1);
        let requester = app.windows[&source.id].render.event_proxy.clone();
        app.windows.insert(address.id, window);
        app.pending_presentations.insert(
            address,
            PendingPresentation::Requested(WindowRequester::Local(requester)),
        );
        app.window_presented(address);
        app.window_presented(address);
        app.close_window(address.id, Ok(()));
        assert!(app.pending_presentations.is_empty());
        assert!(
            app.windows[&source.id]
                .render
                .input_state
                .lock()
                .toast
                .is_none()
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
        app.pending_presentations
            .insert(address, PendingPresentation::Initial);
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
        let (window, _) = crate::window_host::headless_host();
        let address = window.render.event_proxy.address;
        let proxy = window.render.event_proxy.clone();
        let mut app = AppHost::new(proxy.event_sender(), None, None, Instant::now());
        let (source, _) = add_quit_test_window(&mut app, 1);
        let requester = app.windows[&source.id].render.event_proxy.clone();
        app.windows.insert(address.id, window);
        app.pending_presentations.insert(
            address,
            PendingPresentation::Requested(WindowRequester::Local(requester)),
        );
        app.close_window(
            address.id,
            Err("software: could not present the first frame"),
        );

        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert!(app.window_failure_diagnostic.is_none());
        assert!(
            app.windows[&source.id]
                .render
                .input_state
                .lock()
                .toast
                .as_ref()
                .unwrap()
                .text
                .contains("software: could not present the first frame")
        );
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
        app.pending_presentations.insert(
            address,
            PendingPresentation::Requested(WindowRequester::Broker(launch)),
        );

        app.expire_forwarded_windows(before);
        assert_eq!(app.next_window_launch_deadline(), Some(deadline));
        app.expire_forwarded_windows(deadline);
        assert!(matches!(
            app.pending_presentations.get(&address),
            Some(PendingPresentation::ExpiredBroker)
        ));
        assert_eq!(app.next_window_launch_deadline(), None);
        app.window_presented(address);
        assert!(app.windows.contains_key(&address.id));
        assert!(app.pending_presentations.is_empty());
    }

    #[test]
    fn a_renderer_failure_after_forwarded_launch_expiry_uses_the_window_diagnostic() {
        let (window, _) = crate::window_host::headless_host();
        let address = window.render.event_proxy.address;
        let deadline = Instant::now();
        let mut app = AppHost::new(
            window.render.event_proxy.event_sender(),
            None,
            None,
            deadline,
        );
        app.windows.insert(address.id, window);
        app.running_renderers.insert(address);
        app.pending_presentations.insert(
            address,
            PendingPresentation::Requested(WindowRequester::Broker(LaunchId::with_deadline(
                deadline,
            ))),
        );

        app.expire_forwarded_windows(deadline);
        app.renderer_stopped(address, Err("renderer stopped before its first frame"));

        assert!(app.pending_presentations.is_empty());
        assert!(!app.windows.contains_key(&address.id));
        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert_eq!(
            app.window_failure_diagnostic,
            Some("renderer stopped before its first frame")
        );
    }

    #[test]
    fn dismissing_the_initial_window_during_setup_only_fails_an_explicit_command() {
        let now = Instant::now();
        let address = WindowAddress {
            id: WindowId::dummy(),
            generation: 0,
        };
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
                    now,
                );
                assert!(app.initial_launch.take().is_some());
                let setup = SessionSetup::new(address, None, now);
                let phase = if spawning {
                    WindowLaunchPhase::StartingSession(setup.clone())
                } else {
                    WindowLaunchPhase::Configuring(Box::new(test_configuration(now)))
                };
                app.cancel_window_launch(None, &phase);
                assert_eq!(app.exit_status, expected);
                assert_eq!(setup.canceled.load(Ordering::Acquire), spawning);
            }
        }
    }

    fn test_configuration(now: Instant) -> WindowConfiguration {
        let prepared = prepare_window(
            None,
            WindowStart::Transfer {
                id: TabId(1),
                position: None,
            },
            None,
            None,
            wallpaper_test_events(),
        );
        WindowConfiguration::new(prepared, InitialSizing::Complete, 1.0, now)
    }

    fn wallpaper_test_events() -> WindowEventSender {
        WindowEventSender::Headless(mpsc::channel().0)
    }

    #[test]
    fn fractional_dpi_rounds_cells_before_sizing_the_configured_grid() {
        let mut prepared = test_configuration(Instant::now()).prepared;
        prepared.config.dimensions =
            config41::WindowDimensions::try_from("103x37".to_owned()).unwrap();
        prepared.config.dpi_scale = None;
        prepared.config.gutter = true;
        prepared.font_system = FontSystem::new(None, 20.0, 1);
        let scale = 1.25;
        let mut fonts = prepared.font_system.fork();
        fonts.set_scale_factor(scale as f32);
        let logical = requested_window_size(&prepared, None).to_physical(scale);
        let fitted = requested_window_size(&prepared, Some(scale)).to_physical(scale);
        let grid = |size| renderer_sw41::startup_grid_dimensions(&fonts, true, size);
        let expected = (103, 37);

        assert_ne!(grid(logical), expected);
        assert_eq!(grid(fitted), expected);
        prepared.config.dpi_scale = Some(1.25);
        assert_eq!(
            requested_window_size(&prepared, Some(2.0)).to_physical::<u32>(2.0),
            fitted
        );
    }

    #[test]
    fn reconciling_session_config_resets_the_previous_fixed_dpi() {
        let mut prepared = test_configuration(Instant::now()).prepared;
        let mut config = prepared.config.clone();
        config.dpi_scale = Some(1.0);
        prepared.reconcile_window_config(config.clone(), 1.25);
        let base_pitch = (
            prepared.font_system.cell_width,
            prepared.font_system.cell_height,
        );

        config.dpi_scale = Some(2.0);
        prepared.reconcile_window_config(config.clone(), 1.25);
        assert_ne!(
            (
                prepared.font_system.cell_width,
                prepared.font_system.cell_height
            ),
            base_pitch,
        );

        config.dpi_scale = Some(1.0);
        prepared.reconcile_window_config(config, 1.25);
        assert_eq!(
            (
                prepared.font_system.cell_width,
                prepared.font_system.cell_height
            ),
            base_pitch,
        );
    }

    #[test]
    fn font_fitting_preserves_size_choices_made_before_the_session_opens() {
        let requested = PhysicalSize::new(800, 600);
        let resized = PhysicalSize::new(1024, 768);
        let compositor_sized = StartupSize::new(resized, requested);
        assert!(!compositor_sized.can_fit_fonts);

        let mut startup = StartupSize::new(requested, requested);
        assert!(!startup.resize(requested, None));
        assert!(startup.can_fit_fonts);

        assert!(startup.resize(resized, None));
        assert!(startup.resize(requested, None));
        assert!(!startup.can_fit_fonts);
    }

    #[test]
    fn expected_startup_resize_preserves_font_fit_eligibility() {
        let requested = PhysicalSize::new(800, 600);
        let target = PhysicalSize::new(820, 620);
        let mut startup = StartupSize::new(requested, requested);

        assert!(startup.resize(target, Some(target)));
        assert!(startup.can_fit_fonts);

        let clamped = PhysicalSize::new(825, 625);
        assert!(startup.resize(clamped, Some(requested)));
        assert!(!startup.can_fit_fonts);
    }

    #[test]
    fn only_pending_initial_discovery_can_fit_the_open_window() {
        let mut configuration = test_configuration(Instant::now());
        let config = configuration.prepared.config.clone();
        let dimensions = PhysicalSize::new(800, 480);
        let mut size = StartupSize::new(dimensions, dimensions);
        configuration.settle_fonts(&mut size, config.clone());
        assert!(!size.can_fit_fonts);

        // A new PTY window can still fit the final metrics after it settles.
        let mut configuration = test_configuration(Instant::now());
        configuration.prepared.command = Some(None);
        let mut size = StartupSize::new(dimensions, dimensions);
        configuration.settle_fonts(&mut size, config.clone());
        assert!(size.can_fit_fonts);

        configuration.settle_fonts(
            &mut size,
            config41::Config {
                font_size: config.font_size + 1.0,
                ..config
            },
        );
        assert!(!size.can_fit_fonts);
    }

    #[test]
    fn only_the_expected_font_resize_can_finish_settling_early() {
        let now = Instant::now();
        let target = PhysicalSize::new(800, 600);
        let mut config = test_configuration(now);
        config.sizing = InitialSizing::WaitingForResize(target);
        config.resized(target, now);
        assert_eq!(config.settle_at, now);

        config.sizing = InitialSizing::WaitingForResize(target);
        config.resized(PhysicalSize::new(1024, 768), now);
        assert_eq!(config.settle_at, now + CONFIGURE_SETTLE_TIME);
        let later = now + Duration::from_millis(10);
        config.resized(target, later);
        assert_eq!(config.settle_at, later + CONFIGURE_SETTLE_TIME);
    }

    #[test]
    fn confirming_a_dpi_fit_does_not_extend_the_configure_deadline() {
        let now = Instant::now();
        let mut config = test_configuration(now);
        let target = PhysicalSize::new(1040, 651);
        config.scale_resize = Some(target);
        config.resized(target, now + Duration::from_millis(25));
        assert_eq!(config.settle_at, now + CONFIGURE_SETTLE_TIME);
        assert_eq!(config.scale_resize, None);
    }

    #[test]
    fn configure_settle_time_is_capped_and_a_forwarded_deadline_can_wake_it_earlier() {
        let now = Instant::now();
        let mut config = test_configuration(now);
        assert_eq!(config.settle_at, now + CONFIGURE_SETTLE_TIME);

        config.extend_settle_time(now + Duration::from_millis(25));
        assert_eq!(config.settle_at, now + Duration::from_millis(75));
        config.extend_settle_time(now + Duration::from_millis(225));
        let settle_by = now + Duration::from_millis(250);
        assert_eq!(config.settle_at, settle_by);

        let phase = WindowLaunchPhase::Configuring(Box::new(config));
        let forwarded = now + Duration::from_millis(200);
        let requester = WindowRequester::Broker(LaunchId::with_deadline(forwarded));
        assert_eq!(phase.next_deadline(None), settle_by);
        assert_eq!(phase.next_deadline(Some(&requester)), forwarded);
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
        let (events, _) = mpsc::channel();
        let now = Instant::now();
        let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
        let (source, _) = add_quit_test_window(&mut app, 1);
        let requester = app.windows[&source.id].render.event_proxy.clone();
        let setup = SessionSetup::new(requester.address, None, now);
        app.finish_expired_session(
            &setup,
            Some(&WindowRequester::Local(requester)),
            setup.deadline,
        );
        assert!(setup.canceled.load(Ordering::Acquire));
        {
            let input = app.windows[&source.id].render.input_state.lock();
            let message = &input.toast.as_ref().unwrap().text;
            assert!(message.contains("shell may have started"));
            assert!(message.contains("Timed out during session setup"));
        }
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
            SessionSetup {
                address,
                canceled: Arc::default(),
                deadline: Instant::now(),
            },
            WindowEventSender::Headless(events),
            WindowWorkerLifetime::reserve_session(&Arc::default()).unwrap(),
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
    fn an_expired_forwarded_session_keeps_its_worker_slot_until_exit() {
        let (events, replies) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (started, running) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        let now = Instant::now();
        let launch = LaunchId::with_deadline(now + timeout);
        let mut app = AppHost::new(WindowEventSender::Headless(events.clone()), None, None, now);
        let workers = app.forwarded_session_workers.clone();
        let other_slots: Vec<_> = (1..MAX_SESSION_WORKERS_PER_ORIGIN)
            .map(|_| WindowWorkerLifetime::reserve_session(&workers).unwrap())
            .collect();
        let setup = SessionSetup::new(
            WindowAddress {
                id: WindowId::dummy(),
                generation: 0,
            },
            Some(launch),
            now,
        );
        start_session_worker(
            setup.clone(),
            WindowEventSender::Headless(events),
            WindowWorkerLifetime::reserve_session(&workers).unwrap(),
            move || {
                started.send(()).unwrap();
                blocked.recv_timeout(timeout).unwrap();
                Err(LaunchReply::Failed("late session result".into()))
            },
        )
        .unwrap();
        running.recv_timeout(timeout).unwrap();
        app.finish_expired_session(
            &setup,
            Some(&WindowRequester::Broker(launch)),
            launch.deadline,
        );
        assert!(setup.stopped());
        assert!(WindowWorkerLifetime::reserve_session(&workers).is_none());
        assert!(app.begin_session_setup(None).is_some());
        release.send(()).unwrap();
        drop(app);
        assert!(matches!(
            replies.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        let deadline = Instant::now() + timeout;
        while workers.load(Ordering::Acquire) != other_slots.len() {
            assert!(
                Instant::now() < deadline,
                "expired worker did not release its slot"
            );
            thread::yield_now();
        }
        assert!(WindowWorkerLifetime::reserve_session(&workers).is_some());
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
            SessionSetup::new(address, None, Instant::now()),
            WindowEventSender::Headless(events),
            WindowWorkerLifetime::reserve_session(&Arc::default()).unwrap(),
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

    #[cfg(unix)]
    #[test]
    fn preparing_a_forwarded_window_does_not_start_its_command() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let prepared = prepare_forwarded_window(
            Launch {
                cwd: Some(dir.path().as_os_str().to_owned()),
                command: Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf started > started".into(),
                ]),
                environment: Vec::new(),
                umask: Some(0o077),
            },
            wallpaper_test_events(),
        );
        assert_eq!(prepared.umask, Some(0o077));
        assert!(prepared.command.flatten().is_some());
        assert!(!marker.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_environment_keeps_the_wayland_display_but_not_the_inherited_socket() {
        let prepared = prepare_forwarded_window(
            Launch {
                cwd: None,
                command: None,
                environment: vec![
                    ("WAYLAND_SOCKET".into(), "42".into()),
                    ("WAYLAND_DISPLAY".into(), "wayland-2".into()),
                ],
                umask: None,
            },
            wallpaper_test_events(),
        );
        assert_eq!(
            prepared.environment.unwrap().as_ref(),
            &[(
                OsString::from("WAYLAND_DISPLAY"),
                OsString::from("wayland-2")
            )]
        );
    }

    #[cfg(unix)]
    fn running_test_shell() -> (
        tempfile::TempDir,
        PreparedWindow,
        StartingShell,
        mpsc::Receiver<AppEvent>,
    ) {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("test-shell");
        std::fs::write(&script, "#!/bin/sh\n: > ready\nexec /bin/cat\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let prepared = prepare_forwarded_window(
            Launch {
                cwd: Some(dir.path().as_os_str().to_owned()),
                command: None,
                environment: vec![("SHELL".into(), script.into_os_string())],
                umask: None,
            },
            wallpaper_test_events(),
        );
        let (events, replies) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(5);
        let shell = start_shell(
            &prepared,
            deadline,
            WindowEventSender::Headless(events),
            WindowWorkerLifetime::reserve_session(&Arc::default()).unwrap(),
        )
        .unwrap();
        while !dir.path().join("ready").exists() {
            assert!(Instant::now() < deadline, "shell did not start");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(replies.try_recv(), Err(mpsc::TryRecvError::Empty)));
        (dir, prepared, shell, replies)
    }

    #[cfg(unix)]
    #[test]
    fn closing_a_configuring_window_releases_the_shell_without_publishing_it() {
        let (_dir, prepared, shell, replies) = running_test_shell();
        let now = Instant::now();
        let mut config = WindowConfiguration::new(prepared, InitialSizing::Complete, 1.0, now);
        config.shell = Some(shell);
        let phase = WindowLaunchPhase::Configuring(Box::new(config));
        let (events, _) = mpsc::channel();
        let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
        let (source, _) = add_quit_test_window(&mut app, 1);
        let requester = WindowRequester::Local(app.windows[&source.id].render.event_proxy.clone());
        app.cancel_window_launch(Some(&requester), &phase);
        drop(phase);
        assert!(
            app.windows[&source.id]
                .render
                .input_state
                .lock()
                .toast
                .as_ref()
                .unwrap()
                .text
                .contains("shell may have started")
        );
        assert!(matches!(
            replies.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn shell_runs_before_window_settles_and_receives_the_final_grid() {
        let (_dir, prepared, shell, replies) = running_test_shell();
        let setup = SessionSetup::new(
            WindowAddress {
                id: WindowId::dummy(),
                generation: 1,
            },
            None,
            Instant::now(),
        );
        shell
            .settled
            .send(SettledWindow {
                setup: setup.clone(),
                prepared,
                grid: (103, 37),
            })
            .unwrap();
        let AppEvent::SessionPrepared(address, Ok(spawned)) =
            replies.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected a shell session");
        };
        assert!(address == setup.address);
        let tab = spawned.session.unwrap().tab;
        let terminal = tab.terminal.lock();
        let viewport = terminal.viewport();
        assert_eq!(viewport.cols, 103);
        assert_eq!(
            terminal41::view::total_rows(terminal.active(), viewport),
            37
        );
        assert!(
            tab.pty
                .is_current_geometry(session::pty_geometry(&terminal))
        );
    }

    #[cfg(unix)]
    fn wait_for_child_exit(route: &session::SessionRoute) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !route.exited.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "child did not exit");
            thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }

    #[cfg(unix)]
    fn spawn_test_command(script: &str) -> (session::Session, mpsc::Receiver<AppEvent>) {
        let mut prepared = prepare_window(
            None,
            WindowStart::Session(Some(LaunchCommand::Argv(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
            ]))),
            None,
            None,
            wallpaper_test_events(),
        );
        prepared
            .render_thread_handle
            .set(thread::current())
            .unwrap();
        let (send, events) = mpsc::channel();
        let session =
            spawn_prepared_session(&mut prepared, (80, 24), WindowEventSender::Headless(send))
                .unwrap()
                .unwrap();
        (session, events)
    }

    #[cfg(unix)]
    #[test]
    fn explicit_command_completion_survives_exit_before_endpoint_registration() {
        let (session, events) = spawn_test_command("exit 7");
        let id = session.tab.id;
        wait_for_child_exit(&session.tab.route);
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));

        let (mut host, _) = crate::window_host::headless_host();
        host.input.endpoints.insert(id, session.endpoint);
        (session.start_terminal)().unwrap();

        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            AppEvent::Tab(tab, crate::window_host::TabMessage::LaunchCommandFinished(Some(7)))
                if tab == id
        ));
        assert!(events.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn explicit_command_completion_reports_signal_after_endpoint_registration() {
        let (session, events) = spawn_test_command("read -r line; kill -TERM \"$$\"");
        let id = session.tab.id;
        let (mut host, _) = crate::window_host::headless_host();
        host.input.endpoints.insert(id, session.endpoint);
        (session.start_terminal)().unwrap();
        host.input
            .endpoints
            .get_mut(&id)
            .unwrap()
            .writer
            .write(b"\n")
            .unwrap();
        wait_for_child_exit(&session.tab.route);

        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            AppEvent::Tab(tab, crate::window_host::TabMessage::LaunchCommandFinished(None))
                if tab == id
        ));
        assert!(events.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn forwarded_sessions_create_files_with_their_requesting_launchers_mask() {
        use std::os::unix::fs::PermissionsExt;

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
            let mut prepared = prepare_forwarded_window(
                Launch {
                    cwd: Some(dir.path().as_os_str().to_owned()),
                    command: Some(command(&forwarded_path)),
                    environment: Vec::new(),
                    umask: Some(umask),
                },
                wallpaper_test_events(),
            );
            prepared
                .render_thread_handle
                .set(thread::current())
                .unwrap();
            let (send, _events) = mpsc::channel();
            let send = WindowEventSender::Headless(send);
            let session = spawn_prepared_session(&mut prepared, (80, 24), send.clone())
                .unwrap()
                .unwrap();
            wait_for_child_exit(&session.tab.route);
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
            let mut follow_up = prepare_local_window(
                launch,
                WindowStart::Session(None),
                &|| false,
                wallpaper_test_events(),
            )
            .unwrap();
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
            wait_for_child_exit(&follow_up.tab.route);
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
            wallpaper_test_events(),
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
}

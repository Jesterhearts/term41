mod sizing;

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use font41::FontSystem;
use parking_lot::Mutex;
use pty_pipe41::LaunchCommand;
use renderer_sw41::StartupPresenter;
use renderer41::compute_gutter_width;
#[cfg(test)]
use winit::dpi::PhysicalSize;
use winit::dpi::Size;
use winit::event::Ime;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
#[cfg(target_os = "linux")]
use winit::platform::wayland::ActiveEventLoopExtWayland;
use winit::window::Window;
use winit::window::WindowId;

use self::sizing::InitialSizing;
use self::sizing::StartupSize;
use self::sizing::WindowConfiguration;
use self::sizing::fitted_window_size;
use self::sizing::requested_window_size;
use super::AppEvent;
use super::AppHost;
use super::CapturedWindowEvent;
use super::InitialLaunch;
use super::WindowAddress;
use super::WindowEventSender;
use super::WindowLifecycleEvent;
use super::WindowProxy;
use super::tab_drop;
use super::tab_drop::WindowPosition;
use crate::instance::LaunchId;
use crate::instance::LaunchReply;
use crate::instance::LaunchStage;
use crate::instance::ShellLaunch;
use crate::renderer::RenderEvent;
use crate::renderer::RenderHost;
use crate::renderer::RenderRestartSettings;
use crate::renderer::startup_background::StartupWallpaper;
use crate::session;
use crate::session::LaunchEnvironment;
use crate::session::LaunchFailure;
use crate::window_host::ImeOwner;
use crate::window_host::InputState;
#[cfg(test)]
use crate::window_host::MouseRuntime;
use crate::window_host::RenderRuntime;
use crate::window_host::SessionLaunchData;
use crate::window_host::StartupState;
use crate::window_host::TabId;
use crate::window_host::WindowHost;
use crate::window_host::WindowHostInit;
use crate::window_host::WindowMessage;
use crate::window_host::WindowMetrics;
use crate::window_host::create_window;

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

enum WindowStart {
    Shell,
    Command(LaunchCommand),
    Transfer {
        id: TabId,
        position: Option<WindowPosition>,
    },
}

impl WindowStart {
    fn from_command(command: Option<LaunchCommand>) -> Self {
        command.map_or(Self::Shell, Self::Command)
    }

    fn needs_session(&self) -> bool {
        matches!(self, Self::Shell | Self::Command(_))
    }

    fn position(&self) -> Option<WindowPosition> {
        match self {
            Self::Transfer { position, .. } => *position,
            Self::Shell | Self::Command(_) => None,
        }
    }
}

pub(crate) struct PreparedWindow {
    window: WindowSetup,
    start: WindowStart,
}

struct WindowSetup {
    wallpaper: Option<StartupWallpaper>,
    cwd: Option<PathBuf>,
    environment: Option<LaunchEnvironment>,
    umask: Option<u16>,
    config: Arc<config41::Config>,
    font_system: FontSystem,
    render_thread_handle: Arc<term41::RenderWake>,
    tab_id: TabId,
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
    #[cfg(target_os = "linux")]
    x11_watch: StartupX11Watch,
}

#[cfg(target_os = "linux")]
#[derive(PartialEq, Eq)]
enum StartupX11Watch {
    WaitingForPaint,
    Painted,
    Watching,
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
        match presenter.present_initial_surface(&self.window) {
            Ok(()) => {
                #[cfg(target_os = "linux")]
                if self.x11_watch == StartupX11Watch::WaitingForPaint
                    && super::linux_window::x11_window_id(&self.window).is_some()
                {
                    self.x11_watch = StartupX11Watch::Painted;
                }
            }
            Err(error) => tracing::warn!("Could not repaint the startup surface: {error}"),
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
            WindowLaunchPhase::StartingSession(setup) => setup.start.deadline,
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

const MAX_STARTUP_EVENTS: usize = 256;
const MAX_STARTUP_TEXT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartupStateEvent {
    Focus,
    Modifiers,
    ImeEnabled,
    Occlusion,
    Cursor,
    Resize,
    Scale,
}

fn startup_state_event(event: &WindowEvent) -> Option<StartupStateEvent> {
    Some(match event {
        WindowEvent::Focused(_) => StartupStateEvent::Focus,
        WindowEvent::ModifiersChanged(_) => StartupStateEvent::Modifiers,
        WindowEvent::Ime(Ime::Enabled | Ime::Disabled) => StartupStateEvent::ImeEnabled,
        WindowEvent::Occluded(_) => StartupStateEvent::Occlusion,
        WindowEvent::CursorMoved { .. } | WindowEvent::CursorLeft { .. } => {
            StartupStateEvent::Cursor
        }
        WindowEvent::Resized(_) => StartupStateEvent::Resize,
        WindowEvent::ScaleFactorChanged { .. } => StartupStateEvent::Scale,
        _ => return None,
    })
}

fn startup_text_bytes(event: &WindowEvent) -> usize {
    match event {
        WindowEvent::Ime(Ime::Commit(text) | Ime::Preedit(text, _)) => text.capacity(),
        WindowEvent::KeyboardInput { event, .. } => {
            use winit::keyboard::Key;

            let key_bytes = |key: &Key| match key {
                Key::Character(text) => text.len(),
                _ => 0,
            };
            let bytes = key_bytes(&event.logical_key)
                .saturating_add(event.text.as_ref().map_or(0, |text| text.len()));
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            let bytes = {
                use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

                bytes
                    .saturating_add(key_bytes(&event.key_without_modifiers()))
                    .saturating_add(event.text_with_all_modifiers().map_or(0, str::len))
            };
            bytes
        }
        _ => 0,
    }
}

#[derive(Default)]
struct StartupInput {
    events: Vec<CapturedWindowEvent>,
    text_bytes: usize,
    last_was_cursor_move: bool,
    received_focus: bool,
    overflowed: bool,
    canceled_input: bool,
    canceled_preedit_active: Option<bool>,
}

impl StartupInput {
    fn record(
        &mut self,
        event: CapturedWindowEvent,
        replay: bool,
    ) {
        if !replay {
            self.last_was_cursor_move = false;
            return;
        }
        self.received_focus |= matches!(event.event, WindowEvent::Focused(true));
        if self.overflowed {
            self.record_state(event);
            return;
        }
        let cursor_move = matches!(event.event, WindowEvent::CursorMoved { .. });
        if cursor_move && self.last_was_cursor_move {
            self.events.pop();
        }
        self.text_bytes = self
            .text_bytes
            .saturating_add(startup_text_bytes(&event.event));
        if self.events.len() == MAX_STARTUP_EVENTS || self.text_bytes > MAX_STARTUP_TEXT_BYTES {
            // Replaying a partial key or IME sequence can change its meaning.
            // Keep the latest window state in arrival order and cancel all
            // typing.
            self.overflowed = true;
            for queued in std::mem::take(&mut self.events) {
                self.record_state(queued);
            }
            self.record_state(event);
            return;
        }
        self.events.push(event);
        self.last_was_cursor_move = cursor_move;
    }

    fn record_state(
        &mut self,
        event: CapturedWindowEvent,
    ) {
        match &event.event {
            WindowEvent::Ime(Ime::Preedit(text, _)) if !text.is_empty() => {
                self.canceled_preedit_active = Some(true);
            }
            WindowEvent::Ime(Ime::Preedit(_, _)) => {
                // The IME can clear preedit immediately before committing it.
                self.canceled_preedit_active = self.canceled_preedit_active.map(|_| false);
            }
            WindowEvent::Ime(Ime::Commit(_) | Ime::Disabled) => self.canceled_preedit_active = None,
            _ => {}
        }
        if let Some(kind) = startup_state_event(&event.event) {
            self.events
                .retain(|queued| startup_state_event(&queued.event) != Some(kind));
            self.events.push(event);
        } else {
            self.canceled_input = true;
        }
    }
}

impl PendingWindow {
    pub(super) fn window(&self) -> &Window {
        &self.surface.window
    }

    #[cfg(target_os = "linux")]
    pub(super) fn watch_x11_lock_keys(
        &mut self,
        keys: &mut super::lock_keys::X11LockKeys,
    ) {
        if self.surface.x11_watch != StartupX11Watch::Watching {
            keys.watch(&self.surface.window);
            self.surface.x11_watch = StartupX11Watch::Watching;
        }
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

struct SessionStart {
    spawn: Arc<session::SessionSpawn>,
    deadline: Instant,
}

impl SessionStart {
    fn new(deadline: Instant) -> Self {
        Self {
            spawn: Arc::default(),
            deadline,
        }
    }
}

impl Drop for SessionStart {
    fn drop(&mut self) {
        self.spawn.cancel();
    }
}

struct SessionSetup {
    address: WindowAddress,
    start: SessionStart,
}

impl SessionSetup {
    fn new(
        address: WindowAddress,
        launch: Option<LaunchId>,
        now: Instant,
    ) -> Self {
        Self {
            address,
            start: SessionStart::new(
                launch.map_or(now + LOCAL_SESSION_SETUP_TIMEOUT, |id| id.deadline),
            ),
        }
    }

    fn expired(
        &self,
        now: Instant,
    ) -> bool {
        now >= self.start.deadline
    }
}

pub(crate) struct SpawnedSession {
    prepared: WindowSetup,
    session: Option<session::Session>,
}

pub(super) fn presentation_failure(startup: &StartupState) -> Option<&'static str> {
    (!startup.launch_presented
        && startup.software_only
        && startup.present_failures >= crate::window_host::MAX_PRESENT_FAILURES)
        .then_some("software: could not present the first frame")
}

impl PreparedWindow {
    #[cfg(all(test, unix))]
    pub(super) fn position(&self) -> Option<WindowPosition> {
        self.start.position()
    }

    #[cfg(all(test, unix))]
    pub(super) fn launch_data(&self) -> SessionLaunchData {
        SessionLaunchData {
            directory: self.window.cwd.clone(),
            environment: self.window.environment.clone(),
            umask: self.window.umask,
        }
    }
}

impl WindowSetup {
    fn reconcile_config(
        &mut self,
        current: Arc<config41::Config>,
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
    let tab_id = match &start {
        WindowStart::Transfer { id, .. } => *id,
        WindowStart::Shell | WindowStart::Command(_) => session::next_tab_id(),
    };
    PreparedWindow {
        window: WindowSetup {
            wallpaper: Some(wallpaper),
            cwd,
            environment,
            umask,
            config,
            font_system,
            render_thread_handle,
            tab_id,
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
    let activation = {
        environment.retain(|(key, _)| key != "WAYLAND_SOCKET");
        DesktopActivation::take_from(&mut environment)
    };
    #[cfg(windows)]
    let cwd = cwd.or_else(|| {
        environment
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("USERPROFILE"))
            .map(|(_, value)| PathBuf::from(value))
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

fn prepare_initial_window(
    launch: InitialLaunch,
    events: WindowEventSender,
) -> PreparedWindow {
    #[cfg(any(windows, target_os = "linux"))]
    {
        prepare_window_with_environment(
            launch.cwd,
            WindowStart::from_command(launch.command),
            launch.environment,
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
const PREPARATION_WORKERS_BUSY: &str = "Too many window preparations are still running";

fn create_pending_surface(
    event_loop: &ActiveEventLoop,
    mut prepared: PreparedWindow,
    shell: Option<StartingShell>,
    start_time: Instant,
    app_started: Instant,
    focus_serial: u64,
) -> Result<(PendingSurface, WindowConfiguration), LaunchFailure> {
    let needs_session = prepared.start.needs_session();
    let config = &prepared.window.config;
    let render_settings = RenderRestartSettings::from_config(config);
    prepared.window.font_system.sync_loaded_fonts();
    let requested = requested_window_size(&prepared, None);
    let sizing = if !prepared.window.font_system.has_loaded_fonts() && needs_session {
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
        std::mem::take(&mut prepared.window.activation).for_window(event_loop),
    )
    .map_err(|error| LaunchFailure::classify(error.to_string(), shell.is_some()))?;
    tab_drop::position_transfer_window(&window, prepared.start.position());
    let native_scale = window.scale_factor();
    let wayland = WindowHost::uses_whole_logical_pixels(&window);
    let mut initial_pixels = requested.to_physical(native_scale);
    if matches!(requested, Size::Physical(_)) && wayland {
        initial_pixels = initial_pixels
            .to_logical::<u32>(native_scale)
            .to_physical(native_scale);
    }
    let mut size = StartupSize::new(window.inner_size(), initial_pixels);
    size.can_fit_fonts &= !config.fullscreen;
    let mut scale_resize = None;
    if needs_session && size.can_fit_fonts {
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
        prepared.window.font_system.fork(),
        scale,
        config.gutter,
        app_started,
    );
    let mut wallpaper = prepared
        .window
        .wallpaper
        .take()
        .expect("initial wallpaper setup");
    let changed = wallpaper.reconcile(config);
    wallpaper.update(presenter.as_mut(), changed);
    let ready = match &mut presenter {
        None => Err("software: cannot create a drawing surface".into()),
        Some(presenter) if needs_session => presenter
            .present_initial_surface(&window)
            .map_err(|error| format!("software: cannot present the initial surface: {error}")),
        Some(_) => Ok(()),
    };
    // A maximization or async size request can still be pending. Wayland can
    // also send the tiled size after the first startup buffer maps the window.
    let expect_configure =
        needs_session && (scale_resize.is_some() || config.fullscreen || wayland);
    #[cfg(target_os = "linux")]
    let x11_watch = if needs_session
        && ready.is_ok()
        && super::linux_window::x11_window_id(&window).is_some()
    {
        StartupX11Watch::Painted
    } else {
        StartupX11Watch::WaitingForPaint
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
        #[cfg(target_os = "linux")]
        x11_watch,
    };
    let now = Instant::now();
    let mut configuration = WindowConfiguration::new(prepared, sizing, native_scale, now);
    if expect_configure {
        configuration.extend_settle_time(now);
    }
    configuration.shell = shell;
    configuration.scale_resize = scale_resize;
    Ok((surface, configuration))
}

fn report_initial_launch_failure(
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

fn session_request(
    prepared: &WindowSetup,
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
        window_sync_epoch: None,
    }
}

fn reconcile_session_config(config: &mut Arc<config41::Config>) {
    // The worker can start after a reload. Refresh the settings that affect
    // the child environment without changing the grid chosen for this launch.
    let current = config41::config();
    if config.feature_permissions == current.feature_permissions
        && config.shell_integration.hooks == current.shell_integration.hooks
        && config.command_editor.enabled == current.command_editor.enabled
    {
        return;
    }
    let config = Arc::make_mut(config);
    config.feature_permissions = current.feature_permissions.clone();
    config.shell_integration.hooks = current.shell_integration.hooks;
    config.command_editor.enabled = current.command_editor.enabled;
}

fn spawn_prepared_session(
    prepared: PreparedWindow,
    grid: (u32, u32),
    events: WindowEventSender,
    spawn: &session::SessionSpawn,
    deadline: Instant,
) -> io::Result<SpawnedSession> {
    let command = match prepared.start {
        WindowStart::Shell => None,
        WindowStart::Command(command) => Some(command),
        WindowStart::Transfer { .. } => unreachable!("tab transfers already have a PTY"),
    };
    let mut prepared = prepared.window;
    reconcile_session_config(&mut prepared.config);
    let session = session::spawn_session_before(
        session_request(&prepared, grid, command),
        &prepared.config,
        &prepared.font_system,
        prepared.render_thread_handle.clone(),
        events,
        spawn,
        deadline,
    )?;
    Ok(SpawnedSession {
        prepared,
        session: Some(session),
    })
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

fn session_result<T>(spawn: impl FnOnce() -> Result<T, LaunchFailure>) -> Result<T, LaunchFailure> {
    catch_unwind(AssertUnwindSafe(spawn)).unwrap_or_else(|_| {
        Err(LaunchFailure::PossiblyStarted(
            "Session setup panicked".into(),
        ))
    })
}

fn start_session_worker(
    setup: &SessionSetup,
    events: WindowEventSender,
    lifetime: WindowWorkerLifetime,
    prepare: impl FnOnce(&session::SessionSpawn, Instant) -> Result<Box<SpawnedSession>, LaunchFailure>
    + Send
    + 'static,
) -> io::Result<()> {
    let address = setup.address;
    let spawn = setup.start.spawn.clone();
    let deadline = setup.start.deadline;
    run_session_worker(lifetime, move || {
        if spawn.check_running(deadline).is_err() {
            return;
        }
        let result = session_result(|| prepare(&spawn, deadline));
        if spawn.check_running(deadline).is_ok() {
            events.send(AppEvent::SessionPrepared(address, result));
        }
    })
}

struct SettledWindow {
    address: WindowAddress,
    prepared: PreparedWindow,
    grid: (u32, u32),
}

struct StartingShell {
    start: SessionStart,
    settled: mpsc::Sender<SettledWindow>,
}

// Only the worker waits. Dropping the sender on a failed or canceled window
// releases the session, and dropping its start guard prevents a pending spawn.
fn start_shell(
    prepared: &WindowSetup,
    deadline: Instant,
    events: WindowEventSender,
    lifetime: WindowWorkerLifetime,
) -> io::Result<StartingShell> {
    let (settled, window) = mpsc::channel();
    let start = SessionStart::new(deadline);
    start_shell_worker(prepared, &start, events, lifetime, window)?;
    Ok(StartingShell { settled, start })
}

fn start_shell_worker(
    prepared: &WindowSetup,
    start: &SessionStart,
    events: WindowEventSender,
    lifetime: WindowWorkerLifetime,
    window: mpsc::Receiver<SettledWindow>,
) -> io::Result<()> {
    // The maximized grid depends on the size the compositor assigns.
    let dimensions = if prepared.config.fullscreen {
        config41::WindowDimensions::default()
    } else {
        prepared.config.dimensions
    };
    let request = session_request(prepared, dimensions.grid(), None);
    let mut config = prepared.config.clone();
    let fonts = prepared.font_system.fork();
    let renderer = prepared.render_thread_handle.clone();
    let spawn = start.spawn.clone();
    let deadline = start.deadline;
    run_session_worker(lifetime, move || {
        if spawn.check_running(deadline).is_err() {
            return;
        }
        let (window, provisional) = match window.try_recv() {
            Err(mpsc::TryRecvError::Disconnected) => return,
            Ok(window) => (window, None),
            Err(mpsc::TryRecvError::Empty) => {
                let session = session_result(|| {
                    reconcile_session_config(&mut config);
                    session::spawn_session_before(
                        request,
                        &config,
                        &fonts,
                        renderer,
                        events.clone(),
                        &spawn,
                        deadline,
                    )
                    .map_err(LaunchFailure::from_pty_error)
                });
                let Ok(window) = window.recv() else { return };
                (window, Some(session))
            }
        };
        let SettledWindow {
            address,
            prepared,
            grid,
        } = window;
        if spawn.check_running(deadline).is_err() {
            return;
        }
        let result = session_result(|| {
            let Some(session) = provisional else {
                return spawn_prepared_session(prepared, grid, events.clone(), &spawn, deadline)
                    .map(Box::new)
                    .map_err(LaunchFailure::from_pty_error);
            };
            let session = session?;
            let prepared = prepared.window;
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
        if spawn.check_running(deadline).is_ok() {
            events.send(AppEvent::SessionPrepared(address, result));
        }
    })
}

type WindowWorkerLifetime = runtime41::SlotPermit<'static>;

impl super::LaunchState {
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
        }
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
                .map_err(|error| LaunchFailure::NotStarted(error.to_string())),
            Err(_) => Err(LaunchFailure::NotStarted(
                "window preparation failed".into(),
            )),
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

fn reconcile_open_window_config(
    surface: &mut PendingSurface,
    spawned: &mut SpawnedSession,
) {
    // Apply configuration changes from PTY setup before interpreting child
    // output.
    let prepared = &mut spawned.prepared;
    let snapshot = config41::config_snapshot();
    let fonts_changed =
        prepared.reconcile_window_config(snapshot.settings.clone(), surface.window.scale_factor());
    surface.size.can_fit_fonts &= !fonts_changed;
    let changed = surface.wallpaper.reconcile(&prepared.config);
    surface
        .wallpaper
        .update(surface.presenter.as_mut(), changed);
    if let Some(session) = &spawned.session {
        crate::renderer::grid::apply_tab_settings(
            &session.tab,
            &prepared.config,
            snapshot.allows_scrollback_trim(),
        );
    }
    if let Some(presenter) = &mut surface.presenter {
        presenter
            .painter_mut()
            .set_layout(prepared.font_system.fork(), prepared.config.gutter);
    }
}

fn spawn_render_thread(
    prepared: WindowSetup,
    render_settings: RenderRestartSettings,
    window: Arc<Window>,
    display: winit::event_loop::OwnedDisplayHandle,
    render: &RenderRuntime,
    event_rx: mpsc::Receiver<RenderEvent>,
    transfer_rx: mpsc::Receiver<crate::window_host::TabTransfer>,
    startup_release_rx: mpsc::Receiver<Vec<crate::window_host::Tab>>,
    start_time: Instant,
    app_started: Instant,
    background: Option<crate::renderer::startup_background::StartupBackground>,
    fit_initial_fonts: bool,
) -> io::Result<()> {
    let WindowSetup {
        cwd,
        config,
        font_system,
        render_thread_handle,
        tab_id,
        ..
    } = prepared;
    let proxy = render.event_proxy.clone();
    let input_state = render.input_state.clone();
    let config_reload = render.config_reload.clone();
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
                let mut config = Arc::unwrap_or_clone(config);
                render_settings.apply_to(&mut config);
                config.script_permissions = config41::config().script_permissions.clone();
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
                    fit_initial_fonts,
                )
            }))
            .unwrap_or(Err("render thread panicked"));
            proxy.send_lifecycle_event(WindowLifecycleEvent::RenderStopped(result));
        })
        .map(|_| ())
}

impl AppHost {
    #[cfg(target_os = "linux")]
    pub(super) fn watch_painted_x11_windows(&mut self) {
        // Subscribe after the first software buffer but before PTY setup can
        // delay the replay of lock-key snapshots.
        for pending in self.launch.pending_windows.values_mut() {
            if pending.surface.x11_watch == StartupX11Watch::Painted {
                pending.watch_x11_lock_keys(&mut self.x11.lock_keys);
            }
        }
    }

    pub(super) fn refresh_pending_wallpapers(&mut self) {
        if !self.launch.pending_windows.is_empty() {
            let config = config41::config();
            for pending in self.launch.pending_windows.values_mut() {
                pending.surface.refresh_wallpaper(&config);
            }
        }
    }

    pub(super) fn start_initial_window(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        if let Some(launch) = self.launch.initial_launch.take() {
            let prepared = prepare_initial_window(launch, self.proxy.clone());
            self.begin_window_launch(event_loop, prepared, None, self.start_time);
        }
    }

    pub(super) fn prepare_broker_window_async(
        &mut self,
        id: LaunchId,
        launch: ShellLaunch,
    ) {
        self.advance_quit();
        if self.quit.committed() {
            if let Some(server) = &self.server {
                server.complete(id, LaunchReply::Retry);
            }
            return;
        }
        let requester = WindowRequester::Broker(id);
        if self.advance_window_launch(
            Some(&requester),
            LaunchStage::Queued,
            LaunchStage::Preparing,
        ) {
            let Some(lifetime) = self.launch.broker_preparation_workers.try_acquire_owned() else {
                self.finish_window_launch(
                    Some(&requester),
                    LaunchFailure::NotStarted(PREPARATION_WORKERS_BUSY.into()),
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
                    self.launch.preparing_launches.insert(id, task);
                }
                Err(error) => {
                    self.finish_window_launch(
                        Some(&requester),
                        LaunchFailure::NotStarted(error.to_string()),
                    );
                }
            }
        }
    }

    pub(super) fn handle_launch_prepared(
        &mut self,
        event_loop: &ActiveEventLoop,
        preparation: WindowPreparation,
        start_time: Instant,
        prepared: Result<Box<PreparedWindow>, LaunchFailure>,
    ) {
        self.advance_quit();
        let requester = match preparation {
            WindowPreparation::Broker(id)
                if self.launch.preparing_launches.remove(&id).is_some() =>
            {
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
                Err(failure) => self.finish_window_launch(Some(&requester), failure),
            }
        }
    }

    fn close_failed_presentations(&mut self) {
        let failed: Vec<_> = self
            .launch
            .pending_presentations
            .keys()
            .filter_map(|&address| {
                let startup = &self.window_table.get(address)?.startup;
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
                .launch
                .pending_windows
                .remove(&id)
                .expect("pending window event");
            self.cancel_window_launch(pending.requester.as_ref(), &pending.phase);
        } else {
            let pending = self
                .launch
                .pending_windows
                .get_mut(&id)
                .expect("pending window event");
            if matches!(event.event, WindowEvent::Focused(true)) {
                self.window_table.focus_serial += 1;
                pending.surface.focus_serial = self.window_table.focus_serial;
            }
            pending.handle_event(event, Instant::now());
        }
    }

    pub(super) fn handle_session_prepared(
        &mut self,
        event_loop: &ActiveEventLoop,
        address: WindowAddress,
        spawned: Result<Box<SpawnedSession>, LaunchFailure>,
    ) {
        self.advance_quit();
        let Some(PendingWindow {
            phase: WindowLaunchPhase::StartingSession(setup),
            ..
        }) = self.launch.pending_windows.get(&address.id)
        else {
            return;
        };
        if setup.address != address {
            return;
        }
        let now = Instant::now();
        let PendingWindow {
            surface,
            requester,
            phase,
        } = self.launch.pending_windows.remove(&address.id).unwrap();
        let WindowLaunchPhase::StartingSession(setup) = phase else {
            unreachable!("only session setups can report a session");
        };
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
                    self.launch
                        .pending_presentations
                        .insert(address, presentation);
                }
                Err(failure) => self.finish_window_launch(requester.as_ref(), failure),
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
            .launch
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
            prepare_local_window(launch, WindowStart::Shell, stopped, events)
        });
    }

    pub(super) fn cancel_pending_windows_for_quit(&mut self) {
        self.launch.initial_launch = None;
        self.launch.preparing_local_windows.clear();
        for (id, _) in self.launch.preparing_launches.drain() {
            if let Some(server) = &self.server {
                server.complete(id, LaunchReply::Retry);
            }
        }
        let pending = std::mem::take(&mut self.launch.pending_windows);
        for pending in pending.into_values() {
            self.cancel_window_launch(pending.requester.as_ref(), &pending.phase);
        }
    }

    pub(super) fn start_transfer_preparation(
        &self,
        request: u64,
        id: TabId,
        position: Option<WindowPosition>,
        launch: SessionLaunchData,
        start_time: Instant,
        task: &PreparationDeadline,
    ) -> io::Result<()> {
        let lifetime = self
            .launch
            .local_preparation_workers
            .try_acquire_owned()
            .ok_or_else(|| io::Error::other(PREPARATION_WORKERS_BUSY))?;
        let events = self.proxy.clone();
        start_window_preparation(
            WindowPreparation::Transfer { tab: id, request },
            start_time,
            task,
            lifetime,
            self.proxy.clone(),
            move |_| {
                Ok(prepare_window(
                    launch.directory,
                    WindowStart::Transfer { id, position },
                    launch.environment,
                    launch.umask,
                    events,
                ))
            },
        )
    }

    pub(super) fn open_transfer_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        mut prepared: PreparedWindow,
        start_time: Instant,
    ) -> Result<WindowAddress, LaunchFailure> {
        prepared.window.reconcile_config(config41::config());
        create_pending_surface(
            event_loop,
            prepared,
            None,
            start_time,
            self.start_time,
            self.window_table.focus_serial,
        )
        .and_then(|(mut surface, config)| {
            let (prepared, _) = config.settle(&mut surface);
            let WindowStart::Transfer { .. } = prepared.start else {
                unreachable!("tab transfers already have a PTY");
            };
            let address = self.window_table.allocate_address(surface.window.id());
            self.open_prepared_window(
                event_loop,
                surface,
                address,
                SpawnedSession {
                    prepared: prepared.window,
                    session: None,
                },
            )
        })
    }

    fn open_prepared_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        mut surface: PendingSurface,
        address: WindowAddress,
        mut spawned: SpawnedSession,
    ) -> Result<WindowAddress, LaunchFailure> {
        reconcile_open_window_config(&mut surface, &mut spawned);
        let PendingSurface {
            window,
            presenter,
            wallpaper,
            render_settings,
            size,
            focus_serial,
            input,
            start_time,
            #[cfg(target_os = "linux")]
            x11_watch,
        } = surface;
        let SpawnedSession { prepared, session } = spawned;
        let child_started = session.is_some();
        let background = wallpaper.into_background();
        let initial_size = (child_started && size.can_fit_fonts).then_some(size.current.into());
        let WindowSetup {
            config,
            font_system,
            render_thread_handle,
            tab_id,
            ..
        } = &prepared;
        let tab_id = *tab_id;
        let (cell_width, cell_height) = (font_system.cell_width(), font_system.cell_height());
        let id = window.id();
        let proxy = WindowProxy {
            address,
            proxy: self.proxy.clone(),
        };

        let (event_tx, event_rx) = mpsc::channel::<RenderEvent>();
        let (startup_release_tx, startup_release_rx) = mpsc::sync_channel(1);
        let (transfer_tx, transfer_rx) = mpsc::channel();
        let config_reload = Arc::new(crate::renderer::PendingConfigReload::default());
        let active_tab = session.as_ref().map(|session| session.tab.id);
        let (tabs, endpoints, start_terminal) = match session {
            Some(session) => {
                if presenter.is_some() {
                    session.tab.route.set_startup_redraw(Some(proxy.clone()));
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
            first_paint_started_at: Some(start_time),
            keybindings: config.keybindings.clone(),
            command_editor_config: config.command_editor.clone().into(),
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
        let mut host = WindowHost::new(WindowHostInit {
            window: Some(window.clone()),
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
            endpoints,
            active_tab,
            transferring_tab: active_tab.is_none().then_some(tab_id),
            launch_environment: prepared.environment.clone(),
            launch_umask: prepared.umask,
            history_writer: self.history_writer.clone(),
            render: RenderRuntime {
                #[cfg(feature = "hardware-accelerated")]
                frame_ready: None,
                input_state,
                event_tx,
                transfer_tx,
                thread_handle: render_thread_handle.clone(),
                event_proxy: proxy,
                config_reload,
            },
            metrics: WindowMetrics {
                monitor_pixels: None,
                window_size: window.inner_size().into(),
                initial_size,
                initial_grid: config.dimensions,
                new_tab_text: config.new_tab_text.clone(),
            },
        });
        host.update_monitor_size(true);
        if let Some(start_terminal) = start_terminal {
            start_terminal
                .start()
                .map_err(|error| LaunchFailure::PossiblyStarted(error.to_string()))?;
        }
        if crate::window_host::present_startup_frame(&mut host, &window) {
            window.request_redraw();
        }
        #[cfg(target_os = "linux")]
        if x11_watch != StartupX11Watch::Watching {
            self.x11.lock_keys.watch(&window);
        }
        let focused = window.has_focus();
        spawn_render_thread(
            prepared,
            render_settings,
            window,
            event_loop.owned_display_handle(),
            &host.render,
            event_rx,
            transfer_rx,
            startup_release_rx,
            start_time,
            self.start_time,
            background,
            initial_size.is_some(),
        )
        .map_err(|error| LaunchFailure::classify(error.to_string(), child_started))?;
        self.window_table.running_renderers.insert(address);
        self.window_table.windows.insert(id, host);
        self.replay_startup_input(event_loop, address, focus_serial, focused, input);
        Ok(address)
    }

    fn replay_startup_input(
        &mut self,
        event_loop: &ActiveEventLoop,
        address: WindowAddress,
        focus_serial: u64,
        focused: bool,
        input: StartupInput,
    ) {
        let id = address.id;
        if self.reconcile_startup_focus(id, focus_serial, focused, &input) {
            let event = self.capture_window_event(id, WindowEvent::Focused(true));
            self.dispatch_window_event(event_loop, id, event);
        }
        for event in input.events {
            self.dispatch_window_event(event_loop, id, event);
        }
        if input.canceled_input
            && let Some(host) = self.window_table.get_mut(address)
        {
            if let Some(active) = input.canceled_preedit_active {
                host.keyboard.ime_owner = Some(ImeOwner::Canceled);
                host.keyboard.ime_preedit_active = active;
            }
            let _ = host.handle_message(WindowMessage::ShowToast(
                "Startup input was canceled because the buffer filled. Please type it again."
                    .into(),
            ));
        }
    }

    fn reconcile_startup_focus(
        &mut self,
        id: WindowId,
        focus_serial: u64,
        focused: bool,
        input: &StartupInput,
    ) -> bool {
        let synthesize_focus = focused
            && !input
                .events
                .iter()
                .any(|event| matches!(event.event, WindowEvent::Focused(_)));
        // Replay focus for the new host's input state, but keep app-wide focus
        // ordered by when the native events arrived.
        if focus_serial == self.window_table.focus_serial
            && (synthesize_focus || input.received_focus)
        {
            self.window_table.last_focused = Some(id);
        }
        synthesize_focus
    }

    fn spawn_window_session(
        &mut self,
        id: WindowId,
    ) {
        let address = self.window_table.allocate_address(id);
        let PendingWindow {
            mut surface,
            requester,
            phase,
        } = self
            .launch
            .pending_windows
            .remove(&id)
            .expect("settled window");
        let WindowLaunchPhase::Configuring(mut config) = phase else {
            unreachable!("only configuring windows can settle");
        };
        let launch = requester.as_ref().and_then(WindowRequester::broker);
        let shell = config.shell.take();
        let (prepared, grid) = config.settle(&mut surface);
        let (setup, spawned) = if let Some(StartingShell { start, settled }) = shell {
            // The worker's setup budget started before window creation.
            let setup = SessionSetup { address, start };
            let spawned = settled
                .send(SettledWindow {
                    address,
                    prepared,
                    grid,
                })
                .map_err(|_| LaunchFailure::PossiblyStarted("Shell setup worker stopped".into()));
            (setup, spawned)
        } else {
            let Some(lifetime) = self.begin_session_setup(requester.as_ref()) else {
                return;
            };
            let setup = SessionSetup::new(address, launch, Instant::now());
            let proxy = self.proxy.clone();
            let spawned = start_session_worker(
                &setup,
                self.proxy.clone(),
                lifetime,
                move |spawn, deadline| {
                    spawn_prepared_session(prepared, grid, proxy, spawn, deadline)
                        .map(Box::new)
                        .map_err(LaunchFailure::from_pty_error)
                },
            )
            .map_err(|error| LaunchFailure::NotStarted(error.to_string()));
            (setup, spawned)
        };
        match spawned {
            Ok(()) => {
                self.launch.pending_windows.insert(
                    id,
                    PendingWindow {
                        surface,
                        requester,
                        phase: WindowLaunchPhase::StartingSession(setup),
                    },
                );
            }
            Err(failure) => self.finish_window_launch(requester.as_ref(), failure),
        }
    }

    fn begin_session_setup(
        &mut self,
        requester: Option<&WindowRequester>,
    ) -> Option<WindowWorkerLifetime> {
        let workers = if requester.and_then(WindowRequester::broker).is_some() {
            &self.launch.forwarded_session_workers
        } else {
            &self.launch.local_session_workers
        };
        let Some(lifetime) = workers.try_acquire_owned() else {
            self.finish_window_launch(
                requester,
                LaunchFailure::NotStarted(
                    "Too many window session setups are still running".into(),
                ),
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
        mut prepared: PreparedWindow,
        requester: Option<WindowRequester>,
        start_time: Instant,
    ) {
        prepared.window.reconcile_config(config41::config());
        // Wayland tiling can change the grid after the initial buffer maps.
        // Wait for that configure before the child can read its PTY size.
        let start_shell_early = matches!(prepared.start, WindowStart::Shell);
        #[cfg(target_os = "linux")]
        let start_shell_early = start_shell_early && !event_loop.is_wayland();
        let shell = if start_shell_early {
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
            match start_shell(&prepared.window, deadline, self.proxy.clone(), lifetime) {
                Ok(shell) => Some(shell),
                Err(error) => {
                    self.finish_window_launch(
                        requester.as_ref(),
                        LaunchFailure::NotStarted(error.to_string()),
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
            self.window_table.focus_serial,
        ) {
            Ok((surface, config)) => {
                self.launch.pending_windows.insert(
                    surface.window.id(),
                    PendingWindow {
                        surface,
                        requester,
                        phase: WindowLaunchPhase::Configuring(Box::new(config)),
                    },
                );
            }
            Err(failure) => self.finish_window_launch(requester.as_ref(), failure),
        }
    }

    fn finish_window_launch(
        &mut self,
        requester: Option<&WindowRequester>,
        failure: LaunchFailure,
    ) {
        match requester {
            Some(WindowRequester::Broker(id)) => {
                if let Some(server) = &self.server {
                    server.complete(
                        *id,
                        match failure {
                            LaunchFailure::NotStarted(error) => LaunchReply::Failed(error),
                            LaunchFailure::PossiblyStarted(error) => {
                                LaunchReply::PossiblyStarted(error)
                            }
                        },
                    );
                }
            }
            Some(WindowRequester::Local(proxy)) => {
                let message = match failure {
                    LaunchFailure::NotStarted(error) => format!("Could not open window: {error}"),
                    LaunchFailure::PossiblyStarted(error) => {
                        format!("The shell may have started, but the window failed: {error}")
                    }
                };
                self.report_local_window_failure(proxy.address, message, io::stderr());
            }
            None => {
                report_initial_launch_failure(io::stderr(), failure);
                self.exit_status = ExitCode::FAILURE;
            }
        }
    }

    fn cancel_window_launch(
        &mut self,
        requester: Option<&WindowRequester>,
        phase: &WindowLaunchPhase,
    ) {
        let failure = match phase {
            WindowLaunchPhase::Configuring(config) => {
                if let Some(shell) = &config.shell {
                    LaunchFailure::classify(
                        "Window closed during shell startup".into(),
                        shell.start.spawn.cancel(),
                    )
                } else {
                    LaunchFailure::NotStarted("Window closed before the command started".into())
                }
            }
            WindowLaunchPhase::StartingSession(setup) => LaunchFailure::classify(
                "Window closed during session setup".into(),
                setup.start.spawn.cancel(),
            ),
        };
        if requester.is_some() || self.launch.initial_command_requested {
            self.finish_window_launch(requester, failure);
        }
    }

    pub(super) fn window_presented(
        &mut self,
        address: WindowAddress,
    ) {
        self.finish_presented_moves(address);
        if let Some(PendingPresentation::Requested(WindowRequester::Broker(id))) =
            self.launch.pending_presentations.remove(&address)
            && let Some(server) = &self.server
        {
            server.complete(id, LaunchReply::Opened);
        }
    }

    pub(super) fn finish_closed_presentation(
        &mut self,
        address: WindowAddress,
        result: Result<(), &'static str>,
    ) -> bool {
        let requester = match self.launch.pending_presentations.remove(&address) {
            Some(PendingPresentation::Initial) if result.is_err() => None,
            Some(PendingPresentation::Requested(requester)) => Some(requester),
            _ => return false,
        };
        let message = result
            .err()
            .unwrap_or("Window closed before its first frame");
        self.finish_window_launch(
            requester.as_ref(),
            LaunchFailure::PossiblyStarted(message.into()),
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
        self.launch.preparing_launches.retain(|&id, _| {
            if now < id.deadline {
                return true;
            }
            if let Some(server) = server {
                server.expire(id, now);
            }
            false
        });
        self.launch.pending_windows.retain(|_, pending| {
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
        for presentation in self.launch.pending_presentations.values_mut() {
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
            .launch
            .pending_windows
            .iter()
            .filter_map(|(&id, pending)| match &pending.phase {
                WindowLaunchPhase::StartingSession(setup) if setup.expired(now) => Some(id),
                _ => None,
            })
            .collect();
        for id in expired {
            let pending = self.launch.pending_windows.remove(&id).unwrap();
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
        let may_have_started = setup.start.spawn.cancel();
        match requester.and_then(WindowRequester::broker) {
            Some(id) => {
                if let Some(server) = &self.server {
                    server.expire(id, now);
                }
            }
            None => self.finish_window_launch(
                requester,
                LaunchFailure::classify("Timed out during session setup".into(), may_have_started),
            ),
        }
    }

    pub(super) fn next_window_launch_deadline(&self) -> Option<Instant> {
        self.launch
            .pending_presentations
            .values()
            .filter_map(PendingPresentation::broker)
            .chain(self.launch.preparing_launches.keys().copied())
            .map(|id| id.deadline)
            .chain(
                self.launch
                    .preparing_local_windows
                    .values()
                    .map(|pending| pending.task.deadline),
            )
            .chain(
                self.launch
                    .pending_windows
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
        if self.quit.committed() {
            return;
        }
        let Some(lifetime) = self.launch.local_preparation_workers.try_acquire_owned() else {
            self.finish_window_launch(
                Some(&WindowRequester::Local(requester)),
                LaunchFailure::NotStarted(PREPARATION_WORKERS_BUSY.into()),
            );
            return;
        };
        let id = self.launch.next_window_preparation;
        self.launch.next_window_preparation += 1;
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
                self.launch.preparing_local_windows.insert(id, pending);
            }
            Err(error) => self.finish_window_launch(
                Some(&WindowRequester::Local(requester)),
                LaunchFailure::NotStarted(error.to_string()),
            ),
        }
    }

    fn finish_local_preparation(
        &mut self,
        id: u64,
        now: Instant,
    ) -> Option<WindowRequester> {
        let pending = self.launch.preparing_local_windows.remove(&id)?;
        let requester = WindowRequester::Local(pending.requester.clone());
        if now < pending.task.deadline {
            Some(requester)
        } else {
            self.finish_window_launch(
                Some(&requester),
                LaunchFailure::NotStarted("Timed out preparing the window".into()),
            );
            None
        }
    }

    fn expire_local_window_preparations(
        &mut self,
        now: Instant,
    ) {
        let expired: Vec<_> = self
            .launch
            .preparing_local_windows
            .iter()
            .filter_map(|(&id, pending)| (now >= pending.task.deadline).then_some(id))
            .collect();
        for id in expired {
            self.finish_local_preparation(id, now);
        }
    }

    fn report_local_window_failure(
        &mut self,
        address: WindowAddress,
        message: String,
        mut diagnostic: impl io::Write,
    ) {
        if let Some(host) = self.window_table.get_mut(address) {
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
    use super::sizing::CONFIGURE_SETTLE_TIME;
    use super::*;

    #[test]
    fn initial_launch_failures_write_one_diagnostic_without_tracing() {
        for (failure, expected) in [
            (
                LaunchFailure::NotStarted("Window creation failed".into()),
                "term41: failed to open initial window: Window creation failed\n",
            ),
            (
                LaunchFailure::PossiblyStarted("Timed out during session setup".into()),
                "term41: failed to open initial window: The requested process may have run. Check \
                 its effects before retrying: Timed out during session setup\n",
            ),
        ] {
            let mut diagnostic = Vec::new();
            report_initial_launch_failure(&mut diagnostic, failure);
            assert_eq!(diagnostic, expected.as_bytes());
        }
    }

    #[test]
    fn closing_the_last_window_preserves_an_on_time_local_launch() {
        let (events, _) = mpsc::channel();
        let now = Instant::now();
        let mut app = AppHost::new(WindowEventSender::Headless(events), None, None, now);
        let (source, _) = add_quit_test_window(&mut app, 1);
        let requester = app.window_table.windows[&source.id]
            .render
            .event_proxy
            .clone();
        let canceled = Arc::new(AtomicBool::new(false));
        app.launch.preparing_local_windows.insert(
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
        let requester = app.window_table.windows[&source.id]
            .render
            .event_proxy
            .clone();
        let canceled = Arc::new(AtomicBool::new(false));
        app.launch.preparing_local_windows.insert(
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
        let workers = app.launch.broker_preparation_workers.clone();
        let limit = MAX_BROKER_PREPARATION_WORKERS;
        let _other_workers: Vec<_> = (1..limit)
            .map(|_| workers.try_acquire_owned().unwrap())
            .collect();
        let lifetime = workers.try_acquire_owned().unwrap();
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
        app.launch.preparing_launches.insert(id, task);
        running.recv_timeout(timeout).unwrap();

        app.expire_forwarded_windows(deadline);
        assert!(app.launch.preparing_launches.is_empty());
        assert_eq!(app.next_window_launch_deadline(), None);
        assert!(workers.try_acquire_owned().is_none());

        release.send(()).unwrap();
        assert!(matches!(
            replies.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(workers.try_acquire_owned().is_some());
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
        app.window_table
            .get_mut(source)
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
            app.window_table.windows[&address.id]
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
        app.window_table.focus_serial = 2;
        app.window_table.last_focused = Some(active);
        let mut buffered = StartupInput::default();
        for focused in [true, false] {
            buffered.record(
                CapturedWindowEvent::capture(WindowEvent::Focused(focused), |_| None),
                true,
            );
        }

        assert!(!app.reconcile_startup_focus(pending, 1, false, &buffered));
        assert_eq!(app.window_table.last_focused, Some(active));

        assert!(!app.reconcile_startup_focus(pending, 2, false, &buffered));
        assert_eq!(app.window_table.last_focused, Some(pending));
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
    fn startup_event_overflow_cancels_typing_and_keeps_the_latest_window_state() {
        let mut input = StartupInput::default();
        let record = |input: &mut StartupInput, event| {
            input.record(CapturedWindowEvent::capture(event, |_| None), true);
        };
        record(&mut input, WindowEvent::Focused(true));
        record(
            &mut input,
            WindowEvent::Resized(PhysicalSize::new(640, 480)),
        );
        for _ in 0..MAX_STARTUP_EVENTS {
            record(&mut input, WindowEvent::Ime(Ime::Commit("x".into())));
        }
        record(&mut input, WindowEvent::Focused(false));
        let latest_size = PhysicalSize::new(960, 720);
        record(&mut input, WindowEvent::Resized(latest_size));
        record(&mut input, WindowEvent::Ime(Ime::Commit("tail".into())));

        assert!(input.canceled_input);
        assert!(input.received_focus);
        assert!(matches!(&input.events[..], [focus, resize]
            if matches!(focus.event, WindowEvent::Focused(false))
                && matches!(resize.event, WindowEvent::Resized(size) if size == latest_size)));
    }

    #[test]
    fn startup_text_limit_accounts_for_the_retained_allocation() {
        let mut text = String::with_capacity(MAX_STARTUP_TEXT_BYTES + 1);
        text.push('x');
        let mut input = StartupInput::default();
        input.record(
            CapturedWindowEvent::capture(WindowEvent::Ime(Ime::Preedit(text, None)), |_| None),
            true,
        );
        assert!(input.canceled_input);
        assert!(input.events.is_empty());
        assert_eq!(input.canceled_preedit_active, Some(true));
        input.record(
            CapturedWindowEvent::capture(
                WindowEvent::Ime(Ime::Preedit(String::new(), None)),
                |_| None,
            ),
            true,
        );
        assert_eq!(input.canceled_preedit_active, Some(false));
    }

    #[test]
    fn startup_click_cannot_activate_the_newly_visible_close_button() {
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
        let is_close = |event| {
            matches!(
                event,
                RenderEvent::Action(crate::window_host::RenderAction::CloseWindow)
            )
        };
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
        app.launch.preparing_launches.insert(
            LaunchId::with_deadline(deadline),
            PreparationDeadline::new(deadline),
        );

        app.quit.request();
        app.advance_quit();
        assert!(matches!(app.quit, quit::Quit::Finishing));
        assert!(app.launch.preparing_launches.is_empty());
        assert!(app.windows_finished());
        assert!(app.launch.local_preparation_workers.has_active());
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
        let requester = app.window_table.windows[&source.id]
            .render
            .event_proxy
            .clone();
        app.window_table.windows.insert(address.id, window);
        app.launch.pending_presentations.insert(
            address,
            PendingPresentation::Requested(WindowRequester::Local(requester)),
        );
        app.window_presented(address);
        app.window_presented(address);
        app.close_window(address.id, Ok(()));
        assert!(app.launch.pending_presentations.is_empty());
        assert!(
            app.window_table.windows[&source.id]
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
        app.launch
            .pending_presentations
            .insert(address, PendingPresentation::Initial);
        window.startup.launch_presented = true;
        app.window_presented(address);
        let result = window.handle_message(WindowMessage::RestoreSoftwareRenderer(Box::new(
            FontSystem::new(None, 14.0, 1),
        )));
        app.window_table.windows.insert(address.id, window);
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
        let requester = app.window_table.windows[&source.id]
            .render
            .event_proxy
            .clone();
        app.window_table.windows.insert(address.id, window);
        app.launch.pending_presentations.insert(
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
            app.window_table.windows[&source.id]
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
        app.window_table.windows.insert(address.id, window);
        app.launch.pending_presentations.insert(
            address,
            PendingPresentation::Requested(WindowRequester::Broker(launch)),
        );

        app.expire_forwarded_windows(before);
        assert_eq!(app.next_window_launch_deadline(), Some(deadline));
        app.expire_forwarded_windows(deadline);
        assert!(matches!(
            app.launch.pending_presentations.get(&address),
            Some(PendingPresentation::ExpiredBroker)
        ));
        assert_eq!(app.next_window_launch_deadline(), None);
        app.window_presented(address);
        assert!(app.window_table.windows.contains_key(&address.id));
        assert!(app.launch.pending_presentations.is_empty());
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
        app.window_table.windows.insert(address.id, window);
        app.window_table.running_renderers.insert(address);
        app.launch.pending_presentations.insert(
            address,
            PendingPresentation::Requested(WindowRequester::Broker(LaunchId::with_deadline(
                deadline,
            ))),
        );

        app.expire_forwarded_windows(deadline);
        app.renderer_stopped(address, Err("renderer stopped before its first frame"));

        assert!(app.launch.pending_presentations.is_empty());
        assert!(!app.window_table.windows.contains_key(&address.id));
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
        for spawning in [false, true] {
            for (command, expected) in [
                (None, ExitCode::SUCCESS),
                (
                    Some(LaunchCommand::Argv(vec!["command".into()])),
                    ExitCode::FAILURE,
                ),
                #[cfg(windows)]
                (
                    Some(LaunchCommand::Cmd("echo dedicated".into())),
                    ExitCode::FAILURE,
                ),
            ] {
                let launch = InitialLaunch {
                    cwd: None,
                    command,
                    environment: vec![],
                    umask: None,
                };
                let (events, _) = mpsc::channel();
                let mut app =
                    AppHost::new(WindowEventSender::Headless(events), None, Some(launch), now);
                assert!(app.launch.initial_launch.take().is_some());
                let setup = SessionSetup::new(address, None, now);
                let spawn = setup.start.spawn.clone();
                let phase = if spawning {
                    WindowLaunchPhase::StartingSession(setup)
                } else {
                    WindowLaunchPhase::Configuring(Box::new(test_configuration(now)))
                };
                app.cancel_window_launch(None, &phase);
                assert_eq!(app.exit_status, expected);
                assert_eq!(
                    spawn
                        .check_running(now + LOCAL_SESSION_SETUP_TIMEOUT)
                        .is_err(),
                    spawning
                );
            }
        }
    }

    pub(super) fn test_configuration(now: Instant) -> WindowConfiguration {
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
    fn reconciling_session_config_resets_the_previous_fixed_dpi() {
        let mut prepared = test_configuration(Instant::now()).prepared.window;
        let mut config = prepared.config.clone();
        Arc::make_mut(&mut config).dpi_scale = Some(1.0);
        prepared.reconcile_window_config(config.clone(), 1.25);
        let base_pitch = (
            prepared.font_system.cell_width(),
            prepared.font_system.cell_height(),
        );

        Arc::make_mut(&mut config).dpi_scale = Some(2.0);
        prepared.reconcile_window_config(config.clone(), 1.25);
        assert_ne!(
            (
                prepared.font_system.cell_width(),
                prepared.font_system.cell_height()
            ),
            base_pitch,
        );

        Arc::make_mut(&mut config).dpi_scale = Some(1.0);
        prepared.reconcile_window_config(config, 1.25);
        assert_eq!(
            (
                prepared.font_system.cell_width(),
                prepared.font_system.cell_height()
            ),
            base_pitch,
        );
    }

    #[test]
    fn configure_settle_time_is_capped_and_a_forwarded_deadline_can_wake_it_earlier() {
        let now = Instant::now();
        let mut config = test_configuration(now);
        config.extend_settle_time(now);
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
        let requester = app.window_table.windows[&source.id]
            .render
            .event_proxy
            .clone();
        let setup = SessionSetup::new(requester.address, None, now);
        let deadline = setup.start.deadline;
        setup.start.spawn.begin(deadline).unwrap();
        app.finish_expired_session(&setup, Some(&WindowRequester::Local(requester)), deadline);
        assert!(setup.start.spawn.check_running(deadline).is_err());
        {
            let input = app.window_table.windows[&source.id]
                .render
                .input_state
                .lock();
            let message = &input.toast.as_ref().unwrap().text;
            assert!(message.contains("shell may have started"));
            assert!(message.contains("Timed out during session setup"));
        }
        assert_eq!(app.exit_status, ExitCode::SUCCESS);
        app.finish_expired_session(&setup, None, deadline);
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
            &SessionSetup {
                address,
                start: SessionStart::new(Instant::now()),
            },
            WindowEventSender::Headless(events),
            Arc::new(runtime41::BoundedSlots::new(1))
                .try_acquire_owned()
                .unwrap(),
            move |_, _| {
                spawned.send(()).unwrap();
                Err(LaunchFailure::NotStarted("test worker".into()))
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
        let workers = app.launch.forwarded_session_workers.clone();
        let _other_slots: Vec<_> = (1..MAX_SESSION_WORKERS_PER_ORIGIN)
            .map(|_| workers.try_acquire_owned().unwrap())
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
            &setup,
            WindowEventSender::Headless(events),
            workers.try_acquire_owned().unwrap(),
            move |_, _| {
                started.send(()).unwrap();
                blocked.recv_timeout(timeout).unwrap();
                Err(LaunchFailure::NotStarted("late session result".into()))
            },
        )
        .unwrap();
        running.recv_timeout(timeout).unwrap();
        app.finish_expired_session(
            &setup,
            Some(&WindowRequester::Broker(launch)),
            launch.deadline,
        );
        assert!(setup.start.spawn.check_running(launch.deadline).is_err());
        assert!(workers.try_acquire_owned().is_none());
        assert!(app.begin_session_setup(None).is_some());
        release.send(()).unwrap();
        drop(app);
        assert!(matches!(
            replies.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        let deadline = Instant::now() + timeout;
        while workers.try_acquire_owned().is_none() {
            assert!(
                Instant::now() < deadline,
                "expired worker did not release its slot"
            );
            thread::yield_now();
        }
        assert!(workers.try_acquire_owned().is_some());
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
        let setup = SessionSetup::new(address, None, Instant::now());
        start_session_worker(
            &setup,
            WindowEventSender::Headless(events),
            Arc::new(runtime41::BoundedSlots::new(1))
                .try_acquire_owned()
                .unwrap(),
            move |_, _| {
                started.send(()).unwrap();
                blocked.recv_timeout(timeout).unwrap();
                Err(LaunchFailure::NotStarted("injected PTY failure".into()))
            },
        )
        .unwrap();
        running.recv_timeout(timeout).unwrap();
        crate::window_host::handle_ime_commit(&mut open_window, "x");
        assert_eq!(read_pty_until(&mut reader, b"x", timeout), b"x");
        assert!(matches!(replies.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release.send(()).unwrap();
        assert!(matches!(
            replies.recv_timeout(timeout).unwrap(),
            AppEvent::SessionPrepared(result_address, Err(LaunchFailure::NotStarted(_))) if result_address == address
        ));
    }

    #[test]
    fn software_surface_failure_reports_whether_the_child_started() {
        let fail = || Err("injected presenter failure".to_owned());
        assert!(
            matches!(check_launch_surface(fail(), false, false), Err(LaunchFailure::NotStarted(message)) if message.contains("presenter"))
        );
        assert!(
            matches!(check_launch_surface(fail(), false, true), Err(LaunchFailure::PossiblyStarted(message)) if message.contains("presenter"))
        );
        assert!(check_launch_surface(fail(), true, false).is_ok());
    }

    #[test]
    fn initial_shell_launch_can_be_forwarded_with_its_launch_context() {
        let cwd = PathBuf::from("two words");
        let environment = vec![("LAUNCH_TEST".into(), "value".into())];
        let launch = InitialLaunch {
            cwd: Some(cwd.clone()),
            command: None,
            environment: environment.clone(),
            umask: Some(0o077),
        };
        let request = launch
            .broker_request()
            .expect("shell launches use election");
        assert_eq!(request.cwd, Some(cwd.as_os_str()));
        assert_eq!(request.environment, environment);
        assert_eq!(request.umask, Some(0o077));

        let forwarded = prepare_forwarded_window(
            ShellLaunch {
                cwd: request.cwd.map(OsString::from),
                environment: request.environment.to_vec(),
                umask: request.umask,
            },
            wallpaper_test_events(),
        );
        assert_eq!(forwarded.window.cwd.as_deref(), Some(cwd.as_path()));
        assert_eq!(forwarded.window.umask, Some(0o077));
        assert!(matches!(forwarded.start, WindowStart::Shell));

        let prepared = prepare_initial_window(launch, wallpaper_test_events());
        assert_eq!(prepared.window.cwd.as_deref(), Some(cwd.as_path()));
        assert!(matches!(prepared.start, WindowStart::Shell));
    }

    #[test]
    fn explicit_argv_skips_election_and_preserves_empty_and_quoted_arguments() {
        let argv = ["cmd.exe", "/C", r#"type "two words""#, ""].map(OsString::from);
        let launch = InitialLaunch {
            cwd: None,
            command: Some(LaunchCommand::Argv(argv.to_vec())),
            environment: Vec::new(),
            umask: None,
        };
        assert!(launch.broker_request().is_none());
        let prepared = prepare_initial_window(launch, wallpaper_test_events());
        assert!(
            matches!(prepared.start, WindowStart::Command(LaunchCommand::Argv(initial)) if initial == argv)
        );
    }

    #[cfg(windows)]
    #[test]
    fn dedicated_cmd_skips_election_and_preserves_its_command_string() {
        let command = r#"".\copy file.cmd" "source file.txt""#;
        let launch = InitialLaunch {
            cwd: None,
            command: Some(LaunchCommand::Cmd(command.into())),
            environment: Vec::new(),
            umask: None,
        };
        assert!(launch.broker_request().is_none());
        let prepared = prepare_initial_window(launch, wallpaper_test_events());
        assert!(
            matches!(prepared.start, WindowStart::Command(LaunchCommand::Cmd(raw)) if raw == command)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_environment_keeps_the_wayland_display_but_not_the_inherited_socket() {
        let prepared = prepare_forwarded_window(
            ShellLaunch {
                cwd: None,
                environment: vec![
                    ("WAYLAND_SOCKET".into(), "42".into()),
                    ("WAYLAND_DISPLAY".into(), "wayland-2".into()),
                ],
                umask: None,
            },
            wallpaper_test_events(),
        );
        assert_eq!(
            prepared.window.environment.unwrap().as_ref(),
            &[(
                OsString::from("WAYLAND_DISPLAY"),
                OsString::from("wayland-2")
            )]
        );
    }

    #[cfg(unix)]
    fn prepare_test_shell(dir: &std::path::Path) -> PreparedWindow {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join("test-shell");
        std::fs::write(&script, "#!/bin/sh\n: > ready\nexec /bin/cat\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        prepare_forwarded_window(
            ShellLaunch {
                cwd: Some(dir.as_os_str().to_owned()),
                environment: vec![("SHELL".into(), script.into_os_string())],
                umask: None,
            },
            wallpaper_test_events(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn canceling_an_entered_session_worker_prevents_the_shell_from_creating_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        let prepared = prepare_test_shell(dir.path());
        let (events, replies) = mpsc::channel();
        let (entered, running) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        let now = Instant::now();
        let setup = SessionSetup::new(
            WindowAddress {
                id: WindowId::dummy(),
                generation: 1,
            },
            None,
            now,
        );
        let events = WindowEventSender::Headless(events);
        start_session_worker(
            &setup,
            events.clone(),
            Arc::new(runtime41::BoundedSlots::new(1))
                .try_acquire_owned()
                .unwrap(),
            move |spawn, deadline| {
                entered.send(()).unwrap();
                resume.recv_timeout(timeout).unwrap();
                let result = spawn_prepared_session(prepared, (80, 24), events, spawn, deadline);
                finished
                    .send(result.as_ref().err().map(io::Error::kind))
                    .unwrap();
                result.map(Box::new).map_err(LaunchFailure::from_pty_error)
            },
        )
        .unwrap();
        let phase = WindowLaunchPhase::StartingSession(setup);
        let mut app = AppHost::new(wallpaper_test_events(), None, None, now);
        running.recv_timeout(timeout).unwrap();
        app.cancel_window_launch(None, &phase);
        release.send(()).unwrap();
        assert_eq!(
            result.recv_timeout(timeout).unwrap(),
            Some(io::ErrorKind::Interrupted)
        );
        assert!(matches!(
            replies.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(!dir.path().join("ready").exists());
    }

    #[cfg(unix)]
    fn running_test_shell() -> (
        tempfile::TempDir,
        PreparedWindow,
        StartingShell,
        mpsc::Receiver<AppEvent>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let prepared = prepare_test_shell(dir.path());
        let (events, replies) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(5);
        let shell = start_shell(
            &prepared.window,
            deadline,
            WindowEventSender::Headless(events),
            Arc::new(runtime41::BoundedSlots::new(1))
                .try_acquire_owned()
                .unwrap(),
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
        let requester = WindowRequester::Local(
            app.window_table.windows[&source.id]
                .render
                .event_proxy
                .clone(),
        );
        app.cancel_window_launch(Some(&requester), &phase);
        drop(phase);
        assert!(
            app.window_table.windows[&source.id]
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
                address: setup.address,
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
    #[test]
    fn shell_starts_on_the_settled_grid_when_it_is_already_available() {
        let dir = tempfile::tempdir().unwrap();
        let mut provisional = prepare_test_shell(dir.path());
        Arc::make_mut(&mut provisional.window.config).dimensions =
            config41::WindowDimensions::default();
        Arc::make_mut(&mut provisional.window.config).status_line = config41::StatusLineMode::Off;
        let mut prepared = prepare_test_shell(dir.path());
        Arc::make_mut(&mut prepared.window.config).status_line =
            config41::StatusLineMode::Indicator;
        let (cols, rows) = (103, 37);
        let now = Instant::now();
        let setup = SessionSetup::new(
            WindowAddress {
                id: WindowId::dummy(),
                generation: 1,
            },
            None,
            now,
        );
        let (settled, window) = mpsc::channel();
        settled
            .send(SettledWindow {
                address: setup.address,
                prepared,
                grid: (cols, rows),
            })
            .unwrap();
        let (events, replies) = mpsc::channel();
        start_shell_worker(
            &provisional.window,
            &setup.start,
            WindowEventSender::Headless(events),
            Arc::new(runtime41::BoundedSlots::new(1))
                .try_acquire_owned()
                .unwrap(),
            window,
        )
        .unwrap();
        let AppEvent::SessionPrepared(address, Ok(spawned)) =
            replies.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected a shell session");
        };
        assert!(address == setup.address);
        let tab = spawned.session.unwrap().tab;
        // The first snapshot records the grid at spawn.
        let snapshots = tab.snapshot_output.lock();
        let initial = snapshots.output_buffer();
        assert_eq!((initial.viewport_cols, initial.total_rows), (cols, rows));
        assert_eq!(initial.status_line_row, Some(rows - 1));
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
    fn spawn_test_session(
        prepared: PreparedWindow,
        grid: (u32, u32),
        events: WindowEventSender,
    ) -> io::Result<SpawnedSession> {
        spawn_prepared_session(
            prepared,
            grid,
            events,
            &session::SessionSpawn::default(),
            Instant::now() + LOCAL_SESSION_SETUP_TIMEOUT,
        )
    }

    #[cfg(unix)]
    fn spawn_test_command(script: &str) -> (session::Session, mpsc::Receiver<AppEvent>) {
        let prepared = prepare_window(
            None,
            WindowStart::Command(LaunchCommand::Argv(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
            ])),
            None,
            None,
            wallpaper_test_events(),
        );
        prepared
            .window
            .render_thread_handle
            .set(thread::current())
            .unwrap();
        let (send, events) = mpsc::channel();
        let session = spawn_test_session(prepared, (80, 24), WindowEventSender::Headless(send))
            .unwrap()
            .session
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
        session.start_terminal.start().unwrap();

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
        session.start_terminal.start().unwrap();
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
            let forwarded_name = format!("forwarded-{umask:o}");
            let forwarded_path = dir.path().join(&forwarded_name);
            let shell = dir.path().join("test-shell");
            std::fs::write(&shell, format!("#!/bin/sh\nprintf ok > {forwarded_name}\n")).unwrap();
            std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
            let prepared = prepare_forwarded_window(
                ShellLaunch {
                    cwd: Some(dir.path().as_os_str().to_owned()),
                    environment: vec![("SHELL".into(), shell.into_os_string())],
                    umask: Some(umask),
                },
                wallpaper_test_events(),
            );
            assert!(!forwarded_path.exists());
            prepared
                .window
                .render_thread_handle
                .set(thread::current())
                .unwrap();
            let (send, _events) = mpsc::channel();
            let send = WindowEventSender::Headless(send);
            let session = spawn_test_session(prepared, (80, 24), send.clone())
                .unwrap()
                .session
                .unwrap();
            wait_for_child_exit(&session.tab.route);
            let (mut host, requests) = crate::window_host::headless_host();
            let id = session.tab.id;
            host.input.endpoints.insert(id, session.endpoint);
            host.input.active_tab = Some(id);
            assert!(crate::window_host::run_local_action(
                &mut host,
                config41::keybindings::Action::OpenWindow,
                id,
            ));
            let AppEvent::WindowLifecycle(_, WindowLifecycleEvent::OpenWindow(launch)) =
                requests.try_recv().unwrap()
            else {
                panic!("expected follow-up window launch");
            };
            // Use a one-shot shell to check the file mode without sending
            // interactive input.
            let follow_up_path = dir.path().join(format!("follow-up-{umask:o}"));
            let follow_up = prepare_local_window(
                launch,
                WindowStart::Command(LaunchCommand::Argv(command(&follow_up_path))),
                &|| false,
                wallpaper_test_events(),
            )
            .unwrap();
            follow_up
                .window
                .render_thread_handle
                .set(thread::current())
                .unwrap();
            let follow_up = spawn_test_session(follow_up, (80, 24), send)
                .unwrap()
                .session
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

    #[cfg(target_os = "linux")]
    #[test]
    fn both_window_startup_paths_use_reloaded_child_settings() {
        use std::os::unix::fs::PermissionsExt;

        const TEST_ROOT: &str = "TERM41_TEST_WINDOW_STARTUP_RELOAD_ROOT";
        let Some(root) = std::env::var_os(TEST_ROOT).map(PathBuf::from) else {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "app::launch::tests::both_window_startup_paths_use_reloaded_child_settings",
                ])
                .env(TEST_ROOT, root.path())
                .env("XDG_CONFIG_HOME", root.path())
                .env("TMPDIR", root.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed;"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        let config_dir = root.join("term41");
        std::fs::create_dir(&config_dir).unwrap();
        let config_path = config_dir.join("config.toml");
        std::fs::write(&config_path, "[shell_integration]\nhooks = false\n").unwrap();
        let (changed, changes) = mpsc::channel();
        let (initial, _) = config41::init_config(move |change| {
            let _ = changed.send(change);
        });
        assert!(!initial.shell_integration.hooks);
        assert!(
            terminal41::iterm_features::term_features(&initial.feature_permissions).contains("Cw")
        );

        let shell = root.join("bash");
        std::fs::write(
            &shell,
            "#!/bin/sh\nprintf '%s' \"$TERM_FEATURES\" > features\n: > ready\nexec /bin/cat\n",
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
        let prepare = |name| {
            let dir = root.join(name);
            std::fs::create_dir(&dir).unwrap();
            let prepared = prepare_forwarded_window(
                ShellLaunch {
                    cwd: Some(dir.as_os_str().to_owned()),
                    environment: vec![("SHELL".into(), shell.clone().into_os_string())],
                    umask: None,
                },
                wallpaper_test_events(),
            );
            (dir, prepared)
        };
        let (early_dir, early) = prepare("early");
        let (settled_dir, settled) = prepare("settled");

        let staged = config_dir.join("staged.toml");
        std::fs::write(
            &staged,
            "[shell_integration]\nhooks = true\n[security.clipboard]\nwrite = \
             'deny'\n[security.features]\nmacros = 'all'\n",
        )
        .unwrap();
        std::fs::rename(staged, &config_path).unwrap();
        let reload_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = reload_deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for a settings reload");
            let change = changes.recv_timeout(remaining).unwrap();
            if change.settings_changed {
                break;
            }
        }
        let current = config41::config();
        assert!(current.shell_integration.hooks);
        let features = terminal41::iterm_features::term_features(&current.feature_permissions);
        assert!(!features.contains("Cw"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let wait_for_features = |dir: &std::path::Path| {
            while !dir.join("ready").exists() {
                assert!(Instant::now() < deadline, "shell did not start");
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                std::fs::read_to_string(dir.join("features")).unwrap(),
                features
            );
        };

        let (events, replies) = mpsc::channel();
        let early_shell = start_shell(
            &early.window,
            deadline,
            WindowEventSender::Headless(events),
            Arc::new(runtime41::BoundedSlots::new(1))
                .try_acquire_owned()
                .unwrap(),
        )
        .unwrap();
        wait_for_features(&early_dir);
        early_shell
            .settled
            .send(SettledWindow {
                address: WindowAddress {
                    id: WindowId::dummy(),
                    generation: 1,
                },
                prepared: early,
                grid: (80, 24),
            })
            .unwrap();
        let AppEvent::SessionPrepared(_, Ok(early)) =
            replies.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected an early shell session");
        };
        let settled = spawn_test_session(settled, (80, 24), wallpaper_test_events()).unwrap();
        wait_for_features(&settled_dir);
        for session in [early.session.unwrap(), settled.session.unwrap()] {
            assert!(session.tab.pty.shell_prompt_token().is_some());
            assert!(session.tab.terminal.lock().macro_feature_enabled());
        }
    }
}

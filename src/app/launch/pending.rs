use std::io;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Instant;

use pty_pipe41::LaunchCommand;
use renderer_sw41::StartupPresenter;
use winit::dpi::Size;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
#[cfg(target_os = "linux")]
use winit::platform::wayland::ActiveEventLoopExtWayland;
use winit::window::Window;
use winit::window::WindowId;

use super::super::CapturedWindowEvent;
use super::super::tab_drop;
use super::LOCAL_PREPARATION_TIMEOUT;
use super::LOCAL_SESSION_SETUP_TIMEOUT;
use super::LaunchState;
use super::LocalWindowPreparation;
use super::PREPARATION_WORKERS_BUSY;
use super::PendingPresentation;
use super::PreparationDeadline;
use super::WindowPreparationRequest;
use super::WindowRequester;
use super::check_launch_surface;
use super::expired_launch;
use super::sizing::InitialSizing;
use super::sizing::StartupSize;
use super::sizing::WindowConfiguration;
use super::sizing::fitted_window_size;
use super::sizing::requested_window_size;
use super::start_window_preparation;
use super::startup_input::StartupInput;
use super::startup_input::can_replay_startup_input;
use crate::app_events::AppEvent;
use crate::app_events::PreparedWindow;
use crate::app_events::SpawnedSession;
use crate::app_events::WindowAddress;
use crate::app_events::WindowEventSender;
use crate::app_events::WindowPosition;
use crate::app_events::WindowProxy;
use crate::app_events::WindowSetup;
use crate::app_events::WindowStart;
use crate::instance::LaunchId;
use crate::instance::LaunchReply;
use crate::instance::LaunchStage;
use crate::instance::Server;
use crate::instance::ShellLaunch;
use crate::renderer::RenderRestartSettings;
use crate::renderer::startup_background::StartupWallpaper;
use crate::session::LaunchFailure;
use crate::session::SessionSpawnGuard;
use crate::session::run_guarded_spawn;
use crate::session::{
    self,
};
use crate::window_host::BackdropHost;
use crate::window_host::SessionLaunchData;
use crate::window_host::TabId;
use crate::window_host::WindowBackdrop;
use crate::window_host::WindowHost;
use crate::window_host::create_window;

pub(in crate::app) struct PendingWindow {
    pub(in crate::app) surface: PendingSurface,
    pub(in crate::app) requester: Option<WindowRequester>,
    pub(super) phase: WindowLaunchPhase,
}

pub(super) enum WindowLaunchPhase {
    Configuring(Box<WindowConfiguration>),
    StartingSession(SessionSetup),
}

pub(in crate::app) struct PendingSurface {
    pub(in crate::app) backdrop: WindowBackdrop,
    pub(in crate::app) window: Arc<Window>,
    pub(in crate::app) presenter: Option<StartupPresenter>,
    pub(in crate::app) wallpaper: StartupWallpaper,
    pub(in crate::app) render_settings: RenderRestartSettings,
    pub(in crate::app) start_time: Instant,
    pub(super) size: StartupSize,
    pub(in crate::app) focus_serial: u64,
    pub(in crate::app) input: StartupInput,
    #[cfg(target_os = "linux")]
    pub(super) x11_watch: StartupX11Watch,
}

#[cfg(target_os = "linux")]
#[derive(PartialEq, Eq)]
pub(super) enum StartupX11Watch {
    WaitingForPaint,
    Painted,
    Watching,
}

impl PendingSurface {
    pub(super) fn refresh_wallpaper(
        &mut self,
        config: &config41::Config,
    ) {
        let changed = self.wallpaper.reconcile(config);
        if self.wallpaper.update(self.presenter.as_mut(), changed) {
            self.repaint();
        }
    }

    pub(super) fn refresh_config(
        &mut self,
        config: &config41::Config,
    ) {
        let wallpaper_changed = self.wallpaper.reconcile(config);
        let wallpaper_needs_repaint = self
            .wallpaper
            .update(self.presenter.as_mut(), wallpaper_changed);
        let backdrop_needs_commit = self
            .backdrop
            .set_blur(config.background_blur)
            .needs_surface_commit();
        if wallpaper_needs_repaint || backdrop_needs_commit {
            self.repaint();
        }
    }

    pub(super) fn sync_backdrop_size(&mut self) {
        if self
            .backdrop
            .sync_window_size(&self.window)
            .needs_surface_commit()
        {
            self.repaint();
        }
    }

    pub(super) fn repaint(&mut self) {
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
                    && crate::app::linux_window::x11_window_id(&self.window).is_some()
                {
                    self.x11_watch = StartupX11Watch::Painted;
                }
            }
            Err(error) => tracing::warn!("Could not repaint the startup surface: {error}"),
        }
    }
}

impl WindowLaunchPhase {
    pub(super) fn next_deadline(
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

impl PendingWindow {
    pub(in crate::app) fn window(&self) -> &Window {
        &self.surface.window
    }

    #[cfg(target_os = "linux")]
    pub(in crate::app) fn watch_x11_lock_keys(
        &mut self,
        keys: &mut crate::app::lock_keys::X11LockKeys,
    ) {
        if self.surface.x11_watch != StartupX11Watch::Watching {
            keys.watch(&self.surface.window);
            self.surface.x11_watch = StartupX11Watch::Watching;
        }
    }

    pub(super) fn handle_event(
        &mut self,
        event: CapturedWindowEvent,
        now: Instant,
    ) {
        let replay = match event.event {
            _ if can_replay_startup_input(&event.event) => true,
            WindowEvent::ScaleFactorChanged {
                scale_factor,
                inner_size_writer: ref writer,
            } => {
                let blur_commit = self
                    .surface
                    .backdrop
                    .set_physical_size(self.surface.window.inner_size(), scale_factor)
                    .needs_surface_commit();
                match &mut self.phase {
                    WindowLaunchPhase::Configuring(config) => {
                        config.scale_changed(&self.surface, scale_factor, writer.clone(), now);
                        false
                    }
                    WindowLaunchPhase::StartingSession(_) => {
                        if blur_commit {
                            self.surface.repaint();
                        }
                        true
                    }
                }
            }
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                let blur_commit = self
                    .surface
                    .backdrop
                    .set_physical_size(size, self.surface.window.scale_factor())
                    .needs_surface_commit();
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
                        } else if blur_commit && target != Some(size) {
                            self.surface.repaint();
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

pub(in crate::app) struct SessionSetup {
    pub(in crate::app) address: WindowAddress,
    pub(in crate::app) start: SessionSpawnGuard,
}

impl SessionSetup {
    pub(super) fn new(
        address: WindowAddress,
        launch: Option<LaunchId>,
        now: Instant,
    ) -> Self {
        Self {
            address,
            start: SessionSpawnGuard::new(
                launch.map_or(now + LOCAL_SESSION_SETUP_TIMEOUT, |id| id.deadline),
            ),
        }
    }

    pub(super) fn expired(
        &self,
        now: Instant,
    ) -> bool {
        now >= self.start.deadline
    }
}

pub(super) fn create_pending_surface(
    event_loop: &ActiveEventLoop,
    backdrop_host: &BackdropHost,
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
    let blur_size = if size.current.width > 0 && size.current.height > 0 {
        size.current
    } else {
        initial_pixels
    };
    let (backdrop, _) = backdrop_host.attach(
        window.clone(),
        render_settings.opacity,
        config.background_blur,
        blur_size,
        native_scale,
    );
    let scale = config.dpi_scale.map_or(native_scale, f64::from);
    let mut presenter = StartupPresenter::with_opacity(
        window.clone(),
        prepared.window.font_system.fork(),
        scale,
        config.gutter,
        render_settings.opacity,
        config.palette.bg,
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
        && crate::app::linux_window::x11_window_id(&window).is_some()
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
        backdrop,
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

fn session_request(
    prepared: &WindowSetup,
    (cols, rows): (u32, u32),
    command: Option<LaunchCommand>,
) -> session::SessionRequest {
    session::SessionRequest {
        id: prepared.view_id,
        cols,
        rows,
        cwd: prepared.cwd.clone(),
        command,
        environment: prepared.environment.clone(),
        umask: prepared.umask,
        window_sync_epoch: None,
    }
}

pub(super) fn spawn_prepared_session(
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
    session::reconcile_shared_pty_launch_config(&mut prepared.config);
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

pub(super) fn start_session_worker(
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
        if let Some(result) = run_guarded_spawn(&spawn, deadline, || prepare(&spawn, deadline)) {
            events.send(AppEvent::SessionPrepared(address, result));
        }
    })
}

pub(super) struct SettledWindow {
    pub(super) address: WindowAddress,
    pub(super) prepared: PreparedWindow,
    pub(super) grid: (u32, u32),
}

pub(super) struct StartingShell {
    pub(super) start: SessionSpawnGuard,
    pub(super) settled: mpsc::Sender<SettledWindow>,
}

// Only the worker waits. Dropping the sender on a failed or canceled window
// releases the session, and dropping its start guard prevents a pending spawn.
pub(super) fn start_shell(
    prepared: &WindowSetup,
    deadline: Instant,
    events: WindowEventSender,
    lifetime: WindowWorkerLifetime,
) -> io::Result<StartingShell> {
    let (settled, window) = mpsc::channel();
    let start = SessionSpawnGuard::new(deadline);
    start_shell_worker(prepared, &start, events, lifetime, window)?;
    Ok(StartingShell { settled, start })
}

pub(super) fn start_shell_worker(
    prepared: &WindowSetup,
    start: &SessionSpawnGuard,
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
                let Some(session) = run_guarded_spawn(&spawn, deadline, || {
                    session::reconcile_shared_pty_launch_config(&mut config);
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
                }) else {
                    return;
                };
                let Ok(window) = window.recv() else { return };
                (window, Some(session))
            }
        };
        let SettledWindow {
            address,
            prepared,
            grid,
        } = window;
        if let Some(Err(error)) = provisional {
            if Instant::now() < deadline {
                events.send(AppEvent::SessionPrepared(address, Err(error)));
            }
            return;
        }
        let result = run_guarded_spawn(&spawn, deadline, || {
            let Some(Ok(session)) = provisional else {
                return spawn_prepared_session(prepared, grid, events.clone(), &spawn, deadline)
                    .map(Box::new)
                    .map_err(LaunchFailure::from_pty_error);
            };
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
        if let Some(result) = result {
            events.send(AppEvent::SessionPrepared(address, result));
        }
    })
}

pub(super) type WindowWorkerLifetime = runtime41::SlotPermit<'static>;

pub(in crate::app) enum LaunchNotice {
    Broker(LaunchId, LaunchReply),
    Local(WindowAddress, String),
    Initial(LaunchFailure),
}

pub(in crate::app) fn finish_window_launch(
    requester: Option<&WindowRequester>,
    failure: LaunchFailure,
) -> LaunchNotice {
    match requester {
        Some(WindowRequester::Broker(id)) => LaunchNotice::Broker(
            *id,
            match failure {
                LaunchFailure::NotStarted(error) => LaunchReply::Failed(error),
                LaunchFailure::PossiblyStarted(error) => LaunchReply::PossiblyStarted(error),
            },
        ),
        Some(WindowRequester::Local(proxy)) => {
            let message = match failure {
                LaunchFailure::NotStarted(error) => format!("Could not open window: {error}"),
                LaunchFailure::PossiblyStarted(error) => {
                    format!("The shell may have started, but the window failed: {error}")
                }
            };
            LaunchNotice::Local(proxy.address(), message)
        }
        None => LaunchNotice::Initial(failure),
    }
}

pub(in crate::app) fn advance_window_launch(
    server: Option<&Server>,
    requester: Option<&WindowRequester>,
    from: LaunchStage,
    to: LaunchStage,
) -> bool {
    requester
        .and_then(WindowRequester::broker)
        .is_none_or(|id| server.is_some_and(|server| server.advance(id, from, to)))
}

pub(in crate::app) fn finish_expired_session(
    server: Option<&Server>,
    setup: &SessionSetup,
    requester: Option<&WindowRequester>,
    now: Instant,
) -> Option<LaunchNotice> {
    let may_have_started = setup.start.spawn.cancel();
    match requester.and_then(WindowRequester::broker) {
        Some(id) => {
            if let Some(server) = server {
                server.expire(id, now);
            }
            None
        }
        None => Some(finish_window_launch(
            requester,
            LaunchFailure::classify("Timed out during session setup".into(), may_have_started),
        )),
    }
}

impl LaunchState {
    #[cfg(target_os = "linux")]
    pub(in crate::app) fn watch_painted_x11_windows(
        &mut self,
        keys: &mut crate::app::lock_keys::X11LockKeys,
    ) {
        // Subscribe after the first software buffer but before PTY setup can
        // delay the replay of lock-key snapshots.
        for pending in self.pending_windows.values_mut() {
            if pending.surface.x11_watch == StartupX11Watch::Painted {
                pending.watch_x11_lock_keys(keys);
            }
        }
    }

    pub(in crate::app) fn refresh_pending_wallpapers(&mut self) {
        if !self.pending_windows.is_empty() {
            let config = config41::config();
            for pending in self.pending_windows.values_mut() {
                pending.surface.refresh_wallpaper(&config);
            }
        }
    }

    pub(in crate::app) fn refresh_pending_config(
        &mut self,
        config: &config41::Config,
    ) {
        for pending in self.pending_windows.values_mut() {
            pending.surface.refresh_config(config);
        }
    }

    pub(in crate::app) fn prepare_broker_window_async(
        &mut self,
        server: Option<&Server>,
        events: &WindowEventSender,
        id: LaunchId,
        launch: ShellLaunch,
    ) -> Option<LaunchNotice> {
        let requester = WindowRequester::Broker(id);
        if advance_window_launch(
            server,
            Some(&requester),
            LaunchStage::Queued,
            LaunchStage::Preparing,
        ) {
            let Some(lifetime) = self.broker_preparation_workers.try_acquire_owned() else {
                return Some(finish_window_launch(
                    Some(&requester),
                    LaunchFailure::NotStarted(PREPARATION_WORKERS_BUSY.into()),
                ));
            };
            let task = PreparationDeadline::new(id.deadline);
            match start_window_preparation(
                WindowPreparationRequest::Broker { id, launch },
                Instant::now(),
                task.cancellation.clone(),
                lifetime,
                events.clone(),
                #[cfg(test)]
                None,
            ) {
                Ok(()) => {
                    self.preparing_launches.insert(id, task);
                }
                Err(error) => {
                    return Some(finish_window_launch(
                        Some(&requester),
                        LaunchFailure::NotStarted(error.to_string()),
                    ));
                }
            }
        }
        None
    }

    pub(in crate::app) fn handle_pending_window_event(
        &mut self,
        id: WindowId,
        focus_serial: &mut u64,
        event: CapturedWindowEvent,
    ) -> Option<LaunchNotice> {
        if matches!(
            event.event,
            WindowEvent::CloseRequested | WindowEvent::Destroyed
        ) {
            let pending = self
                .pending_windows
                .remove(&id)
                .expect("pending window event");
            self.cancel_window_launch(pending.requester.as_ref(), &pending.phase)
        } else {
            let pending = self
                .pending_windows
                .get_mut(&id)
                .expect("pending window event");
            if matches!(event.event, WindowEvent::Focused(true)) {
                *focus_serial += 1;
                pending.surface.focus_serial = *focus_serial;
                pending.surface.sync_backdrop_size();
            }
            pending.handle_event(event, Instant::now());
            None
        }
    }

    pub(in crate::app) fn settled_windows(
        &mut self,
        now: Instant,
    ) -> Vec<WindowId> {
        self.pending_windows
            .iter_mut()
            .filter_map(|(&id, pending)| {
                let WindowLaunchPhase::Configuring(config) = &mut pending.phase else {
                    return None;
                };
                config.ready(&mut pending.surface, now).then_some(id)
            })
            .collect()
    }

    pub(in crate::app) fn start_transfer_preparation(
        &self,
        events: &WindowEventSender,
        request: u64,
        id: TabId,
        position: Option<WindowPosition>,
        launch: SessionLaunchData,
        start_time: Instant,
        task: &PreparationDeadline,
    ) -> io::Result<()> {
        let lifetime = self
            .local_preparation_workers
            .try_acquire_owned()
            .ok_or_else(|| io::Error::other(PREPARATION_WORKERS_BUSY))?;
        start_window_preparation(
            WindowPreparationRequest::Transfer {
                request,
                tab: id,
                position,
                launch,
            },
            start_time,
            task.cancellation.clone(),
            lifetime,
            events.clone(),
            #[cfg(test)]
            None,
        )
    }

    pub(in crate::app) fn begin_window_launch(
        &mut self,
        event_loop: &ActiveEventLoop,
        backdrop: &BackdropHost,
        server: Option<&Server>,
        events: &WindowEventSender,
        app_started: Instant,
        focus_serial: u64,
        mut prepared: PreparedWindow,
        requester: Option<WindowRequester>,
        start_time: Instant,
    ) -> Result<(), LaunchNotice> {
        prepared.window.reconcile_config(config41::config());
        // Wayland tiling can change the grid after the initial buffer maps.
        // Wait for that configure before the child can read its PTY size.
        let start_shell_early = matches!(prepared.start, WindowStart::Shell);
        #[cfg(target_os = "linux")]
        let start_shell_early = start_shell_early && !event_loop.is_wayland();
        let shell = if start_shell_early {
            let Some(lifetime) = self.begin_session_setup(server, requester.as_ref())? else {
                return Ok(());
            };
            let deadline = requester
                .as_ref()
                .and_then(WindowRequester::broker)
                .map_or_else(
                    || Instant::now() + LOCAL_SESSION_SETUP_TIMEOUT,
                    |id| id.deadline,
                );
            match start_shell(&prepared.window, deadline, events.clone(), lifetime) {
                Ok(shell) => Some(shell),
                Err(error) => {
                    return Err(finish_window_launch(
                        requester.as_ref(),
                        LaunchFailure::NotStarted(error.to_string()),
                    ));
                }
            }
        } else {
            None
        };
        match create_pending_surface(
            event_loop,
            backdrop,
            prepared,
            shell,
            start_time,
            app_started,
            focus_serial,
        ) {
            Ok((surface, config)) => {
                self.pending_windows.insert(
                    surface.window.id(),
                    PendingWindow {
                        surface,
                        requester,
                        phase: WindowLaunchPhase::Configuring(Box::new(config)),
                    },
                );
            }
            Err(failure) => return Err(finish_window_launch(requester.as_ref(), failure)),
        }
        Ok(())
    }

    pub(in crate::app) fn spawn_window_session(
        &mut self,
        address: WindowAddress,
        server: Option<&Server>,
        events: &WindowEventSender,
    ) -> Result<(), LaunchNotice> {
        let id = address.id;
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
                .map_err(|_| {
                    LaunchFailure::classify(
                        "Shell setup worker stopped".into(),
                        setup.start.spawn.cancel(),
                    )
                });
            (setup, spawned)
        } else {
            let Some(lifetime) = self.begin_session_setup(server, requester.as_ref())? else {
                return Ok(());
            };
            let setup = SessionSetup::new(address, launch, Instant::now());
            let proxy = events.clone();
            let spawned =
                start_session_worker(&setup, events.clone(), lifetime, move |spawn, deadline| {
                    spawn_prepared_session(prepared, grid, proxy, spawn, deadline)
                        .map(Box::new)
                        .map_err(LaunchFailure::from_pty_error)
                })
                .map_err(|error| LaunchFailure::NotStarted(error.to_string()));
            (setup, spawned)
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
            Err(failure) => return Err(finish_window_launch(requester.as_ref(), failure)),
        }
        Ok(())
    }

    pub(in crate::app) fn begin_session_setup(
        &mut self,
        server: Option<&Server>,
        requester: Option<&WindowRequester>,
    ) -> Result<Option<WindowWorkerLifetime>, LaunchNotice> {
        let workers = if requester.and_then(WindowRequester::broker).is_some() {
            &self.forwarded_session_workers
        } else {
            &self.local_session_workers
        };
        let Some(lifetime) = workers.try_acquire_owned() else {
            return Err(finish_window_launch(
                requester,
                LaunchFailure::NotStarted(
                    "Too many window session setups are still running".into(),
                ),
            ));
        };
        // Mark the launch as possibly started only after reserving capacity,
        // but before any worker can run the child.
        Ok(advance_window_launch(
            server,
            requester,
            LaunchStage::Configuring,
            LaunchStage::StartingSession,
        )
        .then_some(lifetime))
    }

    pub(super) fn cancel_window_launch(
        &mut self,
        requester: Option<&WindowRequester>,
        phase: &WindowLaunchPhase,
    ) -> Option<LaunchNotice> {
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
        (requester.is_some() || self.initial_command_requested)
            .then(|| finish_window_launch(requester, failure))
    }

    pub(in crate::app) fn finish_closed_presentation(
        &mut self,
        address: WindowAddress,
        result: Result<(), &'static str>,
    ) -> Option<LaunchNotice> {
        let requester = match self.pending_presentations.remove(&address) {
            Some(PendingPresentation::Initial) if result.is_err() => None,
            Some(PendingPresentation::Requested(requester)) => Some(requester),
            _ => return None,
        };
        let message = result
            .err()
            .unwrap_or("Window closed before its first frame");
        Some(finish_window_launch(
            requester.as_ref(),
            LaunchFailure::PossiblyStarted(message.into()),
        ))
    }

    pub(in crate::app) fn expire_forwarded_windows(
        &mut self,
        server: Option<&Server>,
        now: Instant,
    ) {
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

    pub(in crate::app) fn expire_window_sessions(
        &mut self,
        server: Option<&Server>,
        now: Instant,
    ) -> Vec<LaunchNotice> {
        let expired: Vec<_> = self
            .pending_windows
            .iter()
            .filter_map(|(&id, pending)| match &pending.phase {
                WindowLaunchPhase::StartingSession(setup) if setup.expired(now) => Some(id),
                _ => None,
            })
            .collect();
        expired
            .into_iter()
            .filter_map(|id| {
                let pending = self.pending_windows.remove(&id).unwrap();
                let WindowLaunchPhase::StartingSession(setup) = pending.phase else {
                    unreachable!("only session setups have a setup timeout");
                };
                finish_expired_session(server, &setup, pending.requester.as_ref(), now)
            })
            .collect()
    }

    pub(in crate::app) fn next_deadline(&self) -> Option<Instant> {
        self.pending_presentations
            .values()
            .filter_map(PendingPresentation::broker)
            .chain(self.preparing_launches.keys().copied())
            .map(|id| id.deadline)
            .chain(
                self.preparing_local_windows
                    .values()
                    .map(|pending| pending.task.deadline()),
            )
            .chain(
                self.pending_windows
                    .values()
                    .map(|pending| pending.phase.next_deadline(pending.requester.as_ref())),
            )
            .min()
    }

    pub(in crate::app) fn prepare_local_window_async(
        &mut self,
        events: &WindowEventSender,
        requester: WindowProxy,
        launch: session::SessionLaunch,
    ) -> Option<LaunchNotice> {
        let Some(lifetime) = self.local_preparation_workers.try_acquire_owned() else {
            return Some(finish_window_launch(
                Some(&WindowRequester::Local(requester)),
                LaunchFailure::NotStarted(PREPARATION_WORKERS_BUSY.into()),
            ));
        };
        let id = self.allocate_preparation_id();
        let start_time = Instant::now();
        let pending = LocalWindowPreparation {
            requester: requester.clone(),
            task: PreparationDeadline::new(start_time + LOCAL_PREPARATION_TIMEOUT),
        };
        match start_window_preparation(
            WindowPreparationRequest::Local { id, launch },
            start_time,
            pending.task.cancellation.clone(),
            lifetime,
            events.clone(),
            #[cfg(test)]
            self.local_preparation_pause.take(),
        ) {
            Ok(()) => {
                self.preparing_local_windows.insert(id, pending);
                None
            }
            Err(error) => Some(finish_window_launch(
                Some(&WindowRequester::Local(requester)),
                LaunchFailure::NotStarted(error.to_string()),
            )),
        }
    }

    pub(in crate::app) fn finish_local_preparation(
        &mut self,
        id: u64,
        now: Instant,
    ) -> Result<Option<WindowRequester>, LaunchNotice> {
        let Some(pending) = self.preparing_local_windows.remove(&id) else {
            return Ok(None);
        };
        let requester = WindowRequester::Local(pending.requester.clone());
        if now < pending.task.deadline() {
            Ok(Some(requester))
        } else {
            Err(finish_window_launch(
                Some(&requester),
                LaunchFailure::NotStarted("Timed out preparing the window".into()),
            ))
        }
    }

    pub(in crate::app) fn expire_local_window_preparations(
        &mut self,
        now: Instant,
    ) -> Vec<LaunchNotice> {
        let expired: Vec<_> = self
            .preparing_local_windows
            .iter()
            .filter_map(|(&id, pending)| (now >= pending.task.deadline()).then_some(id))
            .collect();
        expired
            .into_iter()
            .filter_map(|id| self.finish_local_preparation(id, now).err())
            .collect()
    }

    pub(in crate::app) fn cancel_pending_windows_for_quit(
        &mut self,
        server: Option<&Server>,
    ) -> Vec<LaunchNotice> {
        self.initial_launch = None;
        self.preparing_local_windows.clear();
        for (id, _) in self.preparing_launches.drain() {
            if let Some(server) = server {
                server.complete(id, LaunchReply::Retry);
            }
        }
        std::mem::take(&mut self.pending_windows)
            .into_values()
            .filter_map(|pending| {
                self.cancel_window_launch(pending.requester.as_ref(), &pending.phase)
            })
            .collect()
    }

    pub(in crate::app) fn allocate_preparation_id(&mut self) -> u64 {
        let id = self.next_window_preparation;
        self.next_window_preparation += 1;
        id
    }

    pub(in crate::app) fn take_session_reply(
        &mut self,
        address: WindowAddress,
        server: Option<&Server>,
        now: Instant,
    ) -> Result<Option<(PendingSurface, Option<WindowRequester>)>, LaunchNotice> {
        let Some(PendingWindow {
            phase: WindowLaunchPhase::StartingSession(setup),
            ..
        }) = self.pending_windows.get(&address.id)
        else {
            return Ok(None);
        };
        if setup.address != address {
            return Ok(None);
        }
        let PendingWindow {
            surface,
            requester,
            phase,
        } = self.pending_windows.remove(&address.id).unwrap();
        let WindowLaunchPhase::StartingSession(setup) = phase else {
            unreachable!("only session setups can report a session");
        };
        if setup.expired(now) {
            return finish_expired_session(server, &setup, requester.as_ref(), now)
                .map_or(Ok(None), Err);
        }
        Ok(advance_window_launch(
            server,
            requester.as_ref(),
            LaunchStage::StartingSession,
            LaunchStage::Presenting,
        )
        .then_some((surface, requester)))
    }

    pub(in crate::app) fn record_pending_presentation(
        &mut self,
        address: WindowAddress,
        requester: Option<WindowRequester>,
    ) {
        self.pending_presentations.insert(
            address,
            requester.map_or(PendingPresentation::Initial, PendingPresentation::Requested),
        );
    }

    pub(in crate::app) fn window_presented(
        &mut self,
        address: WindowAddress,
    ) -> Option<LaunchNotice> {
        match self.pending_presentations.remove(&address) {
            Some(PendingPresentation::Requested(WindowRequester::Broker(id))) => {
                Some(LaunchNotice::Broker(id, LaunchReply::Opened))
            }
            _ => None,
        }
    }
}
pub(in crate::app) fn settle_transfer_window(
    event_loop: &ActiveEventLoop,
    backdrop: &BackdropHost,
    mut prepared: PreparedWindow,
    start_time: Instant,
    app_started: Instant,
    focus_serial: u64,
) -> Result<(PendingSurface, SpawnedSession), LaunchFailure> {
    prepared.window.reconcile_config(config41::config());
    let (mut surface, config) = create_pending_surface(
        event_loop,
        backdrop,
        prepared,
        None,
        start_time,
        app_started,
        focus_serial,
    )?;
    let (prepared, _) = config.settle(&mut surface);
    let WindowStart::Transfer { .. } = prepared.start else {
        unreachable!("tab transfers already have a PTY");
    };
    let spawned = SpawnedSession {
        prepared: prepared.window,
        session: None,
    };
    Ok((surface, spawned))
}

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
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
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use font41::FontSystem;
use parking_lot::Mutex;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::ControlFlow;
use winit::event_loop::EventLoop;
use winit::event_loop::EventLoopProxy;
use winit::window::WindowId;

use crate::INITIAL_COLS;
use crate::INITIAL_ROWS;
use crate::command_catalog::CommandCatalog;
use crate::history_runtime::HistoryWriter;
use crate::instance::Launch;
use crate::instance::LaunchId;
use crate::instance::LaunchReply;
use crate::instance::Master;
use crate::instance::Server;
use crate::renderer::RenderEvent;
use crate::renderer::RenderHost;
use crate::renderer::compute_gutter_width;
use crate::session;
use crate::session::LaunchEnvironment;
use crate::unpark_thread_if_started;
use crate::window_host::CommandRuntime;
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
mod tab_drop;
mod tab_move;
mod tab_preview;
#[cfg(target_os = "linux")]
mod wayland_tab_drag;

pub(crate) enum AppEvent {
    Launch(LaunchId, Launch),
    LaunchPrepared(
        WindowRequester,
        Instant,
        Result<Box<PreparedWindow>, LaunchReply>,
    ),
    Window(WindowAddress, WindowMessage),
    Tab(TabId, TabMessage),
    ConfigChanged,
    HistoryChanged,
    PastedBackgroundCleared,
    LogToast,
}

#[derive(Clone)]
pub(crate) enum WindowRequester {
    Broker(LaunchId),
    Local(WindowProxy),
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
    Session(Option<Vec<OsString>>),
    Transfer {
        id: TabId,
        position: Option<PhysicalPosition<i32>>,
    },
}

pub(crate) struct PreparedWindow {
    cwd: Option<PathBuf>,
    environment: Option<LaunchEnvironment>,
    config: config41::Config,
    font_system: FontSystem,
    render_thread_handle: Arc<OnceLock<thread::Thread>>,
    tab_id: TabId,
    position: Option<PhysicalPosition<i32>>,
    session: Option<session::Session>,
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
        if let Some(session) = &self.session {
            let mut terminal = session.tab.terminal.lock();
            terminal.apply_settings(terminal41::settings::RuntimeSettings::from(&current));
            terminal.set_grapheme_fonts(&self.font_system);
        }
        self.config = current;
    }
}

fn prepare_window(
    cwd: Option<PathBuf>,
    start: WindowStart,
    environment: Option<LaunchEnvironment>,
    events: WindowEventSender,
) -> io::Result<PreparedWindow> {
    let config = config41::config();
    let font_system = tracing::debug_span!("init_font_system").in_scope(|| {
        FontSystem::new(
            config.fonts.clone(),
            config.font_size,
            config.font_supersampling,
        )
    });
    let render_thread_handle = Arc::new(OnceLock::new());
    let (tab_id, position, session) = match start {
        WindowStart::Transfer { id, position } => (id, position, None),
        WindowStart::Session(command) => {
            let id = session::next_tab_id();
            let session = session::spawn_session(
                session::SessionRequest {
                    id,
                    cols: INITIAL_COLS,
                    rows: INITIAL_ROWS,
                    scrollback_lines: config.scrollback_lines,
                    cwd: cwd.clone(),
                    command,
                    environment: environment.clone(),
                    window_sync_epoch: 0,
                },
                &config,
                &font_system,
                render_thread_handle.clone(),
                events,
            )?;
            (id, None, Some(session))
        }
    };
    Ok(PreparedWindow {
        cwd,
        environment,
        config,
        font_system,
        render_thread_handle,
        tab_id,
        position,
        session,
    })
}

fn prepare_forwarded_window(
    launch: Launch,
    events: WindowEventSender,
) -> io::Result<Box<PreparedWindow>> {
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
    prepare_window(
        cwd,
        WindowStart::Session(launch.command),
        Some(launch.environment.into()),
        events,
    )
    .map(Box::new)
}

fn prepared_window_reply(
    prepared: Result<Box<PreparedWindow>, LaunchReply>,
    open: impl FnOnce(PreparedWindow) -> Result<WindowAddress, Box<dyn std::error::Error>>,
) -> LaunchReply {
    match prepared {
        Ok(prepared) => match open(*prepared) {
            Ok(_) => LaunchReply::Opened,
            Err(error) => LaunchReply::PossiblyStarted(error.to_string()),
        },
        Err(reply) => reply,
    }
}

struct PendingMove {
    source: WindowAddress,
    destination: TabDestination,
    // The app can recover an attachment until the destination renderer
    // takes the tab. Its input endpoint stays in the source until then.
    attachment: Option<(WindowAddress, Arc<Mutex<Option<Tab>>>)>,
}

struct AppHost {
    pending_local_windows: usize,
    server: Option<Server>,
    proxy: WindowEventSender,
    windows: HashMap<WindowId, WindowHost>,
    running_renderers: HashSet<WindowAddress>,
    pending_moves: HashMap<TabId, PendingMove>,
    drag_preview_fonts: Option<FontSystem>,
    desktop_tab_drag: Option<tab_preview::DesktopTabDrag>,
    drop_slot_window: Option<WindowAddress>,
    #[cfg(target_os = "linux")]
    wayland_tab_drag: Option<wayland_tab_drag::WaylandTabDrag>,
    #[cfg(target_os = "linux")]
    wayland_lock_keys: Option<lock_keys::WaylandLockKeys>,
    next_window_generation: u64,
    last_focused: Option<WindowId>,
    recording_warnings: VecDeque<String>,
    recording_shutdown_deadline: Option<Instant>,
    download_shutdown_deadline: Option<Instant>,
    initial_launch: Option<Launch>,
    start_time: Instant,
    history_writer: Rc<RefCell<Option<HistoryWriter>>>,
    exit_status: ExitCode,
}

pub(crate) fn run(
    launch: Launch,
    start_time: Instant,
    master: Option<Master>,
) -> io::Result<ExitCode> {
    let event_loop = tracing::debug_span!("create_event_loop")
        .in_scope(|| EventLoop::with_user_event().build())
        .map_err(io::Error::other)?;
    let proxy = event_loop.create_proxy();
    let launch_proxy = proxy.clone();
    let (_master, server) = master
        .and_then(|elected| {
            elected.listen_or_release(move |id, launch| {
                launch_proxy
                    .send_event(AppEvent::Launch(id, launch))
                    .is_ok()
            })
        })
        .map_or((None, None), |(master, server)| {
            (Some(master), Some(server))
        });
    crate::install_log_toast_forwarder(proxy.clone());
    let config_proxy = proxy.clone();
    config41::init_config(move || {
        let _ = config_proxy.send_event(AppEvent::ConfigChanged);
    });

    let mut host = AppHost::new(
        WindowEventSender::Native(proxy),
        server,
        Some(launch),
        start_time,
    );
    event_loop.run_app(&mut host).map_err(io::Error::other)?;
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
            pending_local_windows: 0,
            server,
            proxy,
            windows: HashMap::new(),
            running_renderers: HashSet::new(),
            pending_moves: HashMap::new(),
            drag_preview_fonts: None,
            desktop_tab_drag: None,
            drop_slot_window: None,
            #[cfg(target_os = "linux")]
            wayland_tab_drag: None,
            #[cfg(target_os = "linux")]
            wayland_lock_keys: None,
            next_window_generation: 0,
            last_focused: None,
            recording_warnings: VecDeque::new(),
            recording_shutdown_deadline: None,
            download_shutdown_deadline: None,
            initial_launch,
            start_time,
            history_writer: Rc::new(RefCell::new(None)),
            exit_status: ExitCode::SUCCESS,
        }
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
        start_time: Instant,
    ) -> Result<WindowAddress, Box<dyn std::error::Error>> {
        let prepared = prepare_window(cwd, start, environment, self.proxy.clone())?;
        self.open_prepared_window(event_loop, prepared, start_time)
    }

    fn open_prepared_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        mut prepared: PreparedWindow,
        start_time: Instant,
    ) -> Result<WindowAddress, Box<dyn std::error::Error>> {
        // Preparation can outlive a reload. Reconcile before releasing any
        // child output to the parser or starting scripts.
        prepared.reconcile_config(config41::config());
        let PreparedWindow {
            cwd,
            environment,
            config,
            font_system,
            render_thread_handle,
            tab_id,
            position,
            session,
        } = prepared;
        let cell_width = font_system.cell_width;
        let cell_height = font_system.cell_height;
        let window = create_window(
            event_loop,
            cell_width,
            cell_height,
            config.opacity,
            config.gutter,
        )?;
        let initial_size = session.is_some().then(|| window.inner_size().into());
        if let Some(position) = position {
            window.set_outer_position(position);
        }
        let id = window.id();
        let address = WindowAddress {
            id,
            generation: self.next_window_generation,
        };
        self.next_window_generation += 1;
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
                presenter: None,
                tabs,
                next_redraw: None,
                release_tx: Some(startup_release_tx),
                script_output: None,
                start_time,
            },
            input: InputRuntime {
                pending_tab_changes: 0,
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
            mouse: MouseRuntime::default(),
            metrics: WindowMetrics {
                window_size: window.inner_size().into(),
                initial_size,
                new_tab_text: config.new_tab_text.clone(),
            },
            modals: ModalRuntime {
                history_lookup_generation: 0,
                recording_popup: None,
                permission_modal: None,
                pending_download: None,
                confirmation: None,
                pending_close_confirmation: None,
                queued_permission_requests: VecDeque::new(),
                toast_deadline: None,
            },
        };
        if let Some(start_terminal) = start_terminal {
            start_terminal()?;
        }
        host.start_presenting(&window, font_system.fork(), &config);
        let display = event_loop.owned_display_handle();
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
                    renderer.run(window, display, startup_release_rx, start_time)
                }))
                .unwrap_or(Err("render thread panicked"));
                proxy.send_event(WindowMessage::RenderStopped(result));
            })?;
        self.running_renderers.insert(address);
        self.windows.insert(id, host);
        Ok(address)
    }

    fn prepare_window_async(
        &mut self,
        requester: WindowRequester,
        prepare: impl FnOnce(WindowEventSender) -> io::Result<Box<PreparedWindow>> + Send + 'static,
    ) {
        let events = self.proxy.clone();
        let worker_requester = requester.clone();
        let start_time = Instant::now();
        let spawned = thread::Builder::new()
            .name("window-prepare".into())
            .spawn(move || {
                let prepared = match catch_unwind(AssertUnwindSafe(|| prepare(events.clone()))) {
                    Ok(result) => result.map_err(|error| {
                        if error
                            .get_ref()
                            .is_some_and(|error| error.is::<pty_pipe41::ChildStartedError>())
                        {
                            LaunchReply::PossiblyStarted(error.to_string())
                        } else {
                            LaunchReply::Failed(error.to_string())
                        }
                    }),
                    Err(_) => Err(LaunchReply::PossiblyStarted(
                        "window preparation failed".into(),
                    )),
                };
                events.send(AppEvent::LaunchPrepared(
                    worker_requester,
                    start_time,
                    prepared,
                ));
            });
        if let Err(error) = spawned {
            self.reply_to_window_request(&requester, LaunchReply::Failed(error.to_string()));
        } else if matches!(requester, WindowRequester::Local(_)) {
            self.pending_local_windows += 1;
        }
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
        if let Some(host) = self.windows.remove(&id) {
            let address = host.render.event_proxy.address;
            #[cfg(target_os = "linux")]
            if let Some(dnd) = &mut self.wayland_tab_drag {
                dnd.cancel_from(address);
            }
            self.clear_desktop_tab_drag(id);
            if self.drop_slot_window == Some(address) {
                self.drop_slot_window = None;
            }
            let thread_handle = host.render.thread_handle.clone();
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
        if let Err(error) = result {
            warn!("window renderer stopped: {error}");
            self.exit_status = ExitCode::FAILURE;
        }
        // A native ID can be reused while a destroyed window's renderer
        // is still finishing. Only close the host for this address.
        if self
            .windows
            .get(&address.id)
            .is_some_and(|host| host.render.event_proxy.address == address)
        {
            self.close_window(address.id, Ok(()));
        }
    }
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
        if let Some(launch) = self.initial_launch.take()
            && let Err(error) = self.open_window(
                event_loop,
                launch.cwd.map(PathBuf::from),
                WindowStart::Session(launch.command),
                None,
                self.start_time,
            )
        {
            error!("failed to open initial window: {error}");
            self.exit_status = ExitCode::FAILURE;
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: WindowEvent,
    ) {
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
            AppEvent::Launch(id, launch) => {
                self.prepare_window_async(WindowRequester::Broker(id), move |events| {
                    prepare_forwarded_window(launch, events)
                });
            }
            AppEvent::LaunchPrepared(requester, start_time, prepared) => {
                if matches!(requester, WindowRequester::Local(_)) {
                    self.pending_local_windows -= 1;
                }
                let reply = prepared_window_reply(prepared, |prepared| {
                    self.open_prepared_window(event_loop, prepared, start_time)
                });
                self.reply_to_window_request(&requester, reply);
            }
            AppEvent::Window(address, WindowMessage::RenderStopped(result)) => {
                self.renderer_stopped(address, result);
            }
            AppEvent::Window(address, message) => {
                let id = address.id;
                let Some(host) = self
                    .windows
                    .get_mut(&id)
                    .filter(|host| host.render.event_proxy.address == address)
                else {
                    return;
                };
                match message {
                    WindowMessage::OpenWindow(launch) => {
                        let proxy = host.render.event_proxy.clone();
                        self.prepare_window_async(WindowRequester::Local(proxy), move |events| {
                            let launch = launch.prepare()?;
                            prepare_window(
                                launch.cwd,
                                WindowStart::Session(None),
                                launch.environment,
                                events,
                            )
                            .map(Box::new)
                        });
                    }
                    WindowMessage::MoveTab(tab, destination) => {
                        self.begin_tab_move(address, tab, destination);
                    }
                    WindowMessage::DropTab(tab, position) => {
                        self.drop_tab(address, tab, position);
                    }
                    WindowMessage::TabDetached(id, tab) => {
                        self.finish_tab_detach(event_loop, address, id, tab);
                    }
                    WindowMessage::TabAttached(id) => {
                        self.finish_tab_attach(address, id);
                    }
                    WindowMessage::PickTabDestination(tab) => {
                        self.pick_tab_destination(address, tab);
                    }
                    message => {
                        if let Err(error) = host.handle_message(message) {
                            self.close_window(id, Err(error));
                        }
                    }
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
            AppEvent::ConfigChanged => {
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
        let finishing_windows = self.initial_launch.is_none()
            && self.running_renderers.is_empty()
            && self.pending_local_windows == 0;
        let now = Instant::now();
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
        let cleanup_pending = pty_pipe41::child_cleanup_pending()
            || crate::scripting::script_cleanup_pending()
            || recording_pending
            || download_pending
            || clipboard_pending;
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
            clip41::shutdown_platform_workers();
            event_loop.exit();
            return;
        }
        let deadline = self.windows.values_mut().filter_map(WindowHost::tick).min();
        let deadline = deadline.into_iter().chain(self.show_pending_toast()).min();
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

    #[cfg(unix)]
    #[test]
    fn a_failed_window_reports_that_its_command_may_have_run() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let (send, _received) = mpsc::channel();
        let prepared = prepare_forwarded_window(
            Launch {
                cwd: Some(dir.path().as_os_str().to_owned()),
                command: Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf started > started".into(),
                ]),
                environment: Vec::new(),
            },
            WindowEventSender::Headless(send),
        )
        .unwrap();
        let reply = prepared_window_reply(Ok(prepared), |_prepared| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while std::fs::read(&marker).ok().as_deref() != Some(b"started") {
                assert!(
                    Instant::now() < deadline,
                    "command did not write its marker"
                );
                thread::sleep(Duration::from_millis(1));
            }
            Err(io::Error::other("injected native window failure").into())
        });
        assert!(
            matches!(reply, LaunchReply::PossiblyStarted(error) if error.contains("native window failure"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepared_sessions_apply_current_permissions_before_processing_output() {
        let (send, _received) = mpsc::channel();
        let mut prepared = prepare_window(
            None,
            WindowStart::Session(Some(vec!["/bin/cat".into()])),
            None,
            WindowEventSender::Headless(send),
        )
        .unwrap();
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
        let terminal = prepared.session.as_ref().unwrap().tab.terminal.clone();
        assert!(terminal.lock().macro_feature_enabled());

        prepared.reconcile_config(config41::Config::default());
        assert!(!terminal.lock().macro_feature_enabled());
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

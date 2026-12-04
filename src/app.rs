use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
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
use std::time::Instant;

use font41::FontSystem;
use history41::HistoryStore;
use parking_lot::Mutex;
use terminal41::pane::ChildEnvironment;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::ControlFlow;
use winit::event_loop::EventLoop;
use winit::event_loop::EventLoopProxy;
use winit::window::WindowId;

use crate::INITIAL_COLS;
use crate::INITIAL_ROWS;
use crate::command_catalog::CommandCatalog;
use crate::history_runtime;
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
use crate::window_host::WindowHost;
use crate::window_host::WindowMessage;
use crate::window_host::WindowMetrics;
use crate::window_host::create_window;

const EVENT_QUEUE_SIZE: usize = 4096;

pub(crate) enum AppEvent {
    Launch(LaunchId, Launch),
    Window(WindowAddress, WindowMessage),
    ConfigChanged,
    LogToast(String),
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
    proxy: EventLoopProxy<AppEvent>,
}

impl WindowProxy {
    pub(crate) fn send_event(
        &self,
        message: WindowMessage,
    ) {
        let _ = self
            .proxy
            .send_event(AppEvent::Window(self.address, message));
    }
}

struct AppHost {
    server: Server,
    proxy: EventLoopProxy<AppEvent>,
    windows: HashMap<WindowId, WindowHost>,
    running_renderers: HashSet<WindowAddress>,
    next_window_generation: u64,
    last_focused: Option<WindowId>,
    initial_command: Option<Option<Vec<String>>>,
    start_time: Instant,
    history_store: Option<HistoryStore>,
    history_writer: Rc<RefCell<Option<HistoryWriter>>>,
    exit_status: ExitCode,
}

pub(crate) fn run(
    command: Option<Vec<String>>,
    start_time: Instant,
    master: &Master,
) -> io::Result<ExitCode> {
    let event_loop = tracing::debug_span!("create_event_loop").in_scope(|| {
        EventLoop::with_user_event()
            .build()
            .expect("create event loop")
    });
    let proxy = event_loop.create_proxy();
    let launch_proxy = proxy.clone();
    let server = master.listen(move |id, launch| {
        launch_proxy
            .send_event(AppEvent::Launch(id, launch))
            .is_ok()
    })?;
    crate::install_log_toast_forwarder(proxy.clone());
    let config_proxy = proxy.clone();
    config41::init_config(move || {
        let _ = config_proxy.send_event(AppEvent::ConfigChanged);
    });

    let history_store =
        history_runtime::history_db_path().and_then(|path| match history41::open(&path) {
            Ok(store) => Some(store),
            Err(error) => {
                warn!(
                    "persistent command history: failed to open {}: {error}",
                    path.display()
                );
                None
            }
        });
    let history_writer = history_store
        .clone()
        .and_then(history_runtime::spawn_history_writer);
    let mut host = AppHost {
        server,
        proxy,
        windows: HashMap::new(),
        running_renderers: HashSet::new(),
        next_window_generation: 0,
        last_focused: None,
        initial_command: Some(command),
        start_time,
        history_store,
        history_writer: Rc::new(RefCell::new(history_writer)),
        exit_status: ExitCode::SUCCESS,
    };
    event_loop.run_app(&mut host).expect("run event loop");
    Ok(host.exit_status)
}

impl AppHost {
    fn open_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        cwd: Option<PathBuf>,
        command: Option<Vec<String>>,
        environment: Option<LaunchEnvironment>,
        start_time: Instant,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let config = config41::config();
        let font_system = tracing::debug_span!("init_font_system").in_scope(|| {
            FontSystem::new(
                config.fonts.clone(),
                config.font_size,
                config.font_supersampling,
            )
        });
        let cell_width = font_system.cell_width;
        let cell_height = font_system.cell_height;
        let window = create_window(event_loop, cell_width, cell_height, config.opacity)?;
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

        let (event_tx, event_rx) = cueue::cueue::<RenderEvent>(EVENT_QUEUE_SIZE)?;
        let (startup_release_tx, startup_release_rx) = mpsc::sync_channel(1);
        let (child_exit_tx, child_exit_rx) = mpsc::channel();
        let config_reload = Arc::new(AtomicBool::new(false));
        let render_thread_handle = Arc::new(OnceLock::new());

        // Start the shell while the startup presenter and renderer are being
        // built.
        let tab_id = session::next_tab_id();
        let redraw_proxy = proxy.clone();
        let initial_session = session::spawn_session(
            session::SessionRequest {
                id: tab_id,
                pane: terminal41::pane::PaneRequest {
                    cols: INITIAL_COLS,
                    rows: INITIAL_ROWS,
                    cwd: cwd.clone(),
                    command,
                    environment: environment.as_deref().cloned(),
                },
                window_sync_epoch: 0,
                startup_redraw: Some(Box::new(move || {
                    redraw_proxy.send_event(WindowMessage::RequestStartupRedraw);
                })),
            },
            &config,
            &font_system,
            render_thread_handle.clone(),
            proxy.clone(),
            child_exit_tx.clone(),
        )?;

        let input_state = Arc::new(Mutex::new(InputState {
            keybindings: config.keybindings.clone(),
            command_editor_config: config.command_editor.clone(),
            tab_count: 1,
            tab_order: vec![tab_id],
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
                tabs: vec![initial_session.tab],
                next_redraw: None,
                release_tx: Some(startup_release_tx),
                script_output: None,
                start_time,
            },
            input: InputRuntime {
                endpoints: HashMap::from([(tab_id, initial_session.endpoint)]),
                active_tab: Some(tab_id),
                window_hidden: false,
                launch_directory: cwd.clone(),
                launch_environment: environment.clone(),
            },
            command: CommandRuntime {
                catalog: CommandCatalog::from_config(&config.command_editor),
                history_store: self.history_store.clone(),
                history_writer: self.history_writer.clone(),
                shell_history_entries: Vec::new(),
                shell_history_loaded: false,
                shell_history_enabled: config.command_editor.deep_history_integration,
            },
            render: RenderRuntime {
                input_state: input_state.clone(),
                event_tx,
                thread_handle: render_thread_handle.clone(),
                event_proxy: proxy.clone(),
                config_reload: config_reload.clone(),
            },
            keyboard: KeyboardRuntime::default(),
            mouse: MouseRuntime::default(),
            metrics: WindowMetrics {
                window_size: window.inner_size().into(),
                new_tab_text: config.new_tab_text.clone(),
            },
            modals: ModalRuntime {
                recording_popup: None,
                permission_modal: None,
                history_confirmation: None,
                queued_permission_requests: VecDeque::new(),
                next_recording_popup_token: 1,
                next_toast_token: 1,
            },
        };
        (initial_session.start_terminal)();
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
                    let mut renderer = RenderHost::new(
                        event_rx,
                        child_exit_rx,
                        child_exit_tx,
                        config_reload,
                        proxy.clone(),
                        font_system,
                        config,
                        input_state,
                        render_thread_handle,
                        tab_id,
                        cwd,
                        environment,
                    );
                    renderer.run(window, display, startup_release_rx, start_time)
                }))
                .unwrap_or(Err("render thread panicked"));
                proxy.send_event(WindowMessage::RenderStopped(result));
            })?;
        self.running_renderers.insert(address);
        self.windows.insert(id, host);
        Ok(())
    }

    fn close_window(
        &mut self,
        id: WindowId,
        result: Result<(), &'static str>,
    ) {
        if let Some(host) = self.windows.remove(&id) {
            let thread_handle = host.render.thread_handle.clone();
            drop(host);
            unpark_thread_if_started(&thread_handle);
        }
        if self.last_focused == Some(id) {
            self.last_focused = None;
        }
        if let Err(error) = result {
            warn!("window closed: {error}");
            self.exit_status = ExitCode::FAILURE;
        }
    }
}

impl ApplicationHandler<AppEvent> for AppHost {
    fn resumed(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        if let Some(command) = self.initial_command.take()
            && let Err(error) = self.open_window(event_loop, None, command, None, self.start_time)
        {
            error!("failed to open initial window: {error}");
            self.exit_status = ExitCode::FAILURE;
        }
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        id: WindowId,
        event: WindowEvent,
    ) {
        let Some(host) = self.windows.get_mut(&id) else {
            return;
        };
        match event {
            WindowEvent::Focused(true) => self.last_focused = Some(id),
            WindowEvent::Destroyed => {
                self.close_window(id, Ok(()));
                return;
            }
            _ => {}
        }
        host.handle_window_event(event);
    }

    fn user_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: AppEvent,
    ) {
        match event {
            AppEvent::Launch(id, launch) => {
                let cwd = launch.cwd.map(PathBuf::from).filter(|dir| dir.is_dir());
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
                let opened = ChildEnvironment::new(launch.environment)
                    .map_err(Box::<dyn std::error::Error>::from)
                    .and_then(|environment| {
                        self.open_window(
                            event_loop,
                            cwd,
                            launch.command,
                            Some(Arc::new(environment)),
                            Instant::now(),
                        )
                    });
                let reply = match opened {
                    Ok(()) => LaunchReply::Opened,
                    Err(error) => LaunchReply::Failed(error.to_string()),
                };
                self.server.complete(id, reply);
            }
            AppEvent::Window(address, WindowMessage::RenderStopped(result)) => {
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
                }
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
                    WindowMessage::OpenWindow(cwd) => {
                        if let Some(dir) = cwd.as_ref()
                            && !dir.is_dir()
                        {
                            warn!(
                                "failed to open new window: no such directory: {}",
                                dir.display()
                            );
                            return;
                        }
                        let environment = host.input.launch_environment.clone();
                        if let Err(error) =
                            self.open_window(event_loop, cwd, None, environment, Instant::now())
                        {
                            warn!("failed to open new window: {error}");
                        }
                    }
                    message => {
                        if let Err(error) = host.handle_message(message) {
                            self.close_window(id, Err(error));
                        }
                    }
                }
            }
            AppEvent::ConfigChanged => {
                for host in self.windows.values() {
                    host.render.config_reload.store(true, Ordering::Release);
                    unpark_thread_if_started(&host.render.thread_handle);
                }
            }
            AppEvent::LogToast(message) => {
                let id = self.last_focused.or_else(|| {
                    self.windows
                        .values()
                        .map(|host| host.render.event_proxy.address)
                        .max_by_key(|address| address.generation)
                        .map(|address| address.id)
                });
                if let Some(host) = id.and_then(|id| self.windows.get_mut(&id)) {
                    let _ = host.handle_message(WindowMessage::ShowToast(message));
                }
            }
        }
    }

    fn about_to_wait(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        if self.initial_command.is_none()
            && self.running_renderers.is_empty()
            && self.server.close_if_idle()
        {
            event_loop.exit();
            return;
        }
        let deadline = self.windows.values_mut().filter_map(WindowHost::tick).min();
        event_loop.set_control_flow(deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

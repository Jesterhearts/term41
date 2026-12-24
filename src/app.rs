use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU8;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use font41::FontSystem;
use pty_pipe41::LaunchCommand;
use runtime41::BoundedSlots;
use terminal41::KittyKeys;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::ControlFlow;
use winit::event_loop::EventLoop;
use winit::event_loop::EventLoopProxy;
use winit::window::WindowId;

use crate::history_runtime;
use crate::history_runtime::HistoryWriter;
use crate::instance::LaunchId;
use crate::instance::Master;
use crate::instance::Server;
use crate::instance::ShellLaunch;
use crate::instance::ShellLaunchRef;
use crate::renderer::RenderEvent;
use crate::session;
use crate::window_host::DetachedTab;
use crate::window_host::TabDestination;
use crate::window_host::TabId;
use crate::window_host::TabMessage;
use crate::window_host::WindowHost;
use crate::window_host::WindowMessage;

mod launch;
#[cfg(target_os = "linux")]
mod linux_window;
mod lock_keys;
#[cfg(target_os = "macos")]
mod macos_quit;
mod quit;
mod tab_drop;
mod tab_move;
mod tab_preview;
#[cfg(target_os = "linux")]
mod wayland_registry;
#[cfg(target_os = "linux")]
mod wayland_tab_drag;

use launch::LocalWindowPreparation;
use launch::PendingPresentation;
use launch::PendingWindow;
use launch::PreparationDeadline;
use launch::PreparedWindow;
use launch::SpawnedSession;
use launch::WindowPreparation;
use tab_move::PendingMove;

use crate::session::LaunchFailure;

struct CapturedWindowEvent {
    event: WindowEvent,
    lock_keys: Option<KittyKeys>,
}

impl CapturedWindowEvent {
    fn capture(
        event: WindowEvent,
        read_lock_keys: impl FnOnce(&WindowEvent) -> Option<KittyKeys>,
    ) -> Self {
        // A pending window can replay these events after the native locks have
        // changed.
        let lock_keys = match &event {
            WindowEvent::Focused(_) | WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_) => {
                read_lock_keys(&event)
            }
            _ => None,
        };
        Self { event, lock_keys }
    }

    fn deliver(
        self,
        host: &mut WindowHost,
        overlapping_bar: bool,
    ) {
        if let Some(keys) = self.lock_keys {
            host.keyboard.lock_keys = keys;
        }
        host.handle_window_event(self.event, overlapping_bar);
    }
}

pub(crate) enum AppEvent {
    #[cfg(target_os = "macos")]
    QuitRequested,
    Launch(LaunchId, ShellLaunch),
    LaunchPrepared(
        WindowPreparation,
        Instant,
        Result<Box<PreparedWindow>, LaunchFailure>,
    ),
    SessionPrepared(WindowAddress, Result<Box<SpawnedSession>, LaunchFailure>),
    Window(WindowAddress, WindowMessage),
    WindowLifecycle(WindowAddress, WindowLifecycleEvent),
    Tab(TabId, TabMessage),
    ConfigChanged(config41::ConfigChange),
    StartupWallpaperReady,
    HistoryChanged,
    #[cfg(target_os = "linux")]
    X11OutputStarted,
    PastedBackgroundCleared(u64),
    LogToast,
}

/// Events addressed to the application that affect a window's lifecycle or tab
/// ownership.
pub(crate) enum WindowLifecycleEvent {
    QuitApplication,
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
    TabReturned(TabId),
    RenderStopped(Result<(), &'static str>),
    QuitWindowCanceled,
    QuitWindowApproved,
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
    Native {
        proxy: EventLoopProxy<AppEvent>,
        #[cfg(target_os = "linux")]
        output: Option<Arc<X11Output>>,
    },
    #[cfg(test)]
    Headless(mpsc::Sender<AppEvent>),
}

// Under sustained drawing, X11 key events can sit in the client queue
// until winit runs again. Bound that wait only during output bursts.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct X11Output(AtomicU8);

#[cfg(target_os = "linux")]
impl X11Output {
    const ARMED: u8 = 1;
    const DIRTY: u8 = 2;
    const IDLE: u8 = 0;

    fn note_output(&self) -> bool {
        let mut state = self.0.load(Ordering::Relaxed);
        while state != Self::DIRTY {
            match self
                .0
                .compare_exchange(state, Self::DIRTY, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return state == Self::IDLE,
                Err(current) => state = current,
            }
        }
        false
    }

    fn next_check(
        &self,
        deadline: &mut Option<Instant>,
        now: Instant,
    ) -> Option<Instant> {
        loop {
            match self.0.load(Ordering::Relaxed) {
                Self::IDLE => return None,
                Self::DIRTY => {
                    self.0.store(Self::ARMED, Ordering::Relaxed);
                    *deadline = Some(now + Duration::from_millis(16));
                }
                _ => {}
            }
            if let Some(end) = *deadline
                && now < end
            {
                return Some(end.min(now + Duration::from_millis(3)));
            }
            // A chunk can arrive just as the deadline expires. Check again
            // if the reader marked it dirty while we tried to go idle.
            if self
                .0
                .compare_exchange(
                    Self::ARMED,
                    Self::IDLE,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                *deadline = None;
                return None;
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn x11_output_wakes_once_per_burst_and_stops_when_idle() {
    let output = X11Output::default();
    let mut deadline = None;
    let now = Instant::now();
    let at = |ms| now + Duration::from_millis(ms);
    assert_eq!(output.next_check(&mut deadline, now), None);
    assert!(output.note_output());
    assert!(!output.note_output());
    assert_eq!(output.next_check(&mut deadline, now), Some(at(3)));
    assert!(!output.note_output());
    assert_eq!(output.next_check(&mut deadline, at(17)), Some(at(20)));
    assert_eq!(output.next_check(&mut deadline, at(33)), None);
    assert!(output.note_output());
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

    pub(crate) fn pasted_background_cleared(
        &self,
        generation: u64,
    ) {
        self.proxy
            .send(AppEvent::PastedBackgroundCleared(generation));
    }

    pub(crate) fn history_changed(&self) {
        self.proxy.send(AppEvent::HistoryChanged);
    }

    pub(crate) fn config_changed(
        &self,
        change: config41::ConfigChange,
    ) {
        self.proxy.send(AppEvent::ConfigChanged(change));
    }
}

impl WindowEventSender {
    #[cfg(test)]
    pub(crate) fn discarded_for_test() -> Self {
        Self::Headless(mpsc::channel().0)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn note_output(&self) {
        if let Self::Native {
            output: Some(output),
            ..
        } = self
            && output.note_output()
        {
            self.send(AppEvent::X11OutputStarted);
        }
    }

    pub(crate) fn send(
        &self,
        event: AppEvent,
    ) {
        match self {
            Self::Native { proxy, .. } => {
                let _ = proxy.send_event(event);
            }
            #[cfg(test)]
            Self::Headless(sender) => {
                let _ = sender.send(event);
            }
        }
    }
}

pub(crate) struct InitialLaunch {
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) command: Option<LaunchCommand>,
    pub(crate) environment: Vec<(OsString, OsString)>,
    pub(crate) umask: Option<u16>,
}

impl InitialLaunch {
    pub(crate) fn broker_request(&self) -> Option<ShellLaunchRef<'_>> {
        // Supervisors expect an explicit command to run in the process they
        // started. That process must also avoid hosting unrelated launches.
        if self.command.is_some() {
            return None;
        }
        Some(ShellLaunchRef {
            cwd: self.cwd.as_deref().map(std::path::Path::as_os_str),
            environment: &self.environment,
            umask: self.umask,
        })
    }
}

#[derive(Default)]
struct WindowTable {
    windows: HashMap<WindowId, WindowHost>,
    running_renderers: HashSet<WindowAddress>,
    next_window_generation: u64,
    last_focused: Option<WindowId>,
    focus_serial: u64,
}

impl WindowTable {
    fn get(
        &self,
        address: WindowAddress,
    ) -> Option<&WindowHost> {
        self.by_id(address.id)
            .filter(|host| host.render.event_proxy.address == address)
    }

    fn get_mut(
        &mut self,
        address: WindowAddress,
    ) -> Option<&mut WindowHost> {
        self.by_id_mut(address.id)
            .filter(|host| host.render.event_proxy.address == address)
    }

    fn by_id(
        &self,
        id: WindowId,
    ) -> Option<&WindowHost> {
        self.windows.get(&id)
    }

    fn by_id_mut(
        &mut self,
        id: WindowId,
    ) -> Option<&mut WindowHost> {
        self.windows.get_mut(&id)
    }

    fn allocate_address(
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
}

struct LaunchState {
    next_window_preparation: u64,
    preparing_local_windows: HashMap<u64, LocalWindowPreparation>,
    local_preparation_workers: Arc<BoundedSlots>,
    preparing_launches: HashMap<LaunchId, PreparationDeadline>,
    broker_preparation_workers: Arc<BoundedSlots>,
    pending_windows: HashMap<WindowId, PendingWindow>,
    pending_presentations: HashMap<WindowAddress, PendingPresentation>,
    local_session_workers: Arc<BoundedSlots>,
    forwarded_session_workers: Arc<BoundedSlots>,
    initial_launch: Option<InitialLaunch>,
    initial_command_requested: bool,
}

#[derive(Default)]
struct TabMoveState {
    pending_moves: HashMap<TabId, PendingMove>,
    #[cfg(target_os = "linux")]
    move_focus_checks: HashMap<WindowAddress, (WindowAddress, Instant)>,
}

#[derive(Default)]
struct TabDragState {
    drag_preview_fonts: Option<FontSystem>,
    desktop_tab_drag: Option<tab_preview::DesktopTabDrag>,
    drop_slot_window: Option<WindowAddress>,
    #[cfg(target_os = "linux")]
    x11_tab_motion: tab_preview::X11TabMotion,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct WaylandState {
    tab_drag: Option<wayland_tab_drag::WaylandTabDrag>,
    lock_keys: Option<lock_keys::WaylandLockKeys>,
    // The registry owns the display handle, so it must drop after both queues.
    registry: Option<wayland_registry::WaylandRegistry>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct X11State {
    output_deadline: Option<Instant>,
    lock_keys: lock_keys::X11LockKeys,
    drop_connection: Option<tab_drop::X11DropConnection>,
    drop_retry_at: Option<Instant>,
}

struct AppHost {
    launch: LaunchState,
    window_table: WindowTable,
    moves: TabMoveState,
    drag: TabDragState,
    #[cfg(target_os = "linux")]
    wayland: WaylandState,
    #[cfg(target_os = "linux")]
    x11: X11State,
    server: Option<Server>,
    proxy: WindowEventSender,
    quit: quit::Quit,
    recording_warnings: VecDeque<String>,
    shutdown_cleanup: quit::ShutdownCleanup,
    start_time: Instant,
    history_writer: Rc<RefCell<Option<HistoryWriter>>>,
    exit_status: ExitCode,
    window_failure_diagnostic: Option<&'static str>,
}

pub(crate) fn run(
    launch: InitialLaunch,
    start_time: Instant,
    master: Option<Master>,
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
    crate::logging::install_log_toast_forwarder(proxy.clone());
    let config_proxy = proxy.clone();
    let (config, startup_change) = config41::init_config(move |change| {
        let _ = config_proxy.send_event(AppEvent::ConfigChanged(change));
    });
    crate::logging::apply_config(config.log_level);

    let mut host = AppHost::new(
        WindowEventSender::Native {
            proxy,
            #[cfg(target_os = "linux")]
            output: {
                use winit::platform::x11::EventLoopExtX11;
                event_loop.is_x11().then(Arc::default)
            },
        },
        server,
        Some(launch),
        start_time,
    );
    host.apply_history_config(startup_change);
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
        initial_launch: Option<InitialLaunch>,
        start_time: Instant,
    ) -> Self {
        Self {
            launch: LaunchState::new(initial_launch),
            window_table: WindowTable::default(),
            moves: TabMoveState::default(),
            drag: TabDragState::default(),
            #[cfg(target_os = "linux")]
            wayland: WaylandState::default(),
            #[cfg(target_os = "linux")]
            x11: X11State::default(),
            server,
            proxy,
            quit: quit::Quit::default(),
            recording_warnings: VecDeque::new(),
            shutdown_cleanup: quit::ShutdownCleanup::default(),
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
            history_runtime::schedule_retention_trim(
                &mut self.history_writer.borrow_mut(),
                path,
                limit,
                self.proxy.clone(),
            );
        }
    }

    fn advance_quit(&mut self) {
        use quit::QuitStep;

        if matches!(self.quit, quit::Quit::Reviewing { .. }) {
            self.return_unpresented_moves_for_quit();
        }
        loop {
            let step = self.quit.next_step(
                self.window_table
                    .windows
                    .values()
                    .map(|host| host.render.event_proxy.address),
                |address| self.window_table.get(address).is_some(),
                self.window_table.last_focused,
                !self.moves.pending_moves.is_empty(),
            );
            match step {
                Some(QuitStep::Review(address)) => {
                    self.send_quit_step(address, RenderEvent::ReviewQuitWindow);
                    return;
                }
                Some(QuitStep::BeginClosing) => self.cancel_pending_windows_for_quit(),
                Some(QuitStep::Commit(address)) => {
                    self.send_quit_step(address, RenderEvent::CommitQuitWindow);
                    return;
                }
                None => return,
            }
        }
    }

    fn send_quit_step(
        &mut self,
        address: WindowAddress,
        event: RenderEvent,
    ) {
        let host = self.window_table.get_mut(address).unwrap();
        if let Some(window) = &host.window {
            if window.is_minimized() == Some(true) {
                window.set_minimized(false);
            }
            window.focus_window();
        }
        crate::window_host::send(&host.render, event);
    }

    fn cancel_quit(
        &mut self,
        address: WindowAddress,
    ) -> bool {
        let Some(canceled) = self.quit.cancel(address) else {
            return false;
        };
        for address in canceled {
            if let Some(host) = self.window_table.get_mut(address) {
                crate::window_host::reset_quit_recording_review(host);
                crate::window_host::send(&host.render, RenderEvent::CancelQuitWindow);
            }
        }
        true
    }

    fn show_pending_toast(&mut self) -> Option<Instant> {
        if self.recording_warnings.is_empty() && !crate::logging::has_pending_log_toast() {
            return None;
        }
        show_pending_toast(
            self.window_table
                .windows
                .values_mut()
                .filter(|host| host.window.is_some()),
            self.window_table.last_focused,
            &mut self.recording_warnings,
        )
    }

    fn windows_finished(&self) -> bool {
        self.launch.initial_launch.is_none()
            && self.window_table.running_renderers.is_empty()
            && self.launch.pending_windows.is_empty()
            && self.launch.preparing_local_windows.is_empty()
    }

    fn close_window(
        &mut self,
        id: WindowId,
        result: Result<(), &'static str>,
    ) {
        let mut handled_by_launch = false;
        if let Some(mut host) = self.window_table.windows.remove(&id) {
            let address = host.render.event_proxy.address;
            handled_by_launch = self.finish_closed_presentation(address, result);
            #[cfg(target_os = "linux")]
            if let Some(dnd) = &mut self.wayland.tab_drag {
                dnd.cancel_from(address);
            }
            self.clear_desktop_tab_drag(id);
            if self.drag.drop_slot_window == Some(address) {
                self.drag.drop_slot_window = None;
            }
            let thread_handle = host.render.thread_handle.clone();
            self.recover_transfer_endpoints(address, &mut host);
            drop(host);
            thread_handle.notify();
            self.recover_transfers_to(address);
            self.cancel_moves_from(address);
        }
        if self.window_table.last_focused == Some(id) {
            self.window_table.last_focused = None;
        }
        if let Err(error) = result {
            warn!("window closed: {error}");
            self.exit_status = ExitCode::FAILURE;
            if !handled_by_launch {
                self.window_failure_diagnostic.get_or_insert(error);
            }
        }
    }

    fn handle_window_lifecycle(
        &mut self,
        address: WindowAddress,
        event: WindowLifecycleEvent,
    ) {
        use WindowLifecycleEvent::*;

        match (event, self.window_table.get_mut(address)) {
            (QuitApplication, Some(_)) => self.quit.request(),
            (QuitWindowApproved, _) => self.quit.approve(address),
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
                self.prepare_local_window_launch(proxy, launch);
            }
            (MoveTab(tab, destination), Some(_)) => {
                self.begin_tab_move(address, tab, destination.into());
            }
            (DropTab(tab, position), Some(_)) => self.drop_tab(address, tab, position),
            (TabDetached(id, tab), Some(_)) => self.finish_tab_detach(address, id, tab),
            (TabAttached { id, activated_at }, Some(_)) => {
                self.finish_tab_attach(address, id, activated_at);
            }
            (TabReturned(id), Some(_)) => self.finish_tab_return(address, id),
            (PickTabDestination(tab), Some(_)) => self.pick_tab_destination(address, tab),
            (_, None) => {}
        }
    }

    fn renderer_stopped(
        &mut self,
        address: WindowAddress,
        result: Result<(), &'static str>,
    ) {
        if !self.window_table.running_renderers.remove(&address) {
            return;
        }
        // A native ID can be reused while a destroyed window's renderer
        // is still finishing. Only close the host for this address.
        if self.window_table.get(address).is_some() {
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

    fn capture_window_event(
        &mut self,
        id: WindowId,
        event: WindowEvent,
    ) -> CapturedWindowEvent {
        CapturedWindowEvent::capture(event, |event| {
            #[cfg(target_os = "linux")]
            if self.wayland.lock_keys.is_none()
                && let Some(pending) = self.launch.pending_windows.get_mut(&id)
            {
                pending.watch_x11_lock_keys(&mut self.x11.lock_keys);
            }
            let window = self
                .launch
                .pending_windows
                .get(&id)
                .map(PendingWindow::window)
                .or_else(|| self.window_table.by_id(id)?.window.as_deref())?;
            if matches!(event, WindowEvent::Focused(false)) {
                #[cfg(target_os = "linux")]
                if self.wayland.lock_keys.is_none() {
                    self.x11.lock_keys.read(window, event);
                }
                return None;
            }
            #[cfg(target_os = "linux")]
            let keys = self.wayland.lock_keys.as_mut().map_or_else(
                || self.x11.lock_keys.read(window, event),
                |keyboard| keyboard.read(window, event),
            );
            #[cfg(not(target_os = "linux"))]
            let keys = {
                let _ = event;
                lock_keys::native(window)
            };
            Some(keys)
        })
    }

    fn dispatch_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: CapturedWindowEvent,
    ) {
        #[cfg(target_os = "linux")]
        if !matches!(
            event.event,
            WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_) | WindowEvent::RedrawRequested
        ) || self
            .wayland
            .tab_drag
            .as_ref()
            .is_some_and(wayland_tab_drag::WaylandTabDrag::is_active)
        {
            self.dispatch_wayland_tab_drag();
        }
        #[cfg(target_os = "linux")]
        if self.handle_wayland_drag_input(id, &event.event) {
            return;
        }
        let Some(host) = self.window_table.by_id(id) else {
            return;
        };
        let overlapping_bar = match &event.event {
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
        if matches!(event.event, WindowEvent::Destroyed) {
            self.close_window(id, Ok(()));
            return;
        }
        let moved = matches!(event.event, WindowEvent::CursorMoved { .. });
        let host = self.window_table.by_id_mut(id).unwrap();
        event.deliver(host, overlapping_bar.is_some());
        #[cfg(target_os = "linux")]
        if moved {
            self.maybe_start_wayland_tab_drag(id);
        }
        if moved {
            self.update_desktop_tab_drag(event_loop, id, overlapping_bar);
        } else if self
            .drag
            .desktop_tab_drag
            .as_ref()
            .is_some_and(|drag| drag.source.id == id)
            && self.window_table.windows[&id]
                .render
                .input_state
                .lock()
                .tab_drag
                .is_none()
        {
            self.clear_desktop_tab_drag(id);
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
        .or_else(crate::logging::take_log_toast)?;
    let _ = host.handle_message(WindowMessage::ShowToast(message));
    host.modals.toast_deadline
}

impl ApplicationHandler<AppEvent> for AppHost {
    fn resumed(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        #[cfg(target_os = "linux")]
        let starting = self.launch.initial_launch.is_some();
        self.start_initial_window(event_loop);
        #[cfg(target_os = "linux")]
        if starting {
            self.connect_wayland_features(event_loop);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: WindowEvent,
    ) {
        let event = self.capture_window_event(id, event);
        if self.launch.pending_windows.contains_key(&id) {
            self.handle_pending_window_event(id, event);
            return;
        }
        #[cfg(target_os = "linux")]
        let Some(event) = self.coalesce_x11_tab_motion(event_loop, id, event) else {
            return;
        };
        if matches!(event.event, WindowEvent::Focused(true))
            && self.window_table.windows.contains_key(&id)
        {
            self.window_table.focus_serial += 1;
            self.window_table.last_focused = Some(id);
        }
        self.dispatch_window_event(event_loop, id, event);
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
                self.quit.request();
            }
            AppEvent::Launch(id, launch) => self.prepare_broker_window_async(id, launch),
            AppEvent::LaunchPrepared(preparation, start_time, prepared) => {
                self.handle_launch_prepared(event_loop, preparation, start_time, prepared);
            }
            AppEvent::SessionPrepared(address, spawned) => {
                self.handle_session_prepared(event_loop, address, spawned);
            }
            AppEvent::WindowLifecycle(address, event) => {
                self.handle_window_lifecycle(address, event);
            }
            AppEvent::Window(address, message) => {
                if let Some(host) = self.window_table.get_mut(address)
                    && let Err(error) = host.handle_message(message)
                {
                    self.close_window(address.id, Err(error));
                }
            }
            AppEvent::Tab(id, message) => {
                if let TabMessage::RecordingFinished(result) = &message {
                    for host in self.window_table.windows.values_mut() {
                        crate::window_host::settle_close_recording(host, result);
                    }
                    if !result.end.is_complete() {
                        warn!("{}", crate::window_host::recording_result_message(result));
                    }
                }
                if let Some(host) = self
                    .window_table
                    .windows
                    .values_mut()
                    .find(|host| host.input.endpoints.contains_key(&id))
                {
                    host.handle_tab_message(id, message);
                } else if let TabMessage::RecordingFinished(result) = message {
                    let message = crate::window_host::recording_result_message(&result);
                    if result.end.is_complete() {
                        info!("{message}");
                    } else {
                        self.recording_warnings.push_back(message);
                    }
                }
            }
            AppEvent::ConfigChanged(change) => {
                if change.settings_changed {
                    if let Some(level) = change.log_level {
                        crate::logging::apply_config(level);
                    }
                    self.apply_history_config(change);
                    self.refresh_pending_wallpapers();
                }
                for host in self.window_table.windows.values() {
                    if host.render.config_reload.queue(change) {
                        host.render.thread_handle.notify();
                    }
                }
            }
            AppEvent::StartupWallpaperReady => self.refresh_pending_wallpapers(),
            #[cfg(target_os = "linux")]
            AppEvent::X11OutputStarted => {}
            AppEvent::HistoryChanged => {
                for host in self.window_table.windows.values_mut() {
                    host.invalidate_persistent_history();
                }
            }
            AppEvent::PastedBackgroundCleared(generation) => {
                for host in self.window_table.windows.values_mut() {
                    crate::window_host::send(
                        &host.render,
                        RenderEvent::RestoreConfiguredBackground(generation),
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
        if let Some(keyboard) = &mut self.wayland.lock_keys {
            keyboard.finish_batch();
        }
        #[cfg(target_os = "linux")]
        self.dispatch_wayland_registry();
        self.advance_quit();
        let now = Instant::now();
        #[cfg(target_os = "linux")]
        self.flush_due_x11_tab_motion(event_loop, now);
        #[cfg(target_os = "linux")]
        self.watch_painted_x11_windows();
        self.advance_pending_window_launches(now);
        self.expire_move_preparations(now);
        self.recover_unpresented_moves();
        let finishing_windows = self.windows_finished();
        let clipboard_pending = clip41::pending_write_deadline().is_some_and(|at| now < at);
        let work = if finishing_windows {
            quit::ShutdownWork {
                recordings: crate::output_recording::recordings_in_progress(),
                downloads: crate::window_host::downloads_in_progress(),
                children: self.launch.local_session_workers.has_active()
                    || self.launch.forwarded_session_workers.has_active()
                    || crate::renderer::tab_launch::tab_launch_cleanup_pending()
                    || pty_pipe41::child_cleanup_pending()
                    || crate::scripting::script_cleanup_pending(),
            }
        } else {
            quit::ShutdownWork::default()
        };
        let cleanup_pending =
            self.shutdown_cleanup.pending(finishing_windows, work, now) || clipboard_pending;
        if finishing_windows
            && !cleanup_pending
            && self.server.as_ref().is_none_or(Server::close_if_idle)
        {
            self.shutdown_cleanup.warn_if_unfinished();
            crate::window_host::shutdown_notifications();
            clip41::shutdown_platform_workers();
            #[cfg(target_os = "macos")]
            if matches!(self.quit, quit::Quit::Finishing) {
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
        let focus_deadline = self.check_move_focus(now);
        let deadline = self
            .window_table
            .windows
            .values_mut()
            .filter_map(WindowHost::tick)
            .min();
        #[cfg(target_os = "linux")]
        let deadline = deadline.into_iter().chain(focus_deadline).min();
        let deadline = deadline
            .into_iter()
            .chain(self.show_pending_toast())
            .chain(self.next_window_launch_deadline())
            .chain(self.next_move_preparation_deadline())
            .min();
        let deadline = deadline
            .into_iter()
            .chain(
                (finishing_windows && cleanup_pending).then_some(now + Duration::from_millis(20)),
            )
            .min();
        #[cfg(target_os = "linux")]
        let deadline = deadline
            .into_iter()
            .chain(self.drag.x11_tab_motion.deadline())
            .chain(
                self.wayland
                    .tab_drag
                    .as_ref()
                    .and_then(|drag| drag.dispatch_deadline(now)),
            )
            .min();
        #[cfg(target_os = "linux")]
        let deadline = match &self.proxy {
            WindowEventSender::Native {
                output: Some(output),
                ..
            } => deadline
                .into_iter()
                .chain(output.next_check(&mut self.x11.output_deadline, now))
                .min(),
            _ => deadline,
        };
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
        app.window_table.last_focused = Some(first.id);

        app.quit.request();
        app.advance_quit();
        assert!(matches!(
            first_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        app.quit.approve(second);
        app.quit.request();
        app.advance_quit();
        assert!(second_events.try_recv().is_err());

        app.quit.approve(first);
        app.advance_quit();
        assert!(matches!(
            second_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        assert!(first_events.try_recv().is_err());
        assert!(!app.cancel_quit(first));
        assert!(app.cancel_quit(second));
        assert_eq!(app.window_table.windows.len(), 2);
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

        app.quit.request();
        app.advance_quit();
        assert!(matches!(
            first_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        app.quit.approve(first);
        app.advance_quit();
        assert!(matches!(
            second_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        let (third, third_events) = add_quit_test_window(&mut app, 3);
        app.quit.approve(second);
        app.advance_quit();
        assert!(matches!(
            third_events.try_recv(),
            Ok(RenderEvent::ReviewQuitWindow)
        ));
        assert!(first_events.try_recv().is_err());
        assert!(second_events.try_recv().is_err());
        app.quit.approve(third);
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
        assert!(matches!(app.quit, quit::Quit::Finishing));
    }

    pub(super) fn add_quit_test_window(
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
        app.window_table.windows.insert(address.id, host);
        (address, receive)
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
        app.window_table.running_renderers.insert(old);
        app.window_table
            .windows
            .insert(id, crate::window_host::headless_host().0);
        app.close_window(id, Ok(()));
        host.render.event_proxy.address = replacement;
        app.window_table.running_renderers.insert(replacement);
        app.window_table.windows.insert(id, host);

        assert!(app.window_table.get(old).is_none());
        assert!(app.window_table.get_mut(old).is_none());
        assert!(app.window_table.get(replacement).is_some());
        app.renderer_stopped(old, Err("renderer failed"));
        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert_eq!(app.window_failure_diagnostic, Some("renderer failed"));
        assert!(app.window_table.windows[&id].render.event_proxy.address == replacement);
        assert!(app.window_table.running_renderers.contains(&replacement));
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

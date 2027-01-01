use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
#[cfg(test)]
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use pty_pipe41::LaunchCommand;
use terminal41::KittyKeys;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::ControlFlow;
use winit::event_loop::EventLoop;
use winit::window::WindowId;

use crate::app_events::AppEvent;
use crate::app_events::WindowAddress;
use crate::app_events::WindowEventSender;
use crate::app_events::WindowLifecycleEvent;
use crate::app_events::WindowPosition;
use crate::app_events::WindowProxy;
use crate::history_runtime::SharedHistoryWriter;
use crate::instance::LaunchId;
use crate::instance::LaunchReply;
use crate::instance::LaunchStage;
use crate::instance::Master;
use crate::instance::Server;
use crate::instance::ShellLaunch;
use crate::instance::ShellLaunchRef;
use crate::session;
use crate::window_host::BackdropHost;
use crate::window_host::TabId;
use crate::window_host::TabMessage;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
#[cfg(any(test, feature = "hardware-accelerated"))]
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
mod wayland_activation;
#[cfg(target_os = "linux")]
mod wayland_registry;
#[cfg(target_os = "linux")]
mod wayland_tab_drag;
mod window_table;
mod workspace;

use launch::LaunchNotice;
use launch::LaunchState;
use launch::PendingSurface;
use launch::PendingWindow;
use launch::PreparationDeadline;
use launch::StartupInput;
use launch::WindowRequester;
#[cfg(target_os = "linux")]
use linux_window::X11State;
use tab_move::TabMoveState;
use tab_preview::TabDragState;
#[cfg(target_os = "linux")]
use wayland_registry::WaylandState;
use window_table::WindowTable;

use crate::app_events::PreparedWindow;
use crate::app_events::SpawnedSession;
use crate::app_events::WindowPreparation;
use crate::session::LaunchFailure;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowEventSource {
    Live,
    StartupReplay,
}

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
            host.set_lock_keys(keys);
        }
        host.handle_window_event(self.event, overlapping_bar);
    }

    fn deliver_startup_state(
        self,
        host: &mut WindowHost,
    ) {
        if let Some(keys) = self.lock_keys {
            host.set_lock_keys(keys);
        }
        host.apply_startup_state_event(self.event);
    }
}

pub(crate) struct InitialLaunch {
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) explicit_directory: bool,
    pub(crate) command: Option<LaunchCommand>,
    pub(crate) environment: Option<Vec<(OsString, OsString)>>,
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
            environment: self.environment.as_deref(),
            umask: self.umask,
        })
    }
}

const ALLOCATOR_RECLAIM_DELAY: Duration = Duration::from_secs(1);

struct AppHost {
    launch: LaunchState,
    workspace_restore: workspace::WorkspaceRestoreState,
    window_table: WindowTable,
    backdrop: BackdropHost,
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
    allocator_reclaim_at: Option<Instant>,
    start_time: Instant,
    history_writer: SharedHistoryWriter,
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
    let proxy = WindowEventSender::Native {
        proxy: event_loop.create_proxy(),
        #[cfg(target_os = "linux")]
        output: {
            use winit::platform::x11::EventLoopExtX11;
            event_loop.is_x11().then(Arc::default)
        },
    };
    #[cfg(target_os = "macos")]
    let _native_quit = {
        let proxy = proxy.clone();
        macos_quit::NativeQuit::install(move || proxy.try_send(AppEvent::QuitRequested))?
    };
    let launch_proxy = proxy.clone();
    let server = master.and_then(|elected| {
        elected.listen_or_release(move |id, launch| {
            launch_proxy.try_send(AppEvent::Launch(id, launch))
        })
    });
    crate::logging::install_log_toast_forwarder(proxy.clone());
    let config_proxy = proxy.clone();
    let (config, startup_change) = config41::init_config(move |change| {
        config_proxy.send(AppEvent::ConfigChanged(change));
    });
    crate::logging::apply_config(config.log_level);

    let mut host = AppHost::new(proxy, server, Some(launch), start_time);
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
            workspace_restore: workspace::WorkspaceRestoreState::default(),
            window_table: WindowTable::default(),
            backdrop: BackdropHost::default(),
            moves: TabMoveState::default(),
            drag: TabDragState::default(),
            #[cfg(target_os = "linux")]
            wayland: WaylandState::default(),
            #[cfg(target_os = "linux")]
            x11: X11State::default(),
            server,
            proxy: proxy.clone(),
            quit: quit::Quit::default(),
            recording_warnings: VecDeque::new(),
            shutdown_cleanup: quit::ShutdownCleanup::default(),
            allocator_reclaim_at: None,
            start_time,
            history_writer: SharedHistoryWriter::new(proxy),
            exit_status: ExitCode::SUCCESS,
            window_failure_diagnostic: None,
        }
    }

    fn apply_history_config(
        &self,
        change: config41::ConfigChange,
    ) {
        if let Some(limit) = change.persistent_history_trim {
            self.history_writer.schedule_retention_trim(limit);
        }
    }

    fn handle_recording_finished(
        &mut self,
        id: ViewId,
        result: crate::output_recording::RecordingResult,
    ) {
        let summary = result.summary_message();
        let complete = result.end.is_complete();
        // Capture the owning window before settle_close_recording synchronously
        // removes a closing tab's endpoint so the saved-file toast still
        // reaches the surviving window.
        let owner = self
            .window_table
            .tab_owner_mut(id)
            .as_deref()
            .map(WindowHost::address);
        for host in self.window_table.windows.values_mut() {
            crate::window_host::settle_close_recording(host, &result, &summary);
        }
        if !complete {
            warn!("{summary}");
        }
        if let Some(host) = owner
            .and_then(|address| self.window_table.get_mut(address))
            .filter(|host| !host.session.should_exit)
        {
            host.show_toast(summary);
        } else if !self
            .moves
            .buffer_tab_message(id, TabMessage::RecordingFinished(result))
        {
            if complete {
                info!("{summary}");
            } else {
                self.recording_warnings.push_back(summary);
            }
        }
    }

    fn advance_quit(&mut self) {
        use quit::QuitStep;

        if matches!(self.quit, quit::Quit::Reviewing { .. }) {
            self.moves
                .return_unpresented_moves_for_quit(&mut self.window_table);
        }
        loop {
            let step = self
                .quit
                .next_step(&self.window_table, !self.moves.pending_moves.is_empty());
            match step {
                Some(QuitStep::Review(address)) => {
                    let needs_focus = self.window_table.get_mut(address).is_some_and(|host| {
                        host.review_quit_window();
                        host.quit_review_needs_focus()
                    });
                    if needs_focus {
                        self.focus_window_for_quit(address);
                    }
                    return;
                }
                Some(QuitStep::BeginClosing) => self.cancel_pending_windows_for_quit(),
                Some(QuitStep::Commit(address)) => {
                    let needs_focus = self.window_table.get_mut(address).is_some_and(|host| {
                        host.commit_quit_window();
                        !host.session.should_exit
                    });
                    if needs_focus {
                        self.focus_window_for_quit(address);
                    }
                    return;
                }
                None => return,
            }
        }
    }

    fn focus_window_for_quit(
        &mut self,
        address: WindowAddress,
    ) {
        #[cfg(target_os = "linux")]
        if self
            .wayland
            .activate_window(address, &self.window_table, Instant::now())
        {
            return;
        }
        if let Some(host) = self.window_table.get_mut(address)
            && let Some(window) = &host.window
        {
            if window.is_minimized() == Some(true) {
                window.set_minimized(false);
            }
            window.focus_window();
        }
    }

    fn cancel_quit(
        &mut self,
        address: WindowAddress,
    ) -> bool {
        let Some(canceled) = self.quit.cancel(address) else {
            return false;
        };
        #[cfg(target_os = "linux")]
        self.wayland.cancel_activation();
        for address in canceled {
            if let Some(host) = self.window_table.get_mut(address) {
                crate::window_host::reset_quit_recording_review(host);
                host.reset_quit_window();
            }
        }
        true
    }

    fn show_pending_toast(&mut self) -> Option<Instant> {
        if self.recording_warnings.is_empty() && !crate::logging::has_pending_log_toast() {
            return None;
        }
        self.window_table
            .show_pending_toast(&mut self.recording_warnings, true)
    }

    fn windows_finished(&self) -> bool {
        #[cfg(feature = "hardware-accelerated")]
        let gpu_running = !self.window_table.running_gpu_presenters.is_empty();
        #[cfg(not(feature = "hardware-accelerated"))]
        let gpu_running = false;
        self.launch.initial_launch.is_none()
            && !self.workspace_restore.has_pending()
            && self.window_table.windows.is_empty()
            && !gpu_running
            && self.launch.pending_windows.is_empty()
            && self.launch.preparing_local_windows.is_empty()
    }

    // Only coarse window and tab closes schedule this debounced background
    // purge. Aborted launches and other `runtime41::spawn_blocking` jobs are
    // reclaimed by `runtime41`'s worker retirement hook after the 10-second
    // idle keep-alive so launch modules stay decoupled from allocator policy.
    fn schedule_allocator_reclaim(
        &mut self,
        now: Instant,
    ) {
        self.allocator_reclaim_at = Some(now + ALLOCATOR_RECLAIM_DELAY);
    }

    fn poll_allocator_reclaim(
        &mut self,
        now: Instant,
    ) -> Option<Instant> {
        let deadline = self.allocator_reclaim_at?;
        if now >= deadline {
            self.allocator_reclaim_at = None;
            crate::allocator::reclaim_memory_async();
            None
        } else {
            Some(deadline)
        }
    }

    fn close_window(
        &mut self,
        id: WindowId,
        result: Result<(), &'static str>,
    ) {
        let mut handled_by_launch = false;
        if let Some(mut host) = self.window_table.windows.remove(&id) {
            let address = host.address();
            #[cfg(feature = "hardware-accelerated")]
            if host.take_gpu_presenter_spawned() {
                self.window_table.running_gpu_presenters.insert(address);
            }
            let notice = self.launch.finish_closed_presentation(address, result);
            handled_by_launch = notice.is_some();
            self.apply_launch_notice(notice);
            #[cfg(target_os = "linux")]
            if let Some(dnd) = &mut self.wayland.tab_drag {
                dnd.cancel_from(address);
            }
            #[cfg(target_os = "linux")]
            self.wayland.cancel_activation_for(address);
            self.drag.clear_desktop_tab_drag(&self.window_table, id);
            if self.drag.drop_slot_window == Some(address) {
                self.drag.drop_slot_window = None;
            }
            self.moves
                .recover_from_closing_window(&mut self.window_table, address, &mut host);
            drop(host);
            self.recording_warnings.extend(
                self.moves
                    .cancel_moves_from(&mut self.window_table, address),
            );
            self.schedule_allocator_reclaim(Instant::now());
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
            (CloseWindow(result), _) => {
                if self.window_table.get(address).is_some() {
                    self.close_window(address.id, result);
                }
            }
            #[cfg(feature = "hardware-accelerated")]
            (GpuPresenterStopped(result), _) => self.gpu_presenter_stopped(address, result),
            (LaunchPresented, Some(host)) => {
                if !host.session.should_exit || host.is_launch_presented() {
                    host.mark_launch_presented();
                    self.window_presented(address);
                }
            }
            (OpenWindow(launch), Some(host)) => {
                let proxy = host.event_proxy().clone();
                self.prepare_local_window_launch(proxy, launch);
            }
            (MoveTab(tab, destination), Some(_)) => {
                self.begin_tab_move(address, tab, destination.into());
            }
            (DropTab(tab, position), Some(_)) => self.drop_tab(address, tab, position),
            (PickTabDestination(tab), Some(_)) => {
                self.window_table.pick_tab_destination(address, tab)
            }
            (SaveWorkspaceLayout(slot), Some(_)) => {
                self.request_save_workspace(address, slot);
            }
            (RestoreWorkspaceLayout(target), Some(_)) => {
                self.request_restore_workspace(address, target);
            }
            (DeleteWorkspaceLayout(slot, expected_revision), Some(_)) => {
                self.request_delete_workspace(address, slot, expected_revision);
            }
            (_, None) => {}
        }
    }

    #[cfg(feature = "hardware-accelerated")]
    fn gpu_presenter_stopped(
        &mut self,
        address: WindowAddress,
        result: Result<(), &'static str>,
    ) {
        let tracked = self
            .window_table
            .get_mut(address)
            .is_some_and(WindowHost::take_gpu_presenter_spawned)
            || self.window_table.running_gpu_presenters.remove(&address);
        if !tracked {
            return;
        }
        // A native ID can be reused while a destroyed window's GPU presenter
        // is still finishing. Only close the host for this address.
        if let Err(error) = result {
            if self.window_table.get(address).is_some() {
                self.close_window(address.id, Err(error));
            } else {
                warn!("window GPU presenter stopped: {error}");
                self.exit_status = ExitCode::FAILURE;
                self.window_failure_diagnostic.get_or_insert(error);
            }
        }
        self.schedule_allocator_reclaim(Instant::now());
    }

    pub(super) fn start_initial_window(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        if let Some(launch) = self.launch.initial_launch.take()
            && let Err(launch) = self.try_start_restored_workspace(event_loop, launch)
        {
            let prepared = launch::prepare_initial_window(launch, self.proxy.clone());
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
        let notice =
            self.launch
                .prepare_broker_window_async(self.server.as_ref(), &self.proxy, id, launch);
        self.apply_launch_notice(notice);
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
        if launch::advance_window_launch(
            self.server.as_ref(),
            Some(&requester),
            LaunchStage::BeforeStart,
            LaunchStage::BeforeStart,
        ) {
            match prepared {
                Ok(prepared) => {
                    self.begin_window_launch(event_loop, *prepared, Some(requester), start_time)
                }
                Err(failure) => self.apply_launch_notice(Some(launch::finish_window_launch(
                    Some(&requester),
                    failure,
                ))),
            }
        }
    }

    fn close_failed_presentations(&mut self) {
        let failed: Vec<_> = self
            .launch
            .pending_presentations
            .keys()
            .filter_map(|&address| {
                self.window_table
                    .get(address)?
                    .launch_presentation_failure()
                    .map(|error| (address.id, error))
            })
            .collect();
        for (id, error) in failed {
            self.close_window(id, Err(error));
        }
    }

    fn handle_session_prepared(
        &mut self,
        event_loop: &ActiveEventLoop,
        address: WindowAddress,
        spawned: Result<Box<SpawnedSession>, LaunchFailure>,
    ) {
        self.advance_quit();
        match self
            .launch
            .take_session_reply(address, self.server.as_ref(), Instant::now())
        {
            Ok(Some((surface, requester))) => {
                match spawned.and_then(|spawned| {
                    self.open_prepared_window(event_loop, surface, address, *spawned)
                }) {
                    Ok(address) => {
                        let workspace_restore_id = match requester {
                            Some(WindowRequester::Workspace { restore_id, .. }) => Some(restore_id),
                            _ => None,
                        };
                        self.launch.record_pending_presentation(address, requester);
                        if let Some(restore_id) = workspace_restore_id {
                            self.handle_workspace_window_settled(restore_id);
                        }
                    }
                    Err(failure) => {
                        self.apply_launch_notice(Some(launch::finish_window_launch(
                            requester.as_ref(),
                            failure,
                        )));
                    }
                }
            }
            Ok(None) => {}
            Err(notice) => self.apply_launch_notice(Some(notice)),
        }
    }

    fn advance_pending_window_launches(
        &mut self,
        now: Instant,
    ) {
        self.launch
            .expire_forwarded_windows(self.server.as_ref(), now);
        self.expire_local_window_preparations(now);
        for notice in self
            .launch
            .expire_window_sessions(self.server.as_ref(), now)
        {
            self.apply_launch_notice(Some(notice));
        }
        for id in self.launch.settled_windows(now) {
            let address = self.window_table.allocate_address(id);
            let notice = self
                .launch
                .spawn_window_session(address, self.server.as_ref(), &self.proxy)
                .err();
            self.apply_launch_notice(notice);
        }
        self.close_failed_presentations();
    }

    fn expire_local_window_preparations(
        &mut self,
        now: Instant,
    ) {
        for notice in self.launch.expire_local_window_preparations(now) {
            self.apply_launch_notice(Some(notice));
        }
    }

    fn finish_local_preparation(
        &mut self,
        id: u64,
        now: Instant,
    ) -> Option<WindowRequester> {
        match self.launch.finish_local_preparation(id, now) {
            Ok(requester) => requester,
            Err(notice) => {
                self.apply_launch_notice(Some(notice));
                None
            }
        }
    }

    fn cancel_pending_windows_for_quit(&mut self) {
        self.workspace_restore.cancel_for_quit();
        for notice in self
            .launch
            .cancel_pending_windows_for_quit(self.server.as_ref())
        {
            self.apply_launch_notice(Some(notice));
        }
    }

    fn apply_launch_notice(
        &mut self,
        notice: Option<LaunchNotice>,
    ) {
        match notice {
            Some(LaunchNotice::Broker(id, reply)) => {
                if let Some(server) = &self.server {
                    server.complete(id, reply);
                }
            }
            Some(LaunchNotice::Local(address, message)) => {
                self.report_local_window_failure(address, message, io::stderr());
            }
            Some(LaunchNotice::Initial(failure)) => {
                launch::report_initial_launch_failure(io::stderr(), failure);
                self.exit_status = ExitCode::FAILURE;
            }
            Some(LaunchNotice::WorkspaceCanceled { restore_id }) => {
                self.handle_workspace_window_canceled(restore_id);
            }
            Some(LaunchNotice::WorkspaceFailed {
                restore_id,
                failure,
            }) => {
                warn!("Could not open restored workspace window: {failure}");
                self.handle_workspace_window_failed(restore_id, failure);
            }
            None => {}
        }
    }

    fn begin_window_launch(
        &mut self,
        event_loop: &ActiveEventLoop,
        prepared: PreparedWindow,
        requester: Option<WindowRequester>,
        start_time: Instant,
    ) {
        let notice = self
            .launch
            .begin_window_launch(
                event_loop,
                &self.backdrop,
                self.server.as_ref(),
                &self.proxy,
                self.start_time,
                self.window_table.focus_serial,
                prepared,
                requester,
                start_time,
            )
            .err();
        self.apply_launch_notice(notice);
    }

    fn open_transfer_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        prepared: PreparedWindow,
        start_time: Instant,
    ) -> Result<WindowAddress, LaunchFailure> {
        let (surface, spawned) = launch::settle_transfer_window(
            event_loop,
            &self.backdrop,
            prepared,
            start_time,
            self.start_time,
            self.window_table.focus_serial,
        )?;
        let address = self.window_table.allocate_address(surface.window.id());
        self.open_prepared_window(event_loop, surface, address, spawned)
    }

    fn open_prepared_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        surface: PendingSurface,
        address: WindowAddress,
        spawned: SpawnedSession,
    ) -> Result<WindowAddress, LaunchFailure> {
        let window = launch::assemble_window(
            WindowProxy {
                address,
                proxy: self.proxy.clone(),
            },
            self.history_writer.clone(),
            self.start_time,
            #[cfg(target_os = "linux")]
            &mut self.x11.lock_keys,
            event_loop,
            surface,
            spawned,
        )?;
        self.window_table.windows.insert(address.id, window.host);
        self.replay_startup_input(
            event_loop,
            address,
            window.focus_serial,
            window.focused,
            window.input,
        );
        Ok(address)
    }

    fn window_presented(
        &mut self,
        address: WindowAddress,
    ) {
        self.moves
            .finish_presented_moves(&mut self.window_table, address);
        let notice = self.launch.window_presented(address);
        self.apply_launch_notice(notice);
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
        if self
            .window_table
            .reconcile_startup_focus(id, focus_serial, focused, &input)
        {
            let event = self.capture_window_event(id, WindowEvent::Focused(true));
            self.dispatch_window_event(event_loop, id, event, WindowEventSource::StartupReplay);
        }
        for event in input.events {
            self.dispatch_window_event(event_loop, id, event, WindowEventSource::StartupReplay);
        }
        if let Some(active) = input.canceled_preedit_active
            && let Some(host) = self.window_table.get_mut(address)
        {
            host.cancel_startup_preedit(active);
        }
    }

    fn report_local_window_failure(
        &mut self,
        address: WindowAddress,
        message: String,
        mut diagnostic: impl io::Write,
    ) {
        if let Some(host) = self.window_table.get_mut(address) {
            host.show_toast(message);
        } else {
            let _ = writeln!(diagnostic, "term41: {message}");
            self.exit_status = ExitCode::FAILURE;
        }
    }

    pub(super) fn prepare_local_window_launch(
        &mut self,
        requester: WindowProxy,
        launch: session::SessionLaunch,
    ) {
        if !self.quit.committed() {
            let notice = self
                .launch
                .prepare_local_window_async(&self.proxy, requester, launch);
            self.apply_launch_notice(notice);
        }
    }

    fn begin_tab_move(
        &mut self,
        source: WindowAddress,
        id: TabId,
        destination: tab_move::MoveDestination,
    ) {
        let Some(moved) =
            self.moves
                .begin_tab_move(&mut self.window_table, &self.quit, source, id, destination)
        else {
            return;
        };
        let request = self.launch.allocate_preparation_id();
        let start = Instant::now();
        let deadline = PreparationDeadline::new(start + launch::LOCAL_PREPARATION_TIMEOUT);
        let preparation = self
            .launch
            .start_transfer_preparation(
                &self.proxy,
                request,
                moved.id,
                moved.position,
                moved.launch.clone(),
                start,
                &deadline,
            )
            .map(|()| (request, deadline));
        self.moves
            .track_new_window_move(&mut self.window_table, moved, preparation);
    }

    pub(super) fn finish_move_preparation(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: TabId,
        request: u64,
        start_time: Instant,
        prepared: Result<Box<PreparedWindow>, LaunchFailure>,
    ) {
        let Some(tab_move::PreparedMove {
            origin,
            group: tab,
            pending_messages,
            prepared,
        }) = self.moves.resolve_move_preparation(
            &mut self.window_table,
            id,
            request,
            Instant::now(),
            prepared,
        )
        else {
            return;
        };
        match self.open_transfer_window(event_loop, *prepared, start_time) {
            Ok(target) => {
                self.moves.attach_moved_tab(
                    &mut self.window_table,
                    id,
                    origin,
                    tab,
                    pending_messages,
                    target,
                    None,
                    None,
                );
            }
            Err(error) => {
                warn!("failed to open window for moved tab: {error}");
                self.moves
                    .restore_tab(&mut self.window_table, origin, tab, pending_messages, None);
            }
        }
    }

    fn recover_unpresented_moves(&mut self) {
        for (id, result) in self.moves.recover_unpresented_moves(&self.window_table) {
            self.close_window(id, result);
        }
    }

    pub(super) fn drop_tab(
        &mut self,
        source: WindowAddress,
        tab: TabId,
        position: (f64, f64),
    ) {
        let Some(host) = self.window_table.get(source) else {
            return;
        };
        let Some(screen) = tab_drop::screen_position(host, position) else {
            // Wayland can detach only through a compositor-confirmed drop.
            return;
        };
        let target = self.tab_bar_at(source.id, screen);
        #[cfg(target_os = "macos")]
        let position = WindowPosition::AppKit(screen);
        #[cfg(not(target_os = "macos"))]
        let position = WindowPosition::Physical(screen);
        self.complete_tab_drop(source, tab, target, Some(position));
    }

    fn tab_bar_at(
        &mut self,
        source: WindowId,
        screen: tab_drop::ScreenPosition,
    ) -> Option<tab_preview::DropTarget> {
        self.window_table.tab_bar_at(
            #[cfg(target_os = "linux")]
            &mut self.x11,
            source,
            screen,
        )
    }

    fn overlapping_tab_bar(
        &mut self,
        source: WindowId,
        local: (f64, f64),
    ) -> Option<tab_preview::DropTarget> {
        let (address, tab, point) = self.window_table.overlapping_drag(source, local)?;
        self.drag.ensure_desktop_tab_drag(address, tab);
        self.tab_bar_at(source, point)
            .filter(|(id, _)| *id != source)
    }

    fn complete_tab_drop(
        &mut self,
        source: WindowAddress,
        tab: TabId,
        target: Option<tab_preview::DropTarget>,
        position: Option<WindowPosition>,
    ) {
        match self
            .window_table
            .resolve_tab_drop(source, tab, target, position)
        {
            tab_drop::TabDropAction::Reorder(slot) => {
                if let Some(host) = self.window_table.get_mut(source) {
                    host.reorder_dropped_tab(slot.dragged, slot.before);
                }
            }
            tab_drop::TabDropAction::Move(destination) => {
                self.begin_tab_move(source, tab, destination)
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn dispatch_wayland_tab_drag(&mut self) {
        let update = self.wayland.tab_drag_update();
        self.apply_wayland_drag_update(update);
    }

    #[cfg(target_os = "linux")]
    fn apply_wayland_drag_update(
        &mut self,
        update: wayland_tab_drag::WaylandDragUpdate,
    ) {
        use wayland_tab_drag::WaylandDragUpdate;
        match update {
            WaylandDragUpdate::Inactive => {}
            WaylandDragUpdate::Dropped(drop) => {
                self.drag.clear_tab_drop_slot(&self.window_table);
                let target = self.window_table.wayland_drop_target(drop.target);
                self.complete_tab_drop(drop.source, drop.tab, target, None);
            }
            WaylandDragUpdate::Hover { tab, surface } => {
                let target = self.window_table.wayland_drop_target(surface);
                let joining = self
                    .drag
                    .update_tab_drop_slot(&self.window_table, tab, target);
                self.wayland
                    .tab_drag
                    .as_mut()
                    .unwrap()
                    .show_window_preview(!joining);
            }
            WaylandDragUpdate::ClearPreview => self.drag.clear_tab_drop_slot(&self.window_table),
        }
    }

    #[cfg(target_os = "linux")]
    fn maybe_start_wayland_tab_drag(
        &mut self,
        id: WindowId,
    ) {
        let Some(host) = self.window_table.by_id_mut(id) else {
            return;
        };
        let Some((tab, window)) = self.wayland.drag_start(host) else {
            return;
        };
        let source = host.address();
        let images = self
            .drag
            .tab_drag_preview_images(&self.window_table, source, tab, false);
        if self
            .wayland
            .tab_drag
            .as_mut()
            .unwrap()
            .begin(source, tab, &window, images)
        {
            crate::window_host::finish_tab_drag(self.window_table.by_id_mut(id).unwrap());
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
        source: WindowEventSource,
    ) {
        #[cfg(not(target_os = "linux"))]
        let _ = source;
        #[cfg(target_os = "linux")]
        if source == WindowEventSource::Live {
            if let Some(outcome) = self.wayland.handle_drag_escape(id, &event.event) {
                self.apply_wayland_drag_update(outcome.update);
                if outcome.consumed {
                    return;
                }
            } else {
                if !matches!(
                    event.event,
                    WindowEvent::KeyboardInput { .. }
                        | WindowEvent::Ime(_)
                        | WindowEvent::RedrawRequested
                ) || self
                    .wayland
                    .tab_drag
                    .as_ref()
                    .is_some_and(wayland_tab_drag::WaylandTabDrag::is_active)
                {
                    self.dispatch_wayland_tab_drag();
                }
                self.wayland
                    .release_pending_escape_on_input(id, &event.event);
                if self.wayland.handle_wayland_drag_input(id, &event.event) {
                    return;
                }
            }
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
            } => self.overlapping_tab_bar(id, host.mouse_pos()),
            _ => None,
        };
        if matches!(event.event, WindowEvent::Destroyed) {
            self.close_window(id, Ok(()));
            return;
        }
        let moved = matches!(event.event, WindowEvent::CursorMoved { .. });
        let host = self.window_table.by_id_mut(id).unwrap();
        if source == WindowEventSource::StartupReplay {
            event.deliver_startup_state(host);
            return;
        }
        event.deliver(host, overlapping_bar.is_some());
        #[cfg(target_os = "linux")]
        if moved {
            self.maybe_start_wayland_tab_drag(id);
        }
        if moved {
            self.drag.update_desktop_tab_drag(
                event_loop,
                &mut self.window_table,
                #[cfg(target_os = "linux")]
                &mut self.x11,
                id,
                overlapping_bar,
            );
        } else if self
            .drag
            .desktop_tab_drag
            .as_ref()
            .is_some_and(|drag| drag.source.id == id)
            && self.window_table.windows[&id].active_tab_drag().is_none()
        {
            self.drag.clear_desktop_tab_drag(&self.window_table, id);
        }
    }
}

impl ApplicationHandler<AppEvent> for AppHost {
    fn resumed(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        self.backdrop.connect(event_loop);
        #[cfg(target_os = "linux")]
        let starting = self.launch.initial_launch.is_some();
        self.start_initial_window(event_loop);
        #[cfg(target_os = "linux")]
        if starting {
            self.wayland.connect_wayland_features(event_loop);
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
            let notice = self.launch.handle_pending_window_event(
                id,
                &mut self.window_table.focus_serial,
                event,
            );
            self.apply_launch_notice(notice);
            return;
        }
        #[cfg(target_os = "linux")]
        let Some(event) = self
            .drag
            .coalesce_x11_tab_motion(&self.window_table, id, event)
        else {
            return;
        };
        #[cfg(target_os = "linux")]
        if let Some((id, motion)) =
            self.drag
                .take_x11_tab_motion_before_event(&self.window_table, id, &event.event)
        {
            self.dispatch_window_event(event_loop, id, motion, WindowEventSource::Live);
        }
        if matches!(event.event, WindowEvent::Focused(true))
            && self.window_table.windows.contains_key(&id)
        {
            self.window_table.focus_serial += 1;
            self.window_table.last_focused = Some(id);
        }
        if let WindowEvent::Resized(size) = event.event
            && let Some(host) = self.window_table.by_id_mut(id)
        {
            host.queue_resize(size);
            return;
        }
        if let Some(host) = self.window_table.by_id_mut(id) {
            match event.event {
                WindowEvent::Moved(_) | WindowEvent::Destroyed => {}
                WindowEvent::CursorMoved { .. } => host.flush_pending_resize(),
                _ => host.flush_pending_layout_updates(),
            }
        }
        self.dispatch_window_event(event_loop, id, event, WindowEventSource::Live);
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
                if let Some(host) = self.window_table.get_mut(address) {
                    host.flush_pending_layout_updates();
                }
                self.handle_window_lifecycle(address, event);
            }
            AppEvent::Window(address, message) => {
                if let Some(host) = self.window_table.get_mut(address) {
                    host.flush_pending_layout_updates();
                    if let Err(error) = host.handle_message(message) {
                        self.close_window(address.id, Err(error));
                    }
                } else {
                    #[cfg(feature = "hardware-accelerated")]
                    if let WindowMessage::GpuLost(Some(paste)) = message {
                        crate::renderer::pasted_background::discard_wallpaper_paste_off_ui_thread(
                            *paste,
                        );
                    }
                }
            }
            AppEvent::Tab(id, TabMessage::RecordingFinished(result)) => {
                self.handle_recording_finished(id, result);
            }
            AppEvent::Tab(id, message) => {
                if let Some(host) = self.window_table.tab_owner_mut(id) {
                    host.flush_pending_layout_updates();
                    host.handle_tab_message(id, message);
                } else {
                    self.moves.buffer_tab_message(id, message);
                }
            }
            AppEvent::ConfigChanged(change) => {
                if change.settings_changed {
                    if let Some(level) = change.log_level {
                        crate::logging::apply_config(level);
                    }
                    self.apply_history_config(change);
                    let config = config41::config();
                    self.launch.refresh_pending_config(&config);
                    for host in self.window_table.windows.values_mut() {
                        host.update_backdrop_blur(config.background_blur);
                    }
                }
                for host in self.window_table.windows.values_mut() {
                    host.flush_pending_layout_updates();
                    host.apply_config_change(change);
                }
            }
            AppEvent::StartupWallpaperReady => self.launch.refresh_pending_wallpapers(),
            #[cfg(target_os = "linux")]
            AppEvent::X11OutputStarted => {}
            AppEvent::HistoryChanged => {
                for host in self.window_table.windows.values_mut() {
                    host.invalidate_persistent_history();
                }
            }
            AppEvent::PastedBackgroundDiscovered => {
                let config = config41::config();
                self.launch.refresh_pending_config(&config);
                for host in self.window_table.windows.values_mut() {
                    host.apply_resolved_background();
                }
            }
            AppEvent::PastedBackgroundCleared(generation) => {
                for host in self.window_table.windows.values_mut() {
                    host.restore_configured_background(generation);
                }
            }
            AppEvent::LogToast => {
                self.show_pending_toast();
            }
            AppEvent::WorkspaceSaved(requester, result) => {
                self.handle_workspace_saved(requester, result);
            }
            AppEvent::WorkspaceDeleted(requester, result) => {
                self.handle_workspace_deleted(requester, result);
            }
        }
    }

    fn about_to_wait(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) {
        for host in self.window_table.windows.values_mut() {
            host.flush_pending_layout_updates();
        }
        self.backdrop.dispatch_pending();
        #[cfg(target_os = "linux")]
        let had_pending_tab_drop = self.wayland.has_pending_tab_drop();
        #[cfg(target_os = "linux")]
        self.dispatch_wayland_tab_drag();
        #[cfg(target_os = "linux")]
        if let Some(keyboard) = &mut self.wayland.lock_keys {
            keyboard.finish_batch();
        }
        #[cfg(target_os = "linux")]
        self.wayland
            .dispatch_activation(&self.window_table, Instant::now());
        #[cfg(target_os = "linux")]
        if self.wayland.dispatch_wayland_registry() {
            self.drag.clear_tab_drop_slot(&self.window_table);
        }
        #[cfg(target_os = "linux")]
        if let Some(drop) = self.wayland.advance_pending_tab_drop() {
            self.apply_wayland_drag_update(wayland_tab_drag::WaylandDragUpdate::Dropped(drop));
        }
        #[cfg(target_os = "linux")]
        if had_pending_tab_drop && !self.wayland.has_pending_tab_drop() {
            let dragging_window = self
                .window_table
                .windows
                .iter()
                .find_map(|(&id, host)| host.active_tab_drag().map(|_| id));
            if let Some(id) = dragging_window {
                self.maybe_start_wayland_tab_drag(id);
            }
        }
        self.advance_quit();
        let now = Instant::now();
        #[cfg(target_os = "linux")]
        if let Some((id, motion)) = self.drag.take_due_x11_tab_motion(&self.window_table, now) {
            self.dispatch_window_event(event_loop, id, motion, WindowEventSource::Live);
        }
        #[cfg(target_os = "linux")]
        self.launch
            .watch_painted_x11_windows(&mut self.x11.lock_keys);
        self.advance_pending_window_launches(now);
        self.advance_workspace_restore(event_loop);
        self.moves
            .expire_move_preparations(&mut self.window_table, now);
        self.recover_unpresented_moves();
        let mut reclaim_from_tabs = false;
        for host in self.window_table.windows.values_mut() {
            reclaim_from_tabs |= host.take_reclaim_allocator();
        }
        if reclaim_from_tabs {
            self.schedule_allocator_reclaim(now);
        }
        if self.history_writer.is_running() {
            self.history_writer.set_watching(
                self.window_table
                    .windows
                    .values()
                    .any(WindowHost::history_ui_active),
            );
        }
        let finishing_windows = self.windows_finished();
        let clipboard_pending = clip41::pending_write_deadline().is_some_and(|at| now < at);
        let work = if finishing_windows {
            quit::ShutdownWork {
                recordings: crate::output_recording::recordings_in_progress(),
                downloads: crate::window_host::downloads_in_progress()
                    || crate::renderer::pasted_background::wallpaper_io_in_progress()
                    || crate::workspace::workspace_io_in_progress(),
                children: self.launch.local_session_workers.has_active()
                    || self.launch.forwarded_session_workers.has_active()
                    || crate::window_host::tab_launch::tab_launch_cleanup_pending()
                    || pty_pipe41::child_cleanup_pending()
                    || crate::scripting::script_cleanup_pending(),
            }
        } else {
            quit::ShutdownWork::default()
        };
        let cleanup_pending = self.shutdown_cleanup.pending(finishing_windows, work, now)
            || clipboard_pending
            || crate::allocator::reclaim_in_progress();
        if finishing_windows
            && !cleanup_pending
            && self.server.as_ref().is_none_or(Server::close_if_idle)
        {
            self.shutdown_cleanup.warn_if_unfinished();
            crate::notifications::shutdown_notifications();
            clip41::shutdown_platform_workers();
            self.history_writer.shutdown();
            #[cfg(target_os = "macos")]
            if matches!(self.quit, quit::Quit::Finishing) {
                drop(self.server.take());
                if macos_quit::NativeQuit::reply(true) {
                    return;
                }
            }
            event_loop.exit();
            return;
        }
        #[cfg(target_os = "linux")]
        let focus_deadline = self.moves.check_move_focus(&mut self.window_table, now);
        let deadline = self
            .window_table
            .windows
            .values_mut()
            .filter_map(WindowHost::tick)
            .min();
        #[cfg(target_os = "linux")]
        let deadline = deadline.into_iter().chain(focus_deadline).min();
        let allocator_reclaim_deadline = (!finishing_windows)
            .then(|| self.poll_allocator_reclaim(now))
            .flatten();
        let deadline = deadline
            .into_iter()
            .chain(self.show_pending_toast())
            .chain(self.launch.next_deadline())
            .chain(self.moves.next_move_preparation_deadline())
            .chain(allocator_reclaim_deadline)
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
            .chain(self.drag.x11_tab_motion_deadline())
            .chain(self.wayland.activation_dispatch_deadline(now))
            .chain(
                self.wayland
                    .tab_drag
                    .as_ref()
                    .and_then(|drag| drag.dispatch_deadline(now)),
            )
            .min();
        #[cfg(target_os = "linux")]
        let deadline = deadline
            .into_iter()
            .chain(self.x11.next_output_check(&self.proxy, now))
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
        let first = add_quit_test_window(&mut app, 1);
        let second = add_quit_test_window(&mut app, 2);
        app.window_table.last_focused = Some(first.id);
        let reviewed = |app: &AppHost, address: WindowAddress| {
            app.window_table.windows[&address.id]
                .session
                .close
                .quit_pending()
        };
        let committed = |app: &AppHost, address: WindowAddress| {
            app.window_table.windows[&address.id].session.should_exit
        };

        app.quit.request();
        app.advance_quit();
        assert!(reviewed(&app, first));
        app.quit.approve(second);
        app.quit.request();
        app.advance_quit();
        assert!(!reviewed(&app, second));

        app.quit.approve(first);
        app.advance_quit();
        assert!(reviewed(&app, second));
        assert!(!app.cancel_quit(first));
        assert!(app.cancel_quit(second));
        assert_eq!(app.window_table.windows.len(), 2);
        assert!(!reviewed(&app, first));
        assert!(!reviewed(&app, second));
        app.advance_quit();
        assert!(!reviewed(&app, first));
        assert!(!reviewed(&app, second));

        app.quit.request();
        app.advance_quit();
        assert!(reviewed(&app, first));
        app.quit.approve(first);
        app.advance_quit();
        assert!(reviewed(&app, second));
        let third = add_quit_test_window(&mut app, 3);
        app.quit.approve(second);
        app.advance_quit();
        assert!(reviewed(&app, third));
        app.quit.approve(third);
        app.advance_quit();
        assert!(committed(&app, first));
        assert!(!app.cancel_quit(first));
        assert!(!committed(&app, second));
        app.close_window(first.id, Ok(()));
        app.advance_quit();
        assert!(committed(&app, second));
        app.close_window(second.id, Ok(()));
        app.advance_quit();
        assert!(committed(&app, third));
        app.close_window(third.id, Ok(()));
        app.advance_quit();
        assert!(matches!(app.quit, quit::Quit::Finishing));
    }

    pub(super) fn add_quit_test_window(
        app: &mut AppHost,
        generation: u64,
    ) -> WindowAddress {
        let (mut host, _) = crate::window_host::headless_host();
        let address = WindowAddress {
            id: generation.into(),
            generation,
        };
        host.render.event_proxy.address = address;
        app.window_table.windows.insert(address.id, host);
        address
    }

    #[cfg(feature = "hardware-accelerated")]
    #[test]
    fn closing_window_with_spawned_gpu_presenter_blocks_exit_until_stopped() {
        let (send, _) = mpsc::channel();
        let mut app = AppHost::new(
            WindowEventSender::Headless(send),
            None,
            None,
            Instant::now(),
        );
        app.launch.initial_launch = None;
        let id = WindowId::dummy();
        let address = WindowAddress { id, generation: 1 };
        let mut host = crate::window_host::headless_host().0;
        host.render.event_proxy.address = address;
        host.gpu_presenter_spawned = true;
        app.window_table.windows.insert(id, host);

        app.close_window(id, Ok(()));
        assert!(app.window_table.windows.is_empty());
        assert!(app.window_table.running_gpu_presenters.contains(&address));
        assert!(!app.windows_finished());

        app.gpu_presenter_stopped(address, Ok(()));
        assert!(!app.window_table.running_gpu_presenters.contains(&address));
        assert!(app.windows_finished());
    }

    #[cfg(feature = "hardware-accelerated")]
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
        app.window_table.running_gpu_presenters.insert(old);
        app.window_table
            .windows
            .insert(id, crate::window_host::headless_host().0);
        app.close_window(id, Ok(()));
        host.render.event_proxy.address = replacement;
        app.window_table.running_gpu_presenters.insert(replacement);
        app.window_table.windows.insert(id, host);

        assert!(app.window_table.get(old).is_none());
        assert!(app.window_table.get_mut(old).is_none());
        assert!(app.window_table.get(replacement).is_some());
        app.gpu_presenter_stopped(old, Err("gpu presenter failed"));
        assert_eq!(app.exit_status, ExitCode::FAILURE);
        assert_eq!(app.window_failure_diagnostic, Some("gpu presenter failed"));
        assert!(app.window_table.windows[&id].render.event_proxy.address == replacement);
        assert!(
            app.window_table
                .running_gpu_presenters
                .contains(&replacement)
        );
    }

    #[test]
    fn pending_recording_warning_waits_for_the_current_toast() {
        let (mut host, _) = crate::window_host::headless_host();
        host.handle_message(WindowMessage::ShowToast("already visible".to_owned()))
            .unwrap();
        let mut pending = VecDeque::from(["Partial recording: session.rec".to_owned()]);
        let mut windows = WindowTable::default();
        let address = host.address();
        windows.windows.insert(address.id, host);
        assert!(windows.show_pending_toast(&mut pending, false).is_none());
        assert_eq!(pending.len(), 1);

        let host = windows.get_mut(address).unwrap();
        host.modals.toast_deadline = Some(Instant::now());
        host.tick();
        assert!(windows.show_pending_toast(&mut pending, false).is_some());
        assert!(pending.is_empty());
        let state = windows.get(address).unwrap().render.input_state.lock();
        assert_eq!(
            state.toast.as_ref().unwrap().text,
            "Partial recording: session.rec"
        );
    }

    #[test]
    fn allocator_reclaim_debounces_and_clears_once_due() {
        let (send, _) = mpsc::channel();
        let start = Instant::now();
        let mut app = AppHost::new(WindowEventSender::Headless(send), None, None, start);
        assert_eq!(app.poll_allocator_reclaim(start), None);

        app.schedule_allocator_reclaim(start);
        let half = start + ALLOCATOR_RECLAIM_DELAY / 2;
        assert_eq!(
            app.poll_allocator_reclaim(half),
            Some(start + ALLOCATOR_RECLAIM_DELAY)
        );

        app.schedule_allocator_reclaim(half);
        assert_eq!(
            app.poll_allocator_reclaim(start + ALLOCATOR_RECLAIM_DELAY),
            Some(half + ALLOCATOR_RECLAIM_DELAY)
        );

        assert_eq!(
            app.poll_allocator_reclaim(half + ALLOCATOR_RECLAIM_DELAY),
            None
        );
        assert_eq!(app.allocator_reclaim_at, None);

        let id = WindowId::dummy();
        app.window_table
            .windows
            .insert(id, crate::window_host::headless_host().0);
        app.close_window(id, Ok(()));
        assert!(app.allocator_reclaim_at.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn recording_finished_delivers_toast_to_surviving_window_after_tab_close() {
        let (send, _) = mpsc::channel();
        let mut app = AppHost::new(
            WindowEventSender::Headless(send),
            None,
            None,
            Instant::now(),
        );
        let (mut host, _events) = crate::window_host::headless_host();
        let address = WindowAddress {
            id: WindowId::dummy(),
            generation: 1,
        };
        host.render.event_proxy.address = address;
        let closing_id = ViewId(1);
        let keeper_id = ViewId(2);
        let closing_tab = crate::window_host::TabId(10);
        let keeper_tab = crate::window_host::TabId(20);
        let (t1, _r1) = crate::renderer::test_support::test_tab_pty(closing_id, "exec cat");
        let (t2, _r2) = crate::renderer::test_support::test_tab_pty(keeper_id, "exec cat");
        let (writer, gate) = crate::output_recording::test_support::blocked_flush();
        let (done, finished) = mpsc::channel();
        let recorder = t1.recorder.clone();
        recorder
            .start(
                crate::output_recording::PreparedRecording::with_test_writer(
                    "saved.rec".into(),
                    writer,
                )
                .unwrap(),
                move |result| {
                    let _ = done.send(result);
                },
            )
            .unwrap();
        host.install_test_tabs_with_ids(vec![(closing_tab, t1), (keeper_tab, t2)]);
        recorder.stop();
        gate.started
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        host.request_close_tab_sync(closing_tab, vec![closing_id]);
        crate::window_host::confirm_recording_close(&mut host);

        app.window_table.windows.insert(address.id, host);
        gate.release.send(Ok(())).unwrap();
        let result = finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(result.end.is_complete());

        app.handle_recording_finished(closing_id, result);
        let host = app.window_table.get(address).unwrap();
        assert!(!host.session.should_exit);
        assert_eq!(host.session.splits.tab_ids(), vec![keeper_tab]);
        let state = host.render.input_state.lock();
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("saved.rec"))
        );
    }
}

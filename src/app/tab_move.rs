use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use winit::event_loop::ActiveEventLoop;

use super::AppHost;
use super::PendingMove;
use super::WindowAddress;
use super::WindowStart;
use crate::session::SessionView;
use crate::unpark_thread_if_started;
use crate::window_host::DetachedTab;
use crate::window_host::Tab;
use crate::window_host::TabDestination;
use crate::window_host::TabId;
use crate::window_host::TabTransfer;
use crate::window_host::WindowHost;
use crate::window_host::WindowMessage;
use crate::window_host::activate_input_tab;
use crate::window_host::open_window_picker;

impl AppHost {
    pub(super) fn pick_tab_destination(
        &mut self,
        source: WindowAddress,
        id: TabId,
    ) {
        let mut windows: Vec<_> = self
            .windows
            .values()
            .filter_map(|host| {
                let address = host.render.event_proxy.address;
                let window = host.window.as_ref()?;
                (address != source && !host.input.endpoints.is_empty()).then(|| {
                    (
                        address,
                        format!("Window {}: {}", address.generation + 1, window.title()),
                    )
                })
            })
            .collect();
        windows.sort_by_key(|(address, _)| address.generation);
        if let Some(host) = self.windows.get_mut(&source.id) {
            open_window_picker(host, id, windows);
        }
    }

    fn live_window(
        &self,
        address: WindowAddress,
    ) -> Option<&WindowHost> {
        self.windows
            .get(&address.id)
            .filter(|host| host.render.event_proxy.address == address)
    }

    fn send_transfer(
        &self,
        address: WindowAddress,
        transfer: TabTransfer,
    ) -> bool {
        let Some(host) = self.live_window(address) else {
            return false;
        };
        if host.render.transfer_tx.send(transfer).is_err() {
            return false;
        }
        unpark_thread_if_started(&host.render.thread_handle);
        true
    }

    pub(super) fn begin_tab_move(
        &mut self,
        source: WindowAddress,
        id: TabId,
        destination: TabDestination,
    ) {
        #[cfg(target_os = "macos")]
        if self.quit.is_some() {
            return;
        }
        if let TabDestination::Existing { window, .. } = destination
            && (window == source || self.live_window(window).is_none())
        {
            if let Some(host) = self.windows.get_mut(&source.id)
                && host.render.event_proxy.address == source
            {
                let _ = host.handle_message(WindowMessage::ShowToast(
                    "That window is no longer open".into(),
                ));
            }
            return;
        }
        if !self.pending_moves.contains_key(&id)
            && self
                .live_window(source)
                .is_some_and(|host| host.input.endpoints.contains_key(&id))
            && self.send_transfer(source, TabTransfer::Detach(id))
        {
            self.pending_moves.insert(
                id,
                PendingMove {
                    source,
                    destination,
                    restore: None,
                    attachment: None,
                    waiting_for_presentation: false,
                },
            );
        }
    }

    pub(super) fn finish_tab_detach(
        &mut self,
        event_loop: &ActiveEventLoop,
        source: WindowAddress,
        id: TabId,
        tab: Option<DetachedTab>,
    ) {
        self.attach_detached_tab(source, id, tab, |host, position| {
            let window = &host.windows[&source.id];
            let launch = window
                .input
                .endpoints
                .get(&id)
                .map(|endpoint| crate::window_host::input::launch_from_endpoint(endpoint, None))
                .unwrap_or_default();
            let cwd = launch.directory_source.and_then(|source| {
                source
                    .foreground
                    .working_directory()
                    .or(source.reported)
                    .or(source.initial)
                    .or(source.home)
            });
            match host.open_window(
                event_loop,
                cwd,
                WindowStart::Transfer { id, position },
                launch.environment,
                launch.umask,
                Instant::now(),
            ) {
                Ok(window) => window,
                Err(error) => {
                    warn!("failed to open window for moved tab: {error}");
                    source
                }
            }
        });
    }

    fn attach_detached_tab(
        &mut self,
        source: WindowAddress,
        id: TabId,
        tab: Option<DetachedTab>,
        open_target: impl FnOnce(&mut Self, Option<winit::dpi::PhysicalPosition<i32>>) -> WindowAddress,
    ) {
        if self
            .pending_moves
            .get(&id)
            .is_none_or(|pending| pending.source != source)
        {
            return;
        }
        let Some(mut pending) = self.pending_moves.remove(&id) else {
            return;
        };
        let Some(DetachedTab { tab, restore }) = tab else {
            return;
        };
        pending.restore = Some(restore);
        let (target, before) = match pending.destination {
            TabDestination::Existing { window, before } => (window, before),
            TabDestination::NewWindow(position) => (open_target(self, position), None),
        };
        let tab = Arc::new(Mutex::new(Some(tab)));
        if target == source {
            self.restore_tab(id, pending, tab);
            return;
        }
        if self.send_transfer(
            target,
            TabTransfer::Attach {
                tab: tab.clone(),
                before,
                activate: true,
                recover_on_stop: true,
            },
        ) {
            pending.attachment = Some((target, tab));
            self.pending_moves.insert(id, pending);
        } else {
            self.restore_tab(id, pending, tab);
        }
    }

    fn restore_tab(
        &mut self,
        id: TabId,
        mut pending: PendingMove,
        tab: Arc<Mutex<Option<Tab>>>,
    ) {
        let restore = pending.restore.expect("detached tab has a source position");
        if self.send_transfer(
            pending.source,
            TabTransfer::Attach {
                tab: tab.clone(),
                before: restore.before,
                activate: restore.was_active,
                recover_on_stop: false,
            },
        ) {
            pending.attachment = Some((pending.source, tab));
            self.pending_moves.insert(id, pending);
        }
    }

    pub(super) fn recover_transfers_to(
        &mut self,
        closed: WindowAddress,
    ) {
        let ids: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| {
                let (target, _) = pending.attachment.as_ref()?;
                (*target == closed).then_some(id)
            })
            .collect();
        for id in ids {
            let mut pending = self.pending_moves.remove(&id).unwrap();
            let (_, slot) = pending.attachment.as_ref().unwrap();
            // Taking from the slot also prevents a closing renderer from
            // picking the tab up after we have decided to restore it.
            let tab = slot.lock().take();
            if let Some(tab) = tab {
                pending.waiting_for_presentation = false;
                self.restore_tab(id, pending, Arc::new(Mutex::new(Some(tab))));
            } else if closed != pending.source && self.running_renderers.contains(&closed) {
                // The renderer has the tab and will return it before
                // RenderStopped.
                self.pending_moves.insert(id, pending);
            } else {
                self.remove_moved_endpoint(pending.source, id);
                self.send_transfer(pending.source, TabTransfer::FinishDetach);
            }
        }
    }

    pub(super) fn recover_transfer_endpoints(
        &mut self,
        target: WindowAddress,
        closing: &mut WindowHost,
    ) {
        for (&id, pending) in &self.pending_moves {
            if !pending.waiting_for_presentation
                || pending
                    .attachment
                    .as_ref()
                    .is_none_or(|(address, _)| *address != target)
            {
                continue;
            }
            if let Some(source) = self.windows.get_mut(&pending.source.id)
                && source.render.event_proxy.address == pending.source
                && let Some(endpoint) = closing.take_input_endpoint(id)
            {
                *endpoint.route.view.lock() = SessionView {
                    renderer: source.render.thread_handle.clone(),
                    startup_redraw: None,
                };
                source.input.endpoints.insert(id, endpoint);
                let _ = source.handle_message(WindowMessage::ShowToast(
                    "The new window closed before displaying the tab. The tab was restored.".into(),
                ));
            }
        }
    }

    fn remove_moved_endpoint(
        &mut self,
        source: WindowAddress,
        id: TabId,
    ) -> Option<crate::window_host::InputEndpoint> {
        let host = self
            .windows
            .get_mut(&source.id)
            .filter(|host| host.render.event_proxy.address == source)?;
        host.take_input_endpoint(id)
    }

    pub(super) fn finish_tab_attach(
        &mut self,
        target: WindowAddress,
        id: TabId,
    ) {
        if self.pending_moves.get(&id).is_none_or(|pending| {
            pending
                .attachment
                .as_ref()
                .is_none_or(|(address, _)| *address != target)
        }) {
            return;
        }
        let Some(mut pending) = self.pending_moves.remove(&id) else {
            return;
        };
        let source = pending.source;
        if source != target {
            if let Some(endpoint) = self.remove_moved_endpoint(source, id) {
                let host = self.windows.get_mut(&target.id).unwrap();
                *endpoint.route.view.lock() = SessionView {
                    renderer: host.render.thread_handle.clone(),
                    startup_redraw: None,
                };
                host.input.endpoints.insert(id, endpoint);
            } else {
                // Explicitly closing the source during a move closes its tab.
                self.send_transfer(target, TabTransfer::Close(id));
                return;
            }
        }
        let host = self.windows.get_mut(&target.id).unwrap();
        if host.input.pending_tab_focus.is_none()
            && (source != target || pending.restore.is_some_and(|restore| restore.was_active))
        {
            activate_input_tab(host, Some(id));
            host.finish_input_transfer(id);
        }
        unpark_thread_if_started(&host.render.thread_handle);
        #[cfg(target_os = "linux")]
        let mut needs_focus = false;
        if source != target
            && let Some(window) = &host.window
        {
            window.request_redraw();
            window.focus_window();
            #[cfg(target_os = "linux")]
            {
                use winit::raw_window_handle::HasWindowHandle;
                use winit::raw_window_handle::RawWindowHandle;
                needs_focus = !window.has_focus()
                    && window
                        .window_handle()
                        .is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)));
                if needs_focus {
                    let _ = host.handle_message(WindowMessage::ShowToast(
                        "Tab moved here. Focus this window to type in it.".into(),
                    ));
                }
            }
        }
        if source != target && !host.startup.launch_presented {
            pending.waiting_for_presentation = true;
            self.pending_moves.insert(id, pending);
        } else {
            drop(pending);
            unpark_thread_if_started(&host.render.thread_handle);
            self.send_transfer(source, TabTransfer::FinishDetach);
        }
        #[cfg(target_os = "linux")]
        if needs_focus
            && let Some(source_host) = self.windows.get_mut(&source.id)
            && source_host.render.event_proxy.address == source
        {
            let _ = source_host.handle_message(WindowMessage::ShowToast(
                "Tab moved. Focus the destination window to type in it.".into(),
            ));
        }
    }

    pub(super) fn finish_presented_moves(
        &mut self,
        target: WindowAddress,
    ) {
        let ready: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| {
                let (address, _) = pending.attachment.as_ref()?;
                (*address == target && pending.waiting_for_presentation).then_some(id)
            })
            .collect();
        for id in ready {
            let pending = self.pending_moves.remove(&id).unwrap();
            let source = pending.source;
            drop(pending);
            self.send_transfer(source, TabTransfer::FinishDetach);
        }
        if let Some(host) = self.live_window(target) {
            unpark_thread_if_started(&host.render.thread_handle);
        }
    }

    pub(super) fn recover_unpresented_moves(&mut self) {
        let failed: std::collections::HashMap<_, _> = self
            .pending_moves
            .values()
            .filter_map(|pending| {
                let (target, _) = pending.attachment.as_ref()?;
                let startup = &self.live_window(*target)?.startup;
                pending.waiting_for_presentation.then_some(())?;
                super::presentation_failure(startup).map(|error| (target.id, error))
            })
            .collect();
        for (id, error) in failed {
            self.close_window(id, Err(error));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use config41::keybindings::Action;
    use terminal41::test_support::TestTerm;
    use winit::window::WindowId;

    use super::*;
    use crate::app::AppEvent;
    use crate::app::FontSystem;
    use crate::app::WindowEventSender;
    use crate::renderer::RenderHost;
    use crate::window_host::TabRecordingClose;
    use crate::window_host::headless_host;
    use crate::window_host::input::run_local_action;
    use crate::window_host::read_pty_until;
    use crate::window_host::request_close_other_tabs;
    use crate::window_host::test_pty;

    fn test_window(
        id: u64,
        first_tab: TabId,
    ) -> (WindowHost, RenderHost, mpsc::Receiver<AppEvent>) {
        let (mut host, events) = headless_host();
        host.render.event_proxy.address.id = WindowId::from(id);
        let (tx, rx) = mpsc::channel();
        host.render.transfer_tx = tx;
        let (tx, render_events) = mpsc::channel();
        host.render.event_tx = tx;
        let renderer = RenderHost::new(
            render_events,
            rx,
            host.render.config_reload.clone(),
            host.render.event_proxy.clone(),
            FontSystem::new(None, 16.0, 1),
            Default::default(),
            host.render.input_state.clone(),
            host.render.thread_handle.clone(),
            first_tab,
            None,
        );
        (host, renderer, events)
    }

    #[test]
    fn cross_window_transfer_moves_the_endpoint_or_recovers_it_if_the_target_closes() {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Startup {
            Presents,
            FrameFailures,
            SurfaceLost,
            WorkerStops,
            WorkerStopsBeforeAcknowledgment,
        }
        use Startup::*;

        let (tx, _) = mpsc::channel();
        let mut app = AppHost::new(WindowEventSender::Headless(tx), None, None, Instant::now());
        for (close_target, close_neighbor, new_window, startup) in [
            (false, false, false, None),
            (true, false, false, None),
            (false, true, false, None),
            (false, false, true, Some(Presents)),
            (false, false, true, Some(FrameFailures)),
            (false, false, true, Some(SurfaceLost)),
            (false, false, true, Some(WorkerStops)),
            (false, false, true, Some(WorkerStopsBeforeAcknowledgment)),
            (false, false, false, Some(WorkerStops)),
        ] {
            let id = TabId(1);
            let original_active = if close_target { TabId(2) } else { id };
            let (mut source, mut source_renderer, source_events) = test_window(1, original_active);
            let (mut target, mut target_renderer, target_events) = test_window(2, id);
            target.startup.launch_presented = startup.is_none();
            let origin = source.render.event_proxy.address;
            let destination = target.render.event_proxy.address;
            let (mut endpoint, pty, mut reader) = test_pty(
                id,
                TestTerm::new_80x24().inner,
                "stty raw -echo; printf ready; exec cat",
            );
            endpoint.launch_umask = Some(0o077);
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            let route = endpoint.route.clone();
            route.view.lock().renderer = source.render.thread_handle.clone();
            let moved = Tab {
                id,
                terminal: endpoint.terminal.clone(),
                #[cfg(feature = "hardware-accelerated")]
                snapshot_output: endpoint.snapshot_output.clone(),
                pty,
                window_sync_epoch: 0,
                terminal_thread: Default::default(),
                route: route.clone(),
            };
            let source_tabs = if close_target || close_neighbor {
                let mut neighbor = |id| {
                    let (endpoint, pty, _reader) =
                        test_pty(id, TestTerm::new_80x24().inner, "exec cat");
                    let tab = Tab {
                        id,
                        terminal: endpoint.terminal.clone(),
                        #[cfg(feature = "hardware-accelerated")]
                        snapshot_output: endpoint.snapshot_output.clone(),
                        pty,
                        window_sync_epoch: 0,
                        terminal_thread: Default::default(),
                        route: endpoint.route.clone(),
                    };
                    source.input.endpoints.insert(id, endpoint);
                    tab
                };
                let mut tabs = vec![neighbor(TabId(2)), moved];
                if close_target {
                    tabs.push(neighbor(TabId(3)));
                }
                tabs
            } else {
                vec![moved]
            };
            source_renderer.accept_startup_tabs(source_tabs);
            source.input.endpoints.insert(id, endpoint);
            source.input.active_tab = Some(original_active);
            app.windows.insert(origin.id, source);
            app.windows.insert(destination.id, target);
            app.running_renderers.insert(destination);

            app.begin_tab_move(
                origin,
                id,
                if new_window {
                    TabDestination::NewWindow(None)
                } else {
                    TabDestination::Existing {
                        window: destination,
                        before: None,
                    }
                },
            );
            if close_target {
                // The window thread still sees the moving tab in its order
                // snapshot, but the renderer will detach it before accepting
                // these close requests.
                let source = app.windows.get_mut(&origin.id).unwrap();
                assert!(run_local_action(source, Action::CloseActiveTab, TabId(3)));
                request_close_other_tabs(source, original_active);
                assert!(source.input.closing_tabs.contains(&id));
            }
            source_renderer.drain_transfers();
            let detached = source_events
                .try_iter()
                .find_map(|event| match event {
                    AppEvent::Window(_, WindowMessage::TabDetached(tab, Some(detached)))
                        if tab == id =>
                    {
                        Some(detached)
                    }
                    _ => None,
                })
                .expect("detached tab");
            assert_eq!(source_renderer.pending_departures_for_test(), 1);
            assert!(app.windows[&origin.id].input.endpoints.contains_key(&id));
            app.attach_detached_tab(origin, id, Some(detached), |_, _| {
                assert!(new_window, "unexpected new window");
                destination
            });

            let mut pending_close = None;
            if close_target {
                let source = app.windows.get_mut(&origin.id).unwrap();
                source_renderer.drain_render_events();
                for event in source_events.try_iter() {
                    if let AppEvent::Window(_, message) = event {
                        match message {
                            WindowMessage::FinalizeTabRecordings(TabRecordingClose::Tab(tab)) => {
                                assert_eq!(tab, TabId(3));
                                assert!(pending_close.replace(message).is_none());
                            }
                            WindowMessage::FinalizeTabRecordings(_) => {
                                panic!("the rejected target must not start recording finalization");
                            }
                            WindowMessage::CancelTabClosures(ref rejected) => {
                                assert_eq!(rejected, &[id]);
                                source.handle_message(message).unwrap();
                            }
                            _ => {}
                        }
                    }
                }
                assert!(pending_close.is_some());
            }

            if close_neighbor {
                let neighbor = TabId(2);
                let source = app.windows.get_mut(&origin.id).unwrap();
                source.input.closing_tabs.insert(neighbor);
                source
                    .render
                    .event_tx
                    .send(crate::renderer::RenderEvent::CloseTab(neighbor))
                    .unwrap();
                source_renderer.drain_render_events();
                for event in source_events.try_iter() {
                    if let AppEvent::Window(
                        _,
                        message @ (WindowMessage::FinalizeTabRecordings(_)
                        | WindowMessage::FinalizeRecordingsBeforeClose { .. }),
                    ) = event
                    {
                        source.handle_message(message).unwrap();
                    }
                }
                source_renderer.drain_render_events();
                for event in source_events.try_iter() {
                    if let AppEvent::Window(_, WindowMessage::RemoveInputEndpoint(tab)) = event {
                        source.take_input_endpoint(tab);
                    }
                }
                assert!(!source.input.endpoints.contains_key(&neighbor));
                assert!(source.input.endpoints.contains_key(&id));
            }

            let (mut owner, events) = if close_target {
                app.windows.remove(&destination.id).unwrap();
                app.recover_transfers_to(destination);
                app.running_renderers.remove(&destination);
                target_renderer.drain_transfers();
                assert!(target_events.try_recv().is_err());
                source_renderer.drain_transfers();
                (origin, &source_events)
            } else {
                target_renderer.drain_transfers();
                (destination, &target_events)
            };
            assert!(events.try_iter().any(|event| matches!(event,
                AppEvent::Window(_, WindowMessage::TabAttached(tab_id)) if tab_id == id)));
            if startup != Some(WorkerStopsBeforeAcknowledgment) {
                app.finish_tab_attach(owner, id);
            }
            let startup_failed = startup.is_some_and(|startup| startup != Presents);
            if startup == Some(Presents) {
                assert_eq!(source_renderer.pending_departures_for_test(), 1);
                app.windows
                    .get_mut(&destination.id)
                    .unwrap()
                    .startup
                    .launch_presented = true;
                app.window_presented(destination);
            } else if let Some(startup) = startup {
                assert_eq!(source_renderer.pending_departures_for_test(), 1);
                let target = app.windows.get_mut(&destination.id).unwrap();
                match startup {
                    SurfaceLost => {
                        let result = target.handle_message(WindowMessage::UseSoftwareRenderer);
                        assert!(result.is_err());
                        app.close_window(destination.id, result);
                    }
                    FrameFailures => {
                        target.startup.present_failures = crate::window_host::MAX_PRESENT_FAILURES;
                        app.recover_unpresented_moves();
                    }
                    WorkerStops | WorkerStopsBeforeAcknowledgment => {}
                    Presents => unreachable!(),
                }
                drop(target_renderer);
                app.renderer_stopped(destination, Err("test renderer stopped"));
                assert!(!app.windows.contains_key(&destination.id));
                source_renderer.drain_transfers();
                assert!(source_events.try_iter().any(|event| matches!(event,
                    AppEvent::Window(_, WindowMessage::TabAttached(tab_id)) if tab_id == id)));
                owner = origin;
                app.finish_tab_attach(owner, id);
            }
            source_renderer.drain_transfers();

            assert!(app.pending_moves.is_empty());
            assert_eq!(source_renderer.pending_departures_for_test(), 0);
            assert_eq!(
                app.windows[&origin.id].input.endpoints.contains_key(&id),
                close_target || startup_failed
            );
            let owner = app.windows.get_mut(&owner.id).unwrap();
            assert_eq!(owner.input.active_tab, Some(original_active));
            let launch =
                crate::window_host::input::launch_from_endpoint(&owner.input.endpoints[&id], None);
            assert_eq!(launch.prepare().unwrap().umask, Some(0o077));
            if close_target {
                assert_eq!(
                    owner.render.input_state.lock().tab_order,
                    [TabId(2), id, TabId(3)]
                );
            }
            assert!(Arc::ptr_eq(
                &route.view.lock().renderer,
                &owner.render.thread_handle
            ));
            owner
                .input
                .endpoints
                .get_mut(&id)
                .unwrap()
                .writer
                .write(b"retained")
                .unwrap();
            assert_eq!(
                read_pty_until(&mut reader, b"retained", timeout),
                b"retained"
            );
            if let Some(close) = pending_close {
                assert!(owner.input.closing_tabs.contains(&TabId(3)));
                assert!(run_local_action(owner, Action::NextTab, original_active));
                assert_eq!(owner.input.active_tab, Some(id));
                owner.handle_message(close).unwrap();
                source_renderer.drain_render_events();
                for event in source_events.try_iter() {
                    if let AppEvent::Window(_, message) = event {
                        owner.handle_message(message).unwrap();
                    }
                }
                assert!(!owner.input.endpoints.contains_key(&TabId(3)));
                assert_eq!(
                    owner.render.input_state.lock().tab_order,
                    [original_active, id]
                );
            }
            app.windows.clear();
            app.running_renderers.clear();
        }
    }
}

use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use config41::config_snapshot;
use renderer41::TabId;
use term41::split::SplitAxis;
use view41::ViewId;

#[cfg(test)]
use super::RenderHost;
use super::SessionState;
use super::grid;
use super::grid::update_terminal_cell_dimensions;
use crate::session;
use crate::session::LaunchFailure;
use crate::session::SessionSpawn;
use crate::session::SessionSpawnGuard;
use crate::session::run_guarded_spawn;
use crate::split_state::TabInsertPosition;
#[cfg(test)]
use crate::window_host::CloseMessage;
use crate::window_host::TabLifecycleMessage;
use crate::window_host::WindowMessage;

/// Where a newly opened tab is placed in the tab bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NewTabPlacement {
    #[default]
    End,
    After(TabId),
}

/// Destination for an asynchronously spawned terminal session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabLaunchTarget {
    NewTab(NewTabPlacement),
    SplitPane(ViewId, SplitAxis),
}

struct QueuedTabLaunch {
    launch: session::SessionLaunch,
    focus_request: u64,
    target: TabLaunchTarget,
}

#[derive(Default)]
pub(super) struct TabLaunches {
    queued: VecDeque<QueuedTabLaunch>,
    pending: Option<PendingTabLaunch>,
    last_unhandled_failure: Option<u64>,
}

impl TabLaunches {
    pub(super) fn has_pending(&self) -> bool {
        self.pending.is_some() || !self.queued.is_empty() || self.last_unhandled_failure.is_some()
    }
}

const TAB_LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);
const TAB_SETUP_TIMED_OUT: &str = "tab setup timed out";
const MAX_TAB_LAUNCH_WORKERS: usize = 8;
static TAB_LAUNCH_WORKERS: runtime41::BoundedSlots =
    runtime41::BoundedSlots::new(MAX_TAB_LAUNCH_WORKERS);

pub(crate) fn tab_launch_cleanup_pending() -> bool {
    TAB_LAUNCH_WORKERS.has_active()
}

fn acquire_tab_launch_worker(
    workers: &runtime41::BoundedSlots
) -> std::io::Result<runtime41::SlotPermit<'_>> {
    workers
        .try_acquire()
        .ok_or_else(|| std::io::Error::other("too many tab setups are still running"))
}

struct PendingTabLaunch {
    focus_request: u64,
    target: TabLaunchTarget,
    start: SessionSpawnGuard,
    result: mpsc::Receiver<(Instant, Result<session::Session, LaunchFailure>)>,
}

fn spawn_tab_launch_worker(
    worker: runtime41::SlotPermit<'static>,
    focus_request: u64,
    target: TabLaunchTarget,
    deadline: Instant,
    wake: Arc<term41::RenderWake>,
    prepare: impl FnOnce(&SessionSpawn) -> Result<session::Session, LaunchFailure> + Send + 'static,
) -> std::io::Result<PendingTabLaunch> {
    let (finished, result) = mpsc::sync_channel(1);
    let start = SessionSpawnGuard::new(deadline);
    let spawn = start.spawn.clone();
    runtime41::spawn_blocking(move || {
        let Some(result) = run_guarded_spawn(&spawn, deadline, || prepare(&spawn)) else {
            return;
        };
        let finished_at = Instant::now();
        if finished_at < deadline && finished.send((finished_at, result)).is_ok() {
            drop(worker);
            wake.notify();
        }
    })?;
    Ok(PendingTabLaunch {
        focus_request,
        target,
        start,
        result,
    })
}

impl SessionState {
    pub(super) fn enqueue_tab_launch(
        &mut self,
        launch: &session::SessionLaunch,
        focus_request: u64,
        target: TabLaunchTarget,
    ) {
        if self.tab_launches.queued.len() < 128 {
            self.tab_launches.queued.push_back(QueuedTabLaunch {
                launch: launch.clone(),
                focus_request,
                target,
            });
        } else {
            self.report_tab_launch_failure(
                focus_request,
                LaunchFailure::NotStarted("too many pending tabs".into()),
            );
        }
    }

    pub(super) fn can_advance_tab_launches(&self) -> bool {
        !self.close.recordings_pending() && !self.close.quit_pending()
    }

    pub(super) fn tab_launch_wait(&self) -> Option<Duration> {
        let pending = self.tab_launches.pending.as_ref()?;
        self.can_advance_tab_launches().then(|| {
            pending
                .start
                .deadline
                .saturating_duration_since(Instant::now())
        })
    }

    pub(super) fn advance_tab_launches(&mut self) {
        if let Some(pending) = &self.tab_launches.pending {
            let result = match pending.result.try_recv() {
                Ok((finished_at, result)) if finished_at < pending.start.deadline => result,
                Err(mpsc::TryRecvError::Empty) if Instant::now() < pending.start.deadline => return,
                Err(mpsc::TryRecvError::Disconnected)
                    if Instant::now() < pending.start.deadline =>
                {
                    Err(LaunchFailure::classify(
                        "tab setup worker stopped".into(),
                        pending.start.spawn.cancel(),
                    ))
                }
                _ => Err(LaunchFailure::classify(
                    TAB_SETUP_TIMED_OUT.into(),
                    pending.start.spawn.cancel(),
                )),
            };
            let focus_request = pending.focus_request;
            let target = pending.target;
            self.tab_launches.pending.take();
            match result {
                Ok(session) => self.install_new_tab(session, focus_request, target),
                Err(error) => self.report_tab_launch_failure(focus_request, error),
            }
        }
        while let Some(queued) = self.tab_launches.queued.pop_front() {
            match self.start_tab_launch(queued.launch, queued.focus_request, queued.target) {
                Ok(pending) => {
                    self.tab_launches.pending = Some(pending);
                    break;
                }
                Err(error) => self.report_tab_launch_failure(
                    queued.focus_request,
                    LaunchFailure::NotStarted(error.to_string()),
                ),
            }
        }
    }

    fn report_tab_launch_failure(
        &mut self,
        focus_request: u64,
        error: LaunchFailure,
    ) {
        let tab_id = self.active_tab().map(|tab| tab.id);
        // The window thread replays queued opens before acknowledging each
        // failure. Acknowledging the latest report also covers earlier ones.
        self.tab_launches.last_unhandled_failure = Some(focus_request);
        self.proxy
            .send_event(WindowMessage::Tab(TabLifecycleMessage::LaunchFailed {
                focus_request,
                tab_id,
                error,
            }));
    }

    pub(super) fn finish_tab_launch_failure(
        &mut self,
        focus_request: u64,
    ) {
        if self.tab_launches.last_unhandled_failure == Some(focus_request) {
            self.tab_launches.last_unhandled_failure = None;
            if self.startup_complete {
                self.exit_if_no_tabs_or_launches();
            }
        }
    }

    fn initial_split_grid(
        &self,
        target: ViewId,
        axis: SplitAxis,
    ) -> Option<(u32, u32)> {
        let content_rect = self.active_content_rect()?;
        let constraints = self.layout_constraints();
        let target_rect = self
            .splits
            .layout_for_pane(target, content_rect, constraints)
            .pane_rect(target)
            .unwrap_or(content_rect);
        let (width, height) = match axis {
            SplitAxis::Horizontal => (
                target_rect.width.saturating_sub(constraints.divider_px) / 2,
                target_rect.height,
            ),
            SplitAxis::Vertical => (
                target_rect.width,
                target_rect.height.saturating_sub(constraints.divider_px) / 2,
            ),
        };
        Some(view41::view_grid_dimensions(
            &self.font_system,
            self.config.gutter,
            (width, height),
        ))
    }

    fn start_tab_launch(
        &self,
        launch: session::SessionLaunch,
        focus_request: u64,
        target: TabLaunchTarget,
    ) -> std::io::Result<PendingTabLaunch> {
        let worker = acquire_tab_launch_worker(&TAB_LAUNCH_WORKERS)?;
        let deadline = Instant::now() + TAB_LAUNCH_TIMEOUT;
        let id = session::next_view_id();
        let grid = match target {
            TabLaunchTarget::SplitPane(pane, axis) if self.splits.contains_pane(pane) => {
                self.initial_split_grid(pane, axis)
            }
            _ => self.current_window_grid_size(),
        };
        let (cols, rows) = grid.unwrap_or_else(|| config41::WindowDimensions::default().grid());
        let mut session_config = self.config.clone();
        let configured_editor = session_config.command_editor.enabled;
        let runtime_editor = self.input_state.lock().command_editor_config.enabled;
        let launch_directory = self.launch_directory.clone();
        let resize_epoch = grid
            .filter(|_| matches!(target, TabLaunchTarget::NewTab(_)))
            .map(|_| self.window_resize_epoch);
        let fonts = self.font_system.fork();
        let wake = self.render_thread_handle.clone();
        let events = self.proxy.event_sender();
        spawn_tab_launch_worker(
            worker,
            focus_request,
            target,
            deadline,
            wake.clone(),
            move |spawn| {
                let launch = launch
                    .prepare()
                    .map_err(|error| LaunchFailure::NotStarted(error.to_string()))?;
                let cwd = launch.cwd.or_else(|| {
                    launch_directory.filter(|dir| session::usable_launch_directory(dir))
                });
                session::reconcile_pty_launch_config(&mut session_config);
                // A local toggle survives until a config reload changes the
                // configured value.
                if session_config.command_editor.enabled == configured_editor {
                    session_config.command_editor.enabled = runtime_editor;
                }
                session::spawn_session_before(
                    session::SessionRequest {
                        id,
                        cols,
                        rows,
                        cwd,
                        command: None,
                        environment: launch.environment,
                        umask: launch.umask,
                        window_sync_epoch: resize_epoch,
                    },
                    &session_config,
                    &fonts,
                    wake,
                    events,
                    spawn,
                    deadline,
                )
                .map_err(LaunchFailure::from_pty_error)
            },
        )
    }

    pub(super) fn install_new_tab(
        &mut self,
        session: session::Session,
        focus_request: u64,
        target: TabLaunchTarget,
    ) {
        let id = session.tab.id;
        let latest = config_snapshot();
        grid::apply_tab_settings(&session.tab, &latest, latest.allows_scrollback_trim());
        let first_tab = self.tabs.is_empty();
        let requested_focus = {
            let state = self.input_state.lock();
            state.tab_focus_generation == focus_request
        };
        let active = first_tab || requested_focus;
        let split_target = match target {
            TabLaunchTarget::SplitPane(pane, axis) => Some((pane, axis)),
            TabLaunchTarget::NewTab(_) => None,
        };
        let previous_focus = split_target
            .filter(|(target, _)| !self.has_uncommitted_attachment(*target))
            .and_then(|(target, _)| self.splits.tab_for_pane(target))
            .map(crate::split_state::SplitTab::focused_pane);
        let split_installed = split_target.is_some_and(|(target, axis)| {
            !self.has_uncommitted_attachment(target) && self.splits.split_pane(target, axis, id)
        });
        if !split_installed {
            let position = match target {
                TabLaunchTarget::NewTab(NewTabPlacement::After(anchor)) => {
                    TabInsertPosition::After(anchor)
                }
                TabLaunchTarget::NewTab(NewTabPlacement::End) | TabLaunchTarget::SplitPane(..) => {
                    TabInsertPosition::End
                }
            };
            self.splits
                .add_single_tab_at(session::next_tab_id(), id, position);
        }
        if active {
            self.active_tab_id = id;
            self.splits.focus_pane(id);
        } else if split_installed && let Some(previous) = previous_focus {
            // Keep the target tab's existing focused pane when this launch no
            // longer owns focus, even if the user switched to another tab.
            self.splits.focus_pane(previous);
        }
        let in_active_tab =
            self.splits.tab_id_for_pane(self.active_tab_id) == self.splits.tab_id_for_pane(id);
        if (!active && !in_active_tab) || self.current_window_grid_size().is_none() {
            update_terminal_cell_dimensions(&session.tab, &self.font_system);
        }
        self.tabs.push(session.tab);
        if active || in_active_tab {
            self.reconcile_active_tab_grid();
        } else {
            self.sync_pane_host_resize_permissions();
            self.sync_input_state();
        }

        // The window thread installs the input endpoint and sets visibility
        // before the child can query its new terminal.
        self.proxy
            .send_event(WindowMessage::Tab(TabLifecycleMessage::Open {
                focus_request,
                tab_id: id,
                endpoint: Box::new(session.endpoint),
                start_terminal: session.start_terminal,
            }));
        // The older launch can replace the departed tab while a newer
        // focus request is unresolved. Publish the fallback after its endpoint.
        if first_tab && !requested_focus {
            self.sync_active_input_tab();
        }
    }
}

#[cfg(test)]
mod tests {
    use config41::Config;
    #[cfg(unix)]
    use config41::keybindings::Action;
    use font41::FontSystem;

    use super::*;
    #[cfg(unix)]
    use crate::renderer::RenderEvent;
    use crate::window_host::ViewId;

    #[cfg(all(test, unix))]
    #[test]
    fn a_slow_new_tab_does_not_override_a_newer_tab_selection() {
        use winit::event::Ime;
        use winit::event::WindowEvent;

        use crate::renderer::test_support::connect_renderer;
        use crate::renderer::test_support::deliver_window_messages;
        use crate::renderer::test_support::test_tab_pty;
        use crate::window_host::headless_host;
        use crate::window_host::read_pty_until;

        for selection_reaches_renderer_first in [true, false] {
            let (mut window, messages) = headless_host();
            let [original, selected, opened] = [ViewId(1), ViewId(2), ViewId(3)];
            let mut renderer = connect_renderer(&mut window, original);
            let timeout = Duration::from_secs(5);
            let make_ready_tab = |id| {
                let (tab, endpoint, mut reader) =
                    test_tab_pty(id, "stty raw -echo; printf ready; exec cat");
                assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
                (tab, endpoint, reader)
            };
            let (original_tab, original_endpoint, _original_reader) = make_ready_tab(original);
            let (selected_tab, selected_endpoint, mut selected_reader) = make_ready_tab(selected);
            window.input.endpoints.insert(original, original_endpoint);
            window.input.endpoints.insert(selected, selected_endpoint);
            renderer.accept_startup_tabs(vec![original_tab, selected_tab]);
            deliver_window_messages(&mut window, &messages);
            assert_eq!(window.input.active_tab, Some(original));

            assert!(crate::window_host::run_local_action(
                &mut window,
                Action::NewTab,
                original
            ));
            window.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
            let event = renderer.session.event_rx.try_recv().unwrap();
            renderer.handle_render_event(&event);
            let focus_request = renderer
                .session
                .tab_launches
                .queued
                .pop_front()
                .unwrap()
                .focus_request;
            let (finish, result) = mpsc::channel();
            renderer.session.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                target: TabLaunchTarget::NewTab(NewTabPlacement::End),
                start: SessionSpawnGuard::new(Instant::now() + TAB_LAUNCH_TIMEOUT),
                result,
            });

            assert!(crate::window_host::run_local_action(
                &mut window,
                Action::NextTab,
                original
            ));
            assert_eq!(window.input.active_tab, Some(selected));
            if selection_reaches_renderer_first {
                renderer.drain_render_events();
                deliver_window_messages(&mut window, &messages);
            }

            let (tab, endpoint, mut opened_reader) = make_ready_tab(opened);
            let (started, start) = mpsc::channel();
            finish
                .send((
                    Instant::now(),
                    Ok(session::Session {
                        tab,
                        endpoint,
                        start_terminal: crate::session::PendingTerminalWorker::for_test(
                            crate::session::TestTerminalStart::Notify(started),
                        ),
                    }),
                ))
                .unwrap();
            renderer.session.advance_tab_launches();
            assert_eq!(
                renderer.session.active_tab_id,
                if selection_reaches_renderer_first {
                    selected
                } else {
                    original
                }
            );
            deliver_window_messages(&mut window, &messages);
            assert_eq!(window.input.active_tab, Some(selected));
            start.try_recv().unwrap();

            renderer.drain_render_events();
            deliver_window_messages(&mut window, &messages);
            assert_eq!(renderer.session.active_tab_id, selected);
            assert_eq!(window.input.active_tab, Some(selected));
            assert!(window.input.pending_tab_focus.is_none());
            let expected_order = {
                let state = window.render.input_state.lock();
                [original, selected, opened].map(|view| state.splits.tab_id_for_pane(view).unwrap())
            };
            assert_eq!(window.render.input_state.lock().tab_order, expected_order);
            window.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);
            window
                .input
                .endpoints
                .get_mut(&opened)
                .unwrap()
                .writer
                .write(b"|")
                .unwrap();
            assert_eq!(read_pty_until(&mut opened_reader, b"|", timeout), b"|");
            assert_eq!(
                read_pty_until(&mut selected_reader, b"fresh", timeout),
                b"fresh"
            );
        }
    }

    #[cfg(all(test, unix))]
    #[test]
    fn last_shell_exit_waits_for_new_tab_launch_but_explicit_close_does_not() {
        use crate::app_events::AppEvent;
        use crate::renderer::test_support::connect_renderer;
        use crate::renderer::test_support::test_tab_pty;
        use crate::window_host::headless_host;
        for (outcome, late) in [
            (Some(true), false),
            (Some(true), true),
            (Some(false), false),
            (None, false),
        ] {
            let (mut window, messages) = headless_host();
            let [original, replacement] = [ViewId(1), ViewId(2)];
            let mut renderer = connect_renderer(&mut window, original);
            let (tab, _endpoint, _) = test_tab_pty(original, "exec cat");
            let route = tab.route.clone();
            route.exited.store(true, Ordering::Release);
            route
                .output_end
                .set(terminal41::TerminalOutputEnd::Pty(
                    pty_pipe41::PtyOutputEnd::Eof,
                ))
                .unwrap();
            renderer.session.tabs.push(tab);

            renderer.handle_render_event(&RenderEvent::SpawnNewTab {
                launch: Default::default(),
                focus_request: 0,
                placement: NewTabPlacement::End,
            });
            renderer.drain_child_exit_notifications();
            assert!(!route.reported_exit.load(Ordering::Acquire));
            assert!(messages.try_recv().is_err());

            let focus_request = renderer
                .session
                .tab_launches
                .queued
                .pop_front()
                .unwrap()
                .focus_request;
            let (finish, result) = mpsc::channel();
            let spawn = Arc::new(SessionSpawn::default());
            renderer.session.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                target: TabLaunchTarget::NewTab(NewTabPlacement::End),
                start: SessionSpawnGuard {
                    deadline: Instant::now() + TAB_LAUNCH_TIMEOUT,
                    spawn: spawn.clone(),
                },
                result,
            });
            renderer.drain_child_exit_notifications();
            assert!(!route.reported_exit.load(Ordering::Acquire));
            assert!(messages.try_recv().is_err());

            if let Some(succeeded) = outcome {
                let deadline = Instant::now();
                renderer
                    .session
                    .tab_launches
                    .pending
                    .as_mut()
                    .unwrap()
                    .start
                    .deadline = deadline;
                let finished_at = if late {
                    deadline
                } else {
                    deadline - Duration::from_millis(1)
                };
                finish
                    .send((
                        finished_at,
                        if succeeded {
                            let (tab, endpoint, _) = test_tab_pty(replacement, "exec cat");
                            Ok(session::Session {
                                tab,
                                endpoint,
                                start_terminal: crate::session::PendingTerminalWorker::for_test(
                                    crate::session::TestTerminalStart::Ready,
                                ),
                            })
                        } else {
                            Err(LaunchFailure::NotStarted("test launch failure".into()))
                        },
                    ))
                    .unwrap();
                renderer.drain_render_events();
                renderer.drain_child_exit_notifications();
                assert!(!renderer.session.should_exit);
                if succeeded && !late {
                    assert!(route.reported_exit.load(Ordering::Acquire));
                    assert_eq!(renderer.session.tabs.len(), 1);
                    assert_eq!(renderer.session.active_tab_id, replacement);
                    assert!(messages.try_iter().all(|message| !matches!(
                        message,
                        AppEvent::Window(
                            _,
                            WindowMessage::Close(CloseMessage::FinalizeWindowRecordings { .. })
                        )
                    )));
                    continue;
                }
                assert!(!route.reported_exit.load(Ordering::Acquire));
                let AppEvent::Window(
                    _,
                    failure @ WindowMessage::Tab(TabLifecycleMessage::LaunchFailed { .. }),
                ) = messages.try_recv().unwrap()
                else {
                    panic!("expected a tab launch failure");
                };
                assert!(matches!(
                    &failure,
                    WindowMessage::Tab(TabLifecycleMessage::LaunchFailed { error, .. })
                        if (error.to_string() == TAB_SETUP_TIMED_OUT) == late
                ));
                window.handle_message(failure).unwrap();
                renderer.drain_render_events();
                renderer.drain_child_exit_notifications();
                assert!(route.reported_exit.load(Ordering::Acquire));
            } else {
                window
                    .render
                    .event_tx
                    .send(RenderEvent::Action(
                        crate::window_host::RenderAction::CloseWindow,
                    ))
                    .unwrap();
                renderer.drain_render_events();
            }
            assert!(matches!(
                messages.try_recv(),
                Ok(AppEvent::Window(_, WindowMessage::Close(CloseMessage::FinalizeWindowRecordings { tabs })))
                    if tabs == [original]
            ));
            window
                .render
                .event_tx
                .send(RenderEvent::CloseWindowAfterRecordings(vec![original]))
                .unwrap();
            renderer.drain_render_events();
            assert!(renderer.session.should_exit);
            drop(renderer);
            assert!(
                spawn
                    .check_running(Instant::now() + TAB_LAUNCH_TIMEOUT)
                    .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn detaching_the_last_tab_waits_for_the_replacement_launch() {
        use crate::app_events::AppEvent;
        use crate::renderer::test_support::connect_renderer;
        use crate::renderer::test_support::deliver_window_messages;
        use crate::renderer::test_support::test_tab_pty;
        use crate::tab_transfer::TabTransfer;
        use crate::window_host::headless_host;

        for (succeeds, focus_request) in [(true, 0), (true, 1), (false, 0)] {
            let (mut window, messages) = headless_host();
            let [original, replacement] = [ViewId(1), ViewId(2)];
            let mut renderer = connect_renderer(&mut window, original);
            let (tab, _endpoint, _reader) = test_tab_pty(original, "exec cat");
            #[cfg(feature = "hardware-accelerated")]
            let mut painted_rows = {
                assert!(
                    !renderer
                        .hardware
                        .can_present_empty_window(&renderer.session)
                );
                let mut rows = renderer41::row_cache::SnapshotRows::default();
                rows.update(original, tab.snapshot_output.lock().read());
                assert!(!rows.rows().is_empty());
                renderer.session.input_state.lock().last_presented_tab = Some(original);
                renderer.hardware.last_rendered_tab_id = Some(original);
                renderer.hardware.terminal_area_suspended = true;
                rows
            };
            renderer.accept_startup_tabs(vec![tab]);
            let (finish, result) = mpsc::channel();
            renderer.session.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                target: TabLaunchTarget::NewTab(NewTabPlacement::End),
                start: SessionSpawnGuard::new(Instant::now() + TAB_LAUNCH_TIMEOUT),
                result,
            });

            let original_tab = renderer.session.splits.tab_id_for_pane(original).unwrap();
            for transfer in [TabTransfer::Detach(original_tab), TabTransfer::FinishDetach] {
                window.render.transfer_tx.send(transfer).unwrap();
            }
            assert!(renderer.session_tick());
            assert!(renderer.session.tabs.is_empty());
            assert_eq!(renderer.session.pending_departures, 0);

            #[cfg(feature = "hardware-accelerated")]
            {
                assert!(
                    renderer
                        .hardware
                        .can_present_empty_window(&renderer.session)
                );
                let snapshot =
                    crate::renderer::frame_prep::empty_window_snapshot(&renderer.session.config);
                assert!(matches!(
                    painted_rows.update(original, &snapshot),
                    renderer41::row_cache::RowChanges::Reset
                ));
                assert!(painted_rows.rows().is_empty());
                assert!(snapshot.cursor.is_none());
                assert!(snapshot.status_line_row.is_none());
                renderer
                    .hardware
                    .record_empty_presentation(&renderer.session);
                assert!(
                    renderer
                        .session
                        .input_state
                        .lock()
                        .last_presented_tab
                        .is_none()
                );
                assert!(renderer.hardware.last_rendered_tab_id.is_none());
                assert!(!renderer.hardware.terminal_area_suspended);
                assert!(renderer.session.tab_launches.pending.is_some());
            }

            let result = if succeeds {
                let (tab, endpoint, _) = test_tab_pty(replacement, "exec cat");
                Ok(session::Session {
                    tab,
                    endpoint,
                    start_terminal: crate::session::PendingTerminalWorker::for_test(
                        crate::session::TestTerminalStart::Ready,
                    ),
                })
            } else {
                Err(LaunchFailure::NotStarted("test launch failure".into()))
            };
            finish.send((Instant::now(), result)).unwrap();
            assert!(renderer.session_tick());
            if succeeds {
                assert_eq!(renderer.session.active_tab_id, replacement);
                assert!(messages.try_iter().any(|message| matches!(
                    message,
                    AppEvent::Window(_, WindowMessage::Tab(TabLifecycleMessage::Open { tab_id, .. }))
                        if tab_id == replacement
                )));
            } else {
                deliver_window_messages(&mut window, &messages);
                assert!(!renderer.session_tick());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_last_worker_keeps_the_window_open_until_queued_replacements_finish() {
        use crate::renderer::test_support::connect_renderer;
        use crate::renderer::test_support::deliver_window_messages;
        use crate::renderer::test_support::test_tab_pty;
        use crate::window_host::headless_host;
        use crate::window_host::run_local_action;

        let queue_launch = |renderer: &mut RenderHost| {
            let event @ RenderEvent::SpawnNewTab { .. } =
                renderer.session.event_rx.try_recv().unwrap()
            else {
                panic!("expected a replacement launch");
            };
            renderer.handle_render_event(&event);
            let focus_request = renderer
                .session
                .tab_launches
                .queued
                .pop_front()
                .unwrap()
                .focus_request;
            let (finish, result) = mpsc::channel();
            renderer.session.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                target: TabLaunchTarget::NewTab(NewTabPlacement::End),
                start: SessionSpawnGuard::new(Instant::now() + TAB_LAUNCH_TIMEOUT),
                result,
            });
            finish
        };
        for succeeds in [true, false] {
            let (mut window, messages) = headless_host();
            let [failed, replacement] = [ViewId(1), ViewId(2)];
            let mut renderer = connect_renderer(&mut window, failed);
            renderer.accept_startup_tabs(Vec::new());
            assert!(run_local_action(&mut window, Action::NewTab, failed));
            let finish = queue_launch(&mut renderer);
            assert!(run_local_action(&mut window, Action::NewTab, failed));
            if succeeds {
                assert!(run_local_action(&mut window, Action::NewTab, failed));
            }
            let (tab, endpoint, _reader) = test_tab_pty(failed, "exec cat");
            finish
                .send((
                    Instant::now(),
                    Ok(session::Session {
                        tab,
                        endpoint,
                        start_terminal: crate::session::PendingTerminalWorker::for_test(
                            crate::session::TestTerminalStart::Unavailable,
                        ),
                    }),
                ))
                .unwrap();
            assert!(renderer.session_tick());
            deliver_window_messages(&mut window, &messages);

            let finish = queue_launch(&mut renderer);
            let fail_replacement = || {
                finish
                    .send((
                        Instant::now(),
                        Err(LaunchFailure::NotStarted("setup failed".into())),
                    ))
                    .unwrap();
            };
            if succeeds {
                // The renderer can finish a quick replacement before it
                // receives the separate event that removes the failed tab.
                fail_replacement();
                renderer.session.advance_tab_launches();
            }
            assert!(renderer.session_tick());
            deliver_window_messages(&mut window, &messages);
            assert!(renderer.session.tabs.is_empty());
            assert!(!window.input.endpoints.contains_key(&failed));

            if succeeds {
                let finish = queue_launch(&mut renderer);
                let (tab, endpoint, _reader) = test_tab_pty(replacement, "exec cat");
                finish
                    .send((
                        Instant::now(),
                        Ok(session::Session {
                            tab,
                            endpoint,
                            start_terminal: crate::session::PendingTerminalWorker::for_test(
                                crate::session::TestTerminalStart::Ready,
                            ),
                        }),
                    ))
                    .unwrap();
                assert!(renderer.session_tick());
                deliver_window_messages(&mut window, &messages);
                assert_eq!(renderer.session.active_tab_id, replacement);
                assert_eq!(window.input.active_tab, Some(replacement));
            } else {
                fail_replacement();
                assert!(renderer.session_tick());
                deliver_window_messages(&mut window, &messages);
                assert!(!renderer.session_tick());
                assert!(window.input.active_tab.is_none());
            }
            assert!(window.input.new_tab_input.is_none());
        }
    }

    #[cfg(test)]
    #[test]
    fn stalled_tab_launch_releases_the_slot_without_releasing_the_worker() {
        use crate::app_events::AppEvent;
        use crate::window_host::headless_host;

        static WORKERS: runtime41::BoundedSlots =
            runtime41::BoundedSlots::new(MAX_TAB_LAUNCH_WORKERS);
        let (window, messages) = headless_host();
        let mut renderer = RenderHost::new(
            mpsc::channel().1,
            mpsc::channel().1,
            Default::default(),
            window.render.event_proxy.clone(),
            FontSystem::new(None, 16.0, 1),
            Config::default(),
            window.render.input_state.clone(),
            Default::default(),
            ViewId(1),
            None,
        );
        let (started, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (checked, cancellation) = mpsc::channel();
        let deadline = Instant::now() + TAB_LAUNCH_TIMEOUT;
        renderer.session.tab_launches.pending = Some(
            spawn_tab_launch_worker(
                acquire_tab_launch_worker(&WORKERS).unwrap(),
                7,
                TabLaunchTarget::NewTab(NewTabPlacement::End),
                deadline,
                Default::default(),
                move |spawn| {
                    started.send(()).unwrap();
                    blocked.recv().unwrap();
                    checked.send(spawn.begin(deadline)).unwrap();
                    Err(LaunchFailure::NotStarted("late result".into()))
                },
            )
            .unwrap(),
        );
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            renderer
                .session
                .tab_launch_wait()
                .is_some_and(|wait| !wait.is_zero())
        );
        renderer.session.advance_tab_launches();
        assert!(messages.try_recv().is_err());

        let pending = renderer.session.tab_launches.pending.as_mut().unwrap();
        pending.start.deadline = Instant::now();
        assert_eq!(renderer.session.tab_launch_wait(), Some(Duration::ZERO));
        renderer.session.advance_tab_launches();
        assert!(renderer.session.tab_launches.pending.is_none());
        assert!(matches!(
            messages.try_recv().unwrap(),
            AppEvent::Window(_, WindowMessage::Tab(TabLifecycleMessage::LaunchFailed {
                focus_request: 7, error: LaunchFailure::NotStarted(message), ..
            })) if message == TAB_SETUP_TIMED_OUT
        ));
        let permits: Vec<_> = (1..MAX_TAB_LAUNCH_WORKERS)
            .map(|_| acquire_tab_launch_worker(&WORKERS).unwrap())
            .collect();
        assert!(acquire_tab_launch_worker(&WORKERS).is_err());
        drop(permits);
        assert!(WORKERS.has_active());
        release.send(()).unwrap();
        assert_eq!(
            cancellation
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Interrupted
        );
        assert!(messages.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_tab_launch_that_times_out_after_spawn_warns_and_drops_the_late_session() {
        use crate::app_events::AppEvent;
        use crate::renderer::test_support::connect_renderer;
        use crate::renderer::test_support::test_tab_pty;
        use crate::window_host::headless_host;

        static WORKERS: runtime41::BoundedSlots =
            runtime41::BoundedSlots::new(MAX_TAB_LAUNCH_WORKERS);
        let (mut window, messages) = headless_host();
        let id = ViewId(1);
        let mut renderer = connect_renderer(&mut window, id);
        let (started, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (late, discarded) = mpsc::channel::<()>();
        let deadline = Instant::now() + TAB_LAUNCH_TIMEOUT;
        let mut pending = spawn_tab_launch_worker(
            acquire_tab_launch_worker(&WORKERS).unwrap(),
            7,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
            deadline,
            Default::default(),
            move |spawn| {
                spawn.begin(deadline).unwrap();
                let (tab, endpoint, _reader) = test_tab_pty(id, "exec cat");
                started.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(session::Session {
                    tab,
                    endpoint,
                    start_terminal: crate::session::PendingTerminalWorker::for_test(
                        crate::session::TestTerminalStart::Notify(late),
                    ),
                })
            },
        )
        .unwrap();
        let timeout = Duration::from_secs(5);
        running.recv_timeout(timeout).unwrap();
        pending.start.deadline = Instant::now();
        renderer.session.tab_launches.pending = Some(pending);
        renderer.session.advance_tab_launches();
        assert!(renderer.session.tab_launches.pending.is_none());
        let AppEvent::Window(
            _,
            failure @ WindowMessage::Tab(TabLifecycleMessage::LaunchFailed { .. }),
        ) = messages.try_recv().unwrap()
        else {
            panic!("expected a tab launch failure");
        };
        assert!(matches!(
            &failure,
            WindowMessage::Tab(TabLifecycleMessage::LaunchFailed {
                focus_request: 7, error: LaunchFailure::PossiblyStarted(message), ..
            }) if message == TAB_SETUP_TIMED_OUT
        ));
        window.handle_message(failure).unwrap();
        assert!(
            window
                .render
                .input_state
                .lock()
                .toast
                .as_ref()
                .unwrap()
                .text
                .contains("Check its effects before retrying")
        );
        release.send(()).unwrap();
        assert_eq!(
            discarded.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        renderer.session.advance_tab_launches();
        assert!(renderer.session.tabs.is_empty());
        assert!(messages.try_recv().is_err());
    }

    #[cfg(test)]
    #[test]
    fn software_renderer_wakes_for_a_tab_launch_timeout_without_a_worker_reply() {
        use crate::app_events::AppEvent;
        use crate::window_host::headless_host;

        let (window, messages) = headless_host();
        let (events, incoming) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let proxy = window.render.event_proxy.clone();
        let input_state = window.render.input_state.clone();
        let thread_handle = window.render.thread_handle.clone();
        let render_thread = std::thread::spawn(move || {
            let mut renderer = RenderHost::new(
                incoming,
                mpsc::channel().1,
                Default::default(),
                proxy,
                FontSystem::new(None, 16.0, 1),
                Config::default(),
                input_state,
                thread_handle,
                ViewId(1),
                None,
            );
            renderer.session.tab_launches.pending = Some(PendingTabLaunch {
                focus_request: 7,
                target: TabLaunchTarget::NewTab(NewTabPlacement::End),
                start: SessionSpawnGuard::new(Instant::now() + Duration::from_millis(20)),
                result,
            });
            renderer.run_software_frames();
        });
        let until = Instant::now() + Duration::from_secs(5);
        let received = loop {
            match messages.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(AppEvent::Window(
                    _,
                    WindowMessage::Tab(TabLifecycleMessage::LaunchFailed {
                        focus_request: 7,
                        error,
                        ..
                    }),
                )) => {
                    break matches!(error, LaunchFailure::NotStarted(message) if message == TAB_SETUP_TIMED_OUT);
                }
                Ok(_) => continue,
                Err(_) => break false,
            }
        };
        drop(events);
        render_thread.thread().unpark();
        render_thread.join().unwrap();
        drop(finished);
        assert!(received);
    }

    #[cfg(all(test, unix))]
    #[test]
    fn new_tabs_install_hooks_after_enabling_the_command_editor_at_runtime() {
        let (mut window, events) = crate::window_host::headless_host();
        let id = ViewId(1);
        let mut config = Config::default();
        config.shell_integration.hooks = false;
        config.command_editor.enabled = false;
        std::sync::Arc::make_mut(&mut window.render.input_state.lock().command_editor_config)
            .enabled = false;
        let mut renderer = RenderHost::new(
            mpsc::channel().1,
            mpsc::channel().1,
            Default::default(),
            window.render.event_proxy.clone(),
            FontSystem::new(None, 16.0, 1),
            config,
            window.render.input_state.clone(),
            Default::default(),
            id,
            None,
        );
        crate::window_host::run_local_action(&mut window, Action::ToggleCommandEditor, id);
        let home = tempfile::tempdir().unwrap();
        let pending = renderer
            .session
            .start_tab_launch(
                session::SessionLaunch {
                    environment: Some(
                        vec![
                            ("SHELL".into(), "/bin/bash".into()),
                            ("HOME".into(), home.path().as_os_str().to_owned()),
                            ("PATH".into(), "/usr/bin:/bin".into()),
                        ]
                        .into(),
                    ),
                    umask: Some(0o077),
                    ..Default::default()
                },
                0,
                TabLaunchTarget::NewTab(NewTabPlacement::End),
            )
            .unwrap();
        let (_, session) = pending.result.recv_timeout(Duration::from_secs(5)).unwrap();
        let session = session.unwrap();
        let id = session.tab.id;
        renderer.session.install_new_tab(
            session,
            pending.focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );
        assert_eq!(renderer.session.active_tab_id, id);
        let endpoint = events
            .try_iter()
            .find_map(|event| match event {
                crate::app_events::AppEvent::Window(
                    _,
                    WindowMessage::Tab(TabLifecycleMessage::Open { endpoint, .. }),
                ) => Some(endpoint),
                _ => None,
            })
            .expect("new tab input endpoint");
        assert_eq!(endpoint.shell_editor.shell, Some(hooks41::Shell::Bash));
        assert_eq!(endpoint.launch.umask, Some(0o077));
    }

    #[cfg(all(test, unix))]
    #[test]
    fn install_new_tab_after_places_tab_right_of_anchor_even_when_inactive() {
        use crate::renderer::test_support::connect_renderer;
        use crate::renderer::test_support::deliver_window_messages;
        use crate::renderer::test_support::test_tab_pty;
        use crate::window_host::headless_host;

        let (mut window, messages) = headless_host();
        let [view_a, view_b, view_c, view_d, view_e] =
            [ViewId(1), ViewId(2), ViewId(3), ViewId(4), ViewId(5)];
        let [tab_a, tab_b, tab_c, missing_tab] = [
            session::next_tab_id(),
            session::next_tab_id(),
            session::next_tab_id(),
            session::next_tab_id(),
        ];
        let mut renderer = connect_renderer(&mut window, view_a);
        let (t_a, ep_a, _r_a) = test_tab_pty(view_a, "exec cat");
        let (t_b, ep_b, _r_b) = test_tab_pty(view_b, "exec cat");
        let (t_c, ep_c, _r_c) = test_tab_pty(view_c, "exec cat");
        window.input.endpoints.insert(view_a, ep_a);
        window.input.endpoints.insert(view_b, ep_b);
        window.input.endpoints.insert(view_c, ep_c);
        renderer.accept_startup_tabs_with_ids(vec![(tab_a, t_a), (tab_b, t_b), (tab_c, t_c)]);
        deliver_window_messages(&mut window, &messages);

        // Select tab_c so tab_a is inactive when opening a tab to the right of
        // tab_a.
        crate::window_host::select_input_tab(&mut window, tab_c);
        renderer.drain_render_events();
        deliver_window_messages(&mut window, &messages);
        assert_eq!(renderer.session.active_tab_id, view_c);

        let (t_d, ep_d, _r_d) = test_tab_pty(view_d, "exec cat");
        let focus_request = renderer.session.input_state.lock().tab_focus_generation;
        renderer.session.install_new_tab(
            session::Session {
                tab: t_d,
                endpoint: ep_d,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            },
            focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::After(tab_a)),
        );
        let tab_d = renderer.session.splits.tab_id_for_pane(view_d).unwrap();
        assert_eq!(
            renderer.session.splits.tab_ids(),
            vec![tab_a, tab_d, tab_b, tab_c]
        );
        assert_eq!(
            window.render.input_state.lock().tab_order,
            vec![tab_a, tab_d, tab_b, tab_c]
        );
        assert_eq!(renderer.session.active_tab_id, view_d);

        // If the anchor tab is no longer present, the new tab appends to the
        // end.
        let (t_e, ep_e, _r_e) = test_tab_pty(view_e, "exec cat");
        renderer.session.install_new_tab(
            session::Session {
                tab: t_e,
                endpoint: ep_e,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Ready,
                ),
            },
            focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::After(missing_tab)),
        );
        let tab_e = renderer.session.splits.tab_id_for_pane(view_e).unwrap();
        assert_eq!(
            renderer.session.splits.tab_ids(),
            vec![tab_a, tab_d, tab_b, tab_c, tab_e]
        );
        assert_eq!(
            window.render.input_state.lock().tab_order,
            vec![tab_a, tab_d, tab_b, tab_c, tab_e]
        );
    }
}

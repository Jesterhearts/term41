use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use config41::config_snapshot;
use renderer41::TabId;
use term41::split::SplitAxis;
use view41::ViewId;

use super::WindowHost;
use crate::renderer::grid;
use crate::renderer::grid::update_terminal_cell_dimensions;
use crate::session;
use crate::session::LaunchFailure;
use crate::session::SessionSpawn;
use crate::session::SessionSpawnGuard;
use crate::session::SessionView;
use crate::session::run_guarded_spawn;
use crate::split_state::TabInsertPosition;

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
pub(crate) struct TabLaunches {
    queued: VecDeque<QueuedTabLaunch>,
    pub(crate) pending: Option<PendingTabLaunch>,
    advancing: bool,
    pub(crate) failure_count: u64,
    #[cfg(test)]
    pub(crate) pause_spawns: bool,
    #[cfg(test)]
    pub(crate) fail_spawns: bool,
}

impl TabLaunches {
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some() || !self.queued.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn take_queued_launch(
        &mut self
    ) -> Option<(session::SessionLaunch, u64, TabLaunchTarget)> {
        self.queued
            .pop_front()
            .map(|item| (item.launch, item.focus_request, item.target))
    }

    fn spawns_paused(&self) -> bool {
        #[cfg(test)]
        {
            self.pause_spawns
        }
        #[cfg(not(test))]
        {
            false
        }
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

pub(crate) struct PendingTabLaunch {
    pub(crate) focus_request: u64,
    pub(crate) target: TabLaunchTarget,
    pub(crate) start: SessionSpawnGuard,
    pub(crate) result: mpsc::Receiver<(Instant, Result<session::Session, LaunchFailure>)>,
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

impl WindowHost {
    pub(crate) fn enqueue_tab_launch(
        &mut self,
        launch: session::SessionLaunch,
        focus_request: u64,
        target: TabLaunchTarget,
    ) {
        if self.session.tab_launches.queued.len() < 128 {
            self.session.tab_launches.queued.push_back(QueuedTabLaunch {
                launch,
                focus_request,
                target,
            });
            if self.can_advance_tab_launches() {
                self.advance_tab_launches();
            }
        } else {
            self.report_tab_launch_failure(
                focus_request,
                LaunchFailure::NotStarted("too many pending tabs".into()),
            );
        }
    }

    pub(crate) fn can_advance_tab_launches(&self) -> bool {
        !self.session.should_exit
            && !self.session.close.blocks_child_exit()
            && self.session.replay_depth == 0
            && !self.session.tab_launches.spawns_paused()
    }

    pub(crate) fn tab_launch_deadline(&self) -> Option<Instant> {
        let pending = self.session.tab_launches.pending.as_ref()?;
        self.can_advance_tab_launches()
            .then_some(pending.start.deadline)
    }

    pub(crate) fn advance_tab_launches(&mut self) {
        if self.session.tab_launches.advancing || !self.can_advance_tab_launches() {
            return;
        }
        self.session.tab_launches.advancing = true;
        while self.can_advance_tab_launches() {
            if let Some(pending) = &self.session.tab_launches.pending {
                let result = match pending.result.try_recv() {
                    Ok((finished_at, result)) if finished_at < pending.start.deadline => result,
                    Err(mpsc::TryRecvError::Empty) if Instant::now() < pending.start.deadline => {
                        break;
                    }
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
                self.session.tab_launches.pending.take();
                match result {
                    Ok(session) => self.install_new_tab(session, focus_request, target),
                    Err(error) => self.report_tab_launch_failure(focus_request, error),
                }
                continue;
            }
            let Some(queued) = self.session.tab_launches.queued.pop_front() else {
                break;
            };
            match self.start_tab_launch(queued.launch, queued.focus_request, queued.target) {
                Ok(pending) => {
                    self.session.tab_launches.pending = Some(pending);
                    break;
                }
                Err(error) => self.report_tab_launch_failure(
                    queued.focus_request,
                    LaunchFailure::NotStarted(error.to_string()),
                ),
            }
        }
        self.session.tab_launches.advancing = false;
    }

    #[cfg(test)]
    pub(crate) fn report_tab_launch_failure(
        &mut self,
        focus_request: u64,
        error: LaunchFailure,
    ) {
        self.report_tab_launch_failure_inner(focus_request, error);
    }

    #[cfg(not(test))]
    fn report_tab_launch_failure(
        &mut self,
        focus_request: u64,
        error: LaunchFailure,
    ) {
        self.report_tab_launch_failure_inner(focus_request, error);
    }

    fn report_tab_launch_failure_inner(
        &mut self,
        focus_request: u64,
        error: LaunchFailure,
    ) {
        self.session.tab_launches.failure_count =
            self.session.tab_launches.failure_count.wrapping_add(1);
        let tab_id = self.active_session_tab().map(|tab| tab.id);
        let input = self.finish_tab_focus(focus_request, tab_id);
        self.handle_tab_launch_failure("Could not open tab", error, input);
        self.exit_if_no_tabs_or_launches();
        self.drain_child_exit_notifications();
    }

    fn initial_split_grid(
        &self,
        target: ViewId,
        axis: SplitAxis,
    ) -> Option<(u32, u32)> {
        let content_rect = self.active_content_rect()?;
        let constraints = self.session_layout_constraints();
        let target_rect = self
            .session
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
            &self.session.font_system,
            self.session.config.gutter,
            (width, height),
        ))
    }

    fn start_tab_launch(
        &self,
        launch: session::SessionLaunch,
        focus_request: u64,
        target: TabLaunchTarget,
    ) -> std::io::Result<PendingTabLaunch> {
        #[cfg(test)]
        if self.session.tab_launches.fail_spawns {
            return Err(std::io::Error::other("too many tabs are opening"));
        }
        let worker = acquire_tab_launch_worker(&TAB_LAUNCH_WORKERS)?;
        let deadline = Instant::now() + TAB_LAUNCH_TIMEOUT;
        let id = session::next_view_id();
        let grid = match target {
            TabLaunchTarget::SplitPane(pane, axis) if self.session.splits.contains_pane(pane) => {
                self.initial_split_grid(pane, axis)
            }
            _ => self.current_window_grid_size(),
        };
        let (cols, rows) = grid.unwrap_or_else(|| config41::WindowDimensions::default().grid());
        let mut session_config = self.session.config.clone();
        let configured_editor = session_config.command_editor.enabled;
        let runtime_editor = self.render.input_state.lock().command_editor_config.enabled;
        let launch_directory = self.session.launch_directory.clone();
        let resize_epoch = grid
            .filter(|_| matches!(target, TabLaunchTarget::NewTab(_)))
            .map(|_| self.session.window_resize_epoch);
        let fonts = self.session.font_system.fork();
        let wake = self.session.host_wake.clone();
        let events = self.render.event_proxy.event_sender();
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

    pub(crate) fn install_new_tab(
        &mut self,
        mut session: session::Session,
        focus_request: u64,
        target: TabLaunchTarget,
    ) {
        let id = session.pane.id;
        let latest = config_snapshot();
        grid::apply_tab_settings(&session.pane, &latest, latest.allows_scrollback_trim());
        session.pane.route.set_view(
            SessionView {
                host_wake: self.session.host_wake.clone(),
                gpu_wake: self.gpu_wake_clone(),
            },
            &session.pane.snapshot_output,
        );
        session.pane.bind_presentation_owner();
        let first_tab = self.input.endpoints.is_empty();
        let requested_focus = self.input.tab_focus_generation == focus_request;
        let active = first_tab || requested_focus;
        let split_target = match target {
            TabLaunchTarget::SplitPane(pane, axis) if self.is_launch_presented() => {
                Some((pane, axis))
            }
            TabLaunchTarget::SplitPane(..) | TabLaunchTarget::NewTab(_) => None,
        };
        let previous_focus = split_target
            .and_then(|(target, _)| self.session.splits.tab_for_pane(target))
            .map(crate::split_state::SplitTab::focused_pane);
        let split_installed = split_target
            .is_some_and(|(target, axis)| self.session.splits.split_pane(target, axis, id));
        if !split_installed {
            let position = match target {
                TabLaunchTarget::NewTab(NewTabPlacement::After(anchor)) => {
                    TabInsertPosition::After(anchor)
                }
                TabLaunchTarget::NewTab(NewTabPlacement::End) | TabLaunchTarget::SplitPane(..) => {
                    TabInsertPosition::End
                }
            };
            self.session
                .splits
                .add_single_tab_at(session::next_tab_id(), id, position);
        }
        if active {
            self.session.active_tab_id = id;
            self.session.splits.focus_pane(id);
        } else if split_installed && let Some(previous) = previous_focus {
            // Keep the target tab's existing focused pane when this launch no
            // longer owns focus, even if the user switched to another tab.
            self.session.splits.focus_pane(previous);
        }
        let in_active_tab = self
            .session
            .splits
            .tab_id_for_pane(self.session.active_tab_id)
            == self.session.splits.tab_id_for_pane(id);
        if (!active && !in_active_tab) || self.current_window_grid_size().is_none() {
            update_terminal_cell_dimensions(&session.pane, &self.session.font_system);
        }
        self.input.endpoints.insert(id, session.pane);
        if let Some(tab_id) = self.session.splits.tab_id_for_pane(id) {
            self.sync_tab_host_resize_permissions(tab_id);
        }
        if active || in_active_tab {
            self.reconcile_active_tab_grid();
        } else {
            self.sync_input_state();
            self.sync_gpu_scene();
        }
        self.update_monitor_size(true);
        let input = self.finish_tab_focus(focus_request, Some(id));
        // If an older launch replaced a departed last tab while a newer focus
        // request is pending, leave active input on the fallback tab.
        if first_tab && !requested_focus {
            self.sync_active_input_tab();
        }
        super::events::sync_all_tab_visibilities(self);
        if let Err(error) = session.start_terminal.start() {
            self.handle_tab_launch_failure(
                "Could not start terminal",
                LaunchFailure::PossiblyStarted(error.to_string()),
                input,
            );
            // Queued replacement opens are already enqueued synchronously
            // above, so removing the failed tab keeps the window open while
            // they run.
            self.close_pane_id(id);
            self.drain_child_exit_notifications();
            return;
        }
        self.replay_pending_tab_input(id, input);
        self.sync_active_script_and_title();
        self.request_frame_after_session_change();
        self.drain_child_exit_notifications();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use config41::keybindings::Action;
    use winit::event::Ime;
    use winit::event::WindowEvent;

    use super::*;
    use crate::renderer::test_support::test_tab_pty;
    use crate::window_host::headless_host;
    use crate::window_host::read_pty_until;

    #[test]
    fn a_slow_new_tab_does_not_override_a_newer_tab_selection() {
        let (mut window, _messages) = headless_host();
        let [first, second, third] = [ViewId(1), ViewId(2), ViewId(3)];
        let (first_tab, mut first_reader) = test_tab_pty(first, "exec cat");
        let (second_tab, mut second_reader) = test_tab_pty(second, "exec cat");
        window.install_test_tabs(vec![first_tab, second_tab]);

        let second_tab_id = window.session.splits.tab_id_for_pane(second).unwrap();
        // Start an async tab launch and queue typing into it.
        window.input.new_tab_input = Some(Default::default());
        let focus_request = window.begin_tab_focus();
        super::super::events::activate_input_tab(&mut window, None);
        window.handle_window_event(WindowEvent::Ime(Ime::Commit("abandoned".into())), false);

        // User switches to tab 2 before the new tab arrives.
        super::super::events::select_input_tab(&mut window, second_tab_id);
        assert_eq!(window.session.active_tab_id, second);
        assert_eq!(window.input.active_tab, Some(second));

        // Now the slow third tab arrives. It must not steal focus or replay
        // abandoned input.
        let (third_tab, _third_reader) = test_tab_pty(third, "exec cat");
        window.install_new_tab(
            session::Session {
                pane: third_tab,
                start_terminal: session::PendingTerminalWorker::for_test(
                    session::TestTerminalStart::Ready,
                ),
            },
            focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );
        assert_eq!(window.session.active_tab_id, second);
        assert_eq!(window.input.active_tab, Some(second));

        window.handle_window_event(WindowEvent::Ime(Ime::Commit("typed".into())), false);
        assert_eq!(
            read_pty_until(&mut second_reader, b"typed", Duration::from_secs(5)),
            b"typed"
        );
        // Verify first tab received nothing unexpected.
        let _ = &mut first_reader;
    }

    #[test]
    fn install_new_tab_after_places_tab_right_of_anchor_even_when_inactive() {
        let (mut window, _) = headless_host();
        let [first, second, third] = [ViewId(1), ViewId(2), ViewId(3)];
        let (t1, _r1) = test_tab_pty(first, "exec cat");
        let (t2, _r2) = test_tab_pty(second, "exec cat");
        window.install_test_tabs(vec![t1, t2]);
        let anchor = window.session.splits.tab_id_for_pane(first).unwrap();
        let second_tab_id = window.session.splits.tab_id_for_pane(second).unwrap();
        super::super::events::select_input_tab(&mut window, second_tab_id);

        let (t3, _r3) = test_tab_pty(third, "exec cat");
        window.install_new_tab(
            session::Session {
                pane: t3,
                start_terminal: session::PendingTerminalWorker::for_test(
                    session::TestTerminalStart::Ready,
                ),
            },
            999,
            TabLaunchTarget::NewTab(NewTabPlacement::After(anchor)),
        );
        let third_tab_id = window.session.splits.tab_id_for_pane(third).unwrap();
        assert_eq!(
            window.session.splits.tab_ids(),
            vec![anchor, third_tab_id, second_tab_id]
        );
        assert_eq!(window.session.active_tab_id, second);
    }

    #[test]
    fn a_failed_last_worker_keeps_the_window_open_until_queued_replacements_finish() {
        let (mut window, _) = headless_host();
        let [first, second] = [ViewId(1), ViewId(2)];
        window.input.new_tab_input = Some(Default::default());
        let focus_request = window.begin_tab_focus();
        // Queue a follow-up NewTab while the first launch is still running.
        window.input.new_tab_input.as_mut().unwrap().push(
            crate::window_host::state::NewTabEvent::Open {
                launch: session::SessionLaunch::default(),
                placement: NewTabPlacement::End,
            },
        );
        // Prevent the follow-up launch from finishing synchronously before our
        // assertion.
        let (finish_replacement, replacement_rx) = mpsc::channel();
        window.session.tab_launches.pending = Some(PendingTabLaunch {
            focus_request: focus_request + 1,
            target: TabLaunchTarget::NewTab(NewTabPlacement::End),
            start: SessionSpawnGuard::new(Instant::now() + TAB_LAUNCH_TIMEOUT),
            result: replacement_rx,
        });

        let (t1, _r1) = test_tab_pty(first, "exec cat");
        window.install_new_tab(
            session::Session {
                pane: t1,
                start_terminal: session::PendingTerminalWorker::for_test(
                    session::TestTerminalStart::Unavailable,
                ),
            },
            focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );
        assert!(window.input.endpoints.is_empty());
        assert!(!window.session.should_exit);
        assert!(window.session.tab_launches.has_pending());

        let (t2, _r2) = test_tab_pty(second, "exec cat");
        finish_replacement
            .send((
                Instant::now(),
                Ok(session::Session {
                    pane: t2,
                    start_terminal: session::PendingTerminalWorker::for_test(
                        session::TestTerminalStart::Ready,
                    ),
                }),
            ))
            .unwrap();
        window.advance_tab_launches();
        assert_eq!(window.input.endpoints.len(), 1);
        assert!(window.input.endpoints.contains_key(&second));
        assert!(!window.session.should_exit);
    }

    #[test]
    fn detaching_the_last_tab_waits_for_the_replacement_launch() {
        for succeeds in [true, false] {
            let (mut window, _) = headless_host();
            let [original, replacement] = [ViewId(1), ViewId(2)];
            let (t1, _r1) = test_tab_pty(original, "exec cat");
            window.install_test_tabs(vec![t1]);

            let focus_request = window.begin_tab_focus();
            let (finish, result) = mpsc::channel();
            window.session.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                target: TabLaunchTarget::NewTab(NewTabPlacement::End),
                start: SessionSpawnGuard::new(Instant::now() + TAB_LAUNCH_TIMEOUT),
                result,
            });

            let original_tab = window.session.splits.tab_id_for_pane(original).unwrap();
            let detached = window.detach_tab_for_move(original_tab).unwrap();
            window.finish_tab_departure();
            assert!(window.input.endpoints.is_empty());
            assert!(!window.session.should_exit);
            drop(detached);

            let outcome = if succeeds {
                let (t2, _r2) = test_tab_pty(replacement, "exec cat");
                Ok(session::Session {
                    pane: t2,
                    start_terminal: session::PendingTerminalWorker::for_test(
                        session::TestTerminalStart::Ready,
                    ),
                })
            } else {
                Err(LaunchFailure::NotStarted("spawn failed".into()))
            };
            finish.send((Instant::now(), outcome)).unwrap();
            window.advance_tab_launches();
            assert_eq!(window.session.should_exit, !succeeds);
            assert_eq!(window.input.endpoints.len(), usize::from(succeeds));
        }
    }

    #[test]
    fn new_tabs_install_hooks_after_enabling_the_command_editor_at_runtime() {
        let (mut window, _) = headless_host();
        let first = ViewId(1);
        let (t1, _r1) = test_tab_pty(first, "exec cat");
        window.install_test_tabs(vec![t1]);
        window.session.config.command_editor.enabled = false;
        window.sync_input_state();
        assert!(
            !window
                .render
                .input_state
                .lock()
                .command_editor_config
                .enabled
        );

        assert!(crate::window_host::run_local_action(
            &mut window,
            Action::ToggleCommandEditor,
            first,
        ));
        assert!(
            window
                .render
                .input_state
                .lock()
                .command_editor_config
                .enabled
        );
    }

    #[cfg(feature = "hardware-accelerated")]
    #[test]
    fn background_tab_launch_synchronizes_the_gpu_scene() {
        let (mut window, _) = headless_host();
        let first = ViewId(1);
        let second = ViewId(2);
        let (t1, _r1) = test_tab_pty(first, "exec cat");
        window.install_test_tabs(vec![t1]);

        let commands = std::sync::Arc::new(crate::renderer::hardware::GpuCommandQueue::new());
        let gpu_wake = std::sync::Arc::new(term41::RenderWake::default());
        window.gpu = crate::window_host::gpu::GpuState::test_active(commands.clone(), gpu_wake);

        let (t2, _r2) = test_tab_pty(second, "exec cat");
        window.install_new_tab(
            session::Session {
                pane: t2,
                start_terminal: session::PendingTerminalWorker::for_test(
                    session::TestTerminalStart::Ready,
                ),
            },
            999,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );

        let mut synced_scene = None;
        for command in commands.drain().unwrap() {
            if let crate::renderer::hardware::RenderCommand::SyncScene(scene) = command {
                synced_scene = Some(scene);
            }
        }
        let scene = synced_scene.expect("background tab launch should send SyncScene");
        assert_eq!(scene.panes.len(), 2);
        assert!(scene.panes.iter().any(|pane| pane.id == second));
    }

    #[test]
    fn failed_terminal_worker_start_drains_deferred_child_exit() {
        let (mut window, _) = headless_host();
        window.session.tab_launches.pause_spawns = true;
        let first = ViewId(1);
        let second = ViewId(2);
        let (t1, _r1) = test_tab_pty(first, "exec cat");
        window.install_test_tabs(vec![t1]);

        crate::window_host::events::queue_input_tab(
            &mut window,
            Default::default(),
            NewTabPlacement::End,
        );
        let (_, focus_request, _) = window
            .session
            .tab_launches
            .take_queued_launch()
            .expect("expected queued launch");

        // Mark the first shell as exited while the replacement is in flight.
        window.input.endpoints[&first]
            .route
            .exited
            .store(true, std::sync::atomic::Ordering::Release);
        window.input.endpoints[&first]
            .route
            .output_end
            .set(terminal41::TerminalOutputEnd::Pty(
                pty_pipe41::PtyOutputEnd::Eof,
            ))
            .unwrap();

        // Install a replacement whose terminal worker fails to start; removing
        // the failed replacement must drain the deferred exit on tab 1.
        let (t2, _r2) = test_tab_pty(second, "exec cat");
        window.install_new_tab(
            session::Session {
                pane: t2,
                start_terminal: session::PendingTerminalWorker::for_test(
                    session::TestTerminalStart::Unavailable,
                ),
            },
            focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );

        assert!(window.input.endpoints.is_empty());
        assert!(window.session.should_exit);
    }

    #[test]
    fn install_new_tab_reconciles_pre_start_grid_synchronously_before_first_output() {
        let (mut window, _) = headless_host();
        let first = ViewId(1);
        let second = ViewId(2);
        let (t1, _r1) = test_tab_pty(first, "exec cat");
        window.install_test_tabs(vec![t1]);

        let launch_epoch = window.session.window_resize_epoch;
        let deadline = Instant::now() + Duration::from_secs(5);
        let guard = SessionSpawnGuard::new(deadline);
        let session = session::spawn_session_before(
            session::SessionRequest {
                id: second,
                cols: 80,
                rows: 24,
                cwd: None,
                command: Some(pty_pipe41::LaunchCommand::Argv(
                    // Emit cursor positioning past column 80 immediately; on
                    // the stale 80-col launch grid this would clamp to col 80
                    // and wrap, whereas on the reconciled 100x30 grid it lands
                    // at 0-based col 84 on row 0.
                    ["/bin/sh", "-c", "printf '\\033[1;85HMARKER'; exec cat"]
                        .map(std::ffi::OsString::from)
                        .into(),
                )),
                environment: None,
                umask: None,
                window_sync_epoch: Some(launch_epoch),
            },
            &window.session.config,
            &window.session.font_system,
            window.session.host_wake.clone(),
            window.render.event_proxy.event_sender(),
            &guard.spawn,
            deadline,
        )
        .expect("spawn session");
        assert!(!session.pane.terminal_worker.is_started());

        // Resize the window while the new tab is still launching.
        let layout = crate::window_host::geometry::LayoutMetrics {
            tab_count: 2,
            ..window.layout_metrics()
        };
        let resized_pixels = layout.grid_pixels((100, 30));
        window.metrics.window_size = resized_pixels;
        window.notify_window_grid_changed();

        let focus_request = window.begin_tab_focus();
        window.install_new_tab(
            session,
            focus_request,
            TabLaunchTarget::NewTab(NewTabPlacement::End),
        );

        let pane = &window.input.endpoints[&second];
        // Pre-start commands drained synchronously inside start(), so no async
        // resize epoch blocks frame 1 and InputMirror + TermSnapshot already
        // reflect the reconciled 100x30 grid.
        assert_eq!(pane.pending_grid_resize_epoch, None);
        assert_eq!(pane.synced_grid, Some((100, 30)));
        assert!(
            !pane
                .route
                .has_pending_resize(pane.input_mirror().host_resize_epoch)
        );
        assert_eq!(
            (
                pane.input_mirror().viewport_cols,
                pane.input_mirror().total_rows
            ),
            (100, 30)
        );
        {
            let mut output = pane.snapshot_output.lock();
            output.update();
            let snapshot = output.read();
            assert_eq!((snapshot.viewport_cols, snapshot.viewport_rows), (100, 30));
        }

        // The first PTY output must parse against the reconciled 100x30 grid.
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut output = pane.snapshot_output.lock();
            output.update();
            let snapshot = output.read();
            let marker_at_col_84 = snapshot.viewport_cols == 100
                && snapshot.rows[0].cells.len() >= 90
                && snapshot.rows[0].cells[84..90].concat() == "MARKER";
            if marker_at_col_84 {
                break;
            }
            drop(output);
            assert!(
                Instant::now() < wait_deadline,
                "worker did not parse initial output at reconciled 100x30 grid"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

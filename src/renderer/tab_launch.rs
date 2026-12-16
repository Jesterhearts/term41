use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use config41::config;

use super::RenderHost;
use super::grid;
use super::grid::update_terminal_cell_dimensions;
use crate::INITIAL_COLS;
use crate::INITIAL_ROWS;
use crate::session;
use crate::window_host::WindowMessage;

#[derive(Default)]
pub(super) struct TabLaunches {
    queued: VecDeque<(session::SessionLaunch, u64)>,
    pending: Option<PendingTabLaunch>,
    last_unhandled_failure: Option<u64>,
}

impl TabLaunches {
    pub(super) fn has_pending(&self) -> bool {
        self.pending.is_some() || !self.queued.is_empty() || self.last_unhandled_failure.is_some()
    }
}

const TAB_LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TAB_LAUNCH_WORKERS: usize = 8;
static TAB_LAUNCH_WORKERS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn tab_launch_cleanup_pending() -> bool {
    TAB_LAUNCH_WORKERS.load(Ordering::Acquire) != 0
}

struct TabLaunchWorker<'a>(&'a AtomicUsize);

impl<'a> TabLaunchWorker<'a> {
    fn acquire(workers: &'a AtomicUsize) -> std::io::Result<Self> {
        workers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_TAB_LAUNCH_WORKERS).then_some(count + 1)
            })
            .map_err(|_| std::io::Error::other("too many tab setups are still running"))?;
        Ok(Self(workers))
    }
}

impl Drop for TabLaunchWorker<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PendingTabLaunch {
    focus_request: u64,
    deadline: Instant,
    canceled: Arc<AtomicBool>,
    result: mpsc::Receiver<(Instant, std::io::Result<session::Session>)>,
}

impl Drop for PendingTabLaunch {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
    }
}

fn spawn_tab_launch_worker(
    worker: TabLaunchWorker<'static>,
    focus_request: u64,
    deadline: Instant,
    wake: Arc<OnceLock<Thread>>,
    prepare: impl FnOnce(&dyn Fn() -> std::io::Result<()>) -> std::io::Result<session::Session>
    + Send
    + 'static,
) -> std::io::Result<PendingTabLaunch> {
    let (finished, result) = mpsc::sync_channel(1);
    let canceled = Arc::new(AtomicBool::new(false));
    let worker_canceled = canceled.clone();
    std::thread::Builder::new()
        .name("tab-session".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let check_running = || {
                    if worker_canceled.load(Ordering::Acquire) || Instant::now() >= deadline {
                        Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                    } else {
                        Ok(())
                    }
                };
                check_running()?;
                prepare(&check_running)
            }))
            .unwrap_or_else(|_| Err(std::io::Error::other("tab setup panicked")));
            let finished_at = Instant::now();
            if finished_at < deadline && !worker_canceled.load(Ordering::Acquire) {
                let _ = finished.send((finished_at, result));
                drop(worker);
                crate::unpark_thread_if_started(&wake);
            }
        })?;
    Ok(PendingTabLaunch {
        focus_request,
        deadline,
        canceled,
        result,
    })
}

impl RenderHost {
    pub(super) fn enqueue_tab_launch(
        &mut self,
        launch: &session::SessionLaunch,
        focus_request: u64,
    ) {
        if self.tab_launches.queued.len() < 128 {
            self.tab_launches
                .queued
                .push_back((launch.clone(), focus_request));
        } else {
            self.report_tab_launch_failure(
                focus_request,
                std::io::Error::other("too many pending tabs"),
            );
        }
    }

    pub(super) fn can_advance_tab_launches(&self) -> bool {
        !self.close.recordings_pending() && !self.close.quit_pending()
    }

    pub(super) fn tab_launch_wait(&self) -> Option<Duration> {
        let pending = self.tab_launches.pending.as_ref()?;
        self.can_advance_tab_launches()
            .then(|| pending.deadline.saturating_duration_since(Instant::now()))
    }

    pub(super) fn advance_tab_launches(&mut self) {
        if let Some(pending) = &self.tab_launches.pending {
            let result = match pending.result.try_recv() {
                Ok((finished_at, result)) if finished_at < pending.deadline => result,
                Err(mpsc::TryRecvError::Empty) if Instant::now() < pending.deadline => return,
                Err(mpsc::TryRecvError::Disconnected) if Instant::now() < pending.deadline => {
                    Err(std::io::Error::other("tab setup worker stopped"))
                }
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "tab setup timed out",
                )),
            };
            let focus_request = pending.focus_request;
            self.tab_launches.pending.take();
            match result {
                Ok(session) => self.install_new_tab(session, focus_request),
                Err(error) => self.report_tab_launch_failure(focus_request, error),
            }
        }
        while let Some((launch, focus_request)) = self.tab_launches.queued.pop_front() {
            match self.start_tab_launch(launch, focus_request) {
                Ok(pending) => {
                    self.tab_launches.pending = Some(pending);
                    break;
                }
                Err(error) => self.report_tab_launch_failure(focus_request, error),
            }
        }
    }

    fn report_tab_launch_failure(
        &mut self,
        focus_request: u64,
        error: std::io::Error,
    ) {
        let tab_id = self.active_tab().map(|tab| tab.id);
        // The window thread replays queued opens before acknowledging each
        // failure. Acknowledging the latest report also covers earlier ones.
        self.tab_launches.last_unhandled_failure = Some(focus_request);
        self.proxy.send_event(WindowMessage::NewInputTabFailed {
            focus_request,
            tab_id,
            error,
        });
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

    fn start_tab_launch(
        &self,
        launch: session::SessionLaunch,
        focus_request: u64,
    ) -> std::io::Result<PendingTabLaunch> {
        let worker = TabLaunchWorker::acquire(&TAB_LAUNCH_WORKERS)?;
        let deadline = Instant::now() + TAB_LAUNCH_TIMEOUT;
        let id = session::next_tab_id();
        let (cols, rows) = self
            .current_window_grid_size()
            .unwrap_or((INITIAL_COLS, INITIAL_ROWS));
        let mut session_config = self.config.clone();
        session_config.command_editor.enabled =
            self.input_state.lock().command_editor_config.enabled;
        let launch_directory = self.launch_directory.clone();
        let resize_epoch = self.window_resize_epoch;
        let fonts = self.font_system.fork();
        let wake = self.render_thread_handle.clone();
        let events = self.proxy.event_sender();
        spawn_tab_launch_worker(
            worker,
            focus_request,
            deadline,
            wake.clone(),
            move |check_running| {
                let launch = launch.prepare()?;
                check_running()?;
                session::spawn_session(
                    session::SessionRequest {
                        id,
                        cols,
                        rows,
                        cwd: launch.cwd.or(launch_directory),
                        command: None,
                        environment: launch.environment,
                        umask: launch.umask,
                        window_sync_epoch: resize_epoch,
                    },
                    &session_config,
                    &fonts,
                    wake,
                    events,
                )
            },
        )
    }

    fn install_new_tab(
        &mut self,
        session: session::Session,
        focus_request: u64,
    ) {
        let id = session.tab.id;
        let latest = config();
        grid::apply_tab_settings(&session.tab, &latest);
        update_terminal_cell_dimensions(&session.tab, &self.font_system);
        self.tabs.push(session.tab);
        let first_tab = self.tabs.len() == 1;
        let requested_focus = {
            let state = self.input_state.lock();
            let requested_focus = state.tab_focus_generation == focus_request;
            if first_tab || requested_focus {
                self.active_tab_id = id;
            }
            requested_focus
        };
        if first_tab || requested_focus {
            self.recalculate_grid_size();
        } else {
            self.sync_input_state();
        }

        // The window thread installs the input endpoint and sets visibility
        // before the child can query its new terminal.
        self.proxy.send_event(WindowMessage::OpenInputTab {
            focus_request,
            tab_id: id,
            endpoint: Box::new(session.endpoint),
            start_terminal: session.start_terminal,
        });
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
    use crate::window_host::TabId;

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
            let [original, selected, opened] = [TabId(1), TabId(2), TabId(3)];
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

            assert!(crate::window_host::input::run_local_action(
                &mut window,
                Action::NewTab,
                original
            ));
            window.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
            let event = renderer.event_rx.try_recv().unwrap();
            renderer.handle_render_event(&event);
            let (_, focus_request) = renderer.tab_launches.queued.pop_front().unwrap();
            let (finish, result) = mpsc::channel();
            renderer.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                deadline: Instant::now() + TAB_LAUNCH_TIMEOUT,
                canceled: Default::default(),
                result,
            });

            assert!(crate::window_host::input::run_local_action(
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
                        start_terminal: Box::new(move || {
                            started.send(()).unwrap();
                            Ok(())
                        }),
                    }),
                ))
                .unwrap();
            renderer.advance_tab_launches();
            assert_eq!(
                renderer.active_tab_id,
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
            assert_eq!(renderer.active_tab_id, selected);
            assert_eq!(window.input.active_tab, Some(selected));
            assert!(window.input.pending_tab_focus.is_none());
            assert_eq!(
                window.render.input_state.lock().tab_order,
                [original, selected, opened]
            );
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
        use crate::app::AppEvent;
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
            let [original, replacement] = [TabId(1), TabId(2)];
            let mut renderer = connect_renderer(&mut window, original);
            let (tab, _endpoint, _) = test_tab_pty(original, "exec cat");
            let route = tab.route.clone();
            route.exited.store(true, Ordering::Release);
            route.output_drained.store(true, Ordering::Release);
            renderer.tabs.push(tab);

            renderer.handle_render_event(&RenderEvent::SpawnNewTab(Default::default(), 0));
            renderer.drain_child_exit_notifications();
            assert!(!route.reported_exit.load(Ordering::Acquire));
            assert!(messages.try_recv().is_err());

            let (_, focus_request) = renderer.tab_launches.queued.pop_front().unwrap();
            let (finish, result) = mpsc::channel();
            let canceled = Arc::new(AtomicBool::new(false));
            renderer.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                deadline: Instant::now() + TAB_LAUNCH_TIMEOUT,
                canceled: canceled.clone(),
                result,
            });
            renderer.drain_child_exit_notifications();
            assert!(!route.reported_exit.load(Ordering::Acquire));
            assert!(messages.try_recv().is_err());

            if let Some(succeeded) = outcome {
                let deadline = Instant::now();
                renderer.tab_launches.pending.as_mut().unwrap().deadline = deadline;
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
                                start_terminal: Box::new(|| Ok(())),
                            })
                        } else {
                            Err(std::io::Error::other("test launch failure"))
                        },
                    ))
                    .unwrap();
                renderer.drain_render_events();
                renderer.drain_child_exit_notifications();
                assert!(!renderer.should_exit);
                if succeeded && !late {
                    assert!(route.reported_exit.load(Ordering::Acquire));
                    assert_eq!(renderer.tabs.len(), 1);
                    assert_eq!(renderer.active_tab_id, replacement);
                    assert!(messages.try_iter().all(|message| !matches!(
                        message,
                        AppEvent::Window(_, WindowMessage::FinalizeRecordingsBeforeClose { .. })
                    )));
                    continue;
                }
                assert!(!route.reported_exit.load(Ordering::Acquire));
                let AppEvent::Window(_, failure @ WindowMessage::NewInputTabFailed { .. }) =
                    messages.try_recv().unwrap()
                else {
                    panic!("expected a tab launch failure");
                };
                assert!(matches!(
                    &failure,
                    WindowMessage::NewInputTabFailed { error, .. }
                        if (error.kind() == std::io::ErrorKind::TimedOut) == late
                ));
                window.handle_message(failure).unwrap();
                renderer.drain_render_events();
                renderer.drain_child_exit_notifications();
                assert!(route.reported_exit.load(Ordering::Acquire));
            } else {
                window
                    .render
                    .event_tx
                    .send(RenderEvent::Action(Action::CloseWindow))
                    .unwrap();
                renderer.drain_render_events();
            }
            assert!(matches!(
                messages.try_recv(),
                Ok(AppEvent::Window(_, WindowMessage::FinalizeRecordingsBeforeClose { tabs }))
                    if tabs == [original]
            ));
            window
                .render
                .event_tx
                .send(RenderEvent::CloseWindowAfterRecordings(vec![original]))
                .unwrap();
            renderer.drain_render_events();
            assert!(renderer.should_exit);
            drop(renderer);
            assert!(canceled.load(Ordering::Acquire));
        }
    }

    #[cfg(unix)]
    #[test]
    fn detaching_the_last_tab_waits_for_the_replacement_launch() {
        use crate::app::AppEvent;
        use crate::renderer::test_support::connect_renderer;
        use crate::renderer::test_support::deliver_window_messages;
        use crate::renderer::test_support::test_tab_pty;
        use crate::window_host::TabTransfer;
        use crate::window_host::headless_host;

        for (succeeds, focus_request) in [(true, 0), (true, 1), (false, 0)] {
            let (mut window, messages) = headless_host();
            let [original, replacement] = [TabId(1), TabId(2)];
            let mut renderer = connect_renderer(&mut window, original);
            let (tab, _endpoint, _reader) = test_tab_pty(original, "exec cat");
            #[cfg(feature = "hardware-accelerated")]
            let mut painted_rows = {
                assert!(!renderer.can_present_empty_window());
                let mut rows = renderer41::row_cache::SnapshotRows::default();
                rows.update(original, tab.snapshot_output.lock().read());
                assert!(!rows.rows().is_empty());
                renderer.input_state.lock().last_presented_tab = Some(original);
                renderer.last_rendered_tab_id = Some(original);
                renderer.terminal_area_suspended = true;
                rows
            };
            renderer.accept_startup_tabs(vec![tab]);
            let (finish, result) = mpsc::channel();
            renderer.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                deadline: Instant::now() + TAB_LAUNCH_TIMEOUT,
                canceled: Default::default(),
                result,
            });

            for transfer in [TabTransfer::Detach(original), TabTransfer::FinishDetach] {
                window.render.transfer_tx.send(transfer).unwrap();
            }
            assert!(renderer.session_tick());
            assert!(renderer.tabs.is_empty());
            assert_eq!(renderer.pending_departures, 0);

            #[cfg(feature = "hardware-accelerated")]
            {
                assert!(renderer.can_present_empty_window());
                let snapshot = crate::renderer::empty_window_snapshot(&renderer.config);
                assert!(matches!(
                    painted_rows.update(original, &snapshot),
                    renderer41::row_cache::RowChanges::Reset
                ));
                assert!(painted_rows.rows().is_empty());
                assert!(snapshot.cursor.is_none());
                assert!(snapshot.status_line_row.is_none());
                renderer.record_empty_presentation();
                assert!(renderer.input_state.lock().last_presented_tab.is_none());
                assert!(renderer.last_rendered_tab_id.is_none());
                assert!(!renderer.terminal_area_suspended);
                assert!(renderer.tab_launches.pending.is_some());
            }

            let result = if succeeds {
                let (tab, endpoint, _) = test_tab_pty(replacement, "exec cat");
                Ok(session::Session {
                    tab,
                    endpoint,
                    start_terminal: Box::new(|| Ok(())),
                })
            } else {
                Err(std::io::Error::other("test launch failure"))
            };
            finish.send((Instant::now(), result)).unwrap();
            assert!(renderer.session_tick());
            if succeeds {
                assert_eq!(renderer.active_tab_id, replacement);
                assert!(messages.try_iter().any(|message| matches!(
                    message,
                    AppEvent::Window(_, WindowMessage::OpenInputTab { tab_id, .. })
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
        use crate::window_host::input::run_local_action;

        let queue_launch = |renderer: &mut RenderHost| {
            let event @ RenderEvent::SpawnNewTab(..) = renderer.event_rx.try_recv().unwrap() else {
                panic!("expected a replacement launch");
            };
            renderer.handle_render_event(&event);
            let (_, focus_request) = renderer.tab_launches.queued.pop_front().unwrap();
            let (finish, result) = mpsc::channel();
            renderer.tab_launches.pending = Some(PendingTabLaunch {
                focus_request,
                deadline: Instant::now() + TAB_LAUNCH_TIMEOUT,
                canceled: Default::default(),
                result,
            });
            finish
        };
        for succeeds in [true, false] {
            let (mut window, messages) = headless_host();
            let [failed, replacement] = [TabId(1), TabId(2)];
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
                        start_terminal: Box::new(|| {
                            Err(std::io::Error::other("worker unavailable"))
                        }),
                    }),
                ))
                .unwrap();
            assert!(renderer.session_tick());
            deliver_window_messages(&mut window, &messages);

            let finish = queue_launch(&mut renderer);
            let fail_replacement = || {
                finish
                    .send((Instant::now(), Err(std::io::Error::other("setup failed"))))
                    .unwrap();
            };
            if succeeds {
                // The renderer can finish a quick replacement before it
                // receives the separate event that removes the failed tab.
                fail_replacement();
                renderer.advance_tab_launches();
            }
            assert!(renderer.session_tick());
            deliver_window_messages(&mut window, &messages);
            assert!(renderer.tabs.is_empty());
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
                            start_terminal: Box::new(|| Ok(())),
                        }),
                    ))
                    .unwrap();
                assert!(renderer.session_tick());
                deliver_window_messages(&mut window, &messages);
                assert_eq!(renderer.active_tab_id, replacement);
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
        use crate::app::AppEvent;
        use crate::window_host::headless_host;

        static WORKERS: AtomicUsize = AtomicUsize::new(0);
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
            TabId(1),
            None,
        );
        let (started, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (checked, cancellation) = mpsc::channel();
        let deadline = Instant::now() + TAB_LAUNCH_TIMEOUT;
        renderer.tab_launches.pending = Some(
            spawn_tab_launch_worker(
                TabLaunchWorker::acquire(&WORKERS).unwrap(),
                7,
                deadline,
                Default::default(),
                move |check_running| {
                    started.send(()).unwrap();
                    blocked.recv().unwrap();
                    checked.send(check_running()).unwrap();
                    Err(std::io::Error::other("late result"))
                },
            )
            .unwrap(),
        );
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            renderer
                .tab_launch_wait()
                .is_some_and(|wait| !wait.is_zero())
        );
        renderer.advance_tab_launches();
        assert!(messages.try_recv().is_err());

        let pending = renderer.tab_launches.pending.as_mut().unwrap();
        let canceled = pending.canceled.clone();
        pending.deadline = Instant::now();
        assert_eq!(renderer.tab_launch_wait(), Some(Duration::ZERO));
        renderer.advance_tab_launches();
        assert!(renderer.tab_launches.pending.is_none());
        assert!(canceled.load(Ordering::Acquire));
        assert!(matches!(
            messages.try_recv().unwrap(),
            AppEvent::Window(_, WindowMessage::NewInputTabFailed { focus_request: 7, error, .. })
                if error.kind() == std::io::ErrorKind::TimedOut
        ));
        let permits: Vec<_> = (1..MAX_TAB_LAUNCH_WORKERS)
            .map(|_| TabLaunchWorker::acquire(&WORKERS).unwrap())
            .collect();
        assert!(TabLaunchWorker::acquire(&WORKERS).is_err());
        drop(permits);
        assert_eq!(WORKERS.load(Ordering::Acquire), 1);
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

    #[cfg(test)]
    #[test]
    fn software_renderer_wakes_for_a_tab_launch_timeout_without_a_worker_reply() {
        use crate::app::AppEvent;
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
                TabId(1),
                None,
            );
            renderer.tab_launches.pending = Some(PendingTabLaunch {
                focus_request: 7,
                deadline: Instant::now() + Duration::from_millis(20),
                canceled: Default::default(),
                result,
            });
            renderer.run_software_frames();
        });
        let until = Instant::now() + Duration::from_secs(5);
        let received = loop {
            match messages.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(AppEvent::Window(
                    _,
                    WindowMessage::NewInputTabFailed {
                        focus_request: 7,
                        error,
                        ..
                    },
                )) => {
                    break error.kind() == std::io::ErrorKind::TimedOut;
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
        let id = TabId(1);
        let mut config = Config::default();
        config.shell_integration.hooks = false;
        config.command_editor.enabled = false;
        window
            .render
            .input_state
            .lock()
            .command_editor_config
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
        crate::window_host::input::run_local_action(&mut window, Action::ToggleCommandEditor, id);
        let home = tempfile::tempdir().unwrap();
        let pending = renderer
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
            )
            .unwrap();
        let (_, session) = pending.result.recv_timeout(Duration::from_secs(5)).unwrap();
        let session = session.unwrap();
        let id = session.tab.id;
        renderer.install_new_tab(session, pending.focus_request);
        assert_eq!(renderer.active_tab_id, id);
        let endpoint = events
            .try_iter()
            .find_map(|event| match event {
                crate::app::AppEvent::Window(_, WindowMessage::OpenInputTab { endpoint, .. }) => {
                    Some(endpoint)
                }
                _ => None,
            })
            .expect("new tab input endpoint");
        assert_eq!(endpoint.hooked_shell, Some(hooks41::Shell::Bash));
        assert_eq!(endpoint.launch_umask, Some(0o077));
    }
}

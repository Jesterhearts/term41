use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use config41::Config;
use term41::split::ResizeDirection;
use term41::split::SplitAxis;
use terminal41::TerminalProcessor;
use terminal41::test_support::TestTerm;
use winit::dpi::PhysicalSize;

use super::TabId;
use super::ViewId;
use super::headless_host;
use super::session::InitialFontFit;
use super::test_support::ready_echo_pty;
use crate::app_events::AppEvent;
use crate::app_events::WindowLifecycleEvent;
use crate::output_recording::PreparedRecording;
use crate::renderer::test_support::tab_from_pty;
use crate::renderer::test_support::test_tab_pty;

#[test]
fn host_resize_is_suppressed_and_restored_for_split_panes() {
    let (mut host, _) = headless_host();
    let [left, right] = [ViewId(1), ViewId(2)];
    let (left_tab, left_ep, _left_reader) = test_tab_pty(left, "exec cat");
    let (right_tab, right_ep, _right_reader) = test_tab_pty(right, "exec cat");
    host.input.endpoints.insert(left, left_ep);

    let mut config = Config::default();
    config.feature_permissions.host_resize = true;
    host.session.config = config;
    host.install_test_tabs(vec![left_tab]);
    host.sync_pane_host_resize_permissions();
    assert!(
        host.session.tabs[0]
            .terminal
            .lock()
            .pane()
            .protocol
            .feature_permissions
            .host_resize
    );

    // Splitting suppresses host_resize on every pane in the split tab.
    let focus = host.begin_tab_focus();
    host.install_new_tab(
        crate::session::Session {
            tab: right_tab,
            endpoint: right_ep,
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        },
        focus,
        super::TabLaunchTarget::SplitPane(left, SplitAxis::Horizontal),
    );
    for tab in &host.session.tabs {
        assert!(
            !tab.terminal
                .lock()
                .pane()
                .protocol
                .feature_permissions
                .host_resize
        );
    }

    // Breaking a pane into its own tab restores host_resize on both single-pane
    // tabs.
    let new_tab_id = crate::session::next_tab_id();
    host.break_pane_to_tab_sync(right, new_tab_id);
    for tab in &host.session.tabs {
        assert!(
            tab.terminal
                .lock()
                .pane()
                .protocol
                .feature_permissions
                .host_resize
        );
    }
}

#[test]
fn split_operations_update_layout_zoom_break_and_close_synchronously() {
    let (mut host, _) = headless_host();
    let [left, right] = [ViewId(1), ViewId(2)];
    let tab_id = TabId(10);
    let (left_tab, left_ep, _left_reader) = test_tab_pty(left, "exec cat");
    let (right_tab, right_ep, _right_reader) = test_tab_pty(right, "exec cat");
    host.input.endpoints.insert(left, left_ep);
    host.input.endpoints.insert(right, right_ep);
    host.metrics.window_size = (800, 400);
    host.session.tabs = vec![left_tab, right_tab];
    host.session.splits.add_single_tab(tab_id, left, None);
    assert!(
        host.session
            .splits
            .split_pane(left, SplitAxis::Horizontal, right)
    );
    host.session.splits.focus_pane(left);
    host.session.active_tab_id = left;
    host.input.active_tab = Some(left);
    host.reconcile_active_tab_grid();

    let initial_left_width = host
        .render
        .input_state
        .lock()
        .active_split_layout
        .pane_rect(left)
        .unwrap()
        .width;
    host.resize_pane_sync(ResizeDirection::Right);
    let widened_left_width = host
        .render
        .input_state
        .lock()
        .active_split_layout
        .pane_rect(left)
        .unwrap()
        .width;
    assert!(widened_left_width > initial_left_width);

    host.equalize_panes_sync();
    let equalized_left_width = host
        .render
        .input_state
        .lock()
        .active_split_layout
        .pane_rect(left)
        .unwrap()
        .width;
    assert!((equalized_left_width as i32 - initial_left_width as i32).abs() <= 2);

    host.toggle_pane_zoom_sync();
    assert_eq!(host.render.input_state.lock().visible_panes, vec![left]);
    host.toggle_pane_zoom_sync();
    assert_eq!(
        host.render.input_state.lock().visible_panes,
        vec![left, right]
    );

    host.activate_pane_sync(right);
    let broken_tab = TabId(20);
    host.break_pane_to_tab_sync(right, broken_tab);
    assert_eq!(host.session.splits.tab_ids(), vec![tab_id, broken_tab]);
    assert_eq!(host.session.active_tab_id, right);
    assert_eq!(host.input.active_tab, Some(right));

    host.close_tab_group(broken_tab);
    assert_eq!(host.session.splits.tab_ids(), vec![tab_id]);
    assert_eq!(host.session.active_tab_id, left);
    assert_eq!(host.input.active_tab, Some(left));
}

#[test]
fn initial_font_fit_waits_for_resize_or_timeout_and_is_canceled_by_font_reload() {
    let (mut host, _) = headless_host();
    let tab_id = ViewId(1);
    let (tab, ep, _reader) = test_tab_pty(tab_id, "exec cat");
    host.input.endpoints.insert(tab_id, ep);
    host.install_test_tabs(vec![tab]);

    // Waiting for a window resize suppresses font install until a new window
    // size arrives or the deadline expires.
    let initial_size = (640, 400);
    host.metrics.window_size = initial_size;
    let future = Instant::now() + Duration::from_secs(10);
    host.session.initial_font_fit = InitialFontFit::WaitingForWindowResize {
        previous_size: initial_size,
        deadline: future,
    };
    assert!(!host.sync_loaded_font_metrics());
    assert!(matches!(
        host.session.initial_font_fit,
        InitialFontFit::WaitingForWindowResize { .. }
    ));

    // A duplicate Resized event with the original dimensions must not complete
    // the initial font fit prematurely.
    host.handle_resize(PhysicalSize::new(initial_size.0, initial_size.1));
    assert!(matches!(
        host.session.initial_font_fit,
        InitialFontFit::WaitingForWindowResize { .. }
    ));

    host.handle_resize(PhysicalSize::new(720, 420));
    assert!(matches!(
        host.session.initial_font_fit,
        InitialFontFit::Inactive
    ));

    // Timeout also completes a pending initial font fit.
    let past = Instant::now() - Duration::from_millis(1);
    host.session.initial_font_fit = InitialFontFit::WaitingForWindowResize {
        previous_size: (720, 420),
        deadline: past,
    };
    host.tick();
    assert!(matches!(
        host.session.initial_font_fit,
        InitialFontFit::Inactive
    ));

    // A font reload cancels pending initial font fitting.
    host.session.initial_font_fit = InitialFontFit::PendingDiscovery;
    let mut next = host.session.config.clone();
    next.font_size += 2.0;
    host.apply_config(next, true);
    assert!(matches!(
        host.session.initial_font_fit,
        InitialFontFit::Inactive
    ));
}

#[test]
fn config_reload_updates_detect_urls_shift_escape_and_preserves_startup_render_settings() {
    let (mut host, _) = headless_host();
    let tab_id = ViewId(1);
    let (tab, ep, _reader) = test_tab_pty(tab_id, "exec cat");
    TerminalProcessor::new().process_bytes(&mut tab.terminal.lock(), b"\x1b[?1000h\x1b[>1s");
    assert!(tab.terminal.lock().pane().modes.reports_shift_mouse());
    host.input.endpoints.insert(tab_id, ep);
    host.install_test_tabs(vec![tab]);

    let initial_opacity = host.session.config.opacity;
    let initial_vsync = host.session.config.vsync;
    let new_vsync = match initial_vsync {
        config41::VSync::Off => config41::VSync::On,
        _ => config41::VSync::Off,
    };
    let mut next = host.session.config.clone();
    next.detect_urls = false;
    next.allow_shift_escape = false;
    next.opacity = 0.5;
    next.vsync = new_vsync;
    host.apply_config(next, true);

    assert!(host.render.input_state.lock().detect_urls_disabled);
    assert!(!host.session.config.allow_shift_escape);
    assert!(
        !host.session.tabs[0]
            .terminal
            .lock()
            .pane()
            .modes
            .reports_shift_mouse()
    );
    // Restart-only render settings stay at their startup values while
    // requested_render_settings records the reloaded request.
    assert!((host.session.config.opacity - initial_opacity).abs() <= f32::EPSILON);
    assert_eq!(host.session.config.vsync, initial_vsync);
    assert!((host.session.requested_render_settings.opacity - 0.5).abs() <= f32::EPSILON);
    assert_eq!(host.session.requested_render_settings.vsync, new_vsync);
}

#[test]
fn combined_gutter_and_font_reload_keeps_scrollback() {
    let (mut host, _) = headless_host();
    let tab_id = ViewId(1);
    let mut term = TestTerm::new(40, 10, 100, 16, 8);
    for i in 0..30 {
        term.process(format!("scrollback line {i:02}\r\n").as_bytes());
    }
    let (ep, pty, _reader) = ready_echo_pty(tab_id, term.inner);
    let tab = tab_from_pty(tab_id, &ep, pty, Default::default());
    host.input.endpoints.insert(tab_id, ep);
    host.install_test_tabs(vec![tab]);
    assert!(host.session.tabs[0].terminal.lock().scroll_viewport_up(1) > 0);
    host.session.tabs[0].terminal.lock().set_viewport_offset(0);

    let mut next = host.session.config.clone();
    next.gutter = !next.gutter;
    next.font_size = 12.0;
    host.apply_config(next, false);
    assert!(host.session.tabs[0].terminal.lock().scroll_viewport_up(1) > 0);
}

#[test]
fn synchronized_output_publishes_title_metadata_and_wakes_host_before_grid_changes() {
    let (mut host, _) = headless_host();
    let tab_id = ViewId(1);
    let (tab, ep, _reader) = test_tab_pty(tab_id, "exec cat");
    let wake = host.session.host_wake.clone();
    tab.route.view.lock().host_wake = wake.clone();
    host.input.endpoints.insert(tab_id, ep);
    host.install_test_tabs(vec![tab]);
    wake.take_request();

    let (mut publisher, snapshots) =
        terminal41::terminal_snapshot_buffer(&mut host.session.tabs[0].terminal.lock());
    *host.session.tabs[0].snapshot_output.lock() = snapshots;

    let mut processor = TerminalProcessor::new();
    {
        let mut terminal = host.session.tabs[0].terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b[?2026h\x1b]2;synced-title\x07hidden");
        terminal41::publish_terminal_snapshot(&mut terminal, &mut publisher);
    }
    host.session.tabs[0]
        .route
        .notify_published_snapshot(&host.session.tabs[0].snapshot_output);
    assert!(wake.take_redraw());

    host.sync_active_script_and_title();
    let (status, _) = host.session.script_presentation.status();
    assert!(status.is_none());
}

#[test]
fn delayed_clear_leaves_a_newer_committed_wallpaper_in_place() {
    let (mut host, _) = headless_host();
    host.session.pasted_background_generation = Some(2);

    // An older clear broadcast must not erase a newer committed wallpaper.
    host.restore_configured_background(1);
    assert_eq!(host.session.pasted_background_generation, Some(2));

    // A matching or newer clear generation clears the pasted wallpaper state.
    host.restore_configured_background(2);
    assert_eq!(host.session.pasted_background_generation, None);
}

#[cfg(feature = "hardware-accelerated")]
#[test]
fn close_confirmation_and_recordings_block_gpu_startup_until_canceled() {
    let (mut host, _) = headless_host();
    let [first, second] = [ViewId(1), ViewId(2)];
    let (t1, e1, _r1) = test_tab_pty(first, "exec cat");
    let (t2, e2, _r2) = test_tab_pty(second, "exec cat");
    host.input.endpoints.insert(first, e1);
    host.input.endpoints.insert(second, e2);
    host.install_test_tabs(vec![t1, t2]);

    assert!(!host.session.close.blocks_gpu_startup());
    host.request_close_window_sync(None);
    assert!(host.session.close.blocks_gpu_startup());

    host.cancel_window_close_confirmation();
    assert!(!host.session.close.blocks_gpu_startup());
}

#[test]
fn background_snapshots_wake_for_tab_header_changes_and_resume_on_activation() {
    let (mut host, _) = headless_host();
    let [first, second] = [ViewId(1), ViewId(2)];
    let (t1, e1, _r1) = test_tab_pty(first, "exec cat");
    let (t2, e2, _r2) = test_tab_pty(second, "exec cat");
    let wake = host.session.host_wake.clone();
    t1.route.view.lock().host_wake = wake.clone();
    t2.route.view.lock().host_wake = wake.clone();
    host.input.endpoints.insert(first, e1);
    host.input.endpoints.insert(second, e2);
    host.install_test_tabs(vec![t1, t2]);
    let (mut bg_pub, bg_snap) =
        terminal41::terminal_snapshot_buffer(&mut host.session.tabs[1].terminal.lock());
    *host.session.tabs[1].snapshot_output.lock() = bg_snap;
    host.session.tabs[1]
        .route
        .set_snapshot_foreground(false, &host.session.tabs[1].snapshot_output);
    wake.take_request();

    // Plain output on a background tab does not wake the host.
    let mut processor = TerminalProcessor::new();
    {
        let mut terminal = host.session.tabs[1].terminal.lock();
        processor.process_bytes(&mut terminal, b"plain output");
        terminal41::publish_terminal_snapshot(&mut terminal, &mut bg_pub);
    }
    host.session.tabs[1]
        .route
        .notify_published_snapshot(&host.session.tabs[1].snapshot_output);
    assert!(!wake.take_redraw());

    // A tab title change on the background tab DOES wake the host.
    {
        let mut terminal = host.session.tabs[1].terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b]2;bg-title\x07");
        terminal41::publish_terminal_snapshot(&mut terminal, &mut bg_pub);
    }
    host.session.tabs[1]
        .route
        .notify_published_snapshot(&host.session.tabs[1].snapshot_output);
    assert!(wake.take_redraw());

    // Switching back to the background tab restores foreground snapshot wakes.
    host.session.tabs[1]
        .route
        .set_snapshot_foreground(true, &host.session.tabs[1].snapshot_output);
    {
        let mut terminal = host.session.tabs[1].terminal.lock();
        processor.process_bytes(&mut terminal, b"active again");
        terminal41::publish_terminal_snapshot(&mut terminal, &mut bg_pub);
    }
    host.session.tabs[1]
        .route
        .notify_published_snapshot(&host.session.tabs[1].snapshot_output);
    assert!(wake.take_redraw());
}

#[test]
fn last_child_exit_waits_for_recording_drain_before_closing_window() {
    let (mut host, events) = headless_host();
    let id = ViewId(1);
    let (ep, pty, worker) =
        super::test_support::test_running_pty(id, TestTerm::new_80x24().inner, "exec cat");
    let (writer, gate) = crate::output_recording::test_support::blocked_flush();
    let (done, finished) = std::sync::mpsc::channel();
    let recorder = ep.recorder.clone();
    recorder
        .start(
            PreparedRecording::with_test_writer("exit.rec".into(), writer).unwrap(),
            move |result| {
                let _ = done.send(result);
            },
        )
        .unwrap();
    let tab = tab_from_pty(id, &ep, pty, worker);
    host.input.endpoints.insert(id, ep);
    host.install_test_tabs(vec![tab]);

    // Begin flushing the recording as the child exits.
    recorder.finish_session(terminal41::TerminalOutputEnd::Pty(
        pty_pipe41::PtyOutputEnd::Eof,
    ));
    gate.started.recv_timeout(Duration::from_secs(5)).unwrap();
    host.session.tabs[0]
        .route
        .exited
        .store(true, Ordering::Release);
    host.session.tabs[0]
        .route
        .output_end
        .set(terminal41::TerminalOutputEnd::Pty(
            pty_pipe41::PtyOutputEnd::Eof,
        ))
        .unwrap();

    // Draining child exit notifications waits for the in-flight recording
    // flush before closing the last tab and window.
    host.drain_child_exit_notifications();
    assert!(!host.session.should_exit);
    assert!(matches!(
        host.modals.recording,
        super::RecordingModalState::Finishing(_)
    ));

    gate.release.send(Ok(())).unwrap();
    let result = finished.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(result.end.is_complete());
    super::settle_close_recording(&mut host, &result, &result.summary_message());
    assert!(host.session.tabs.is_empty());
    assert!(host.session.should_exit);
    assert!(events.try_iter().any(|event| matches!(
        event,
        AppEvent::WindowLifecycle(_, WindowLifecycleEvent::CloseWindow(Ok(())))
    )));
}

#[test]
fn last_child_exit_is_deferred_during_pending_tab_launch_and_departure() {
    let (mut host, _events) = headless_host();
    let id = ViewId(1);
    let (ep, pty, worker) =
        super::test_support::test_running_pty(id, TestTerm::new_80x24().inner, "exec cat");
    let tab = tab_from_pty(id, &ep, pty, worker);
    host.input.endpoints.insert(id, ep);
    host.install_test_tabs(vec![tab]);

    // Simulate an in-flight tab departure from this window.
    host.session.pending_departures = 1;
    host.session.tabs[0]
        .route
        .exited
        .store(true, Ordering::Release);
    host.session.tabs[0]
        .route
        .output_end
        .set(terminal41::TerminalOutputEnd::Pty(
            pty_pipe41::PtyOutputEnd::Eof,
        ))
        .unwrap();

    host.drain_child_exit_notifications();
    assert!(!host.session.should_exit);
    assert_eq!(host.session.tabs.len(), 1);
    assert!(
        !host.session.tabs[0]
            .route
            .reported_exit
            .load(Ordering::Acquire)
    );

    // Also keep the window open while a replacement launch is queued even
    // after the departure completes.
    host.session.tab_launches.pause_spawns = true;
    let launch = crate::session::SessionLaunch::default();
    let focus = host.begin_tab_focus();
    host.enqueue_tab_launch(
        launch,
        focus,
        super::TabLaunchTarget::NewTab(super::NewTabPlacement::End),
    );
    host.finish_tab_departure();
    assert!(!host.session.should_exit);
    assert_eq!(host.session.tabs.len(), 1);
    assert!(
        !host.session.tabs[0]
            .route
            .reported_exit
            .load(Ordering::Acquire)
    );

    // Once the replacement tab installs, the old exited tab closes and the
    // replacement stays open.
    let _queued = host.session.tab_launches.take_queued_launch().unwrap();
    let replacement = ViewId(2);
    let (ep2, pty2, worker2) =
        super::test_support::test_running_pty(replacement, TestTerm::new_80x24().inner, "exec cat");
    let tab2 = tab_from_pty(replacement, &ep2, pty2, worker2);
    host.install_new_tab(
        crate::session::Session {
            tab: tab2,
            endpoint: ep2,
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        },
        focus,
        super::TabLaunchTarget::NewTab(super::NewTabPlacement::End),
    );
    assert!(!host.session.should_exit);
    assert_eq!(host.session.tabs.len(), 1);
    assert_eq!(host.session.tabs[0].id, replacement);
}

#[test]
fn child_exit_is_deferred_during_close_confirmation_and_quit_review() {
    let (mut host, _events) = headless_host();
    let [first, second] = [ViewId(1), ViewId(2)];
    let (t1, e1, _r1) = test_tab_pty(first, "exec cat");
    let (t2, e2, _r2) = test_tab_pty(second, "exec cat");
    host.input.endpoints.insert(first, e1);
    host.input.endpoints.insert(second, e2);
    host.install_test_tabs(vec![t1, t2]);

    // Start close-window confirmation while both tabs are alive.
    host.request_close_window_sync(None);
    assert!(host.session.close.blocks_child_exit());

    // Now both children exit while confirmation is open. The first closes, and
    // the last remaining tab's exit stays deferred until confirmation ends.
    for tab in &host.session.tabs {
        tab.route.exited.store(true, Ordering::Release);
        tab.route
            .output_end
            .set(terminal41::TerminalOutputEnd::Pty(
                pty_pipe41::PtyOutputEnd::Eof,
            ))
            .unwrap();
    }
    host.drain_child_exit_notifications();
    assert!(!host.session.should_exit);
    assert_eq!(host.session.tabs.len(), 1);
    assert!(
        !host.session.tabs[0]
            .route
            .reported_exit
            .load(Ordering::Acquire)
    );

    // Canceling the confirmation re-drains the deferred exit and closes the
    // window instead of stranding the exited shell.
    host.cancel_window_close_confirmation();
    assert!(host.session.should_exit);
}

#[cfg(feature = "hardware-accelerated")]
#[test]
fn delayed_gpu_background_clear_carries_clear_generation_for_ordering() {
    let (mut host, _events) = headless_host();
    let commands = std::sync::Arc::new(crate::renderer::hardware::GpuCommandQueue::new());
    let wake = std::sync::Arc::new(term41::RenderWake::default());
    host.gpu = super::gpu::GpuState::test_active(commands.clone(), wake);

    host.restore_configured_background(7);

    let command = commands
        .drain()
        .unwrap()
        .pop_front()
        .expect("GPU clear should enqueue SetBackground");
    assert!(matches!(
        command,
        crate::renderer::hardware::RenderCommand::SetBackground {
            kind: crate::renderer::hardware::BackgroundUpdateKind::Clear {
                clear_generation: 7
            },
            ..
        }
    ));
}

#[test]
fn canceling_last_split_tab_close_confirmation_restores_input_and_child_exit() {
    let (mut host, _events) = headless_host();
    let [pane_a, pane_b] = [ViewId(1), ViewId(2)];
    let tab_id = TabId(10);
    let (t1, e1, _r1) = test_tab_pty(pane_a, "exec cat");
    let (mut t2, e2, _r2) = test_tab_pty(pane_b, "exec cat");
    host.input.endpoints.insert(pane_a, e1);
    host.input.endpoints.insert(pane_b, e2);
    host.install_test_tabs_with_ids(vec![(tab_id, t1)]);
    assert!(
        host.session
            .splits
            .split_pane(pane_a, SplitAxis::Horizontal, pane_b)
    );
    t2.bind_presentation_owner();
    host.session.tabs.push(t2);
    host.sync_input_state();
    host.sync_active_input_tab();

    // Closing the sole multi-pane tab marks both panes closing and opens
    // close-window confirmation.
    super::events::request_close_tab(&mut host, tab_id);
    assert!(host.session.close.blocks_child_exit());
    assert!(!host.input.closing_tabs.is_empty());

    // Canceling confirmation must clear closing_tabs, restore active input,
    // and let subsequent child exits close the window.
    super::modals::cancel_confirmation(&mut host);
    assert!(host.input.closing_tabs.is_empty());
    assert!(host.input.active_tab.is_some());
    assert!(!host.session.close.blocks_child_exit());

    for tab in &host.session.tabs {
        tab.route.exited.store(true, Ordering::Release);
        tab.route
            .output_end
            .set(terminal41::TerminalOutputEnd::Pty(
                pty_pipe41::PtyOutputEnd::Eof,
            ))
            .unwrap();
    }
    host.drain_child_exit_notifications();
    assert!(host.session.should_exit);
}

#[test]
fn ordinary_unpresented_window_still_consumes_child_exit() {
    let (mut host, _events) = headless_host();
    host.startup.launch_presented = false;
    let id = ViewId(1);
    let (tab, endpoint, _reader) = test_tab_pty(id, "exec cat");
    host.input.endpoints.insert(id, endpoint);
    host.install_test_tabs(vec![tab]);

    host.session.tabs[0]
        .route
        .exited
        .store(true, Ordering::Release);
    host.session.tabs[0]
        .route
        .output_end
        .set(terminal41::TerminalOutputEnd::Pty(
            pty_pipe41::PtyOutputEnd::Eof,
        ))
        .unwrap();
    host.drain_child_exit_notifications();
    assert!(host.session.should_exit);
}

#[test]
fn previous_presenter_cannot_commit_onto_moved_or_detached_pane() {
    let (mut source, _) = headless_host();
    let (mut target, _) = headless_host();
    let id = ViewId(1);
    let tab_id = TabId(20);
    let (tab, endpoint, _reader) = test_tab_pty(id, "exec cat");
    let route = tab.route.clone();
    source.input.endpoints.insert(id, endpoint);
    source.install_test_tabs_with_ids(vec![(tab_id, tab)]);
    let old_owner = source.session.tabs[0].presentation_owner;

    let mut term = TestTerm::new_80x24();
    let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
    let base_snap = (**output.read()).clone();
    let scene_with_gen = |generation: u64| {
        let mut snap = base_snap.clone();
        snap.generation = generation;
        crate::session::PresentedTerminalScene {
            snapshot: std::sync::Arc::new(snap),
            images: std::sync::Arc::new([]),
            blink_sampled_at: Instant::now(),
        }
    };

    // Source presenter can commit while it owns the pane.
    assert!(route.commit_presentation_if_owner(old_owner, scene_with_gen(1), None));
    assert_eq!(route.presented_scene().unwrap().snapshot.generation, 1);

    // Detaching immediately revokes the old presenter's ownership, clears its
    // gpu_wake, and disconnects the source window's host_wake so detached
    // output cannot wake the source UI thread.
    let detached = source.detach_tab_for_move(tab_id).unwrap();
    assert!(route.view.lock().gpu_wake.is_none());
    let _ = source.session.host_wake.take_request();
    route.notify_published_snapshot(&detached.group.panes[0].snapshot_output);
    assert!(!source.session.host_wake.redraw_requested());
    assert!(!route.commit_presentation_if_owner(old_owner, scene_with_gen(2), None));
    assert_eq!(route.presented_scene().unwrap().snapshot.generation, 1);

    // Attaching to target mints a distinct presentation owner.
    assert!(target.attach_moved_tab_sync(detached.group, detached.endpoints, None, None));
    let target_owner = target.session.tabs[0].presentation_owner;
    assert_ne!(old_owner, target_owner);
    assert!(route.commit_presentation_if_owner(target_owner, scene_with_gen(3), None));
    assert_eq!(route.presented_scene().unwrap().snapshot.generation, 3);
    // Stale commit from source's GPU presenter cannot overwrite target's scene
    // or clear its completion popup.
    assert!(route.set_completion_popup_if_owner(target_owner, Some((1.0, 2.0, 3.0, 4.0))));
    assert!(!route.commit_presentation_if_owner(old_owner, scene_with_gen(4), None));
    assert!(!route.set_completion_popup_if_owner(old_owner, None));
    assert_eq!(route.presented_scene().unwrap().snapshot.generation, 3);
    let popup = route.with_presentation_and_popup(|_, _, popup| popup);
    assert_eq!(popup, Some((1.0, 2.0, 3.0, 4.0)));

    // Reattaching back to the original source window mints a new owner, so a
    // frame prepared by source before detachment is still rejected.
    let returned = target.detach_tab_for_move(tab_id).unwrap();
    assert!(source.attach_moved_tab_sync(returned.group, returned.endpoints, None, None));
    let reattached_owner = source.session.tabs[0].presentation_owner;
    assert_ne!(reattached_owner, old_owner);
    assert_ne!(reattached_owner, target_owner);
    assert!(!route.commit_presentation_if_owner(old_owner, scene_with_gen(5), None));
    assert!(!route.commit_presentation_if_owner(target_owner, scene_with_gen(5), None));
    assert!(route.commit_presentation_if_owner(reattached_owner, scene_with_gen(6), None));
    assert_eq!(route.presented_scene().unwrap().snapshot.generation, 6);
}

#[cfg(feature = "hardware-accelerated")]
#[test]
fn gpu_scene_sync_never_bleeds_previous_pane_script_display() {
    let (mut host, _events) = headless_host();
    let [first, second] = [ViewId(1), ViewId(2)];
    let (t1, e1, _r1) = test_tab_pty(first, "exec cat");
    let (t2, e2, _r2) = test_tab_pty(second, "exec cat");
    host.input.endpoints.insert(first, e1);
    host.input.endpoints.insert(second, e2);
    host.install_test_tabs(vec![t1, t2]);

    // Seed script display owned by `first`.
    host.session.script_presentation.set_test_display(
        first,
        crate::renderer::script_status::ScriptDisplay {
            title: Some("First Script".into()),
            status: Some(crate::scripting::StatusText::Append("status-1".into())),
            generation: 1,
        },
    );

    let commands = std::sync::Arc::new(crate::renderer::hardware::GpuCommandQueue::new());
    let wake = std::sync::Arc::new(term41::RenderWake::default());
    host.gpu = super::gpu::GpuState::test_active(commands.clone(), wake);

    // Switching to `second` sends SyncScene whose bundled script display must
    // NOT carry `first`'s title or status.
    host.activate_pane_sync(second);
    let scenes: Vec<_> = commands
        .drain()
        .unwrap()
        .into_iter()
        .filter_map(|cmd| match cmd {
            crate::renderer::hardware::RenderCommand::SyncScene(scene) => Some(scene),
            _ => None,
        })
        .collect();
    assert!(!scenes.is_empty());
    for scene in scenes {
        assert_eq!(scene.active_pane_id, second);
        assert_eq!(scene.script.title, None);
        assert_eq!(scene.script.status, None);
    }
}

#[test]
fn entering_gpu_view_refreshes_foreground_metadata_so_title_clear_wakes_host() {
    let (mut host, _events) = headless_host();
    let id = ViewId(1);
    let (tab, ep, _reader) = test_tab_pty(id, "exec cat");
    let route = tab.route.clone();
    host.input.endpoints.insert(id, ep);
    host.install_test_tabs(vec![tab]);

    let (mut publisher, snap_output) =
        terminal41::terminal_snapshot_buffer(&mut host.session.tabs[0].terminal.lock());
    *host.session.tabs[0].snapshot_output.lock() = snap_output;
    let mut processor = TerminalProcessor::new();

    // Terminal sets a title during software mode (gpu_wake == None).
    {
        let mut terminal = host.session.tabs[0].terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b]0;Startup Title\x07");
        terminal41::publish_terminal_snapshot(&mut terminal, &mut publisher);
    }
    route.notify_published_snapshot(&host.session.tabs[0].snapshot_output);
    host.session.host_wake.take_request();

    // Switching the route into GPU mode must seed ActiveMetadata from the
    // current snapshot ("Startup Title"), not leave it at None.
    let gpu_wake = std::sync::Arc::new(term41::RenderWake::default());
    route.set_view(
        crate::session::SessionView {
            host_wake: host.session.host_wake.clone(),
            gpu_wake: Some(gpu_wake.clone()),
        },
        &host.session.tabs[0].snapshot_output,
    );
    host.session.host_wake.take_request();

    // Clearing the title back to empty immediately after GPU activation must
    // still wake host_wake so the native title updates.
    {
        let mut terminal = host.session.tabs[0].terminal.lock();
        processor.process_bytes(&mut terminal, b"\x1b]0;\x07");
        terminal41::publish_terminal_snapshot(&mut terminal, &mut publisher);
    }
    route.notify_published_snapshot(&host.session.tabs[0].snapshot_output);
    assert!(host.session.host_wake.take_redraw());
    assert!(gpu_wake.take_redraw());
}

#[test]
fn queued_resizes_coalesce_to_latest_dimensions_on_flush() {
    let (mut host, _events) = headless_host();
    let id = ViewId(1);
    let (tab, ep, _reader) = test_tab_pty(id, "exec cat");
    host.input.endpoints.insert(id, ep);
    host.install_test_tabs(vec![tab]);
    let epoch_before = host.session.window_resize_epoch;

    host.queue_resize(PhysicalSize::new(500, 300));
    host.queue_resize(PhysicalSize::new(600, 360));
    host.queue_resize(PhysicalSize::new(800, 480));
    assert_eq!(host.session.window_resize_epoch, epoch_before);

    host.flush_pending_resize();
    assert_eq!(host.session.window_resize_epoch, epoch_before + 1);
    assert_eq!(host.metrics.window_size, (800, 480));
    let expected = host.current_window_grid_size().unwrap();
    assert_eq!(host.session.tabs[0].synced_grid, Some(expected));
    let geometry = crate::session::pty_geometry(&host.session.tabs[0].terminal.lock());
    assert_eq!((geometry.cols, geometry.rows), expected);
}

#[test]
fn host_resize_grid_is_preserved_across_unchanged_reconciles() {
    let (mut host, _events) = headless_host();
    let id = ViewId(1);
    let (tab, ep, _reader) = test_tab_pty(id, "exec cat");
    host.input.endpoints.insert(id, ep);
    host.install_test_tabs(vec![tab]);

    // Simulate a terminal application requesting a new grid via host_resize
    // before the compositor acknowledges the outer window resize.
    let (old_w, old_h) = host.metrics.window_size;
    host.session.tabs[0].terminal.lock().resize(132, 43);

    // Reconciling at the unchanged window epoch or receiving a duplicate
    // Resized event with the old dimensions must not clobber the requested
    // grid.
    host.reconcile_active_tab_grid();
    host.handle_resize(PhysicalSize::new(old_w, old_h));
    let geometry = crate::session::pty_geometry(&host.session.tabs[0].terminal.lock());
    assert_eq!((geometry.cols, geometry.rows), (132, 43));
}

#[test]
fn resize_does_not_lock_background_tab_terminals() {
    let (mut host, _events) = headless_host();
    let [active, background] = [ViewId(1), ViewId(2)];
    let (t1, e1, _r1) = test_tab_pty(active, "exec cat");
    let (t2, e2, _r2) = test_tab_pty(background, "exec cat");
    let bg_terminal = t2.terminal.clone();
    host.input.endpoints.insert(active, e1);
    host.input.endpoints.insert(background, e2);
    host.install_test_tabs(vec![t1, t2]);
    host.activate_pane_sync(active);

    // Hold the background terminal lock while resizing the window; grid
    // reconciliation must not touch background tabs.
    let _held = bg_terminal.lock();
    host.handle_resize(PhysicalSize::new(900, 540));
    assert_eq!(host.metrics.window_size, (900, 540));
}

#[test]
fn divider_drag_coalesces_terminal_reconcile_until_flush() {
    let (mut host, _events) = headless_host();
    let [left, right] = [ViewId(1), ViewId(2)];
    let tab_id = TabId(40);
    let (t1, e1, _r1) = test_tab_pty(left, "exec cat");
    let (t2, e2, _r2) = test_tab_pty(right, "exec cat");
    let left_term = t1.terminal.clone();
    let right_term = t2.terminal.clone();
    host.input.endpoints.insert(left, e1);
    host.install_test_tabs_with_ids(vec![(tab_id, t1)]);
    let focus = host.begin_tab_focus();
    host.install_new_tab(
        crate::session::Session {
            tab: t2,
            endpoint: e2,
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        },
        focus,
        super::TabLaunchTarget::SplitPane(left, SplitAxis::Horizontal),
    );
    let node_id = host.render.input_state.lock().active_split_layout.dividers[0].node_id;

    // Queueing multiple divider ratios must not lock either split terminal.
    {
        let _hold_left = left_term.lock();
        let _hold_right = right_term.lock();
        host.queue_divider_ratio(tab_id, node_id, 0.35);
        host.queue_divider_ratio(tab_id, node_id, 0.65);
        assert!(host.session.pending_divider_reconcile);
    }

    host.flush_pending_layout_updates();
    assert!(!host.session.pending_divider_reconcile);
    let layout = host.render.input_state.lock().active_split_layout.clone();
    let left_w = layout.pane_rect(left).unwrap().width;
    let right_w = layout.pane_rect(right).unwrap().width;
    assert!(left_w > right_w);
}

#[test]
fn coalesced_resize_round_trip_still_invalidates_consent_presentations() {
    let (mut host, _events) = headless_host();
    let original = host.metrics.window_size;
    let geometry = {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        super::geometry::consent_geometry(&state, original)
    };
    host.set_history_confirmation_view(Some(super::HistoryConfirmationView::new(
        "Confirm?".into(),
        "Enter confirms.".into(),
    )));
    {
        let state = host.render.input_state.lock();
        let view = state.modals.confirmation.as_ref().unwrap();
        view.acknowledge_if_readable(geometry, Instant::now());
        assert!(view.was_presented_at(geometry));
    }

    // Resizing A -> B -> A before flushing must still invalidate consent so a
    // pre-resize frame cannot confirm the modal.
    host.queue_resize(PhysicalSize::new(original.0 + 40, original.1));
    host.queue_resize(PhysicalSize::new(original.0, original.1));
    host.flush_pending_resize();

    let state = host.render.input_state.lock();
    let view = state.modals.confirmation.as_ref().unwrap();
    assert!(!view.was_presented_at(geometry));
}

#[test]
fn delayed_software_wallpaper_save_matching_cleared_generation_is_ignored() {
    let (mut host, _events) = headless_host();
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("pasted_background.png");
    let paste = crate::renderer::pasted_background::test_prepared_wallpaper_paste(5, &destination);
    let saved = crate::renderer::pasted_background::SavedWallpaperPaste {
        generation: 5,
        revision: 1,
        path: destination.clone(),
        playback: paste.playback,
        first: paste.first,
    };

    host.restore_configured_background(5);
    host.handle_software_wallpaper_saved(Ok(Some(Box::new(saved))));
    assert_eq!(host.session.pasted_background_generation, None);

    // A stale software save whose revision is older than an already-applied
    // rediscovered wallpaper (with the same generation) must also be ignored.
    let stale_paste =
        crate::renderer::pasted_background::test_prepared_wallpaper_paste(6, &destination);
    let stale_saved = crate::renderer::pasted_background::SavedWallpaperPaste {
        generation: 6,
        revision: 2,
        path: destination,
        playback: stale_paste.playback,
        first: stale_paste.first,
    };
    host.session.pasted_background_generation = Some(6);
    host.session.pasted_background_revision = Some(3);
    host.handle_software_wallpaper_saved(Ok(Some(Box::new(stale_saved))));
    assert_eq!(host.session.pasted_background_revision, Some(3));
}

#[test]
fn detaching_unpresented_transfer_resumes_child_exits_for_surviving_tabs() {
    let (mut host, _events) = headless_host();
    host.startup.launch_presented = false;
    let [moved_id, other_id] = [ViewId(1), ViewId(2)];
    let [moved_tab, other_tab] = [TabId(10), TabId(20)];
    let (t1, e1, _r1) = test_tab_pty(moved_id, "exec cat");
    let (mut t2, e2, _r2) = test_tab_pty(other_id, "exec cat");
    assert!(host.attach_moved_tab_sync(
        crate::session::TabGroup::single(moved_tab, t1),
        vec![(moved_id, e1)],
        None,
        None,
    ));
    assert!(host.session.awaiting_transfer_presentation);

    // Add a surviving tab that has already exited while transfer wait is
    // active.
    t2.route.exited.store(true, Ordering::Release);
    t2.route
        .output_end
        .set(terminal41::TerminalOutputEnd::Pty(
            pty_pipe41::PtyOutputEnd::Eof,
        ))
        .unwrap();
    t2.bind_presentation_owner();
    host.session.tabs.push(t2);
    host.session
        .splits
        .add_single_tab(other_tab, other_id, None);
    host.input.endpoints.insert(other_id, e2);
    host.drain_child_exit_notifications();
    assert_eq!(host.session.tabs.len(), 2);

    // Detaching the uncommitted transfer clears the transfer wait and drains
    // the surviving tab's pending exit.
    assert!(host.detach_unpresented_tab(moved_tab).is_some());
    assert!(!host.session.awaiting_transfer_presentation);
    assert!(host.session.should_exit);
}

#[cfg(feature = "hardware-accelerated")]
#[test]
fn gpu_handoff_is_not_deferred_when_software_presenter_is_unavailable() {
    let (mut host, _events) = headless_host();
    host.session.close.set_waiting_for_recordings_for_test(true);
    assert!(host.session.close.blocks_gpu_startup());
    assert!(host.startup.presenter.is_none());
    assert!(!host.can_defer_gpu_handoff_for_test());
}

#[test]
fn closing_last_split_tab_with_pending_launch_still_confirms_and_keeps_launch() {
    let (mut host, _events) = headless_host();
    host.session.tab_launches.pause_spawns = true;
    let [pane_a, pane_b] = [ViewId(1), ViewId(2)];
    let tab_id = TabId(10);
    let (t1, e1, _r1) = test_tab_pty(pane_a, "exec cat");
    let (mut t2, e2, _r2) = test_tab_pty(pane_b, "exec cat");
    host.input.endpoints.insert(pane_a, e1);
    host.input.endpoints.insert(pane_b, e2);
    host.install_test_tabs_with_ids(vec![(tab_id, t1)]);
    assert!(
        host.session
            .splits
            .split_pane(pane_a, SplitAxis::Horizontal, pane_b)
    );
    t2.bind_presentation_owner();
    host.session.tabs.push(t2);
    host.sync_input_state();
    host.sync_active_input_tab();

    // Queue a pending tab launch while the sole tab has two live split panes.
    super::events::queue_input_tab(&mut host, Default::default(), super::NewTabPlacement::End);
    assert!(host.session.tab_launches.has_pending());

    // Closing the sole split tab must still prompt for confirmation instead of
    // silently killing both live panes.
    super::events::request_close_tab(&mut host, tab_id);
    assert!(host.session.close.blocks_child_exit());
    assert!(!host.can_advance_tab_launches());
    assert_eq!(host.session.tabs.len(), 2);
    assert_eq!(
        host.render
            .input_state
            .lock()
            .modals
            .confirmation
            .as_ref()
            .unwrap()
            .message(),
        "Enter closes this tab and its sessions. Escape cancels."
    );

    // Even if another tab attaches before confirmation completes (for example,
    // a moved tab), confirming must close only the original split tab without
    // re-prompting or closing the new tab.
    let replacement = ViewId(3);
    let replacement_tab = TabId(20);
    let (t3, e3, _r3) = test_tab_pty(replacement, "exec cat");
    assert!(host.attach_moved_tab_sync(
        crate::session::TabGroup::single(replacement_tab, t3),
        vec![(replacement, e3)],
        None,
        None,
    ));
    assert_eq!(host.session.tabs.len(), 3);

    host.confirm_window_close(&[pane_a, pane_b]);
    assert!(!host.session.close.blocks_child_exit());
    assert!(!host.session.should_exit);
    assert_eq!(host.session.splits.tab_ids(), vec![replacement_tab]);
    assert_eq!(host.session.tabs.len(), 1);
    assert_eq!(host.session.tabs[0].id, replacement);
    assert!(host.session.tab_launches.has_pending());
}

#[test]
fn config_reload_applies_visible_tab_immediately_and_batches_background_tabs() {
    let (mut host, _events) = headless_host();
    let [t1_id, t2_id, t3_id, t4_id] = [ViewId(1), ViewId(2), ViewId(3), ViewId(4)];
    let (t1, e1, _r1) = test_tab_pty(t1_id, "exec cat");
    let (t2, e2, _r2) = test_tab_pty(t2_id, "exec cat");
    let (t3, e3, _r3) = test_tab_pty(t3_id, "exec cat");
    let (t4, e4, _r4) = test_tab_pty(t4_id, "exec cat");
    for tab in [&t1, &t2, &t3, &t4] {
        TerminalProcessor::new().process_bytes(&mut tab.terminal.lock(), b"\x1b[?1000h\x1b[>1s");
        assert!(tab.terminal.lock().pane().modes.reports_shift_mouse());
    }
    host.input.endpoints.insert(t1_id, e1);
    host.input.endpoints.insert(t2_id, e2);
    host.input.endpoints.insert(t3_id, e3);
    host.input.endpoints.insert(t4_id, e4);
    host.install_test_tabs(vec![t1, t2, t3, t4]);

    let mut next = host.session.config.clone();
    next.allow_shift_escape = false;
    next.feature_permissions.notifications = !next.feature_permissions.notifications;
    let expected_notifications = next.feature_permissions.notifications;
    host.apply_config(next, false);

    // Permission revocations apply immediately to every tab (including
    // background tabs), while full terminal settings update the visible tab
    // immediately and batch background tabs.
    for tab in &host.session.tabs {
        assert_eq!(
            tab.terminal
                .lock()
                .pane()
                .protocol
                .feature_permissions
                .notifications,
            expected_notifications
        );
    }
    assert!(
        !host.session.tabs[0]
            .terminal
            .lock()
            .pane()
            .modes
            .reports_shift_mouse()
    );
    assert!(
        host.session.tabs[1]
            .terminal
            .lock()
            .pane()
            .modes
            .reports_shift_mouse()
    );
    assert_eq!(host.session.pending_config_tabs.len(), 3);
    assert!(host.session.host_wake.redraw_requested());

    // First host-wake batch processes 2 background tabs and re-arms wake for
    // the remaining tab.
    host.handle_host_wake();
    assert_eq!(host.session.pending_config_tabs.len(), 1);
    assert!(host.session.host_wake.redraw_requested());
    assert!(
        !host.session.tabs[1]
            .terminal
            .lock()
            .pane()
            .modes
            .reports_shift_mouse()
    );
    assert!(
        !host.session.tabs[2]
            .terminal
            .lock()
            .pane()
            .modes
            .reports_shift_mouse()
    );
    assert!(
        host.session.tabs[3]
            .terminal
            .lock()
            .pane()
            .modes
            .reports_shift_mouse()
    );

    // Activating the remaining tab flushes its pending config immediately.
    host.activate_pane_sync(t4_id);
    assert!(host.session.pending_config_tabs.is_empty());
    assert!(
        !host.session.tabs[3]
            .terminal
            .lock()
            .pane()
            .modes
            .reports_shift_mouse()
    );
}

#[test]
fn unapproved_scrollback_reduction_after_approved_reload_preserves_background_rows() {
    let (mut host, _events) = headless_host();
    let [active_id, bg_id] = [ViewId(1), ViewId(2)];
    let (t1, e1, _r1) = test_tab_pty(active_id, "exec cat");
    let mut bg_term = TestTerm::new(40, 10, 100, 16, 8);
    for i in 0..40 {
        bg_term.process(format!("scrollback line {i:02}\r\n").as_bytes());
    }
    let (e2, p2, _r2) = ready_echo_pty(bg_id, bg_term.inner);
    let t2 = tab_from_pty(bg_id, &e2, p2, Default::default());
    host.input.endpoints.insert(active_id, e1);
    host.input.endpoints.insert(bg_id, e2);
    host.install_test_tabs(vec![t1, t2]);

    // First reload approves trimming scrollback down to 20 lines; background
    // tab is queued and has not drained yet.
    let mut approved = host.session.config.clone();
    approved.scrollback_lines = 20;
    host.apply_config(approved, true);
    assert_eq!(host.session.pending_config_tabs.len(), 1);

    // Second reload reduces scrollback further to 5 lines without approval
    // before the background queue drains.
    let mut unapproved = host.session.config.clone();
    unapproved.scrollback_lines = 5;
    host.apply_config(unapproved, false);

    host.handle_host_wake();
    assert!(host.session.pending_config_tabs.is_empty());

    // The background tab may trim to the previously approved 20 lines, but must
    // NOT discard scrollback down to the unapproved 5-line limit.
    let scrolled = host.session.tabs[1].terminal.lock().scroll_viewport_up(100);
    assert_eq!(scrolled, 20);
}

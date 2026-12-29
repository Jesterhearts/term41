use clip41::ClipboardKind;
#[cfg(unix)]
use commands41::EditorInput;
#[cfg(unix)]
use commands41::EditorSettings;
#[cfg(unix)]
use commands41::selected_text;
#[cfg(unix)]
use pty_pipe41::LaunchCommand;
#[cfg(unix)]
use pty_pipe41::PtyLaunchOptions;
#[cfg(unix)]
use pty_pipe41::test_support::TEST_GEOMETRY;
use terminal41::test_support::TestTerm;
use terminal41::view;
#[cfg(unix)]
use winit::event::MouseButton;
use winit::keyboard::Key;
#[cfg(unix)]
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

use super::command_palette::close_command_palette;
use super::command_palette::open_command_palette;
#[cfg(unix)]
use super::events::expire_local_pastes;
use super::mouse::handle_cursor_moved;
use super::mouse::handle_mouse_input;
use super::mouse::handle_mouse_wheel;
#[cfg(unix)]
use super::paste::LocalPasteDestination;
#[cfg(unix)]
use super::paste::request_local_paste;
#[cfg(unix)]
use super::permission_dispatch::request_permission;
#[cfg(unix)]
use super::recording::show_recording_start_popup;
#[cfg(unix)]
use super::selection::copy_active_selection_to_clipboard;
#[cfg(unix)]
use super::test_support::capture_pty_input;
#[cfg(unix)]
use super::test_support::ready_echo_pty;
use super::*;
#[cfg(unix)]
use crate::tab_transfer::TabAttachment;
#[cfg(unix)]
use crate::tab_transfer::TabTransfer;
use crate::window_host::CommandMessage;
#[cfg(feature = "hardware-accelerated")]
use crate::window_host::SoftwareRendererUpdate;
#[cfg(feature = "hardware-accelerated")]
use crate::window_host::SurfaceMessage;
use crate::window_host::TabLifecycleMessage;

#[test]
fn osc52_trace_omits_allowed_and_denied_clipboard_contents() {
    use tracing_subscriber::util::SubscriberInitExt;

    let trace = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(trace.reopen().unwrap()))
        .finish();
    let marker = "clipboard trace test";
    let encoded = "Y2xpcGJvYXJkIHRyYWNlIHRlc3Q=";
    let request = format!("\x1b]52;c;{encoded}\x07");
    let subscriber_guard = subscriber.set_default();
    for (policy, expected) in [
        (config41::PermissionPolicy::Allow, marker),
        (config41::PermissionPolicy::Deny, "previous value"),
    ] {
        let mut term = TestTerm::new_80x24();
        term.inner
            .with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        let kind = clip41::ClipboardKind::Clipboard;
        term.inner.pane().clipboard.set(kind, "previous value");
        let mut config = config41::Config::default();
        config.feature_permissions.clipboard.write = policy;
        term.inner.apply_settings((&config).into());
        term.process(request.as_bytes());
        assert_eq!(
            term.inner.pane().clipboard.get(kind).as_deref(),
            Some(expected)
        );
    }
    drop(subscriber_guard);

    let trace = std::fs::read_to_string(trace.path()).unwrap();
    let writes = trace
        .lines()
        .filter(|line| line.contains("Clipboard") && line.contains("write"));
    assert_eq!(writes.count(), 2);
    assert!(!trace.contains(marker));
    assert!(!trace.contains(encoded));
}

#[cfg(feature = "hardware-accelerated")]
#[test]
fn frame_permission_is_consumed_once_and_preserves_snapshot_wakes() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use winit::event::WindowEvent;

    let (mut host, _) = headless_host();
    let ready = Arc::new(AtomicBool::new(false));
    host.handle_message(WindowMessage::Surface(SurfaceMessage::RequestRedraw(
        ready.clone(),
    )))
    .unwrap();
    host.render.thread_handle.notify_snapshot();
    assert!(!ready.load(Ordering::Acquire));
    host.handle_window_event(WindowEvent::RedrawRequested, false);
    assert!(ready.swap(false, Ordering::AcqRel));
    assert_eq!(
        host.render.thread_handle.take_request(),
        term41::Redraw::Snapshot
    );

    host.handle_window_event(WindowEvent::RedrawRequested, false);
    assert!(!ready.load(Ordering::Acquire));
    assert_eq!(
        host.render.thread_handle.take_request(),
        term41::Redraw::Immediate
    );
}

#[test]
#[cfg(feature = "hardware-accelerated")]
fn software_fallback_cancels_an_outstanding_hardware_redraw() {
    let (mut host, _) = headless_host();
    host.handle_message(WindowMessage::Surface(SurfaceMessage::RequestRedraw(
        Default::default(),
    )))
    .unwrap();
    let fonts = font41::FontSystem::new(None, 16.0, 1);
    // A headless host cannot create the replacement surface.
    assert!(
        host.handle_message(WindowMessage::Software(SoftwareRendererUpdate::Restore(
            Box::new(fonts)
        )))
        .is_err()
    );
    assert!(host.render.frame_ready.is_none());
}

#[test]
fn becoming_visible_wakes_the_parked_renderer() {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let (woke, wake) = mpsc::channel();
    let renderer = thread::spawn(move || {
        thread::park();
        woke.send(()).unwrap();
    });
    host.render
        .thread_handle
        .set(renderer.thread().clone())
        .unwrap();
    host.handle_window_event(winit::event::WindowEvent::Occluded(true), false);
    assert!(!host.render.thread_handle.redraw_requested());
    host.handle_window_event(winit::event::WindowEvent::Occluded(false), false);
    let result = wake.recv_timeout(Duration::from_secs(5));
    renderer.thread().unpark();
    renderer.join().unwrap();
    result.unwrap();
    // Consuming the park token must not lose the redraw if a swapchain
    // completion wakes the same thread.
    assert!(host.render.thread_handle.take_redraw());
    assert!(!host.render.thread_handle.redraw_requested());
}

#[cfg(unix)]
#[test]
fn recording_close_review_takes_over_the_palette_until_escape() {
    use std::sync::mpsc;
    use std::time::Duration;
    use std::time::Instant;

    use config41::keybindings::Action;
    use winit::event::WindowEvent;
    use winit::keyboard::KeyCode;
    use winit::keyboard::PhysicalKey;

    use super::test_support::press_test_key;
    use crate::app_events::AppEvent;
    use crate::output_recording::RecorderControl;
    use crate::output_recording::RecordingEnd;
    use crate::renderer::test_support::connect_renderer;
    use crate::renderer::test_support::deliver_window_messages;
    use crate::renderer::test_support::test_tab_pty;

    let (mut host, messages) = headless_host();
    let first = crate::session::next_view_id();
    let second = crate::session::next_view_id();
    let mut renderer = connect_renderer(&mut host, first);
    let (first_tab, mut first_endpoint, _first_reader) = test_tab_pty(first, "exec cat");
    let (second_tab, second_endpoint, _second_reader) = test_tab_pty(second, "exec cat");
    let dir = tempfile::tempdir().unwrap();
    first_endpoint.launch.directory = Some(dir.path().to_owned());
    first_endpoint.launch.environment = Some(
        vec![
            ("SHELL".into(), "/bin/sh".into()),
            ("HOME".into(), dir.path().as_os_str().to_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]
        .into(),
    );
    let recorder = second_endpoint.recorder.clone();
    let (finished, result) = mpsc::channel();
    let path = dir.path().join("recordings").join("second.rec");
    recorder
        .start(RecorderControl::prepare(path).unwrap(), move |result| {
            let _ = finished.send(result);
        })
        .unwrap();
    recorder.write_chunk(b"before the close request");
    host.input.endpoints.insert(first, first_endpoint);
    host.input.endpoints.insert(second, second_endpoint);
    renderer.accept_startup_tabs(vec![first_tab, second_tab]);
    host.handle_window_event(
        WindowEvent::Resized(winit::dpi::PhysicalSize::new(800, 600)),
        false,
    );
    renderer.drain_render_events();
    deliver_window_messages(&mut host, &messages);
    assert_eq!(host.input.active_tab, Some(first));

    let tap = |host: &mut WindowHost, key, code| {
        press_test_key(host, Key::Named(key), code, false);
        handle_key_release(host, PhysicalKey::Code(code));
    };
    let query = |host: &mut WindowHost, text: &str| {
        update_command_palette_query(host, |query| *query = text.into());
        host.modals.command_palette.as_ref().unwrap().items[0].action
    };
    open_command_palette(&mut host);
    assert_eq!(
        query(&mut host, "Toggle output recording"),
        Action::ToggleOutputRecording
    );
    host.handle_window_event(WindowEvent::CloseRequested, false);
    renderer.drain_render_events();
    deliver_window_messages(&mut host, &messages);
    {
        let state = host.render.input_state.lock();
        let geometry = consent_geometry(&state, host.metrics.window_size);
        let overlays = state.overlays();
        assert!(matches!(
            overlays.dialog,
            Some(renderer41::Dialog::Confirmation(_))
        ));
        overlays.resolve().record_dialog_presentation(
            renderer41::DialogPresentation::Complete,
            geometry,
            state.gutter_width as f32,
            Instant::now(),
        );
    }
    tap(&mut host, NamedKey::Enter, KeyCode::Enter);
    renderer.drain_render_events();
    deliver_window_messages(&mut host, &messages);
    assert_eq!(modal_input_owner(&host), Some(ModalInput::Recording));
    assert!(matches!(
        host.render.input_state.lock().overlays().dialog,
        Some(renderer41::Dialog::Recording(_))
    ));

    show_recording_start_popup(&mut host, first, dir.path().join("first.rec"));
    assert!(matches!(
        &host.modals.recording,
        RecordingModalState::PendingClose(session) if session.tabs() == [first, second]
    ));
    tap(&mut host, NamedKey::Escape, KeyCode::Escape);
    renderer.drain_render_events();
    deliver_window_messages(&mut host, &messages);
    assert!(host.render.input_state.lock().recording_popup.is_none());
    assert!(recorder.is_capturing());
    assert_eq!(modal_input_owner(&host), Some(ModalInput::CommandPalette));

    assert_eq!(query(&mut host, "New tab"), Action::NewTab);
    tap(&mut host, NamedKey::Enter, KeyCode::Enter);
    let timeout = Duration::from_secs(5);
    let deadline = Instant::now() + timeout;
    let opened = loop {
        renderer.drain_render_events();
        if let Some(message) = messages.try_iter().find_map(|event| match event {
            AppEvent::Window(_, message @ WindowMessage::Tab(TabLifecycleMessage::Open { .. })) => {
                Some(message)
            }
            AppEvent::Window(
                _,
                WindowMessage::Tab(TabLifecycleMessage::LaunchFailed { error, .. }),
            ) => {
                panic!("could not launch a new tab: {error}");
            }
            _ => None,
        }) {
            break message;
        }
        assert!(
            Instant::now() < deadline,
            "new tab did not launch after Escape"
        );
        std::thread::park_timeout(Duration::from_millis(5));
    };
    host.handle_message(opened).unwrap();
    assert_eq!(host.input.endpoints.len(), 3);
    let active = host.input.active_tab.unwrap();
    assert!(![first, second].contains(&active));
    recorder.stop();
    assert!(matches!(
        result.recv_timeout(timeout).unwrap().end,
        RecordingEnd::Complete
    ));
}

#[test]
fn a_late_history_reply_cannot_open_over_the_palette() {
    let (mut host, _) = headless_host();
    let dir = tempfile::tempdir().unwrap();
    let store = history41::open(&dir.path().join("history.sqlite3")).unwrap();
    history41::store_command(
        &store,
        history41::StoreCommandRequest {
            command: "cargo test".to_owned(),
            cwd: dir.path().to_owned(),
            submitted_at: std::time::SystemTime::now(),
            retention: history41::HistoryRetention::default(),
            ignore_leading_space: true,
        },
    )
    .unwrap();
    let entries = history41::all_commands(&store).unwrap();
    assert_eq!(entries.len(), 1);
    let preview = super::history_deletion::history_deletion_preview(&store).unwrap();
    host.set_history_deletion_view(Some(super::state::HistoryDeletionSlot::Opening));
    let stale = host.modals.invalidate_history_lookup();
    open_command_palette(&mut host);
    host.handle_message(WindowMessage::Command(CommandMessage::AllHistoryLoaded(
        stale,
        Ok(preview.clone()),
    )))
    .unwrap();
    {
        let state = host.render.input_state.lock();
        assert!(matches!(
            state.overlays().dialog,
            Some(renderer41::Dialog::Palette(_))
        ));
        assert!(state.history_deletion.is_none());
    }
    assert_eq!(modal_input_owner(&host), Some(ModalInput::CommandPalette));

    close_command_palette(&mut host);
    host.set_history_deletion_view(Some(super::state::HistoryDeletionSlot::Opening));
    let current = host.modals.invalidate_history_lookup();
    host.handle_message(WindowMessage::Command(CommandMessage::AllHistoryLoaded(
        current,
        Ok(preview),
    )))
    .unwrap();
    assert!(matches!(
        host.render.input_state.lock().overlays().dialog,
        Some(renderer41::Dialog::HistoryDeletion(_))
    ));
    assert_eq!(modal_input_owner(&host), Some(ModalInput::HistoryDeletion));
}

#[cfg(unix)]
#[test]
fn find_owns_its_row_and_detaching_a_tab_releases_its_reported_mouse_press() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
    term.update_search(view::SearchAction::Open);
    let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
    let timeout = Duration::from_secs(5);
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
        state.tab_count = 1;
        state.cell_width = 8;
        state.cell_height = 16;
    }
    host.metrics.window_size = (640, 408);

    handle_cursor_moved(&mut host, 12.0, 400.0, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    handle_mouse_wheel(&mut host, 0.0, 1.0, false);
    let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
    assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");

    handle_cursor_moved(&mut host, 12.0, 385.0, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    let mut endpoint = host.take_input_endpoint(tab, None).unwrap();
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert_eq!(
        capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
        b"\x1b[<35;2;24M\x1b[<0;2;24M\x1b[<0;2;24m|"
    );
}

#[cfg(unix)]
#[test]
fn finishing_a_single_tab_close_does_not_close_a_newly_attached_tab() {
    use std::sync::mpsc;

    use crate::renderer::RenderEvent;

    let (mut host, _) = headless_host();
    let (send, actions) = mpsc::channel();
    host.render.event_tx = send;
    let original = ViewId(1);
    let newly_attached = ViewId(2);
    let original_tab = TabId(10);
    let attached_tab = TabId(20);
    let term = || TestTerm::new_80x24().inner;
    let (original_endpoint, _original_pty, _original_reader) =
        test_pty(original, term(), "exec cat");
    let (attached_endpoint, _attached_pty, _attached_reader) =
        test_pty(newly_attached, term(), "exec cat");
    host.input.endpoints.insert(original, original_endpoint);
    host.input
        .endpoints
        .insert(newly_attached, attached_endpoint);
    host.input.active_tab = Some(newly_attached);
    {
        let mut state = host.render.input_state.lock();
        state.splits.add_single_tab(original_tab, original, None);
        state
            .splits
            .add_single_tab(attached_tab, newly_attached, None);
        state.tab_order = state.splits.tab_ids();
    }
    host.input.closing_tabs.insert(original);
    super::recording::finalize_recordings_before_close(&mut host, vec![original]);
    assert!(matches!(
        actions.try_recv(),
        Ok(RenderEvent::CloseTabAfterRecordings(tab)) if tab == original_tab
    ));
    assert_eq!(host.input.active_tab, Some(newly_attached));
    assert!(host.modals.confirmation.is_none());
}

#[cfg(unix)]
#[test]
fn closing_selected_tabs_drains_their_recordings_and_keeps_other_tabs() {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use std::time::Instant;

    use crate::app_events::AppEvent;
    use crate::output_recording::PreparedRecording;
    use crate::output_recording::RecorderControl;
    use crate::renderer::test_support::connect_renderer;
    use crate::renderer::test_support::deliver_window_messages;
    use crate::renderer::test_support::tab_from_pty;

    let timeout = Duration::from_secs(5);
    for (close_others, keeper_exits, late_arrives) in [
        (false, false, true),
        (true, false, true),
        (true, true, true),
        (true, true, false),
    ] {
        let (mut host, events) = headless_host();
        let closing = ViewId(1);
        let keep = ViewId(2);
        let late = ViewId(3);
        let closing_tab = TabId(10);
        let keep_tab = TabId(20);
        let late_tab = TabId(30);
        let mut renderer = connect_renderer(&mut host, keep);
        let worker = Arc::new(terminal41::TerminalThread::new());
        let (mut endpoint, pty, mut output) = test_pty_with_wakeup(
            closing,
            TestTerm::new_80x24().inner,
            "stty -echo; printf tail; read line",
            worker.wake.clone(),
        );
        endpoint.terminal_worker = Arc::downgrade(&worker);
        let terminal = endpoint.terminal.clone();
        let (publisher, snapshots) = terminal41::terminal_snapshot_buffer(&mut terminal.lock());
        endpoint.snapshot_output = Arc::new(snapshots.into());
        let recorder = endpoint.recorder.clone();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("recordings/closing.rec");
        let prepared = RecorderControl::prepare(path.clone()).unwrap();
        let proxy = host.render.event_proxy.clone();
        recorder
            .start(prepared, move |result| {
                proxy.send_tab_event(closing, TabMessage::RecordingFinished(result));
            })
            .unwrap();

        let keeper_terminal = TestTerm::new_80x24().inner;
        let (keeper, keep_pty, mut keep_output) = if keeper_exits {
            test_pty(
                keep,
                keeper_terminal,
                "stty -echo; printf ready; read -r line",
            )
        } else {
            ready_echo_pty(keep, keeper_terminal)
        };
        let keeper_recorder = keeper.recorder.clone();
        keeper
            .recorder
            .start(
                PreparedRecording::with_test_writer(directory.path().join("kept.rec"), Vec::new())
                    .unwrap(),
                |_| {},
            )
            .unwrap();
        renderer.accept_startup_tabs_with_ids(vec![
            (
                closing_tab,
                tab_from_pty(closing, &endpoint, pty, worker.clone()),
            ),
            (
                keep_tab,
                tab_from_pty(keep, &keeper, keep_pty, Default::default()),
            ),
        ]);
        host.input.endpoints.insert(closing, endpoint);
        host.input.endpoints.insert(keep, keeper);
        host.input.active_tab = Some(keep);

        // Leave the terminal worker stopped so the close request must drain the
        // buffered tail.
        let deadline = Instant::now() + timeout;
        while output.buffered_output_len() < b"tail".len() {
            assert!(
                Instant::now() < deadline,
                "PTY did not buffer the recording tail"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        if close_others {
            super::events::request_close_other_tabs(&mut host, keep_tab);
        } else {
            super::events::request_close_tab(&mut host, closing_tab);
        }
        renderer.drain_render_events();
        deliver_window_messages(&mut host, &events);
        crate::window_host::recording::confirm_recording_close(&mut host);
        assert!(matches!(
            host.modals.recording,
            RecordingModalState::Finishing(_)
        ));
        assert!(host.input.endpoints.contains_key(&closing));

        if keeper_exits {
            assert_eq!(
                read_pty_until(&mut keep_output, b"ready", timeout),
                b"ready"
            );
            let keeper = host.input.endpoints.get_mut(&keep).unwrap();
            keeper.writer.write(b"\n").unwrap();
            read_pty_until(&mut keep_output, b"", timeout);
            assert!(keep_output.output_ended());
            // The headless PTY fixture does not report lifecycle events to the
            // renderer.
            keeper.route.exited.store(true, Ordering::Release);
            keeper
                .route
                .output_end
                .set(terminal41::TerminalOutputEnd::Pty(
                    pty_pipe41::PtyOutputEnd::Eof,
                ))
                .unwrap();
            renderer.drain_child_exit_notifications();
            deliver_window_messages(&mut host, &events);
            assert!(!host.input.endpoints.contains_key(&keep));
        }

        let late_output = if late_arrives {
            let (attached, late_pty, late_output) =
                ready_echo_pty(late, TestTerm::new_80x24().inner);
            host.render
                .transfer_tx
                .send(TabTransfer::Attach {
                    tab_id: late_tab,
                    tab: Arc::new(TabAttachment::new(crate::tab_transfer::TabGroup::single(
                        late_tab,
                        tab_from_pty(late, &attached, late_pty, Default::default()),
                    ))),
                    before: None,
                    focus_generation: None,
                    recover_on_stop: false,
                })
                .unwrap();
            renderer.drain_transfers();
            host.input.endpoints.insert(late, attached);
            Some(late_output)
        } else {
            None
        };
        let output_recorder = recorder.clone();
        worker
            .spawn(terminal41::TerminalTaskSpec {
                name: "test-recording-close".into(),
                terminal,
                pty_reader: output,
                snapshot_publisher: publisher,
                snapshot_ready: Box::new(|| {}),
                tee_read: Box::new(move |bytes| output_recorder.write_chunk(bytes)),
                deliver_effects: Box::new(|_| {}),
                output_drained: Box::new(move |end| recorder.finish_session(end)),
            })
            .unwrap();
        let result = loop {
            if let AppEvent::Tab(id, TabMessage::RecordingFinished(result)) =
                events.recv_timeout(timeout).unwrap()
            {
                assert_eq!(id, closing);
                break result;
            }
        };
        assert!(result.end.is_complete());
        assert_eq!(std::fs::read(path).unwrap(), b"tail");
        super::recording::settle_close_recording(&mut host, &result, &result.summary_message());
        renderer.drain_render_events();
        deliver_window_messages(&mut host, &events);
        assert!(!host.input.endpoints.contains_key(&closing));
        assert_eq!(
            host.render.input_state.lock().tab_order,
            [
                (!keeper_exits).then_some(keep_tab),
                late_arrives.then_some(late_tab)
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
        );
        assert_eq!(
            renderer.is_stopping_for_test(),
            keeper_exits && !late_arrives
        );
        assert_eq!(
            host.input.active_tab,
            if keeper_exits {
                late_arrives.then_some(late)
            } else {
                Some(keep)
            }
        );
        if !keeper_exits {
            assert!(keeper_recorder.is_busy());
            let keeper = host.input.endpoints.get_mut(&keep).unwrap();
            keeper.writer.write(b"survived").unwrap();
            assert_eq!(
                read_pty_until(&mut keep_output, b"survived", timeout),
                b"survived"
            );
        }
        if let Some(mut late_output) = late_output {
            let attached = host.input.endpoints.get_mut(&late).unwrap();
            attached.writer.write(b"survived").unwrap();
            assert_eq!(
                read_pty_until(&mut late_output, b"survived", timeout),
                b"survived"
            );
        }
        keeper_recorder.stop();
    }
}

#[cfg(unix)]
#[test]
fn canceled_paste_keeps_only_mouse_releases_the_child_is_owed() {
    use std::time::Duration;
    use std::time::Instant;

    let (mut host, events) = headless_host();
    let tab = ViewId(1);
    let mut term = TestTerm::new_80x24();
    term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
    term.pane().clipboard.set(ClipboardKind::Clipboard, "paste");
    term.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h");
    let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
    let timeout = Duration::from_secs(5);
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
    }
    host.metrics.window_size = (640, 408);

    let start_paste = |host: &mut WindowHost| {
        request_local_paste(
            host,
            tab,
            ClipboardKind::Clipboard,
            LocalPasteDestination::Terminal,
        )
    };
    for (step, (press_before_paste, committed)) in
        [(true, false), (false, false), (true, true), (false, true)]
            .into_iter()
            .enumerate()
    {
        host.mouse.pos = (12.0, 40.0);
        if !press_before_paste {
            start_paste(&mut host);
        }
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        if press_before_paste {
            start_paste(&mut host);
        }
        handle_cursor_moved(&mut host, 36.0 + 8.0 * step as f64, 56.0, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        if !committed {
            expire_local_pastes(&mut host, Instant::now() + Duration::from_secs(2));
        }
        loop {
            if let crate::app_events::AppEvent::Tab(
                id,
                reply @ TabMessage::LocalPasteReady { .. },
            ) = events.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        }
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        let bytes = capture_pty_input(writer, &mut reader, timeout);
        if !press_before_paste && !committed {
            assert_eq!(bytes, b"|");
            continue;
        }
        let wire = std::str::from_utf8(&bytes).unwrap();
        let press = wire.find("\x1b[<0;").unwrap();
        let motion = wire.find("\x1b[<32;").unwrap();
        let release = wire.rfind("\x1b[<0;").unwrap();
        assert!(press < motion && motion < release, "{wire:?}");
        if committed {
            let paste = wire.find("paste").unwrap();
            assert!(if press_before_paste {
                release < paste
            } else {
                paste < press
            });
        }
    }
}

#[cfg(unix)]
#[test]
fn tab_menu_presses_do_not_reach_the_terminal_below_it() {
    use std::time::Duration;

    for mouse_reporting in [false, true] {
        let (mut host, _) = headless_host();
        let id = ViewId(1);
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "clipboard");
        term.pane().clipboard.set(ClipboardKind::Primary, "primary");
        for _ in 0..30 {
            term.process(b"line\r\n");
        }
        if mouse_reporting {
            term.process(b"\x1b[?1003h\x1b[?1006h");
        }
        let (endpoint, _pty, mut reader) = ready_echo_pty(id, term.inner);
        let timeout = Duration::from_secs(5);
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_context_menu = Some(renderer41::TabContextMenu {
                tab_id: TabId(1),
                x: 32.0,
                hovered_item: None,
            });
        }
        host.mouse.pos = (40.0, 28.0);
        super::mouse::handle_cursor_moved(&mut host, 41.0, 29.0, false);
        super::mouse::handle_mouse_wheel(&mut host, 0.0, -1.0, false);
        assert_eq!(
            host.input.endpoints[&id].terminal.lock().viewport_offset(),
            0
        );
        for button in [MouseButton::Middle, MouseButton::Right, MouseButton::Left] {
            super::mouse::handle_mouse_input(&mut host, true, button, false);
            super::mouse::handle_mouse_input(&mut host, false, button, false);
            assert!(host.input.endpoints[&id].pending_local_paste.is_none());
            assert!(host.mouse.reported_presses.is_empty());
        }
        let writer = &mut host.input.endpoints.get_mut(&id).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
    }
}

#[cfg(unix)]
#[test]
fn tab_and_gutter_menus_replace_each_other_and_route_the_visible_action() {
    use crate::app_events::AppEvent;

    let (mut host, actions) = headless_host();
    let tab = ViewId(1);
    let tab_bar_id = TabId(10);
    let mut term = TestTerm::new(10, 4, 100, 16, 8);
    term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
    term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07ab\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
    term.process(b"\x1b]133;A\x07$ next");
    term.set_viewport_offset(u32::MAX);
    let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![tab_bar_id];
        state.splits.add_single_tab(tab_bar_id, tab, None);
        state.tab_count = 1;
        state.cell_width = 8;
        state.cell_height = 16;
        state.gutter_width = 12;
    }
    let click = |host: &mut WindowHost, x, y, button| {
        handle_cursor_moved(host, x, y, false);
        handle_mouse_input(host, true, button, false);
        handle_mouse_input(host, false, button, false);
    };

    click(&mut host, 16.0, 12.0, MouseButton::Right);
    assert!(host.render.input_state.lock().tab_context_menu.is_some());
    click(&mut host, 8.0, 29.0, MouseButton::Left);
    handle_cursor_moved(&mut host, 32.0, 58.0, false);
    {
        let state = host.render.input_state.lock();
        assert!(state.tab_context_menu.is_none());
        assert_eq!(state.gutter_popup.as_ref().unwrap().hovered_item, Some(0));
        assert_eq!(state.overlays().image_hover_pointer, None);
    }
    click(&mut host, 32.0, 58.0, MouseButton::Left);
    let terminal = host.input.endpoints[&tab].terminal.clone();
    assert_eq!(
        terminal
            .lock()
            .pane()
            .clipboard
            .get(ClipboardKind::Clipboard)
            .as_deref(),
        Some("ab")
    );
    assert!(matches!(
        actions.try_recv(),
        Ok(AppEvent::Tab(id, TabMessage::SelectionCopied { .. })) if id == tab
    ));

    click(&mut host, 8.0, 29.0, MouseButton::Left);
    assert!(host.render.input_state.lock().gutter_popup.is_some());
    assert!(terminal.lock().selection().is_some());
    click(&mut host, 16.0, 12.0, MouseButton::Right);
    assert!(terminal.lock().selection().is_none());
    handle_cursor_moved(&mut host, 32.0, 74.0, false);
    {
        let state = host.render.input_state.lock();
        assert!(state.gutter_popup.is_none());
        assert_eq!(
            state.tab_context_menu.as_ref().unwrap().hovered_item,
            Some(3)
        );
        assert_eq!(state.overlays().image_hover_pointer, None);
    }
    click(&mut host, 32.0, 74.0, MouseButton::Left);
    assert_eq!(
        host.render
            .input_state
            .lock()
            .overlays()
            .image_hover_pointer,
        Some((32.0, 74.0))
    );
    assert!(matches!(
        actions.try_recv(),
        Ok(AppEvent::WindowLifecycle(_, crate::app_events::WindowLifecycleEvent::MoveTab(id, TabDestination::NewWindow(None))))
            if id == tab_bar_id
    ));
}

#[cfg(unix)]
#[test]
fn terminal_mouse_protocol_ignores_chrome_and_unmatched_releases() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let id = ViewId(1);
    let mut terminal = TestTerm::new_80x24();
    terminal.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
    let (endpoint, _pty, mut reader) = ready_echo_pty(id, terminal.inner);
    let timeout = Duration::from_secs(5);
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), id, None);
        state.tab_count = 1;
        state.cell_width = 8;
        state.cell_height = 16;
    }
    host.mouse.pos = (16.0, 2.0);
    crate::window_host::mouse::handle_mouse_wheel(&mut host, 0.0, -1.0, false);
    crate::window_host::mouse::handle_mouse_input(&mut host, true, MouseButton::Right, false);
    host.mouse.pos = (16.0, 32.0);
    crate::window_host::mouse::handle_mouse_input(&mut host, false, MouseButton::Right, false);
    let writer = &mut host.input.endpoints.get_mut(&id).unwrap().writer;
    writer.write(b"marker").unwrap();
    assert_eq!(read_pty_until(&mut reader, b"marker", timeout), b"marker");

    crate::window_host::interaction::update_tab_context_menu(&host.render, None);
    crate::window_host::mouse::handle_mouse_wheel(&mut host, 0.0, -1.0, false);
    host.input
        .endpoints
        .get_mut(&id)
        .unwrap()
        .writer
        .write(b"!")
        .unwrap();
    let reported = read_pty_until(&mut reader, b"!", timeout);
    assert_eq!(reported, b"\x1b[<65;3;1M!");
}

#[cfg(unix)]
#[test]
fn outside_middle_press_dismisses_tab_menu_without_reporting_the_click() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let id = ViewId(1);
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
    let (endpoint, _pty, mut reader) = ready_echo_pty(id, term.inner);
    let timeout = Duration::from_secs(5);
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), id, None);
        state.tab_count = 1;
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_context_menu = Some(renderer41::TabContextMenu {
            tab_id: TabId(1),
            x: 32.0,
            hovered_item: None,
        });
    }
    host.mouse.pos = (16.0, 32.0);
    handle_mouse_input(&mut host, true, MouseButton::Middle, false);
    assert!(host.render.input_state.lock().tab_context_menu.is_none());
    handle_mouse_input(&mut host, false, MouseButton::Middle, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    host.input
        .endpoints
        .get_mut(&id)
        .unwrap()
        .writer
        .write(b"!")
        .unwrap();
    assert_eq!(
        read_pty_until(&mut reader, b"!", timeout),
        b"\x1b[<0;3;1M\x1b[<0;3;1m!"
    );
}

#[cfg(unix)]
#[test]
fn outside_middle_press_dismisses_menus_without_pasting_primary_selection() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut term = TestTerm::new_80x24();
    term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
    term.pane()
        .clipboard
        .set(ClipboardKind::Primary, "primary text");
    let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
        state.cell_width = 8;
        state.cell_height = 16;
        state.gutter_width = 12;
        state.tab_context_menu = Some(renderer41::TabContextMenu {
            tab_id: TabId(1),
            x: 32.0,
            hovered_item: None,
        });
    }
    host.mouse.pos = (16.0, 32.0);

    handle_mouse_input(&mut host, true, MouseButton::Middle, false);
    handle_mouse_input(&mut host, false, MouseButton::Middle, false);
    assert!(host.render.input_state.lock().tab_context_menu.is_none());
    assert!(host.input.endpoints[&tab].pending_local_paste.is_none());

    host.render.input_state.lock().gutter_popup = Some(renderer41::GutterPopup {
        view_id: tab,
        text: Default::default(),
        anchor_x: 32.0,
        anchor_y: 48.0,
        duration_text: None,
        hovered_item: None,
    });

    handle_mouse_input(&mut host, true, MouseButton::Middle, false);
    handle_mouse_input(&mut host, false, MouseButton::Middle, false);
    assert!(host.render.input_state.lock().gutter_popup.is_none());
    assert!(host.input.endpoints[&tab].pending_local_paste.is_none());

    let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
    assert_eq!(
        capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
        b"|"
    );
}

#[cfg(unix)]
#[test]
fn a_new_shell_uses_home_after_the_launch_directory_disappears() {
    use std::time::Duration;

    let root = tempfile::tempdir().unwrap();
    let initial = root.path().join("project");
    let home = root.path().join("home");
    std::fs::create_dir(&initial).unwrap();
    std::fs::create_dir(&home).unwrap();
    let (pty, _writer, mut reader) = pty_pipe41::Pty::spawn_with_options(
        ViewId(1),
        TEST_GEOMETRY,
        PtyLaunchOptions {
            command: Some(LaunchCommand::Argv(vec![
                "/bin/sh".into(),
                "-c".into(),
                "pwd -P; exec cat".into(),
            ])),
            cwd: Some(initial.clone()),
            ..PtyLaunchOptions::default()
        },
        std::sync::Arc::new(std::sync::OnceLock::from(std::thread::current())),
        |_, _| {},
    )
    .unwrap();
    let timeout = Duration::from_secs(5);
    let initial_output = format!("{}\r\n", initial.canonicalize().unwrap().display());
    assert_eq!(
        read_pty_until(&mut reader, initial_output.as_bytes(), timeout),
        initial_output.as_bytes(),
    );
    std::fs::remove_dir(&initial).unwrap();
    let mut source = crate::session::LaunchDirectorySource {
        foreground: pty.foreground(),
        reported: Some(initial.clone()),
        initial: Some(initial.clone()),
        home: Some(home.clone()),
        argument: Some(initial.to_str().unwrap().to_owned()),
    };
    let prepare = |source| {
        crate::session::SessionLaunch {
            directory_source: Some(source),
            ..Default::default()
        }
        .prepare()
    };
    assert_eq!(
        prepare(source.clone()).err().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
    source.argument = Some(".".into());
    assert_eq!(prepare(source.clone()).unwrap().cwd, Some(home.clone()));
    let mut without_base = source.clone();
    without_base.home = None;
    assert_eq!(
        prepare(without_base.clone()).err().unwrap().kind(),
        std::io::ErrorKind::InvalidInput
    );
    without_base.argument = Some(home.to_str().unwrap().to_owned());
    assert_eq!(prepare(without_base).unwrap().cwd, Some(home.clone()));
    source.argument = None;
    let launch = prepare(source).unwrap();
    assert_eq!(launch.cwd.as_deref(), Some(home.as_path()));
    let (_child, _writer, mut reader) = pty_pipe41::Pty::spawn_with_options(
        ViewId(2),
        TEST_GEOMETRY,
        PtyLaunchOptions {
            command: Some(LaunchCommand::Argv(vec![
                "/bin/sh".into(),
                "-c".into(),
                "pwd -P".into(),
            ])),
            cwd: launch.cwd,
            ..PtyLaunchOptions::default()
        },
        std::sync::Arc::new(std::sync::OnceLock::from(std::thread::current())),
        |_, _| {},
    )
    .unwrap();
    let expected = format!("{}\r\n", home.canonicalize().unwrap().display());
    assert_eq!(
        read_pty_until(&mut reader, expected.as_bytes(), timeout),
        expected.as_bytes()
    );
}

#[cfg(unix)]
#[test]
fn recording_confirmation_cannot_start_on_the_replacement_tab() {
    let (mut host, _) = headless_host();
    let original = ViewId(1);
    let replacement = ViewId(2);
    let (endpoint, _original_pty, _original_reader) =
        test_pty(original, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(original, endpoint);
    let (endpoint, _pty, _reader) = test_pty(replacement, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(replacement, endpoint);
    host.input.active_tab = Some(original);
    show_recording_start_popup(&mut host, original, "original.rec".into());
    activate_input_tab(&mut host, Some(replacement));
    assert!(!handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Enter)
    ));
    for id in [original, replacement] {
        let endpoint = &host.input.endpoints[&id];
        assert!(endpoint.recording_start == super::state::RecordingStart::Idle);
        assert!(!endpoint.recorder.is_busy());
    }
    assert!(host.render.input_state.lock().recording_popup.is_none());
}

#[cfg(unix)]
#[test]
fn history_mutation_removes_selected_completions_from_every_tab() {
    let (mut host, _) = headless_host();
    let store_dir = tempfile::tempdir().unwrap();
    let store = history41::open_recovering(&store_dir.path().join("history.sqlite3")).unwrap();
    let config = config41::CommandEditorConfig::default();
    history41::store_command(
        &store,
        crate::history_runtime::store_request(
            "cargo clippy --all".into(),
            store_dir.path().into(),
            &config,
        ),
    )
    .unwrap();
    let query = || {
        history41::recent_commands(&store, history41::HistoryQuery::cwd(store_dir.path(), 10))
            .unwrap()
    };
    let settings = EditorSettings {
        history_entries: query()
            .into_iter()
            .map(|entry| commands41::HistoryEntry::external(entry.command))
            .collect(),
        ..Default::default()
    };
    let mut ptys = Vec::new();
    for id in [ViewId(1), ViewId(2)] {
        let (mut endpoint, pty, reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        ptys.push((pty, reader));
        let editor = &mut endpoint.shell_editor.editor;
        commands41::apply_input(editor, EditorInput::Insert("cargo".into()), &settings);
        commands41::apply_input(editor, EditorInput::HistoryNext, &settings);
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some(" clippy --all")
        );
        host.input.endpoints.insert(id, endpoint);
    }
    history41::clear_all(&store).unwrap();
    host.invalidate_persistent_history();
    assert!(query().is_empty());
    let settings = EditorSettings::default();
    for endpoint in host.input.endpoints.values_mut() {
        let editor = &mut endpoint.shell_editor.editor;
        assert!(editor.displayed_view(&settings).candidates.is_empty());
        commands41::apply_input(editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "cargo");
    }
}

#[cfg(unix)]
#[test]
fn selection_copy_waits_for_success_and_keeps_a_new_selection() {
    use std::time::Duration;

    use clip41::WriteOutcome;

    use crate::app_events::AppEvent;

    let (mut host, replies) = headless_host();
    let tab = ViewId(1);
    let mut term = TestTerm::new_80x24();
    term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
    let (mut endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
    commands41::apply_input(
        &mut endpoint.shell_editor.editor,
        EditorInput::Insert("copy me".into()),
        &EditorSettings::default(),
    );
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);

    for (outcome, reselect) in [
        (WriteOutcome::LocalOnly, false),
        (WriteOutcome::Failed, false),
        (WriteOutcome::System, true),
        (WriteOutcome::System, false),
    ] {
        commands41::select_range(
            &mut host
                .input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .shell_editor
                .editor,
            0,
            4,
        );
        assert!(
            copy_active_selection_to_clipboard(
                &mut host,
                tab,
                ClipboardKind::Clipboard,
                true,
                true
            )
            .is_some()
        );
        assert_eq!(
            selected_text(&host.input.endpoints[&tab].shell_editor.editor).as_deref(),
            Some("copy")
        );
        let clear = loop {
            if let AppEvent::Tab(id, TabMessage::SelectionCopied { outcome, clear }) =
                replies.recv_timeout(Duration::from_secs(5)).unwrap()
            {
                assert_eq!(id, tab);
                assert_eq!(outcome, WriteOutcome::LocalOnly);
                break clear;
            }
        };
        if reselect {
            commands41::select_range(
                &mut host
                    .input
                    .endpoints
                    .get_mut(&tab)
                    .unwrap()
                    .shell_editor
                    .editor,
                0,
                4,
            );
        }
        host.handle_tab_message(tab, TabMessage::SelectionCopied { outcome, clear });
        assert_eq!(
            selected_text(&host.input.endpoints[&tab].shell_editor.editor).as_deref(),
            (outcome != WriteOutcome::System || reselect).then_some("copy"),
        );
    }
}

#[cfg(unix)]
#[test]
fn focus_reports_follow_the_active_tab_without_resetting_its_viewport() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;
    use winit::event::WindowEvent;

    let (mut host, _) = headless_host();
    let attach = |host: &mut WindowHost, id| {
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        for _ in 0..12 {
            term.process(b"history\r\n");
        }
        term.process(b"\x1b[?1004h");
        assert_eq!(term.scroll_viewport_up(6), 6);
        let (endpoint, pty, reader) = ready_echo_pty(id, term.inner);
        host.input.endpoints.insert(id, endpoint);
        (pty, reader)
    };
    let a = ViewId(1);
    let b = ViewId(2);
    let (_pty_a, mut reader_a) = attach(&mut host, a);
    let (_pty_b, mut reader_b) = attach(&mut host, b);

    let check = |host: &mut WindowHost, id, reader: &mut pty_pipe41::PtyReader, expected: &[u8]| {
        let endpoint = host.input.endpoints.get_mut(&id).unwrap();
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, reader, Duration::from_secs(5)),
            expected
        );
        assert_eq!(endpoint.terminal.lock().viewport_offset(), 6);
    };

    activate_input_tab(&mut host, Some(a));
    activate_input_tab(&mut host, Some(b));
    check(&mut host, a, &mut reader_a, b"|");
    check(&mut host, b, &mut reader_b, b"|");

    host.handle_window_event(WindowEvent::Focused(true), false);
    check(&mut host, b, &mut reader_b, b"\x1b[I|");
    activate_input_tab(&mut host, Some(a));
    activate_input_tab(&mut host, Some(a));
    check(&mut host, a, &mut reader_a, b"\x1b[I|");
    check(&mut host, b, &mut reader_b, b"\x1b[O|");

    host.handle_window_event(WindowEvent::Focused(false), false);
    host.handle_window_event(WindowEvent::Focused(false), false);
    activate_input_tab(&mut host, Some(b));
    check(&mut host, a, &mut reader_a, b"\x1b[O|");
    check(&mut host, b, &mut reader_b, b"|");
    host.handle_window_event(WindowEvent::Focused(true), false);
    check(&mut host, a, &mut reader_a, b"|");
    check(&mut host, b, &mut reader_b, b"\x1b[I|");
}

#[cfg(unix)]
#[test]
fn canceling_recording_close_resumes_pending_permissions() {
    let (mut host, _) = headless_host();
    let id = ViewId(1);
    let (endpoint, _pty, _reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    recording::set_test_recording_close_prompt(&mut host, vec![id]);
    request_permission(
        &mut host,
        id,
        PermissionRequest::ItermDownload(terminal41::ItermDownload {
            suggested_name: Some("pending.txt".into()),
            bytes: vec![b'x'],
        }),
    );
    assert!(host.modals.permissions.active().is_none());
    assert!(handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Escape)
    ));
    assert!(host.modals.permissions.active().is_some());
    assert!(host.modals.permissions.queued().is_empty());
}

#[cfg(unix)]
#[test]
fn a_new_transfer_window_delivers_queued_text_only_when_its_tab_attaches() {
    let (mut host, _) = headless_host();
    let (events, actions) = std::sync::mpsc::channel();
    host.render.event_tx = events;
    let tab_id = TabId(40);
    let id = ViewId(4);
    host.input.new_tab_input = Some(NewTabInput {
        transferring_tab: Some(tab_id),
        ..Default::default()
    });
    host.handle_window_event(
        winit::event::WindowEvent::Ime(winit::event::Ime::Commit("first".into())),
        false,
    );
    super::events::open_input_tab(&mut host);
    assert!(
        actions
            .try_iter()
            .all(|action| !matches!(action, crate::renderer::RenderEvent::SpawnNewTab { .. }))
    );
    host.finish_input_transfer(TabId(20), ViewId(2));
    assert!(
        host.input
            .new_tab_input
            .as_ref()
            .unwrap()
            .has_queued_events()
    );
    let (mut endpoint, _pty, mut reader) = ready_echo_pty(id, TestTerm::new_80x24().inner);
    let timeout = std::time::Duration::from_secs(5);
    let environment = vec![(
        "TERM41_TRANSFER_TEST".into(),
        "from the attached tab".into(),
    )];
    endpoint.launch.environment = Some(environment.clone().into());
    host.input.endpoints.insert(id, endpoint);
    host.finish_input_transfer(tab_id, id);
    host.finish_input_transfer(tab_id, id);
    let launch = actions
        .try_iter()
        .find_map(|action| match action {
            crate::renderer::RenderEvent::SpawnNewTab { launch, .. } => Some(launch),
            _ => None,
        })
        .unwrap();
    assert_eq!(launch.environment.as_deref(), Some(environment.as_slice()));
    let writer = &mut host.input.endpoints.get_mut(&id).unwrap().writer;
    assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"first|");
}

#[cfg(all(unix, feature = "hardware-accelerated"))]
#[test]
fn session_stops_posting_startup_redraws_at_gpu_handoff() {
    use crate::app_events::AppEvent;
    use crate::session::notify_snapshot_ready;

    let (mut host, events) = headless_host();
    let tab_id = ViewId(1);
    let (endpoint, _pty, _reader) = test_pty(
        tab_id,
        terminal41::test_support::TestTerm::new_80x24().inner,
        "exec cat",
    );
    let route = endpoint.route.clone();
    route.view.lock().startup_redraw = Some(host.render.event_proxy.clone());
    host.input.endpoints.insert(tab_id, endpoint);

    let (release, tabs) = std::sync::mpsc::sync_channel(1);
    host.startup.release_tx = Some(release);
    host.handle_message(WindowMessage::Surface(SurfaceMessage::TakeStartupTabs))
        .unwrap();
    assert!(tabs.try_recv().unwrap().is_empty());

    for _ in 0..3 {
        notify_snapshot_ready(&route.view.lock());
    }
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(
                event,
                AppEvent::Window(
                    _,
                    WindowMessage::Software(SoftwareRendererUpdate::RequestRedraw)
                )
            ))
            .count(),
        3
    );

    let (reply, released) = std::sync::mpsc::sync_channel(1);
    host.handle_message(WindowMessage::Surface(SurfaceMessage::ReleaseStartup {
        reply,
    }))
    .unwrap();
    assert_eq!(released.try_recv(), Ok(()));
    for _ in 0..3 {
        notify_snapshot_ready(&route.view.lock());
    }
    assert!(events.try_recv().is_err());
}

#[cfg(unix)]
#[test]
fn palette_owns_mouse_motion_wheel_and_release_until_dismissed() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let tab_id = ViewId(1);
    let mut term = terminal41::test_support::TestTerm::new_80x24();
    term.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
    let (endpoint, _pty, mut reader) = ready_echo_pty(tab_id, term.inner);
    let timeout = Duration::from_secs(5);
    host.input.endpoints.insert(tab_id, endpoint);
    host.input.active_tab = Some(tab_id);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
    }
    host.mouse.mouse_buttons.left = true;
    host.mouse.left_drag_active = true;
    host.mouse.selection_drag_moved = true;
    host.mouse.selection_autoscroll_next = Some(std::time::Instant::now());
    open_command_palette(&mut host);
    assert!(!host.mouse.left_drag_active);
    handle_cursor_moved(&mut host, 48.0, 80.0, false);
    handle_mouse_wheel(&mut host, 0.0, -1.0, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(!host.mouse.mouse_buttons.left);
    assert!(!host.mouse.left_drag_active);
    assert!(host.mouse.selection_autoscroll_next.is_none());
    let writer = &mut host.input.endpoints.get_mut(&tab_id).unwrap().writer;
    assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");

    close_command_palette(&mut host);
    handle_cursor_moved(&mut host, 48.0, 80.0, false);
    let writer = &mut host.input.endpoints.get_mut(&tab_id).unwrap().writer;
    assert!(capture_pty_input(writer, &mut reader, timeout).starts_with(b"\x1b[<35;"));

    host.mouse.left_drag_active = true;
    host.mouse.selection_autoscroll_next = Some(std::time::Instant::now());
    host.handle_window_event(winit::event::WindowEvent::Focused(false), false);
    assert!(!host.mouse.left_drag_active);
    assert!(host.mouse.selection_autoscroll_next.is_none());
}

#[cfg(unix)]
#[test]
fn ctrl_click_routes_full_osc8_url_to_permission_review() {
    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let url = format!("https://example.test/{}?tail=END", "x".repeat(4030));
    let mut terminal = TestTerm::new_80x24();
    terminal.process(format!("\x1b[?1049h\x1b]8;;{url}\x07link\x1b]8;;\x07").as_bytes());
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
    }
    host.keyboard.modifiers = ModifiersState::CONTROL;
    handle_cursor_moved(&mut host, 12.0, 32.0, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(
        matches!(host.modals.permissions.active().as_ref().map(|modal| &modal.request),
        Some(PermissionRequest::OpenLink(link)) if link == &url)
    );
    let state = host.render.input_state.lock();
    let modal = state.permission_modal.as_ref().unwrap();
    assert_eq!(
        modal.feature(),
        format!("Tab 1: Open link in browser\n{url}")
    );
}

#[cfg(unix)]
#[test]
fn ctrl_click_routes_plain_text_url_and_wrapped_url_to_permission_review() {
    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut terminal = TestTerm::new(20, 4, 100, 16, 8);
    terminal.process(b"\x1b[?1049hSee (https://example.test/wrapped/path).");
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
    }
    let tab_bar = renderer41::layout::tab_bar_height(16);
    host.metrics.window_size = (20 * 8, tab_bar + 4 * 16);

    // Click on the continuation row (row 1, col 4 -> ".test/wrapped/path").
    let x = 4.0 * 8.0 + 4.0;
    let y = f64::from(tab_bar + 16 + 8);
    host.keyboard.modifiers = ModifiersState::CONTROL;
    handle_cursor_moved(&mut host, x, y, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(matches!(
        host.modals
            .permissions
            .active()
            .as_ref()
            .map(|modal| &modal.request),
        Some(PermissionRequest::OpenLink(link)) if link == "https://example.test/wrapped/path"
    ));
}

#[cfg(unix)]
#[test]
fn ctrl_click_isolates_pinned_prompt_from_viewport_wrapping() {
    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut terminal = TestTerm::new(20, 3, 100, 16, 8);
    terminal.process(
        b"\x1b]133;A\x07https://prompt.test/long/path\x1b]133;B\x07\r\n\x1b]133;C\x07out1\r\nout2",
    );
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
    }
    let tab_bar = renderer41::layout::tab_bar_height(16);
    host.metrics.window_size = (20 * 8, tab_bar + 3 * 16);
    host.keyboard.modifiers = ModifiersState::CONTROL;

    // Row 1 does not wrap backward into the pinned prompt on row 0.
    let x = 2.0 * 8.0 + 4.0;
    let row1_y = f64::from(tab_bar + 16 + 8);
    handle_cursor_moved(&mut host, x, row1_y, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(host.modals.permissions.active().is_none());

    // Clicking the pinned prompt on row 0 opens only the visible portion in
    // that prompt row, without wrapping into row 1.
    let row0_y = f64::from(tab_bar + 8);
    handle_cursor_moved(&mut host, x, row0_y, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(matches!(
        host.modals
            .permissions
            .active()
            .as_ref()
            .map(|modal| &modal.request),
        Some(PermissionRequest::OpenLink(link)) if link == "https://prompt.test/"
    ));
}

#[cfg(unix)]
#[test]
fn ctrl_click_on_synchronized_scene_opens_displayed_plain_text_url() {
    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut terminal = TestTerm::new_80x24();
    terminal.process(b"\x1b[?1049hhttps://displayed.example");
    let presented_snap = std::sync::Arc::new(terminal41::snapshot_terminal(&mut terminal.inner));
    // Begin synchronized update and overwrite the live row so live !=
    // presented.
    terminal.process(b"\x1b[?2026h\x1b[1;1H\x1b[2Khttps://live-unpresented.example");
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: presented_snap,
            images: std::sync::Arc::new([]),
            blink_sampled_at: std::time::Instant::now(),
        });
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
        state.last_presented_tab = Some(tab);
    }
    let tab_bar = renderer41::layout::tab_bar_height(16);
    host.metrics.window_size = (80 * 8, tab_bar + 24 * 16);
    host.keyboard.modifiers = ModifiersState::CONTROL;
    let x = 4.0 * 8.0 + 4.0;
    let y = f64::from(tab_bar + 8);
    handle_cursor_moved(&mut host, x, y, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(matches!(
        host.modals
            .permissions
            .active()
            .as_ref()
            .map(|modal| &modal.request),
        Some(PermissionRequest::OpenLink(link)) if link == "https://displayed.example"
    ));
}

#[cfg(unix)]
#[test]
fn ctrl_shift_click_opens_live_osc8_link_even_with_surviving_captured_selection() {
    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut terminal = TestTerm::new_80x24();
    terminal.process(
        b"\x1b[?1049h\x1b[?1000hword \x1b]8;;https://osc8-shift.example\x07link\x1b]8;;\x07",
    );
    let snap = std::sync::Arc::new(terminal41::snapshot_terminal(&mut terminal.inner));
    let captured = std::sync::Arc::new(
        terminal41::selection::CapturedSelection::start(
            snap.clone(),
            0,
            0,
            terminal41::selection::SelectionMode::Word,
        )
        .expect("captured selection on word"),
    );
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: snap,
            images: std::sync::Arc::new([]),
            blink_sampled_at: std::time::Instant::now(),
        });
    endpoint.route.with_presentation(|_, sel| {
        *sel = Some(captured);
    });
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
        state.last_presented_tab = Some(tab);
    }
    let tab_bar = renderer41::layout::tab_bar_height(16);
    host.metrics.window_size = (80 * 8, tab_bar + 24 * 16);
    let link_x = 6.0 * 8.0 + 4.0;
    let row0_y = f64::from(tab_bar + 8);

    host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
    handle_cursor_moved(&mut host, link_x, row0_y, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(matches!(
        host.modals
            .permissions
            .active()
            .as_ref()
            .map(|modal| &modal.request),
        Some(PermissionRequest::OpenLink(link)) if link == "https://osc8-shift.example"
    ));
}

#[cfg(unix)]
#[test]
fn ctrl_shift_click_on_unsupported_osc8_scheme_extends_captured_selection() {
    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut terminal = TestTerm::new_80x24();
    terminal.process(b"\x1b[?1049hword \x1b]8;;file:///etc/passwd\x07link\x1b]8;;\x07");
    let snap = std::sync::Arc::new(terminal41::snapshot_terminal(&mut terminal.inner));
    let captured = std::sync::Arc::new(
        terminal41::selection::CapturedSelection::start(
            snap.clone(),
            0,
            0,
            terminal41::selection::SelectionMode::Word,
        )
        .expect("captured selection on word"),
    );
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: snap,
            images: std::sync::Arc::new([]),
            blink_sampled_at: std::time::Instant::now(),
        });
    endpoint.route.with_presentation(|_, sel| {
        *sel = Some(captured);
    });
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
        state.last_presented_tab = Some(tab);
    }
    let tab_bar = renderer41::layout::tab_bar_height(16);
    host.metrics.window_size = (80 * 8, tab_bar + 24 * 16);
    let link_x = 6.0 * 8.0 + 4.0;
    let row0_y = f64::from(tab_bar + 8);

    host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
    handle_cursor_moved(&mut host, link_x, row0_y, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    assert!(host.mouse.left_drag_active);
    assert!(host.modals.permissions.active().is_none());
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
}

#[test]
fn physical_modifier_keys_update_url_hover_before_modifiers_changed() {
    use winit::event::ElementState;
    use winit::keyboard::Key;
    use winit::keyboard::KeyCode;
    use winit::keyboard::NamedKey;
    use winit::keyboard::PhysicalKey;

    let (mut host, _) = headless_host();
    {
        let mut state = host.render.input_state.lock();
        state.image_hover_pointer = Some((40.0, 40.0));
    }
    assert_eq!(host.render.input_state.lock().url_hover_pointer(), None);

    // Pressing physical Control enables URL hover before ModifiersChanged.
    super::input::sync_modifier_key_from_keyboard_event(
        &mut host.keyboard,
        PhysicalKey::Code(KeyCode::ControlLeft),
        &Key::Named(NamedKey::Control),
        ElementState::Pressed,
    );
    super::input::sync_url_hover_modifiers(&mut host);
    assert_eq!(
        host.render.input_state.lock().url_hover_pointer(),
        Some((40.0, 40.0))
    );

    // Adding physical Alt disables URL hover to match rectangular selection.
    super::input::sync_modifier_key_from_keyboard_event(
        &mut host.keyboard,
        PhysicalKey::Code(KeyCode::AltLeft),
        &Key::Named(NamedKey::Alt),
        ElementState::Pressed,
    );
    super::input::sync_url_hover_modifiers(&mut host);
    assert_eq!(host.render.input_state.lock().url_hover_pointer(), None);

    // Releasing physical Alt restores URL hover while physical Ctrl is held.
    super::input::sync_modifier_key_from_keyboard_event(
        &mut host.keyboard,
        PhysicalKey::Code(KeyCode::AltLeft),
        &Key::Named(NamedKey::Alt),
        ElementState::Released,
    );
    super::input::sync_url_hover_modifiers(&mut host);
    assert_eq!(
        host.render.input_state.lock().url_hover_pointer(),
        Some((40.0, 40.0))
    );
}

#[cfg(unix)]
#[test]
fn ctrl_hover_motion_only_requests_redraw_when_hovered_cell_changes() {
    use term41::Redraw;

    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut terminal = TestTerm::new_80x24();
    terminal.process(b"\x1b[?1049hhttps://hover.example");
    let snap = std::sync::Arc::new(terminal41::snapshot_terminal(&mut terminal.inner));
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: snap,
            images: std::sync::Arc::new([]),
            blink_sampled_at: std::time::Instant::now(),
        });
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
        state.last_presented_tab = Some(tab);
    }
    let redraw = host.render.thread_handle.clone();
    let tab_bar = renderer41::layout::tab_bar_height(16);
    host.metrics.window_size = (80 * 8, tab_bar + 24 * 16);
    super::input::handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
    let _ = redraw.take_request();

    // Entering col 1, row 0 requests a pointer redraw once.
    let row0_y = f64::from(tab_bar + 4);
    handle_cursor_moved(&mut host, 9.0, row0_y, false);
    assert_ne!(redraw.take_request(), Redraw::None);

    // Moving within the same cell (col 1, row 0) must not request another
    // redraw.
    handle_cursor_moved(&mut host, 14.0, f64::from(tab_bar + 10), false);
    assert_eq!(redraw.take_request(), Redraw::None);

    // Moving into the next cell (col 2, row 0) requests a redraw.
    handle_cursor_moved(&mut host, 18.0, row0_y, false);
    assert_ne!(redraw.take_request(), Redraw::None);

    // Moving into the tab bar clears the hovered cell and requests a redraw
    // once; subsequent motion within the same tab bar region does not redraw.
    handle_cursor_moved(&mut host, 18.0, 6.0, false);
    assert_ne!(redraw.take_request(), Redraw::None);
    handle_cursor_moved(&mut host, 22.0, 8.0, false);
    assert_eq!(redraw.take_request(), Redraw::None);

    // Pressing Ctrl while stationary over a URL records the hovered cell so
    // moving directly into an excluded region with no other hover state (the
    // main-screen gutter) still requests a redraw to clear the underline, and
    // moving within the gutter does not request further redraws.
    let mut main_terminal = TestTerm::new_80x24();
    main_terminal.process(b"https://hover.example");
    let main_snap = std::sync::Arc::new(terminal41::snapshot_terminal(&mut main_terminal.inner));
    let (main_endpoint, _main_pty, _main_reader) =
        test_pty(ViewId(2), main_terminal.inner, "exec cat");
    main_endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: main_snap,
            images: std::sync::Arc::new([]),
            blink_sampled_at: std::time::Instant::now(),
        });
    host.input.active_tab = Some(ViewId(2));
    host.input.endpoints.insert(ViewId(2), main_endpoint);
    {
        let mut state = host.render.input_state.lock();
        state.gutter_width = 16;
        state.last_presented_tab = Some(ViewId(2));
    }
    let main_row_y = f64::from(tab_bar + 23 * 16 + 4);
    super::input::handle_modifiers_changed(&mut host, ModifiersState::empty());
    handle_cursor_moved(&mut host, 26.0, main_row_y, false);
    let _ = redraw.take_request();
    super::input::handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
    assert_ne!(redraw.take_request(), Redraw::None);
    handle_cursor_moved(&mut host, 4.0, main_row_y, false);
    assert_ne!(redraw.take_request(), Redraw::None);
    handle_cursor_moved(&mut host, 8.0, main_row_y, false);
    assert_eq!(redraw.take_request(), Redraw::None);

    // Enabling `detect_urls` via config reload while Ctrl is held over a URL
    // must still clear the underline when the next pointer move enters the
    // gutter.
    host.render.input_state.lock().set_detect_urls(false);
    handle_cursor_moved(&mut host, 26.0, main_row_y, false);
    let _ = redraw.take_request();
    host.render.input_state.lock().set_detect_urls(true);
    handle_cursor_moved(&mut host, 4.0, main_row_y, false);
    assert_ne!(redraw.take_request(), Redraw::None);
}

#[cfg(unix)]
#[test]
fn command_completion_popup_blocks_url_hover_and_ctrl_click() {
    use commands41::CommandEditorCursorStyle;
    use commands41::CommandLineView;

    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut terminal = TestTerm::new(80, 6, 100, 16, 8);
    // Print a URL on the row directly above the bottom prompt row so the
    // completion popup (placed above the caret when at the bottom row) covers
    // the left portion of the URL while leaving its right tail uncovered.
    terminal.process(b"line0\r\nline1\r\nline2\r\nline3\r\nhttps://covered.example/path\r\n$ ");
    let (_, snapshot_output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
    let snapshot_output = parking_lot::Mutex::new(snapshot_output);
    let snap = snapshot_output.lock().read().clone();
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: snap.clone(),
            images: std::sync::Arc::new([]),
            blink_sampled_at: std::time::Instant::now(),
        });
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    let editor = CommandLineView {
        text: "cd ".into(),
        cursor: 3,
        cursor_style: CommandEditorCursorStyle::Beam,
        spans: Vec::new(),
        selection: None,
        completion: None,
        candidates: vec!["alpha".into(), "beta".into()],
        candidate_index: 0,
    };
    let tab_bar = renderer41::layout::tab_bar_height(16);
    let surface_h = tab_bar + 6 * 16;
    host.metrics.window_size = (80 * 8, surface_h);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
        state.last_presented_tab = Some(tab);
        std::sync::Arc::make_mut(&mut state.command_editor_config).enabled = true;
        state.command_editor_views.insert(tab, editor);
    }
    super::input::handle_modifiers_changed(&mut host, ModifiersState::CONTROL);

    // Row 4 holds `https://covered.example/path`, and the caret is at row 5,
    // col 2, so the 2-row completion popup covers rows 3..5 and cols 2..9.
    let url_y = f64::from(tab_bar + 4 * 16 + 8);
    let covered_x = 4.0 * 8.0 + 4.0;
    let uncovered_x = 20.0 * 8.0 + 4.0;

    // Hovering inside the completion popup must not underline the URL beneath.
    handle_cursor_moved(&mut host, covered_x, url_y, false);
    {
        let endpoint = host.input.endpoints.get(&tab).unwrap();
        let snapshots = crate::renderer::frame_prep::collect_window_snapshots(
            std::iter::once((tab, &snapshot_output)),
            tab,
            &snapshot_output,
        );
        let pane_sources = [crate::renderer::frame_prep::PaneFrameSource {
            source: crate::renderer::frame_prep::WindowFrameSource {
                id: tab,
                route: &endpoint.route,
                terminal: &endpoint.terminal,
                worker_failed: false,
                startup_grid: None,
            },
            output: &snapshot_output,
            rect: view41::ViewRect::new(0, tab_bar, 80 * 8, surface_h.saturating_sub(tab_bar)),
        }];
        let frame = crate::renderer::frame_prep::prepare_window_frame(
            tab,
            &pane_sources,
            &[],
            snapshots,
            16,
            Some(tab),
            None,
            &host.render.input_state,
            None,
        );
        assert_eq!(frame.panes[0].terminal.hovered_link, None);
    }

    // Ctrl+clicking inside the completion popup must not request link open.
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(host.render.input_state.lock().permission_modal.is_none());

    // Hovering and Ctrl+clicking the uncovered portion of the URL still works.
    handle_cursor_moved(&mut host, uncovered_x, url_y, false);
    {
        let endpoint = host.input.endpoints.get(&tab).unwrap();
        let snapshots = crate::renderer::frame_prep::collect_window_snapshots(
            std::iter::once((tab, &snapshot_output)),
            tab,
            &snapshot_output,
        );
        let pane_sources = [crate::renderer::frame_prep::PaneFrameSource {
            source: crate::renderer::frame_prep::WindowFrameSource {
                id: tab,
                route: &endpoint.route,
                terminal: &endpoint.terminal,
                worker_failed: false,
                startup_grid: None,
            },
            output: &snapshot_output,
            rect: view41::ViewRect::new(0, tab_bar, 80 * 8, surface_h.saturating_sub(tab_bar)),
        }];
        let frame = crate::renderer::frame_prep::prepare_window_frame(
            tab,
            &pane_sources,
            &[],
            snapshots,
            16,
            Some(tab),
            None,
            &host.render.input_state,
            None,
        );
        assert!(frame.panes[0].terminal.hovered_link.is_some());
    }
    // Active terminal IME preedit blocks Ctrl+click URL activation even on the
    // uncovered portion of the URL, matching hover suppression.
    host.render.input_state.lock().preedit = Some(renderer41::PreeditState {
        text: "nihao".into(),
        cursor: None,
        field: renderer41::PreeditField::Terminal,
    });
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(host.render.input_state.lock().permission_modal.is_none());
    host.render.input_state.lock().preedit = None;

    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(host.render.input_state.lock().permission_modal.is_some());
}

#[cfg(unix)]
#[test]
fn foreground_image_blocks_url_hover_and_ctrl_click() {
    let (mut host, _) = headless_host();
    let tab = ViewId(1);
    let mut terminal = TestTerm::new(80, 6, 100, 16, 8);
    // Print a URL on row 0, then place a 10x1 foreground OSC 1337 image over
    // cols 0..10 using `doNotMoveCursor=1`.
    terminal.process(
        concat!(
            "\x1b[?1049hhttps://image-covered.example/path\x1b[1;1H",
            "\x1b]1337;File=inline=1;width=10;height=1;preserveAspectRatio=0;doNotMoveCursor=1:",
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==\x07",
        )
        .as_bytes(),
    );
    let (_, snapshot_output) = terminal41::terminal_snapshot_buffer(&mut terminal.inner);
    let snapshot_output = parking_lot::Mutex::new(snapshot_output);
    let snap = snapshot_output.lock().read().clone();
    assert!(!snap.visuals.images.is_empty());
    let (endpoint, _pty, _reader) = test_pty(tab, terminal.inner, "exec cat");
    endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: snap.clone(),
            images: snap.visuals.images.clone(),
            blink_sampled_at: std::time::Instant::now(),
        });
    host.input.active_tab = Some(tab);
    host.input.endpoints.insert(tab, endpoint);
    let tab_bar = renderer41::layout::tab_bar_height(16);
    let surface_h = tab_bar + 6 * 16;
    host.metrics.window_size = (80 * 8, surface_h);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        state.tab_order = vec![TabId(1)];
        state.splits.add_single_tab(TabId(1), tab, None);
        state.last_presented_tab = Some(tab);
    }
    super::input::handle_modifiers_changed(&mut host, ModifiersState::CONTROL);

    let row0_y = f64::from(tab_bar + 8);
    let covered_x = 3.0 * 8.0 + 4.0;
    let uncovered_x = 20.0 * 8.0 + 4.0;

    // Hover and Ctrl+click over the foreground image must not highlight or
    // activate the hidden URL underneath.
    handle_cursor_moved(&mut host, covered_x, row0_y, false);
    {
        let endpoint = host.input.endpoints.get(&tab).unwrap();
        let snapshots = crate::renderer::frame_prep::collect_window_snapshots(
            std::iter::once((tab, &snapshot_output)),
            tab,
            &snapshot_output,
        );
        let pane_sources = [crate::renderer::frame_prep::PaneFrameSource {
            source: crate::renderer::frame_prep::WindowFrameSource {
                id: tab,
                route: &endpoint.route,
                terminal: &endpoint.terminal,
                worker_failed: false,
                startup_grid: None,
            },
            output: &snapshot_output,
            rect: view41::ViewRect::new(0, tab_bar, 80 * 8, surface_h.saturating_sub(tab_bar)),
        }];
        let frame = crate::renderer::frame_prep::prepare_window_frame(
            tab,
            &pane_sources,
            &[],
            snapshots,
            16,
            None,
            None,
            &host.render.input_state,
            None,
        );
        assert_eq!(frame.panes[0].terminal.hovered_link, None);
    }
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(host.render.input_state.lock().permission_modal.is_none());

    // Hover and Ctrl+click on the uncovered tail of the URL still work.
    handle_cursor_moved(&mut host, uncovered_x, row0_y, false);
    {
        let endpoint = host.input.endpoints.get(&tab).unwrap();
        let snapshots = crate::renderer::frame_prep::collect_window_snapshots(
            std::iter::once((tab, &snapshot_output)),
            tab,
            &snapshot_output,
        );
        let pane_sources = [crate::renderer::frame_prep::PaneFrameSource {
            source: crate::renderer::frame_prep::WindowFrameSource {
                id: tab,
                route: &endpoint.route,
                terminal: &endpoint.terminal,
                worker_failed: false,
                startup_grid: None,
            },
            output: &snapshot_output,
            rect: view41::ViewRect::new(0, tab_bar, 80 * 8, surface_h.saturating_sub(tab_bar)),
        }];
        let frame = crate::renderer::frame_prep::prepare_window_frame(
            tab,
            &pane_sources,
            &[],
            snapshots,
            16,
            None,
            None,
            &host.render.input_state,
            None,
        );
        assert!(frame.panes[0].terminal.hovered_link.is_some());
    }
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    assert!(host.render.input_state.lock().permission_modal.is_some());
}

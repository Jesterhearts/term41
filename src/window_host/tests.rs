use std::collections::HashMap;

use clip41::ClipboardKind;
use commands41::CommandEditor;
use commands41::CommandEditorCursorStyle;
use commands41::CommandLineView;
use commands41::EditorInput;
use commands41::EditorSettings;
use commands41::VimKey;
#[cfg(unix)]
use commands41::selected_text;
use config41::StatusLineMode;
use terminal41::PasteMode;
use terminal41::Terminal;
use terminal41::host;
use terminal41::prompt::CommandBlockCommand;
use terminal41::prompt::CommandTextSource;
#[cfg(unix)]
use terminal41::test_support::TestTerm;
use terminal41::view;
use winit::event::ElementState;
use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
#[cfg(unix)]
use winit::keyboard::KeyLocation;
#[cfg(unix)]
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use super::*;
use crate::mouse_report_position_from_pixels;
use crate::popup_rerun_command_text;
use crate::popup_rerun_paste;
use crate::reset_viewport_and_invalidate;
use crate::selection_autoscroll_direction;
use crate::selection_copy_source;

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
        term.inner.clipboard = clip41::Clipboard::in_memory();
        let kind = clip41::ClipboardKind::Clipboard;
        term.inner.clipboard.set(kind, "previous value");
        let mut config = config41::Config::default();
        config.feature_permissions.clipboard.write = policy;
        term.inner.apply_settings((&config).into());
        term.process(request.as_bytes());
        assert_eq!(term.inner.clipboard.get(kind).as_deref(), Some(expected));
    }
    drop(subscriber_guard);

    let trace = std::fs::read_to_string(trace.path()).unwrap();
    let action = format!(
        "Clipboard {{ operation: \"write\", payload_bytes: {} }}",
        encoded.len()
    );
    assert_eq!(trace.matches(&action).count(), 2);
    assert!(!trace.contains(marker));
    assert!(!trace.contains(encoded));
}

pub(crate) fn headless_host() -> (WindowHost, std::sync::mpsc::Receiver<crate::app::AppEvent>) {
    use std::sync::mpsc;

    let (app_tx, app_rx) = mpsc::channel();
    let host = WindowHost {
        window: None,
        window_occluded: false,
        startup: StartupState {
            launch_presented: false,
            software_only: true,
            presenter: None,
            present_failures: 0,
            tabs: Vec::new(),
            next_redraw: None,
            release_tx: None,
            script_output: None,
            #[cfg(feature = "hardware-accelerated")]
            start_time: std::time::Instant::now(),
            #[cfg(feature = "hardware-accelerated")]
            app_started: std::time::Instant::now(),
        },
        input: InputRuntime {
            pending_tab_focus: None,
            new_tab_input: None,
            endpoints: HashMap::new(),
            closing_tabs: Default::default(),
            active_tab: None,
            window_hidden: false,
            window_focused: false,
            launch_environment: None,
            launch_umask: None,
        },
        command: CommandRuntime {
            path_completions: Default::default(),
            catalog: Default::default(),
            catalog_updated: None,
            catalog_loading: false,
            history_writer: Default::default(),
            recent_history: None,
            recent_history_loading: false,
            recent_history_retry: None,
        },
        render: RenderRuntime {
            input_state: Default::default(),
            event_tx: mpsc::channel().0,
            transfer_tx: mpsc::channel().0,
            thread_handle: Default::default(),
            event_proxy: crate::app::WindowProxy::headless(app_tx),
            config_reload: Default::default(),
        },
        keyboard: KeyboardRuntime::default(),
        mouse: MouseRuntime {
            position_known: true,
            ..MouseRuntime::default()
        },
        metrics: WindowMetrics {
            window_size: (640, 384),
            initial_size: None,
            new_tab_text: Default::default(),
        },
        modals: ModalRuntime {
            history_lookup_generation: 0,
            history_deletion_opening: false,
            recording_popup: None,
            permission_modal: None,
            pending_download: None,
            confirmation: None,
            pending_close_confirmation: None,
            recording_close_tabs: None,
            quit_recording_review: false,
            queued_permission_requests: Default::default(),
            toast_deadline: None,
        },
    };
    (host, app_rx)
}

#[cfg(unix)]
pub(super) fn drain_history_writer(host: &WindowHost) {
    host.command
        .history_writer
        .borrow_mut()
        .take()
        .expect("history writer was not installed")
        .drain_and_join_for_test();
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
    assert!(wake.try_recv().is_err());
    host.handle_window_event(winit::event::WindowEvent::Occluded(false), false);
    let result = wake.recv_timeout(Duration::from_secs(5));
    renderer.thread().unpark();
    renderer.join().unwrap();
    result.unwrap();
}

#[test]
fn a_failed_tab_launch_reports_the_discarded_input() {
    let (mut host, _) = headless_host();
    super::events::open_input_tab(&mut host);
    host.handle_window_event(
        winit::event::WindowEvent::Ime(winit::event::Ime::Commit("queued".into())),
        false,
    );
    host.handle_message(WindowMessage::NewInputTabFailed {
        focus_request: host.input.pending_tab_focus.unwrap(),
        tab_id: None,
        error: std::io::Error::other("test launch error"),
    })
    .unwrap();
    assert!(host.input.pending_tab_focus.is_none());
    assert!(host.input.new_tab_input.is_none());
    assert_eq!(
        host.render.input_state.lock().toast.as_ref().unwrap().text,
        "Could not open tab: test launch error. Queued actions canceled.",
    );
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
    let view = history_deletion_view(entries);
    let stale = host.modals.invalidate_history_lookup();
    host.modals.history_deletion_opening = true;
    open_command_palette(&mut host);
    host.handle_message(WindowMessage::AllHistoryLoaded(stale, Ok(view.clone())))
        .unwrap();
    {
        let state = host.render.input_state.lock();
        assert!(state.overlays().command_palette.is_some());
        assert!(state.history_deletion.is_none());
    }
    assert_eq!(modal_input_owner(&host), Some(ModalInput::CommandPalette));

    close_command_palette(&host.input, &mut host.render, &host.startup, None);
    let current = host.modals.invalidate_history_lookup();
    host.modals.history_deletion_opening = true;
    host.handle_message(WindowMessage::AllHistoryLoaded(current, Ok(view)))
        .unwrap();
    assert!(
        host.render
            .input_state
            .lock()
            .overlays()
            .history_deletion
            .is_some()
    );
    assert_eq!(modal_input_owner(&host), Some(ModalInput::HistoryDeletion));
}

#[test]
fn a_failed_history_read_keeps_cached_entries_and_delays_retries() {
    let (mut host, _) = headless_host();
    let cwd = std::path::PathBuf::from("directory");
    let limit = 10;
    host.handle_message(WindowMessage::RecentHistoryLoaded {
        cwd: cwd.clone(),
        limit,
        entries: None,
    })
    .unwrap();
    assert!(host.command.recent_history.is_none());
    let (failed_cwd, failed_limit, retry_at) = host.command.recent_history_retry.as_ref().unwrap();
    assert_eq!((failed_cwd, *failed_limit), (&cwd, limit));
    assert!(*retry_at > std::time::Instant::now());

    for entries in [
        Some(vec![commands41::HistoryEntry::external("retained")]),
        None,
    ] {
        host.handle_message(WindowMessage::RecentHistoryLoaded {
            cwd: cwd.clone(),
            limit,
            entries,
        })
        .unwrap();
    }
    assert_eq!(
        host.command.recent_history.as_ref().unwrap().entries[0].command,
        "retained"
    );
    host.handle_message(WindowMessage::RecentHistoryLoaded {
        cwd,
        limit,
        entries: Some(Vec::new()),
    })
    .unwrap();
    assert!(
        host.command
            .recent_history
            .as_ref()
            .unwrap()
            .entries
            .is_empty()
    );
    assert!(host.command.recent_history_retry.is_none());
}

#[cfg(unix)]
#[test]
fn ime_composition_does_not_move_from_a_dismissed_palette_to_the_child() {
    use std::time::Duration;

    use winit::event::Ime;
    use winit::event::WindowEvent;

    let (mut host, _) = headless_host();
    let tab = TabId(1);
    let (endpoint, _pty, mut reader) = test_pty(
        tab,
        TestTerm::new_80x24().inner,
        "stty raw -echo; printf ready; exec cat",
    );
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);

    open_command_palette(&mut host);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("old".into(), None)), false);
    close_command_palette(&host.input, &mut host.render, &host.startup, None);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("late".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh|".into())), false);
    assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"fresh|");
}

#[cfg(unix)]
#[test]
fn ime_commits_only_to_the_active_modal_query() {
    use std::time::Duration;

    use renderer41::PreeditField;
    use winit::event::Ime;
    use winit::event::WindowEvent;

    let (mut host, _) = headless_host();
    let tab = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.update_search(view::SearchAction::Open);
    let (endpoint, _pty, mut reader) =
        test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    host.render.input_state.lock().history_deletion = Some(history_deletion_view(Vec::new()));

    let preedit = || WindowEvent::Ime(Ime::Preedit("界".into(), Some((3, 3))));
    let commit = || WindowEvent::Ime(Ime::Commit("界".into()));
    open_command_palette(&mut host);
    host.handle_window_event(preedit(), false);
    {
        let state = host.render.input_state.lock();
        let overlays = state.overlays();
        assert_eq!(
            overlays.preedit.unwrap().field,
            PreeditField::CommandPalette
        );
        assert!(overlays.command_palette.unwrap().query.is_empty());
        assert!(overlays.history_deletion.is_none());
    }
    host.handle_window_event(commit(), false);
    assert_eq!(
        host.render
            .input_state
            .lock()
            .command_palette
            .as_ref()
            .unwrap()
            .query,
        "界"
    );
    close_command_palette(&host.input, &mut host.render, &host.startup, None);

    host.handle_window_event(preedit(), false);
    {
        let overlays = host.render.input_state.lock().overlays();
        assert_eq!(overlays.preedit.unwrap().field, PreeditField::HistoryFilter);
        assert!(overlays.history_deletion.unwrap().query.is_empty());
    }
    host.render.input_state.lock().history_confirmation = Some(
        renderer41::HistoryConfirmationModal::new("Review".into(), "Confirm".into()),
    );
    assert!(host.render.input_state.lock().overlays().preedit.is_none());
    host.handle_window_event(commit(), false);
    host.render.input_state.lock().history_confirmation = None;
    assert!(
        host.render
            .input_state
            .lock()
            .history_deletion
            .as_ref()
            .unwrap()
            .query()
            .is_empty()
    );
    host.handle_window_event(preedit(), false);
    host.handle_window_event(commit(), false);
    let overlays = host.render.input_state.lock().overlays();
    assert!(overlays.preedit.is_none());
    assert_eq!(overlays.history_deletion.unwrap().query, "界");
    assert!(
        host.input.endpoints[&tab]
            .terminal
            .lock()
            .search
            .query
            .is_empty()
    );
    host.input
        .endpoints
        .get_mut(&tab)
        .unwrap()
        .writer
        .write(b"|")
        .unwrap();
    assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");
}

#[cfg(unix)]
#[test]
fn find_ime_preedit_is_not_committed_until_the_ime_sends_a_commit() {
    use std::time::Duration;

    use winit::event::Ime;
    use winit::event::WindowEvent;

    let (mut host, _) = headless_host();
    let tab = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.update_search(view::SearchAction::Open);
    let (endpoint, _pty, mut reader) =
        test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);

    host.handle_window_event(
        WindowEvent::Ime(Ime::Preedit("界".into(), Some((3, 3)))),
        false,
    );
    let preedit = host.render.input_state.lock().overlays().preedit.unwrap();
    assert_eq!(preedit.field, renderer41::PreeditField::Find);
    assert_eq!(preedit.text, "界");
    assert_eq!(preedit.cursor, Some((3, 3)));
    assert!(
        host.input.endpoints[&tab]
            .terminal
            .lock()
            .search
            .query
            .is_empty()
    );

    host.handle_window_event(WindowEvent::Ime(Ime::Commit("界".into())), false);
    assert!(host.render.input_state.lock().overlays().preedit.is_none());
    assert_eq!(
        host.input.endpoints[&tab].terminal.lock().search.query,
        "界"
    );
    host.input
        .endpoints
        .get_mut(&tab)
        .unwrap()
        .writer
        .write(b"|")
        .unwrap();
    assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");
}

#[cfg(unix)]
#[test]
fn find_owns_its_row_and_detaching_a_tab_releases_its_reported_mouse_press() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let tab = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
    term.update_search(view::SearchAction::Open);
    let (endpoint, _pty, mut reader) =
        test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![tab];
        state.tab_count = 1;
        state.cell_width = 8;
        state.cell_height = 16;
    }
    host.metrics.window_size = (640, 408);

    handle_cursor_moved(&mut host, 12.0, 400.0, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    handle_mouse_wheel(&mut host, 0.0, 1.0, false);
    host.input
        .endpoints
        .get_mut(&tab)
        .unwrap()
        .writer
        .write(b"|")
        .unwrap();
    assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");

    handle_cursor_moved(&mut host, 12.0, 385.0, false);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    let mut endpoint = host.take_input_endpoint(tab).unwrap();
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    endpoint.writer.write(b"|").unwrap();
    assert_eq!(
        read_pty_until(&mut reader, b"|", timeout),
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
    let original = TabId(1);
    let newly_attached = TabId(2);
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
    host.input.closing_tabs.insert(original);
    super::recording::finalize_recordings_before_close(&mut host, vec![original]);
    assert!(matches!(
        actions.try_recv(),
        Ok(RenderEvent::CloseTabAfterRecordings(tab)) if tab == original
    ));
    assert_eq!(host.input.active_tab, Some(newly_attached));
    assert!(host.modals.confirmation.is_none());
}

#[cfg(unix)]
#[test]
fn closing_selected_tabs_drains_their_recordings_and_keeps_other_tabs() {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Duration;
    use std::time::Instant;

    use crate::app::AppEvent;
    use crate::output_recording::PreparedRecording;
    use crate::output_recording::RecorderControl;
    use crate::output_recording::RecordingEnd;
    use crate::renderer::RenderHost;

    let timeout = Duration::from_secs(5);
    for (close_others, keeper_exits, late_arrives) in [
        (false, false, true),
        (true, false, true),
        (true, true, true),
        (true, true, false),
    ] {
        let (mut host, events) = headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let (send, transfers) = mpsc::channel();
        host.render.transfer_tx = send;
        let closing = TabId(1);
        let keep = TabId(2);
        let late = TabId(3);
        let mut renderer = RenderHost::new(
            actions,
            transfers,
            Default::default(),
            host.render.event_proxy.clone(),
            font41::FontSystem::new(None, 16.0, 1),
            Default::default(),
            host.render.input_state.clone(),
            Default::default(),
            keep,
            None,
        );
        let worker = Arc::new(terminal41::TerminalThread::new());
        let (mut endpoint, pty, mut output) = test_pty_with_wakeup(
            closing,
            TestTerm::new_80x24().inner,
            "stty -echo; printf tail; read line",
            worker.thread_handle.clone(),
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

        let tab = |id, endpoint: &InputEndpoint, pty, terminal_thread| Tab {
            id,
            terminal: endpoint.terminal.clone(),
            #[cfg(feature = "hardware-accelerated")]
            snapshot_output: endpoint.snapshot_output.clone(),
            terminal_thread,
            pty,
            window_sync_epoch: 0,
            route: endpoint.route.clone(),
        };
        let (keeper, keep_pty, mut keep_output) = test_pty(
            keep,
            TestTerm::new_80x24().inner,
            if keeper_exits {
                "stty -echo; printf ready; read -r line"
            } else {
                "stty raw -echo; printf ready; exec cat"
            },
        );
        let keeper_recorder = keeper.recorder.clone();
        keeper
            .recorder
            .start(
                PreparedRecording::with_test_writer(directory.path().join("kept.rec"), Vec::new())
                    .unwrap(),
                |_| {},
            )
            .unwrap();
        renderer.accept_startup_tabs(vec![
            tab(closing, &endpoint, pty, worker.clone()),
            tab(keep, &keeper, keep_pty, Default::default()),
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
            super::events::request_close_other_tabs(&mut host, keep);
        } else {
            super::events::request_close_tab(&mut host, closing);
        }
        renderer.drain_render_events();
        for event in events.try_iter() {
            if let AppEvent::Window(_, message) = event {
                host.handle_message(message).unwrap();
            }
        }
        super::confirm_recording_close(&mut host);
        assert!(matches!(
            host.modals.recording_popup,
            Some(RecordingPopupState::FinishingWindow { .. })
        ));
        assert!(host.input.endpoints.contains_key(&closing));

        assert_eq!(
            read_pty_until(&mut keep_output, b"ready", timeout),
            b"ready"
        );
        if keeper_exits {
            let keeper = host.input.endpoints.get_mut(&keep).unwrap();
            keeper.writer.write(b"\n").unwrap();
            read_pty_until(&mut keep_output, b"", timeout);
            assert!(keep_output.output_ended());
            // The headless PTY fixture does not report lifecycle events to the
            // renderer.
            keeper.route.exited.store(true, Ordering::Release);
            keeper.route.output_drained.store(true, Ordering::Release);
            renderer.drain_child_exit_notifications();
            for event in events.try_iter() {
                if let AppEvent::Window(_, message) = event {
                    host.handle_message(message).unwrap();
                }
            }
            assert!(!host.input.endpoints.contains_key(&keep));
        }

        let late_output = if late_arrives {
            let (attached, late_pty, late_output) = test_pty(
                late,
                TestTerm::new_80x24().inner,
                "stty raw -echo; printf ready; exec cat",
            );
            host.render
                .transfer_tx
                .send(TabTransfer::Attach {
                    tab: Arc::new(parking_lot::Mutex::new(Some(tab(
                        late,
                        &attached,
                        late_pty,
                        Default::default(),
                    )))),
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
            .spawn_with_shutdown(
                "test-recording-close".into(),
                terminal,
                output,
                publisher,
                Box::new(|| {}),
                Box::new(move |bytes| output_recorder.write_chunk(bytes)),
                Box::new(|_| {}),
                Box::new(move |end| recorder.finish_session(end.into())),
            )
            .unwrap();
        let result = loop {
            if let AppEvent::Tab(id, TabMessage::RecordingFinished(result)) =
                events.recv_timeout(timeout).unwrap()
            {
                assert_eq!(id, closing);
                break result;
            }
        };
        assert!(matches!(result.end, RecordingEnd::Complete));
        assert_eq!(std::fs::read(path).unwrap(), b"tail");
        super::recording::settle_close_recording(&mut host, &result);
        renderer.drain_render_events();
        for event in events.try_iter() {
            if let AppEvent::Window(_, message) = event {
                host.handle_message(message).unwrap();
            }
        }
        assert!(!host.input.endpoints.contains_key(&closing));
        assert_eq!(
            host.render.input_state.lock().tab_order,
            [
                (!keeper_exits).then_some(keep),
                late_arrives.then_some(late)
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
            assert_eq!(
                read_pty_until(&mut late_output, b"ready", timeout),
                b"ready"
            );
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
pub(super) fn paste_test_key(
    host: &mut WindowHost,
    key: Key,
    code: KeyCode,
    repeat: bool,
) {
    let location = if code == KeyCode::NumpadEnter {
        KeyLocation::Numpad
    } else {
        KeyLocation::Standard
    };
    super::input::handle_key_press(
        host,
        key.clone(),
        location,
        PhysicalKey::Code(code),
        repeat,
        key,
        None,
    );
}

#[cfg(unix)]
pub(super) fn press_ctrl_c(host: &mut WindowHost) {
    let key = Key::Character("c".into());
    let physical = PhysicalKey::Code(KeyCode::KeyC);
    host.keyboard.modifiers = ModifiersState::CONTROL;
    super::input::handle_key_press(
        host,
        key.clone(),
        KeyLocation::Standard,
        physical,
        false,
        key,
        Some("\x03".into()),
    );
    handle_key_release(host, physical);
    host.keyboard.modifiers = ModifiersState::empty();
}

#[cfg(unix)]
pub(super) fn reserve_remaining_input(
    writer: &mut pty_pipe41::PtyWriter
) -> Vec<pty_pipe41::WriteReservation> {
    let reservations = (0..usize::BITS)
        .rev()
        .filter_map(|bit| writer.reserve_write(1 << bit).ok())
        .collect();
    assert_eq!(
        writer.write(b"full").unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    reservations
}

#[cfg(unix)]
#[test]
fn mouse_release_is_queued_even_when_all_other_input_capacity_is_reserved() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let tab = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
    let (endpoint, _pty, mut reader) =
        test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
    }
    host.metrics.window_size = (640, 408);
    host.mouse.pos = (12.0, 40.0);
    handle_mouse_input(&mut host, true, MouseButton::Left, false);
    assert_eq!(read_pty_until(&mut reader, b"M", timeout), b"\x1b[<0;2;2M");
    let other_input =
        reserve_remaining_input(&mut host.input.endpoints.get_mut(&tab).unwrap().writer);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    drop(other_input);
    host.input
        .endpoints
        .get_mut(&tab)
        .unwrap()
        .writer
        .write(b"|")
        .unwrap();
    assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"\x1b[<0;2;2m|");
}

#[cfg(unix)]
#[test]
fn canceled_paste_keeps_only_mouse_releases_the_child_is_owed() {
    use std::time::Duration;
    use std::time::Instant;

    let (mut host, events) = headless_host();
    let tab = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.clipboard = clip41::Clipboard::in_memory();
    term.clipboard.set(ClipboardKind::Clipboard, "paste");
    term.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h");
    let (endpoint, _pty, mut reader) =
        test_pty(tab, term.inner, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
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
            if let crate::app::AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                events.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        }
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        let bytes = read_pty_until(&mut reader, b"|", timeout);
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
fn pending_new_tab_holds_ime_input_for_its_own_endpoint() {
    use std::time::Duration;

    use winit::event::Ime;
    use winit::event::WindowEvent;

    let (mut host, _) = headless_host();
    let (send, actions) = std::sync::mpsc::channel();
    host.render.event_tx = send;
    let original = TabId(1);
    let new = TabId(2);
    let spawn = |id| {
        test_pty(
            id,
            TestTerm::new_80x24().inner,
            "stty raw -echo; printf ready; exec cat",
        )
    };
    let timeout = Duration::from_secs(5);
    let (endpoint, _original_pty, mut original_reader) = spawn(original);
    assert_eq!(
        read_pty_until(&mut original_reader, b"ready", timeout),
        b"ready"
    );
    host.input.endpoints.insert(original, endpoint);
    host.input.active_tab = Some(original);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("old".into(), None)), false);
    super::events::open_input_tab(&mut host);
    let crate::renderer::RenderEvent::SpawnNewTab(_, focus_request) = actions.try_recv().unwrap()
    else {
        panic!("expected a tab launch");
    };
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("late".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("next".into(), None)), false);
    host.input
        .endpoints
        .get_mut(&original)
        .unwrap()
        .writer
        .write(b"|")
        .unwrap();
    assert_eq!(read_pty_until(&mut original_reader, b"|", timeout), b"|");

    let (endpoint, _new_pty, mut new_reader) = spawn(new);
    assert_eq!(read_pty_until(&mut new_reader, b"ready", timeout), b"ready");
    host.handle_message(WindowMessage::OpenInputTab {
        focus_request,
        tab_id: new,
        endpoint: Box::new(endpoint),
        start_terminal: Box::new(|| Ok(())),
    })
    .unwrap();
    assert_eq!(host.input.active_tab, Some(new));
    assert_eq!(
        read_pty_until(&mut new_reader, b"queued", timeout),
        b"queued"
    );
    assert!(host.keyboard.ime_preedit_active);
    assert_eq!(
        host.keyboard.ime_owner,
        Some(ImeOwner::Tab(new, LocalKeyOwner::Terminal(new)))
    );
    super::events::select_input_tab(&mut host, original);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("next".into())), false);
    for (id, reader) in [(original, &mut original_reader), (new, &mut new_reader)] {
        host.input
            .endpoints
            .get_mut(&id)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(reader, b"|", timeout), b"|");
    }
}

#[cfg(unix)]
#[test]
fn selecting_an_existing_tab_cancels_ime_composition_from_a_pending_tab() {
    use std::time::Duration;

    use winit::event::Ime;
    use winit::event::WindowEvent;

    let (mut host, _) = headless_host();
    let original = TabId(1);
    let (endpoint, _pty, mut reader) = test_pty(
        original,
        TestTerm::new_80x24().inner,
        "stty raw -echo; printf ready; exec cat",
    );
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    host.input.endpoints.insert(original, endpoint);
    host.input.active_tab = Some(original);
    super::events::open_input_tab(&mut host);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("queued".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Preedit("stale".into(), None)), false);
    super::events::select_input_tab(&mut host, original);
    assert!(
        host.render
            .input_state
            .lock()
            .toast
            .as_ref()
            .is_some_and(|toast| toast.text == "Queued actions canceled when switching tabs")
    );
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("stale".into())), false);
    host.handle_window_event(WindowEvent::Ime(Ime::Commit("fresh".into())), false);
    assert_eq!(read_pty_until(&mut reader, b"fresh", timeout), b"fresh");
}

#[cfg(unix)]
#[test]
fn tab_menu_presses_do_not_reach_the_terminal_below_it() {
    use std::time::Duration;

    for mouse_reporting in [false, true] {
        let (mut host, _) = headless_host();
        let id = TabId(1);
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "clipboard");
        term.clipboard.set(ClipboardKind::Primary, "primary");
        for _ in 0..30 {
            term.process(b"line\r\n");
        }
        if mouse_reporting {
            term.process(b"\x1b[?1003h\x1b[?1006h");
        }
        let (endpoint, _pty, mut reader) =
            test_pty(id, term.inner, "stty raw -echo; printf ready; exec cat");
        let timeout = Duration::from_secs(5);
        assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_context_menu = Some(crate::renderer::TabContextMenu {
                tab_id: id,
                x: 32.0,
                hovered_item: None,
            });
        }
        host.mouse.pos = (40.0, 28.0);
        super::mouse::handle_cursor_moved(&mut host, 41.0, 29.0, false);
        super::mouse::handle_mouse_wheel(&mut host, 0.0, -1.0, false);
        assert_eq!(
            terminal41::view::viewport_offset(host.input.endpoints[&id].terminal.lock().active()),
            0
        );
        for button in [MouseButton::Middle, MouseButton::Right, MouseButton::Left] {
            super::mouse::handle_mouse_input(&mut host, true, button, false);
            super::mouse::handle_mouse_input(&mut host, false, button, false);
            assert!(host.input.endpoints[&id].pending_local_paste.is_none());
            assert!(host.mouse.reported_presses.is_empty());
        }
        host.input
            .endpoints
            .get_mut(&id)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");
    }
}

#[cfg(unix)]
#[test]
fn tab_and_gutter_menus_replace_each_other_and_route_the_visible_action() {
    use crate::app::AppEvent;

    let (mut host, actions) = headless_host();
    let tab = TabId(1);
    let mut term = TestTerm::new(10, 4, 100, 16, 8);
    term.clipboard = clip41::Clipboard::in_memory();
    term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07ab\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
    term.process(b"\x1b]133;A\x07$ next");
    term.set_viewport_offset(u32::MAX);
    let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![tab];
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
    handle_cursor_moved(&mut host, 32.0, 74.0, false);
    {
        let state = host.render.input_state.lock();
        assert!(state.tab_context_menu.is_none());
        assert_eq!(state.gutter_popup.as_ref().unwrap().hovered_item, Some(1));
        assert_eq!(state.overlays().image_hover_pointer, None);
    }
    click(&mut host, 32.0, 74.0, MouseButton::Left);
    let terminal = host.input.endpoints[&tab].terminal.clone();
    assert_eq!(
        terminal
            .lock()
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
        Ok(AppEvent::Window(_, WindowMessage::MoveTab(id, TabDestination::NewWindow(None))))
            if id == tab
    ));
}

#[cfg(unix)]
#[test]
fn terminal_mouse_protocol_ignores_chrome_and_unmatched_releases() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let id = TabId(1);
    let mut terminal = TestTerm::new_80x24();
    terminal.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
    let (endpoint, _pty, mut reader) =
        test_pty(id, terminal.inner, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![id];
        state.cell_width = 8;
        state.cell_height = 16;
    }
    host.mouse.pos = (16.0, 2.0);
    super::handle_mouse_wheel(&mut host, 0.0, -1.0, false);
    super::handle_mouse_input(&mut host, true, MouseButton::Right, false);
    host.mouse.pos = (16.0, 32.0);
    super::handle_mouse_input(&mut host, false, MouseButton::Right, false);
    let writer = &mut host.input.endpoints.get_mut(&id).unwrap().writer;
    writer.write(b"marker").unwrap();
    assert_eq!(read_pty_until(&mut reader, b"marker", timeout), b"marker");

    super::update_tab_context_menu(&host.render, None);
    super::handle_mouse_wheel(&mut host, 0.0, -1.0, false);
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
fn outside_middle_press_dismisses_tab_menu_before_reporting_both_clicks() {
    use std::time::Duration;

    let (mut host, _) = headless_host();
    let id = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
    let (endpoint, _pty, mut reader) =
        test_pty(id, term.inner, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    {
        let mut state = host.render.input_state.lock();
        state.tab_order = vec![id];
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_context_menu = Some(crate::renderer::TabContextMenu {
            tab_id: id,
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
        b"\x1b[<1;3;1M\x1b[<1;3;1m\x1b[<0;3;1M\x1b[<0;3;1m!"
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
    let (pty, _writer, mut reader) = pty_pipe41::Pty::spawn(
        TabId(1),
        80,
        24,
        8,
        16,
        None,
        Some(vec![
            "/bin/sh".into(),
            "-c".into(),
            "pwd -P; exec cat".into(),
        ]),
        None,
        false,
        Some(initial.clone()),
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
    source.argument = None;
    let launch = prepare(source).unwrap();
    assert_eq!(launch.cwd.as_deref(), Some(home.as_path()));
    let (_child, _writer, mut reader) = pty_pipe41::Pty::spawn(
        TabId(2),
        80,
        24,
        8,
        16,
        None,
        Some(vec!["/bin/sh".into(), "-c".into(), "pwd -P".into()]),
        None,
        false,
        launch.cwd,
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
    let original = TabId(1);
    let replacement = TabId(2);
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
    assert!(host.modals.recording_popup.is_none());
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
    for id in [TabId(1), TabId(2)] {
        let (mut endpoint, pty, reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        ptys.push((pty, reader));
        let editor = &mut endpoint.command_editor;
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
        let editor = &mut endpoint.command_editor;
        assert!(editor.displayed_view(&settings).candidates.is_empty());
        commands41::apply_input(editor, EditorInput::MoveRight, &settings);
        assert_eq!(editor.view(&settings).text, "cargo");
    }
}

#[cfg(unix)]
#[test]
fn synchronized_mouse_selection_copies_the_displayed_word() {
    let (mut host, _) = headless_host();
    let tab = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.clipboard = clip41::Clipboard::in_memory();
    term.process(b"visible text\x1b[?2026h\rprivate text");
    let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
    let (scene, _) = crate::session::scene_for_synchronized_update(
        endpoint.snapshot_output.lock().output_buffer(),
        None,
    );
    let scene = scene.unwrap();
    assert!(
        !endpoint
            .terminal
            .lock()
            .matches_render_snapshot(&scene.snapshot)
    );
    endpoint.route.commit_presentation(scene.clone());
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    {
        let mut layout = host.render.input_state.lock();
        layout.cell_width = 8;
        layout.cell_height = 16;
        layout.gutter_width = 0;
        layout.tab_count = 1;
    }
    host.metrics.window_size = (640, 408);
    let offset =
        renderer41::layout::terminal_block_y_offset_rows(&scene.snapshot.rows, &scene.snapshot);
    host.mouse.pos = (9.0, 25.0 + 16.0 * f64::from(offset));

    for _ in 0..2 {
        super::mouse::handle_terminal_mouse_input(&mut host, true, MouseButton::Left);
        assert!(host.mouse.left_drag_active);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
    }
    let endpoint = &host.input.endpoints[&tab];
    assert_eq!(
        endpoint
            .terminal
            .lock()
            .clipboard
            .get(ClipboardKind::Primary)
            .as_deref(),
        Some("visible")
    );
    let mut painted = (*scene.snapshot).clone();
    crate::session::captured_selection_for_scene(&endpoint.route, &scene)
        .unwrap()
        .apply_highlights(&mut painted);
    assert_eq!(
        painted.rows[0]
            .selected
            .iter()
            .filter(|&&selected| selected)
            .count(),
        7
    );

    host.mouse.last_click_time = None;
    super::mouse::handle_terminal_mouse_input(&mut host, true, MouseButton::Left);
    host.mouse.pos.0 = 9.0 * 8.0;
    assert!(extend_selection_to_mouse(&mut host));
    handle_mouse_input(&mut host, false, MouseButton::Left, false);
    let endpoint = &host.input.endpoints[&tab];
    assert_eq!(
        endpoint
            .terminal
            .lock()
            .clipboard
            .get(ClipboardKind::Primary)
            .as_deref(),
        Some("isible te")
    );

    endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: std::sync::Arc::new((*scene.snapshot).clone()),
            ..scene.clone()
        });
    assert!(endpoint.route.captured_selection.lock().is_some());

    let changed = {
        let (_, snapshot) = terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
        snapshot.output_buffer().clone()
    };
    endpoint
        .route
        .commit_presentation(crate::session::PresentedTerminalScene {
            snapshot: changed,
            ..scene
        });
    assert!(endpoint.route.captured_selection.lock().is_none());
}

#[cfg(unix)]
#[test]
fn ordinary_presentation_lag_selects_only_displayed_text() {
    for (update, keep_highlight) in [
        (b"\x1b[2;1Hupdated".as_slice(), true),
        (b"\x1b[1;1Hprivate".as_slice(), false),
    ] {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        term.process(b"visible text\r\nsecond row");
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let scene = crate::session::PresentedTerminalScene {
            snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
            images: Default::default(),
            blink_sampled_at: std::time::Instant::now(),
        };
        endpoint.route.commit_presentation(scene.clone());
        let next_scene = {
            let mut terminal = endpoint.terminal.lock();
            terminal41::TerminalProcessor::new().process_bytes(&mut terminal, update);
            assert!(!super::mouse::terminal_scene_is_frozen(
                &endpoint, &terminal
            ));
            assert!(!terminal.matches_render_snapshot(&scene.snapshot));
            let (_, snapshot) = terminal41::terminal_snapshot_buffer(&mut terminal);
            crate::session::PresentedTerminalScene {
                snapshot: snapshot.output_buffer().clone(),
                ..scene.clone()
            }
        };
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut layout = host.render.input_state.lock();
            layout.cell_width = 8;
            layout.cell_height = 16;
            layout.gutter_width = 0;
            layout.tab_count = 1;
            layout.last_presented_tab = Some(tab);
        }
        host.metrics.window_size = (640, 408);
        let offset =
            renderer41::layout::terminal_block_y_offset_rows(&scene.snapshot.rows, &scene.snapshot);
        host.mouse.pos = (9.0, 25.0 + 16.0 * f64::from(offset));

        host.mouse.position_known = true;

        for _ in 0..2 {
            handle_mouse_input(&mut host, true, MouseButton::Left, false);
            assert!(host.mouse.left_drag_active);
            handle_mouse_input(&mut host, false, MouseButton::Left, false);
        }
        assert!(
            copy_active_selection_to_clipboard(
                &mut host,
                tab,
                ClipboardKind::Clipboard,
                false,
                false,
            )
            .is_some()
        );
        let endpoint = &host.input.endpoints[&tab];
        assert!(endpoint.terminal.lock().selection().is_none());
        for kind in [ClipboardKind::Primary, ClipboardKind::Clipboard] {
            assert_eq!(
                endpoint.terminal.lock().clipboard.get(kind).as_deref(),
                Some("visible")
            );
        }

        let mut painted = (*next_scene.snapshot).clone();
        let selection = crate::session::captured_selection_for_scene(&endpoint.route, &next_scene);
        assert_eq!(selection.is_some(), keep_highlight);
        if let Some(selection) = selection {
            selection.apply_highlights(&mut painted);
            assert_eq!(
                painted.rows[0]
                    .selected
                    .iter()
                    .filter(|&&selected| selected)
                    .count(),
                7
            );
        }
        endpoint.route.commit_presentation(next_scene);
        assert_eq!(
            endpoint.route.captured_selection.lock().is_some(),
            keep_highlight
        );
        if keep_highlight {
            host.keyboard.modifiers = winit::keyboard::ModifiersState::SHIFT;
            host.mouse.pos = (49.0, host.mouse.pos.1 + 16.0);
            handle_mouse_input(&mut host, true, MouseButton::Left, false);
            assert!(host.mouse.selection_drag_moved);
            handle_mouse_input(&mut host, false, MouseButton::Left, false);
            assert_eq!(
                host.input.endpoints[&tab]
                    .terminal
                    .lock()
                    .clipboard
                    .get(ClipboardKind::Primary)
                    .as_deref(),
                Some("visible text\nupdated")
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn selection_copy_waits_for_success_and_keeps_a_new_selection() {
    use std::time::Duration;

    use clip41::WriteOutcome;

    use crate::app::AppEvent;

    let (mut host, replies) = headless_host();
    let tab = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.clipboard = clip41::Clipboard::in_memory();
    let (mut endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
    commands41::apply_input(
        &mut endpoint.command_editor,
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
            &mut host.input.endpoints.get_mut(&tab).unwrap().command_editor,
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
            selected_text(&host.input.endpoints[&tab].command_editor).as_deref(),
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
                &mut host.input.endpoints.get_mut(&tab).unwrap().command_editor,
                0,
                4,
            );
        }
        host.handle_tab_message(tab, TabMessage::SelectionCopied { outcome, clear });
        assert_eq!(
            selected_text(&host.input.endpoints[&tab].command_editor).as_deref(),
            (outcome != WriteOutcome::System || reselect).then_some("copy"),
        );
    }
}

#[cfg(unix)]
pub(crate) fn test_pty(
    id: TabId,
    terminal: Terminal,
    script: &str,
) -> (InputEndpoint, pty_pipe41::Pty, pty_pipe41::PtyReader) {
    test_pty_with_wakeup(
        id,
        terminal,
        script,
        std::sync::Arc::new(std::sync::OnceLock::from(std::thread::current())),
    )
}

#[cfg(unix)]
pub(crate) fn test_pty_with_wakeup(
    id: TabId,
    mut terminal: Terminal,
    script: &str,
    thread: std::sync::Arc<std::sync::OnceLock<std::thread::Thread>>,
) -> (InputEndpoint, pty_pipe41::Pty, pty_pipe41::PtyReader) {
    use std::sync::Arc;

    let (pty, writer, reader) = pty_pipe41::Pty::spawn(
        id,
        terminal.viewport().cols,
        terminal.viewport().rows,
        8,
        16,
        None,
        Some(vec!["/bin/sh".into(), "-c".into(), script.into()]),
        None,
        false,
        None,
        thread.clone(),
        |_, _| {},
    )
    .unwrap();
    let (_, snapshot_output) = terminal41::terminal_snapshot_buffer(&mut terminal);
    let endpoint = InputEndpoint {
        snapshot_output: Arc::new(snapshot_output.into()),
        terminal: Arc::new(terminal.into()),
        terminal_thread: thread,
        terminal_worker: Default::default(),
        writer,
        foreground: pty.foreground(),
        recorder: crate::output_recording::RecorderControl::new(),
        recording_start: Default::default(),
        command_editor: CommandEditor::new(),
        hooked_shell: None,
        shell_editing: Default::default(),
        pending_local_paste: None,
        shell_history: Default::default(),
        launch_umask: None,
        route: Arc::new(crate::session::SessionRoute {
            presented: Default::default(),
            captured_selection: Default::default(),
            view: crate::session::SessionView {
                renderer: Default::default(),
                startup_redraw: None,
            }
            .into(),
            exited: Default::default(),
            output_drained: Default::default(),
            output_read_failed: Default::default(),
            output_drain_timed_out: Default::default(),
            retain_on_exit: false,
            exit_status: Default::default(),
            reported_exit: Default::default(),
            pending_permissions: Default::default(),
        }),
    };
    (endpoint, pty, reader)
}

#[cfg(unix)]
pub(crate) fn test_running_pty(
    id: TabId,
    terminal: Terminal,
    script: &str,
) -> (
    InputEndpoint,
    pty_pipe41::Pty,
    std::sync::Arc<terminal41::TerminalThread>,
) {
    use std::sync::Arc;

    let worker = Arc::new(terminal41::TerminalThread::new());
    let (mut endpoint, pty, reader) =
        test_pty_with_wakeup(id, terminal, script, worker.thread_handle.clone());
    endpoint.terminal_worker = Arc::downgrade(&worker);
    let (publisher, snapshots) =
        terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
    endpoint.snapshot_output = Arc::new(snapshots.into());
    let output = endpoint.recorder.clone();
    let finish = endpoint.recorder.clone();
    worker
        .spawn_with_shutdown(
            format!("test-terminal-{}", id.0),
            endpoint.terminal.clone(),
            reader,
            publisher,
            Box::new(|| {}),
            Box::new(move |bytes| output.write_chunk(bytes)),
            Box::new(|_| {}),
            Box::new(move |end| finish.finish_session(end.into())),
        )
        .unwrap();
    (endpoint, pty, worker)
}

#[cfg(unix)]
pub(crate) fn read_pty_until(
    reader: &mut pty_pipe41::PtyReader,
    expected: &[u8],
    timeout: std::time::Duration,
) -> Vec<u8> {
    let deadline = std::time::Instant::now() + timeout;
    let mut output = Vec::new();
    let mut buffer = [0; 512];
    loop {
        reader.clear_pending();
        let len = reader.read(&mut buffer);
        output.extend_from_slice(&buffer[..len]);
        if output.ends_with(expected) && !expected.is_empty()
            || reader.output_ended()
            || deadline <= std::time::Instant::now()
        {
            return output;
        }
        if len == 0 {
            std::thread::park_timeout(
                deadline.saturating_duration_since(std::time::Instant::now()),
            );
        }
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
        let (endpoint, pty, mut reader) =
            test_pty(id, term.inner, "stty raw -echo; printf ready; exec cat");
        assert_eq!(
            read_pty_until(&mut reader, b"ready", Duration::from_secs(5)),
            b"ready"
        );
        host.input.endpoints.insert(id, endpoint);
        (pty, reader)
    };
    let a = TabId(1);
    let b = TabId(2);
    let (_pty_a, mut reader_a) = attach(&mut host, a);
    let (_pty_b, mut reader_b) = attach(&mut host, b);

    let check = |host: &mut WindowHost, id, reader: &mut pty_pipe41::PtyReader, expected: &[u8]| {
        let endpoint = host.input.endpoints.get_mut(&id).unwrap();
        // The echoed marker arrives after all reports already sent to this PTY.
        endpoint.writer.write(b"|").unwrap();
        assert_eq!(
            read_pty_until(reader, b"|", Duration::from_secs(5)),
            expected
        );
        assert_eq!(view::viewport_offset(endpoint.terminal.lock().active()), 6);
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

#[test]
fn unverified_clipboard_reads_do_not_open_permission_prompts() {
    let (mut host, _) = headless_host();
    let tab_id = TabId(1);
    host.input.active_tab = Some(tab_id);
    request_permission(
        &mut host,
        tab_id,
        PermissionRequest::Clipboard(
            terminal41::ClipboardRequest::Read {
                kind: ClipboardKind::Clipboard,
                response_selector: b"c".to_vec(),
                c1_mode: terminal41::C1Mode::SevenBit,
            },
            None,
        ),
    );
    assert!(host.modals.permission_modal.is_none());
    assert!(host.modals.queued_permission_requests.is_empty());
    assert_eq!(
        host.render.input_state.lock().toast.as_ref().unwrap().text,
        UNVERIFIED_CLIPBOARD_READ,
    );
}

#[cfg(unix)]
#[test]
fn downloads_use_the_permission_queue_only_for_the_active_tab() {
    let (mut host, _) = headless_host();
    let id = TabId(1);
    let mut term = terminal41::test_support::TestTerm::new_80x24();
    term.process(b"\x1b]1337;File=name=YS50eHQ=:YQ==\x07");
    let (endpoint, _pty, _reader) = test_pty(id, term.inner, "exec cat");
    let route = endpoint.route.clone();
    host.input.endpoints.insert(id, endpoint);

    route.pending_permissions.lock().files = std::mem::take(&mut term.effects);
    super::receive_permission_requests(&mut host, id);
    assert!(host.modals.permission_modal.is_none());

    host.input.active_tab = Some(id);
    route.pending_permissions.lock().files.iterm_downloads = vec![terminal41::ItermDownload {
        suggested_name: Some("a.txt".to_owned()),
        bytes: b"a".to_vec(),
    }];
    super::receive_permission_requests(&mut host, id);
    let state = host.render.input_state.lock();
    let modal = state.permission_modal.as_ref().unwrap();
    assert!(modal.feature().contains("Save incoming file?"));
    assert!(modal.feature().contains("a.txt (1 byte)"));
    drop(state);

    super::settle_permission_modal(&mut host, PermissionDecision::Deny);
    assert!(host.modals.permission_modal.is_none());
    assert!(host.modals.pending_download.is_none());
}

#[cfg(unix)]
#[test]
fn download_overflow_from_both_queues_is_reported_together() {
    let (mut host, _) = headless_host();
    let id = TabId(1);
    let (endpoint, _pty, _reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    let route = endpoint.route.clone();
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);

    request_permission(
        &mut host,
        id,
        PermissionRequest::OpenLink("https://example.com".into()),
    );
    route.pending_permissions.lock().files = terminal41::TerminalEffects {
        iterm_downloads: (1..=4)
            .map(|number| terminal41::ItermDownload {
                suggested_name: Some(format!("{number}.txt")),
                bytes: vec![number],
            })
            .collect(),
        dropped_iterm_downloads: 1,
        ..Default::default()
    };
    super::receive_permission_requests(&mut host, id);

    let queued = &host.modals.queued_permission_requests;
    let names: Vec<_> = queued
        .iter()
        .map(|(_, request)| match request {
            PermissionRequest::ItermDownload(download) => {
                download.suggested_name.as_deref().unwrap()
            }
            _ => panic!("unexpected queued permission"),
        })
        .collect();
    assert_eq!(names, ["1.txt", "2.txt", "3.txt"]);
    assert_eq!(
        host.render.input_state.lock().toast.as_ref().unwrap().text,
        "2 downloads dropped: approval queue is full"
    );
}

#[cfg(unix)]
#[test]
fn canceling_recording_close_resumes_pending_permissions() {
    let (mut host, _) = headless_host();
    let id = TabId(1);
    let (endpoint, _pty, _reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    host.modals.recording_popup = Some(RecordingPopupState::PendingClose { tabs: vec![id] });
    request_permission(
        &mut host,
        id,
        PermissionRequest::ItermDownload(terminal41::ItermDownload {
            suggested_name: Some("pending.txt".into()),
            bytes: vec![b'x'],
        }),
    );
    assert!(host.modals.permission_modal.is_none());
    assert!(handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Escape)
    ));
    assert!(host.modals.permission_modal.is_some());
    assert!(host.modals.queued_permission_requests.is_empty());
}

#[cfg(unix)]
#[test]
fn a_new_transfer_window_delivers_queued_text_only_when_its_tab_attaches() {
    let (mut host, _) = headless_host();
    let (events, actions) = std::sync::mpsc::channel();
    host.render.event_tx = events;
    let id = TabId(4);
    host.input.new_tab_input = Some(NewTabInput {
        transferring_tab: Some(id),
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
            .all(|action| !matches!(action, crate::renderer::RenderEvent::SpawnNewTab(..)))
    );
    host.finish_input_transfer(TabId(2));
    assert!(
        host.input
            .new_tab_input
            .as_ref()
            .unwrap()
            .has_queued_events()
    );
    let (mut endpoint, _pty, mut reader) = test_pty(
        id,
        TestTerm::new_80x24().inner,
        "stty raw -echo; printf ready; exec cat",
    );
    let timeout = std::time::Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
    let environment = vec![(
        "TERM41_TRANSFER_TEST".into(),
        "from the attached tab".into(),
    )];
    endpoint.shell_history.environment = Some(environment.clone().into());
    host.input.endpoints.insert(id, endpoint);
    host.finish_input_transfer(id);
    host.finish_input_transfer(id);
    let launch = actions
        .try_iter()
        .find_map(|action| match action {
            crate::renderer::RenderEvent::SpawnNewTab(launch, _) => Some(launch),
            _ => None,
        })
        .unwrap();
    assert_eq!(launch.environment.as_deref(), Some(environment.as_slice()));
    host.input
        .endpoints
        .get_mut(&id)
        .unwrap()
        .writer
        .write(b"|")
        .unwrap();
    assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"first|");
}

#[cfg(all(unix, feature = "hardware-accelerated"))]
#[test]
fn session_stops_posting_startup_redraws_at_gpu_handoff() {
    use crate::app::AppEvent;
    use crate::session::notify_snapshot_ready;

    let (mut host, events) = headless_host();
    let tab_id = TabId(1);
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
    host.handle_message(WindowMessage::TakeStartupTabs).unwrap();
    assert!(tabs.try_recv().unwrap().is_empty());

    for _ in 0..3 {
        notify_snapshot_ready(&route.view.lock());
    }
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(
                event,
                AppEvent::Window(_, WindowMessage::RequestStartupRedraw)
            ))
            .count(),
        3
    );

    let (reply, released) = std::sync::mpsc::sync_channel(1);
    host.handle_message(WindowMessage::ReleaseStartupSurface { reply })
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
    let tab_id = TabId(1);
    let mut term = terminal41::test_support::TestTerm::new_80x24();
    term.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
    let (endpoint, _pty, mut reader) =
        test_pty(tab_id, term.inner, "stty raw -echo; printf ready; exec cat");
    let timeout = Duration::from_secs(5);
    assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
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
    host.input
        .endpoints
        .get_mut(&tab_id)
        .unwrap()
        .writer
        .write(b"|")
        .unwrap();
    assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");

    close_command_palette(&host.input, &mut host.render, &host.startup, None);
    handle_cursor_moved(&mut host, 48.0, 80.0, false);
    host.input
        .endpoints
        .get_mut(&tab_id)
        .unwrap()
        .writer
        .write(b"|")
        .unwrap();
    assert!(read_pty_until(&mut reader, b"|", timeout).starts_with(b"\x1b[<35;"));

    host.mouse.left_drag_active = true;
    host.mouse.selection_autoscroll_next = Some(std::time::Instant::now());
    host.handle_window_event(winit::event::WindowEvent::Focused(false), false);
    assert!(!host.mouse.left_drag_active);
    assert!(host.mouse.selection_autoscroll_next.is_none());
}

#[cfg(test)]
mod selection_autoscroll_tests {
    use super::*;

    #[test]
    fn selection_autoscroll_detects_terminal_edges() {
        assert_eq!(
            selection_autoscroll_direction(25.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Up)
        );
        assert_eq!(
            selection_autoscroll_direction(49.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Up)
        );
        assert_eq!(selection_autoscroll_direction(50.0, 20, 5, 20.0), None);
        assert_eq!(
            selection_autoscroll_direction(110.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Down)
        );
        assert_eq!(
            selection_autoscroll_direction(135.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Down)
        );
    }

    #[test]
    fn selection_autoscroll_ignores_empty_viewports() {
        assert_eq!(selection_autoscroll_direction(0.0, 0, 5, 22.5), None);
        assert_eq!(selection_autoscroll_direction(0.0, 20, 0, 22.5), None);
    }

    #[test]
    fn extra_pixels_preserve_columns_and_adjust_rows() {
        // After the gutter and tab bar, 43 x 65 pixels hold 4 x 3 cells.
        let hit = |x, y| mouse_report_position_from_pixels(x, y, 10, 20, 8, 4, 3, 0, 65.0 / 3.0);
        assert_eq!((hit(17, 51).col, hit(17, 51).row), (0, 0));
        assert_eq!((hit(18, 52).col, hit(18, 52).row), (1, 1));
        assert_eq!((hit(50, 94).col, hit(50, 94).row), (3, 2));
    }

    #[test]
    fn mouse_position_adds_visible_terminal_row_offset() {
        assert_eq!(
            mouse_report_position_from_pixels(28, 30, 10, 20, 8, 80, 24, 0, 20.0),
            MouseReportPosition {
                col: 2,
                row: 0,
                pixel_x: 20,
                pixel_y: 0,
            }
        );
        assert_eq!(
            mouse_report_position_from_pixels(28, 30, 10, 20, 8, 80, 24, 3, 20.0),
            MouseReportPosition {
                col: 2,
                row: 3,
                pixel_x: 20,
                pixel_y: 60,
            }
        );
    }

    #[test]
    fn app_mouse_position_maps_rendered_blocks_to_active_rows() {
        let mut term = terminal41::test_support::TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"one");
        term.process(b"\x1b]133;A\x07two");
        term.process(b"\x1b]133;A\x07three");

        assert_eq!(
            app_mouse_report_position_for_terminal(
                &term.inner,
                MouseReportPosition {
                    col: 3,
                    row: 4,
                    pixel_x: 30,
                    pixel_y: 87,
                },
                20,
            ),
            Some(MouseReportPosition {
                col: 3,
                row: 0,
                pixel_x: 30,
                pixel_y: 7,
            })
        );
        assert_eq!(
            app_mouse_report_position_for_terminal(
                &term.inner,
                MouseReportPosition {
                    col: 3,
                    row: 2,
                    pixel_x: 30,
                    pixel_y: 47,
                },
                20,
            ),
            None
        );
    }

    #[test]
    fn command_editor_mouse_paste_takes_over_when_open() {
        assert_eq!(
            command_editor_mouse_paste_kind(true, true, MouseButton::Right),
            Some(ClipboardKind::Clipboard)
        );
        assert_eq!(
            command_editor_mouse_paste_kind(true, true, MouseButton::Middle),
            Some(ClipboardKind::Primary)
        );
        assert_eq!(
            command_editor_mouse_paste_kind(false, true, MouseButton::Right),
            None
        );
        assert_eq!(
            command_editor_mouse_paste_kind(true, false, MouseButton::Right),
            None
        );
    }

    #[test]
    fn mouse_modifiers_include_keyboard_event_state_when_modifier_event_lags() {
        let mut keyboard = KeyboardRuntime::default();

        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            ElementState::Pressed,
        );

        assert!(effective_mouse_modifiers(&keyboard).shift_key());
        assert!(mouse_modifiers(&keyboard).shift);
    }

    #[test]
    fn physical_shift_state_tracks_left_and_right_keys_independently() {
        let mut keyboard = KeyboardRuntime::default();

        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            ElementState::Pressed,
        );
        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftRight),
            &Key::Named(NamedKey::Shift),
            ElementState::Pressed,
        );
        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            ElementState::Released,
        );

        assert!(effective_mouse_modifiers(&keyboard).shift_key());

        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftRight),
            &Key::Named(NamedKey::Shift),
            ElementState::Released,
        );

        assert!(!effective_mouse_modifiers(&keyboard).shift_key());
    }

    #[test]
    fn physical_right_alt_does_not_turn_altgraph_into_an_alt_modifier() {
        let mut keyboard = KeyboardRuntime::default();
        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::AltRight),
            &Key::Named(NamedKey::AltGraph),
            ElementState::Pressed,
        );
        assert!(!effective_mouse_modifiers(&keyboard).alt_key());

        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::AltRight),
            &Key::Named(NamedKey::Alt),
            ElementState::Pressed,
        );
        assert!(effective_mouse_modifiers(&keyboard).alt_key());
    }

    #[test]
    fn copy_source_prefers_terminal_selection_over_editor_selection() {
        assert_eq!(
            selection_copy_source(true, true, true),
            Some(SelectionCopySource::Terminal)
        );
        assert_eq!(
            selection_copy_source(false, true, true),
            Some(SelectionCopySource::Editor)
        );
        assert_eq!(selection_copy_source(false, true, false), None);
        assert_eq!(selection_copy_source(false, false, true), None);
    }
}

#[cfg(test)]
mod tab_drag_tests {
    use super::*;

    #[test]
    fn tab_drag_stays_put_until_its_center_crosses_a_tab_boundary() {
        assert_eq!(tab_drag_target_at_x(1, 50.0, 3, 460.0, 10.0), Some(1));
        assert_eq!(tab_drag_target_at_x(1, 149.0, 3, 460.0, 10.0), Some(1));
    }

    #[test]
    fn tab_drag_moves_to_crossed_and_outer_tabs() {
        assert_eq!(tab_drag_target_at_x(1, 49.0, 3, 460.0, 10.0), Some(0));
        assert_eq!(tab_drag_target_at_x(1, 150.0, 3, 460.0, 10.0), Some(2));
        assert_eq!(tab_drag_target_at_x(2, -80.0, 3, 460.0, 10.0), Some(0));
        assert_eq!(tab_drag_target_at_x(0, 500.0, 3, 460.0, 10.0), Some(2));
    }

    #[test]
    fn tab_drag_ignores_missing_and_zero_width_tab_regions() {
        assert_eq!(tab_drag_target_at_x(3, 0.0, 3, 460.0, 10.0), None);
        assert_eq!(tab_drag_target_at_x(0, 0.0, 3, 10.0, 10.0), None);
    }
}

#[cfg(test)]
mod wheel_scroll_tests {
    use super::*;

    const CELL: (u32, u32) = (10, 20);

    fn scroll_lines(
        carry: &mut (f64, f64),
        raw_y: f64,
        pixels: bool,
    ) -> i32 {
        wheel_scroll_lines(carry, (0.0, raw_y), CELL, pixels).1
    }

    #[test]
    fn high_resolution_wheel_ticks_accumulate_into_whole_lines() {
        let mut carry = (0.0, 0.0);
        // winit divides `value120` ticks by 120, so a hi-res wheel reports a
        // detent as twelve steps of 1/12 of a line rather than one step of 1.
        let steps: Vec<i32> = (0..12)
            .map(|_| scroll_lines(&mut carry, 1.0 / 12.0, false))
            .collect();

        assert_eq!(steps.iter().sum::<i32>(), -1);
        assert_eq!(steps.last(), Some(&-1));
    }

    #[test]
    fn sub_cell_pixel_deltas_accumulate_into_whole_lines() {
        let mut carry = (0.0, 0.0);
        // Each event is 8px against a 20px cell: individually below one line.
        assert_eq!(scroll_lines(&mut carry, 8.0, true), 0);
        assert_eq!(scroll_lines(&mut carry, 8.0, true), 0);
        assert_eq!(scroll_lines(&mut carry, 8.0, true), -1);
    }

    #[test]
    fn whole_line_deltas_scroll_immediately() {
        let mut carry = (0.0, 0.0);
        assert_eq!(scroll_lines(&mut carry, 1.0, false), -1);
        assert_eq!(scroll_lines(&mut carry, -3.0, false), 3);
    }

    #[test]
    fn direction_reversal_drops_opposite_residue() {
        let mut carry = (0.0, 0.0);
        assert_eq!(scroll_lines(&mut carry, 0.5, false), 0);
        // Without discarding the upward residue this first downward step would
        // be swallowed paying it off.
        assert_eq!(scroll_lines(&mut carry, -1.0, false), 1);
    }

    #[test]
    fn horizontal_and_vertical_carry_independently() {
        let mut carry = (0.0, 0.0);
        assert_eq!(
            wheel_scroll_lines(&mut carry, (0.5, 0.5), CELL, false),
            (0, 0)
        );
        assert_eq!(
            wheel_scroll_lines(&mut carry, (0.5, 0.0), CELL, false),
            (-1, 0)
        );
        assert_eq!(
            wheel_scroll_lines(&mut carry, (0.0, 0.5), CELL, false),
            (0, -1)
        );
    }

    #[test]
    fn zero_cell_size_does_not_divide_by_zero() {
        let mut carry = (0.0, 0.0);
        assert_eq!(
            wheel_scroll_lines(&mut carry, (0.0, 40.0), (0, 0), true),
            (0, -40)
        );
    }
}

#[cfg(test)]
mod viewport_reset_tests {
    use super::*;

    #[test]
    fn reset_viewport_and_invalidate_marks_visible_rows_dirty() {
        let mut terminal = Terminal::new(
            4,
            3,
            10,
            StatusLineMode::Off,
            config41::FeaturePermissions::default(),
            config41::TerminalLimits::default(),
            16,
            8,
            config41::ColorPalette::default(),
        );
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut terminal, b"1\r\n2\r\n3\r\n4\r\n");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.update();
        let first = output.read().clone();
        let first_generations: Vec<u64> = first.rows.iter().map(|row| row.generation).collect();

        terminal.scroll_viewport_up(1);
        reset_viewport_and_invalidate(&mut terminal);
        terminal41::publish_terminal_snapshot(&mut terminal, &mut publisher);
        output.update();
        let snap = output.read().clone();

        assert_eq!(view::viewport_offset(terminal.active()), 0);
        assert!(!snap.reset_cached_rows);
        assert!(
            snap.rows
                .iter()
                .zip(first_generations)
                .all(|(row, generation)| row.generation > generation)
        );
    }
}

#[cfg(test)]
mod permission_tests {
    use winit::keyboard::ModifiersState;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn ctrl_click_routes_full_osc8_url_to_permission_review() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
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
            state.tab_order = vec![tab];
        }
        host.keyboard.modifiers = ModifiersState::CONTROL;
        handle_cursor_moved(&mut host, 12.0, 32.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(
            matches!(host.modals.permission_modal.as_ref().map(|modal| &modal.request),
            Some(PermissionRequest::OpenLink(link)) if link == &url)
        );
        let state = host.render.input_state.lock();
        let modal = state.permission_modal.as_ref().unwrap();
        assert_eq!(
            modal.feature(),
            format!("Tab 1: Open link in browser\n{url}")
        );
    }

    #[test]
    fn permission_keys_accept_y_only() {
        assert_eq!(
            permission_key_decision(&Key::Character("y".into()), ModifiersState::empty()),
            Some(PermissionDecision::Allow)
        );
        assert_eq!(
            permission_key_decision(&Key::Character("Y".into()), ModifiersState::SHIFT),
            Some(PermissionDecision::Allow)
        );
    }

    #[test]
    fn permission_key_rejects_shortcut_modifiers() {
        for modifier in [
            ModifiersState::CONTROL,
            ModifiersState::ALT,
            ModifiersState::SUPER,
        ] {
            for letter in ["Y", "N"] {
                assert_eq!(
                    permission_key_decision(
                        &Key::Character(letter.into()),
                        modifier | ModifiersState::SHIFT
                    ),
                    None
                );
            }
        }
    }

    #[test]
    fn permission_keys_default_to_no_for_n_enter_and_escape() {
        assert_eq!(
            permission_key_decision(&Key::Character("n".into()), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
        assert_eq!(
            permission_key_decision(&Key::Named(NamedKey::Enter), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
        assert_eq!(
            permission_key_decision(&Key::Named(NamedKey::Escape), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
    }
}

#[cfg(test)]
mod command_editor_context_tests {
    use terminal41::ShellIntegrationPhase;
    use terminal41::test_support::TestTerm;

    use super::*;

    #[test]
    fn command_editor_context_requires_command_phase() {
        let mut term = TestTerm::new_80x24();

        assert_eq!(command_editor_view_context(&term), None);
        assert_eq!(command_editor_input_context(&term), None);

        term.process(b"\x1b]133;B\x07");

        assert_eq!(
            command_editor_view_context(&term),
            Some(CommandEditorContext::default())
        );
        assert_eq!(command_editor_input_context(&term), None);
    }

    #[test]
    fn command_editor_context_hides_while_command_is_running() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]133;B\x07");
        term.process(b"\x1b]133;C\x07");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Output
        );
        assert_eq!(command_editor_view_context(&term), None);
        assert_eq!(command_editor_input_context(&term), None);
    }

    #[test]
    fn command_editor_view_context_returns_after_command_phase_resumes() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1000h");

        assert!(host::mouse_tracking_enabled(term.modes.mouse_tracking));
        assert_eq!(command_editor_view_context(&term), None);
        assert_eq!(command_editor_input_context(&term), None);

        term.process(b"\x1b[?1000l\x1b]133;C\x07");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Output
        );
        assert_eq!(command_editor_view_context(&term), None);

        term.process(b"\x1b]133;B\x07");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Command
        );
        assert_eq!(
            command_editor_view_context(&term),
            Some(CommandEditorContext::default())
        );
    }

    #[test]
    fn command_editor_view_context_keeps_prompt_editor_despite_prompt_keypad_modes() {
        let mut term = TestTerm::new_80x24();
        term.inner.set_shell_prompt_token(Some("test-token"));
        term.process(b"\x1b]133;A\x07\x1b]133;B;term41=test-token\x07");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Command
        );
        assert_eq!(
            command_editor_view_context(&term),
            Some(CommandEditorContext::default())
        );

        term.process(b"\x1b[?1h\x1b=");

        assert!(view::app_cursor_keys(term.active()));
        assert!(view::app_keypad(term.active()));
        assert_eq!(
            command_editor_view_context(&term),
            Some(CommandEditorContext::default())
        );
        assert_eq!(
            command_editor_input_context(&term),
            Some(CommandEditorContext::default())
        );
    }

    #[test]
    fn command_editor_contexts_are_disabled_on_alt_screen() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]133;B\x07");
        term.process(b"\x1b[?1049h");

        assert_eq!(
            term.metadata.shell_integration_phase,
            ShellIntegrationPhase::Command
        );
        assert!(term.on_alt_screen());
        assert_eq!(command_editor_view_context(&term), None);
        assert_eq!(command_editor_input_context(&term), None);
    }

    #[test]
    fn command_editor_view_state_is_scoped_to_its_tab() {
        let view = CommandLineView {
            text: "cargo test".to_owned(),
            cursor: "cargo test".len(),
            cursor_style: CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: None,
            candidates: Vec::new(),
            candidate_index: 0,
        };
        let mut state = HashMap::new();
        state.insert(TabId(7), view);

        assert!(command_editor_view_for_tab_state(&state, TabId(7)).is_some());
        assert!(command_editor_view_for_tab_state(&state, TabId(8)).is_none());
    }
}

#[cfg(test)]
mod command_editor_input_tests {
    use winit::keyboard::ModifiersState;

    use super::*;

    #[test]
    fn control_keys_map_to_line_editor_inputs() {
        assert_eq!(
            command_editor_input(&Key::Character("a".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::MoveLineStart)
        );
        assert_eq!(
            command_editor_input(&Key::Character("c".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::Cancel)
        );
        assert_eq!(
            command_editor_input(&Key::Character("d".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::Delete)
        );
        assert_eq!(
            command_editor_input(&Key::Character("e".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::MoveLineEnd)
        );
        assert_eq!(
            command_editor_input(&Key::Character("k".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::KillToEnd)
        );
        assert_eq!(
            command_editor_input(&Key::Character("u".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::KillToStart)
        );
        assert_eq!(
            command_editor_input(&Key::Character("w".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::DeleteWordLeft)
        );
        assert_eq!(
            command_editor_input(&Key::Character("y".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::Yank)
        );
        assert_eq!(
            command_editor_input(&Key::Character("r".into()), ModifiersState::CONTROL, false),
            None
        );
        assert_eq!(
            command_editor_input(&Key::Character("_".into()), ModifiersState::CONTROL, false),
            Some(EditorInput::Undo)
        );
        assert_eq!(
            command_editor_input(
                &Key::Character("z".into()),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                false,
            ),
            Some(EditorInput::Redo)
        );
    }

    #[test]
    fn alt_keys_map_to_word_editor_inputs() {
        assert_eq!(
            command_editor_input(&Key::Character("b".into()), ModifiersState::ALT, false),
            Some(EditorInput::MoveWordLeft)
        );
        assert_eq!(
            command_editor_input(&Key::Character("f".into()), ModifiersState::ALT, false),
            Some(EditorInput::MoveWordRight)
        );
        assert_eq!(
            command_editor_input(&Key::Character("d".into()), ModifiersState::ALT, false),
            Some(EditorInput::DeleteWordRight)
        );
    }

    #[test]
    fn control_shift_keys_still_fall_through_to_keybindings() {
        assert_eq!(
            command_editor_input(
                &Key::Character("D".into()),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                false,
            ),
            None
        );
    }

    #[test]
    fn shift_enter_inserts_newline() {
        assert_eq!(
            command_editor_input(&Key::Named(NamedKey::Enter), ModifiersState::SHIFT, false),
            Some(EditorInput::Insert("\n".into()))
        );
    }

    #[test]
    fn vim_mode_maps_plain_keys_to_vim_inputs() {
        assert_eq!(
            command_editor_input(&Key::Character("i".into()), ModifiersState::empty(), true),
            Some(EditorInput::Vim(VimKey::Text("i".into())))
        );
        assert_eq!(
            command_editor_input(&Key::Named(NamedKey::Escape), ModifiersState::empty(), true),
            Some(EditorInput::Vim(VimKey::Escape))
        );
        assert_eq!(
            command_editor_input(&Key::Named(NamedKey::Enter), ModifiersState::SHIFT, true),
            Some(EditorInput::Vim(VimKey::ShiftEnter))
        );
        assert_eq!(
            command_editor_input(&Key::Character("r".into()), ModifiersState::CONTROL, true),
            Some(EditorInput::Redo)
        );
        assert_eq!(
            command_editor_input(&Key::Character("c".into()), ModifiersState::CONTROL, true),
            Some(EditorInput::Cancel)
        );
    }

    #[test]
    fn vim_mode_preserves_control_shift_keybindings() {
        assert_eq!(
            command_editor_input(
                &Key::Character("V".into()),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                true,
            ),
            None
        );
    }

    #[test]
    fn ignored_empty_editor_control_inputs_fall_through_to_pty() {
        assert!(ignored_command_editor_input_falls_through(
            &EditorInput::Cancel,
            &Key::Character("c".into()),
            ModifiersState::CONTROL,
            true,
        ));
        assert!(ignored_command_editor_input_falls_through(
            &EditorInput::Delete,
            &Key::Character("d".into()),
            ModifiersState::CONTROL,
            true,
        ));
        assert!(!ignored_command_editor_input_falls_through(
            &EditorInput::Delete,
            &Key::Character("d".into()),
            ModifiersState::CONTROL,
            false,
        ));
        assert!(!ignored_command_editor_input_falls_through(
            &EditorInput::Delete,
            &Key::Named(NamedKey::Delete),
            ModifiersState::empty(),
            true,
        ));
    }

    #[test]
    fn escape_in_empty_non_vim_editor_does_not_fall_through_to_pty() {
        let key = Key::Named(NamedKey::Escape);
        let mods = ModifiersState::empty();
        let input = command_editor_input(&key, mods, false).expect("editor input");
        let mut editor = CommandEditor::new();
        let editor_was_empty = editor.is_empty();
        assert!(matches!(
            commands41::apply_input(&mut editor, input.clone(), &EditorSettings::default()),
            commands41::EditOutcome::Ignored
        ));
        assert!(!ignored_command_editor_input_falls_through(
            &input,
            &key,
            mods,
            editor_was_empty,
        ));
    }

    #[test]
    fn plain_control_character_excludes_shift_alt_and_super() {
        let key = Key::Character("c".into());
        assert!(plain_control_character_key(
            &key,
            ModifiersState::CONTROL,
            "c"
        ));
        assert!(!plain_control_character_key(
            &key,
            ModifiersState::CONTROL | ModifiersState::SHIFT,
            "c"
        ));
        assert!(!plain_control_character_key(
            &key,
            ModifiersState::CONTROL | ModifiersState::ALT,
            "c"
        ));
        assert!(!plain_control_character_key(
            &key,
            ModifiersState::CONTROL | ModifiersState::SUPER,
            "c"
        ));
    }

    #[test]
    fn non_vim_command_editor_view_forces_beam_cursor() {
        let mut editor = CommandEditor::new();
        let settings = EditorSettings::default();

        assert_eq!(
            command_editor_view(&mut editor, &settings, false)
                .expect("view")
                .cursor_style,
            CommandEditorCursorStyle::Beam
        );
        assert_eq!(
            command_editor_view(&mut editor, &settings, true)
                .expect("view")
                .cursor_style,
            CommandEditorCursorStyle::Block
        );
    }

    #[test]
    fn command_editor_view_publishes_the_offer_consumed_by_right_arrow() {
        let mut editor = CommandEditor::new();
        let before = EditorSettings {
            command_words: vec!["cargo".to_owned()].into(),
            ..EditorSettings::default()
        };
        let after = EditorSettings {
            command_words: vec!["cart".to_owned()].into(),
            ..EditorSettings::default()
        };
        commands41::apply_input(&mut editor, EditorInput::Insert("car".to_owned()), &before);
        let view = command_editor_view(&mut editor, &before, false).unwrap();
        assert_eq!(view.completion.as_deref(), Some("go"));
        commands41::apply_input(&mut editor, EditorInput::MoveRight, &after);
        assert_eq!(editor.view(&after).text, "cargo");
    }
}

#[cfg(test)]
mod popup_command_tests {
    use super::*;

    #[test]
    fn popup_rerun_text_trims_observed_command_without_enter() {
        let text = popup_rerun_command_text(CommandBlockCommand {
            text: " cargo test \r".into(),
            source: CommandTextSource::Observed,
        });
        assert_eq!(text, "cargo test");
    }

    #[test]
    fn popup_rerun_text_keeps_untrusted_metadata_for_bracketed_paste_review() {
        let text = popup_rerun_command_text(CommandBlockCommand {
            text: "cargo test\ncargo publish".into(),
            source: CommandTextSource::UntrustedMetadata,
        });
        assert_eq!(text, "cargo test\ncargo publish");
    }

    #[test]
    fn popup_rerun_pastes_single_line_raw_without_bracketed_mode() {
        let paste = popup_rerun_paste(
            CommandBlockCommand {
                text: " cargo test \r".into(),
                source: CommandTextSource::Observed,
            },
            false,
            false,
        );
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Terminal)))
                if text == "cargo test"
        ));
    }

    #[test]
    fn popup_rerun_pastes_to_editor_when_available() {
        let paste = popup_rerun_paste(
            CommandBlockCommand {
                text: "cargo test\ncargo publish".into(),
                source: CommandTextSource::UntrustedMetadata,
            },
            true,
            true,
        );
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Editor))
                if text == "cargo test\ncargo publish"
        ));
    }

    #[test]
    fn popup_rerun_pastes_bracketed_when_mode_is_enabled() {
        let paste = popup_rerun_paste(
            CommandBlockCommand {
                text: "cargo test".into(),
                source: CommandTextSource::Observed,
            },
            false,
            true,
        );
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Bracketed)))
                if text == "cargo test"
        ));
    }

    #[test]
    fn popup_rerun_rejects_multiline_without_bracketed_mode() {
        let paste = popup_rerun_paste(
            CommandBlockCommand {
                text: "cargo test\ncargo publish".into(),
                source: CommandTextSource::UntrustedMetadata,
            },
            false,
            false,
        );
        assert!(paste.is_none());
    }
}

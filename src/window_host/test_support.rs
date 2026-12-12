#[cfg(unix)]
use commands41::CommandEditor;
#[cfg(unix)]
use terminal41::Terminal;
#[cfg(unix)]
use winit::keyboard::Key;
#[cfg(unix)]
use winit::keyboard::KeyCode;
#[cfg(unix)]
use winit::keyboard::KeyLocation;
#[cfg(unix)]
use winit::keyboard::ModifiersState;
#[cfg(unix)]
use winit::keyboard::PhysicalKey;

#[cfg(unix)]
use super::InputEndpoint;
#[cfg(unix)]
use super::TabId;
use super::WindowHost;
use super::state::CommandRuntime;
use super::state::InputRuntime;
use super::state::KeyboardRuntime;
use super::state::ModalRuntime;
use super::state::MouseRuntime;
use super::state::RenderRuntime;
use super::state::StartupState;
use super::state::WindowMetrics;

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
            endpoints: Default::default(),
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

pub(super) fn drain_history_writer(host: &WindowHost) {
    host.command
        .history_writer
        .borrow_mut()
        .take()
        .expect("history writer was not installed")
        .drain_and_join_for_test();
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
    super::keyboard::handle_key_release(host, physical);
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

/// Spawn a raw PTY that echoes input and consume its readiness marker.
#[cfg(unix)]
#[track_caller]
pub(crate) fn ready_echo_pty(
    id: TabId,
    terminal: Terminal,
) -> (InputEndpoint, pty_pipe41::Pty, pty_pipe41::PtyReader) {
    let (endpoint, pty, mut reader) =
        test_pty(id, terminal, "stty raw -echo && printf ready && exec cat");
    assert_eq!(
        read_pty_until(&mut reader, b"ready", std::time::Duration::from_secs(5)),
        b"ready",
        "raw echo PTY did not become ready"
    );
    (endpoint, pty, reader)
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
pub(super) const PTY_MARKER: &[u8] = b"|";

#[cfg(unix)]
pub(super) fn write_pty_marker(writer: &mut pty_pipe41::PtyWriter) {
    writer.write(PTY_MARKER).unwrap();
}

#[cfg(unix)]
pub(super) fn capture_pty_input(
    writer: &mut pty_pipe41::PtyWriter,
    reader: &mut pty_pipe41::PtyReader,
    timeout: std::time::Duration,
) -> Vec<u8> {
    // The echoed marker follows the input already sent to this PTY.
    write_pty_marker(writer);
    read_pty_until(reader, PTY_MARKER, timeout)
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

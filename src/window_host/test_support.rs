#[cfg(unix)]
use commands41::CommandEditor;
#[cfg(unix)]
use pty_pipe41::LaunchCommand;
#[cfg(unix)]
use pty_pipe41::PtyGeometry;
#[cfg(unix)]
use pty_pipe41::PtyLaunchOptions;
#[cfg(unix)]
use pty_pipe41::PtyReader;
#[cfg(unix)]
use pty_pipe41::test_support::TEST_GEOMETRY;
#[cfg(unix)]
use pty_pipe41::test_support::read_output_until;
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
            job_monitor: Default::default(),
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
        command: CommandRuntime::new(Default::default()),
        render: RenderRuntime {
            #[cfg(feature = "hardware-accelerated")]
            frame_ready: None,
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
            monitor_pixels: None,
            window_size: (640, 384),
            initial_size: None,
            initial_grid: Default::default(),
            new_tab_text: Default::default(),
        },
        modals: ModalRuntime::default(),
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

/// Send a press or repeat with the same logical and unmodified key and no
/// separate text. This fixture uses the standard location except for numpad
/// Enter.
#[cfg(unix)]
pub(super) fn press_test_key(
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

#[cfg(target_os = "linux")]
pub(super) fn quote_shell_path(path: &std::path::Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

#[cfg(target_os = "linux")]
pub(super) const BASH_PTY_PROMPT: &str = "test-prompt> ";

#[cfg(target_os = "linux")]
pub(super) fn ready_bash_pty(
    id: TabId,
    terminal: Terminal,
    home: &std::path::Path,
    locale: &str,
) -> (InputEndpoint, pty_pipe41::Pty, PtyReader) {
    // Bash defaults an unset HISTFILE to ~/.bash_history.
    let script = format!(
        "export HOME={} HISTFILE= HISTSIZE=100 HISTFILESIZE=100 HISTCONTROL= HISTIGNORE= \
         TERM=xterm-256color LC_ALL={locale} INPUTRC=/dev/null PS1='{BASH_PTY_PROMPT}'; unset \
         BASH_ENV ENV PROMPT_COMMAND POSIXLY_CORRECT SHELLOPTS BASHOPTS; exec bash --noprofile \
         --norc -i",
        quote_shell_path(home)
    );
    let (mut endpoint, pty, mut reader) = test_pty(id, terminal, &script);
    let prompt = BASH_PTY_PROMPT.as_bytes();
    let timeout = std::time::Duration::from_secs(5);
    let output = read_pty_until(&mut reader, prompt, timeout);
    assert!(output.ends_with(prompt), "{output:?}");
    endpoint
        .writer
        .write(b"bind 'set enable-bracketed-paste on'\r")
        .unwrap();
    let output = read_pty_until(&mut reader, prompt, timeout);
    assert!(output.ends_with(prompt), "{output:?}");
    (endpoint, pty, reader)
}

#[cfg(target_os = "linux")]
pub(super) struct HookedBashPty {
    pub(super) endpoint: InputEndpoint,
    pub(super) reader: PtyReader,
    pub(super) pty: pty_pipe41::Pty,
    pub(super) hooks: hooks41::InstalledHooks,
}

#[cfg(target_os = "linux")]
pub(super) fn hooked_bash_pty(
    id: TabId,
    root: &std::path::Path,
    profile_setup: &str,
) -> HookedBashPty {
    let hooks = hooks41::install_shell_hooks_with_environment(
        hooks41::ShellDetection::Supported {
            shell: hooks41::Shell::Bash,
            path: "bash".into(),
        },
        Default::default(),
    )
    .unwrap()
    .unwrap();
    std::fs::write(
        root.join(".bash_profile"),
        format!("unset PROMPT_COMMAND ATUIN_SESSION ATUIN_HISTORY_ID\n{profile_setup}\n"),
    )
    .unwrap();
    let mut environment: std::collections::BTreeMap<_, _> = std::env::vars_os().collect();
    for key in [
        "BASH_ENV",
        "POSIXLY_CORRECT",
        "SHELLOPTS",
        "BASHOPTS",
        "__TERM41_SHELL_INTEGRATION_INSTALLED",
    ] {
        environment.remove(std::ffi::OsStr::new(key));
    }
    environment.extend([
        ("HOME".into(), root.as_os_str().into()),
        ("HISTFILE".into(), "".into()),
        ("LC_ALL".into(), "C.UTF-8".into()),
        ("INPUTRC".into(), "/dev/null".into()),
    ]);
    let command = hooks.command();
    environment.extend(command.env.iter().cloned());
    let environment: Vec<_> = environment.into_iter().collect();
    let argv = std::iter::once(command.program.clone())
        .chain(command.args.iter().cloned())
        .collect();
    let mut term = terminal41::test_support::TestTerm::new_80x24();
    term.set_shell_prompt_token(hooks.prompt_token());
    let (endpoint, pty, reader) = test_pty_with_options(
        id,
        term.inner,
        PtyLaunchOptions {
            command: Some(LaunchCommand::Argv(argv)),
            environment: Some(&environment),
            cwd: Some(root.to_owned()),
            ..PtyLaunchOptions::default()
        },
        std::sync::Arc::new(std::sync::OnceLock::from(std::thread::current())),
    );
    HookedBashPty {
        endpoint,
        reader,
        pty,
        hooks,
    }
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
pub(super) fn attach_echo_pty(
    host: &mut WindowHost,
    id: TabId,
    terminal: Terminal,
) -> (pty_pipe41::Pty, PtyReader) {
    let (endpoint, pty, reader) = ready_echo_pty(id, terminal);
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    (pty, reader)
}

#[cfg(unix)]
pub(super) fn echo_editor_pty(
    id: TabId
) -> (
    WindowHost,
    std::sync::mpsc::Receiver<crate::app::AppEvent>,
    pty_pipe41::Pty,
    PtyReader,
) {
    let mut term = terminal41::test_support::TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("keyboard-test"));
    term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
    term.clipboard = clip41::Clipboard::in_memory();
    let (mut host, events) = headless_host();
    let (pty, reader) = attach_echo_pty(&mut host, id, term.inner);
    host.render.input_state.lock().command_editor_config.enabled = true;
    (host, events, pty, reader)
}

#[cfg(unix)]
pub(crate) fn test_pty_with_wakeup(
    id: TabId,
    terminal: Terminal,
    script: &str,
    thread: impl Into<pty_pipe41::ConsumerWake>,
) -> (InputEndpoint, pty_pipe41::Pty, pty_pipe41::PtyReader) {
    test_pty_with_options(
        id,
        terminal,
        PtyLaunchOptions {
            command: Some(LaunchCommand::Argv(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
            ])),
            ..PtyLaunchOptions::default()
        },
        thread,
    )
}

#[cfg(unix)]
fn test_pty_with_options(
    id: TabId,
    mut terminal: Terminal,
    options: PtyLaunchOptions<'_>,
    thread: impl Into<pty_pipe41::ConsumerWake>,
) -> (InputEndpoint, pty_pipe41::Pty, pty_pipe41::PtyReader) {
    use std::sync::Arc;

    let thread = thread.into();
    let viewport = terminal.viewport();
    let (pty, writer, reader) = pty_pipe41::Pty::spawn_with_options(
        id,
        PtyGeometry {
            cols: viewport.cols,
            rows: viewport.rows,
            ..TEST_GEOMETRY
        },
        options,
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
        pending_focus_report: None,
        foreground: pty.foreground(),
        job_watch: None,
        recorder: crate::output_recording::RecorderControl::new(),
        recording_start: Default::default(),
        command_editor: CommandEditor::new(),
        hooked_shell: None,
        shell_editing: Default::default(),
        pending_local_paste: None,
        shell_history: Default::default(),
        launch: Default::default(),
        route: Arc::new(crate::session::SessionRoute {
            background_header: Default::default(),
            presented: Default::default(),
            captured_selection: Default::default(),
            view: crate::session::SessionView {
                renderer: Default::default(),
                startup_redraw: None,
            }
            .into(),
            exited: Default::default(),
            output_end: Default::default(),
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
        test_pty_with_wakeup(id, terminal, script, worker.wake.clone());
    endpoint.terminal_worker = Arc::downgrade(&worker);
    let (publisher, snapshots) =
        terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
    endpoint.snapshot_output = Arc::new(snapshots.into());
    let output = endpoint.recorder.clone();
    let finish = endpoint.recorder.clone();
    let route = endpoint.route.clone();
    worker
        .spawn(terminal41::TerminalTaskSpec {
            name: format!("test-terminal-{}", id.0),
            terminal: endpoint.terminal.clone(),
            pty_reader: reader,
            snapshot_publisher: publisher,
            snapshot_ready: Box::new(|| {}),
            tee_read: Box::new(move |bytes| output.write_chunk(bytes)),
            deliver_effects: Box::new(|_| {}),
            output_drained: Box::new(move |end| route.finish_output(&finish, end)),
        })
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
    reader: &mut PtyReader,
    expected: &[u8],
    timeout: std::time::Duration,
) -> Vec<u8> {
    read_output_until(reader, timeout, |_, output| {
        !expected.is_empty() && output.ends_with(expected)
    })
}

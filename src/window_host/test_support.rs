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
use super::PaneSession;
#[cfg(unix)]
use super::ViewId;
use super::WindowHost;
use super::WindowHostInit;
use super::state::RenderRuntime;
use super::state::StartupState;
use super::state::WindowMetrics;

#[cfg(unix)]
pub(crate) struct HostFixture {
    pub(crate) host: WindowHost,
    pub(crate) events: std::sync::mpsc::Receiver<crate::app_events::AppEvent>,
    pub(crate) tab: ViewId,
    pub(crate) reader: Option<PtyReader>,
}

#[cfg(unix)]
impl HostFixture {
    pub(crate) fn new() -> Self {
        let (host, events) = headless_host();
        Self {
            host,
            events,
            tab: ViewId(1),
            reader: None,
        }
    }

    pub(crate) fn echo(terminal: Terminal) -> Self {
        let mut fixture = Self::new();
        let reader = attach_echo_pty(&mut fixture.host, fixture.tab, terminal);
        fixture.reader = Some(reader);
        fixture
    }

    pub(crate) fn echo_default() -> Self {
        Self::echo(terminal41::test_support::TestTerm::new_80x24().inner)
    }

    pub(crate) fn echo_bytes(bytes: &[u8]) -> Self {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(bytes);
        Self::echo(term.inner)
    }

    pub(crate) fn echo_editor() -> Self {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("keyboard-test"));
        term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
        Self::echo(term.inner)
            .with_in_memory_clipboard()
            .with_command_editor()
    }

    pub(crate) fn cat(terminal: Terminal) -> Self {
        let mut fixture = Self::new();
        let (endpoint, reader) = test_pty(fixture.tab, terminal, "exec cat");
        fixture.host.input.endpoints.insert(fixture.tab, endpoint);
        fixture.host.input.active_tab = Some(fixture.tab);
        fixture.reader = Some(reader);
        fixture
    }

    pub(crate) fn cat_default() -> Self {
        Self::cat(terminal41::test_support::TestTerm::new_80x24().inner)
    }

    pub(crate) fn with_in_memory_clipboard(mut self) -> Self {
        let clipboard = clip41::Clipboard::in_memory();
        self.terminal()
            .lock()
            .with_pane_mut(|pane| *pane.clipboard = clipboard.clone());
        self.endpoint_mut().clipboard = clipboard;
        self
    }

    pub(crate) fn set_clipboard(
        &self,
        kind: clip41::ClipboardKind,
        text: &str,
    ) {
        self.endpoint().clipboard.set(kind, text);
    }

    pub(crate) fn clipboard(
        &self,
        kind: clip41::ClipboardKind,
    ) -> Option<String> {
        self.endpoint()
            .clipboard
            .get(kind)
            .map(|text| text.to_string())
    }

    pub(crate) fn with_command_editor(self) -> Self {
        std::sync::Arc::make_mut(&mut self.host.render.input_state.lock().command_editor_config)
            .enabled = true;
        self
    }

    pub(crate) fn with_keybindings(
        mut self,
        bindings: config41::keybindings::Keybindings,
    ) -> Self {
        self.host.session.config.keybindings = bindings;
        self
    }

    pub(crate) fn process_terminal_bytes(
        &self,
        bytes: &[u8],
    ) {
        terminal41::TerminalProcessor::new().process_bytes(&mut self.terminal().lock(), bytes);
    }

    pub(crate) fn present_active_dialog(&self) {
        let layout = self.host.layout_metrics();
        let geometry = layout.consent_geometry(self.host.metrics.window_size);
        let state = self.host.render.input_state.lock();
        let overlays = state.overlays();
        overlays.resolve().record_dialog_presentation(
            renderer41::DialogPresentation::Complete,
            geometry,
            layout.gutter_width as f32,
            std::time::Instant::now(),
        );
    }

    pub(crate) fn editor_text(&self) -> String {
        self.endpoint()
            .shell_editor
            .editor
            .view(&commands41::EditorSettings::default())
            .text
    }

    pub(crate) fn toast_text(&self) -> Option<String> {
        self.host
            .render
            .input_state
            .lock()
            .toast
            .as_ref()
            .map(|toast| toast.text.clone())
    }

    pub(crate) fn ime_commit(
        &mut self,
        text: &str,
    ) {
        self.host.handle_window_event(
            winit::event::WindowEvent::Ime(winit::event::Ime::Commit(text.into())),
            false,
        );
    }

    pub(crate) fn ime_preedit(
        &mut self,
        text: &str,
        cursor: Option<(usize, usize)>,
    ) {
        self.host.handle_window_event(
            winit::event::WindowEvent::Ime(winit::event::Ime::Preedit(text.into(), cursor)),
            false,
        );
    }

    pub(crate) fn modifiers_changed(
        &mut self,
        modifiers: ModifiersState,
    ) {
        super::input::handle_modifiers_changed(&mut self.host, modifiers);
    }

    pub(crate) fn set_physical_modifier(
        &mut self,
        code: KeyCode,
        key: winit::keyboard::NamedKey,
        state: winit::event::ElementState,
    ) {
        super::input::sync_modifier_key_from_keyboard_event(
            &mut self.host.keyboard,
            PhysicalKey::Code(code),
            &Key::Named(key),
            state,
        );
    }

    pub(crate) fn tap_key(
        &mut self,
        key: Key,
        code: KeyCode,
    ) {
        self.press_key(key, code, false);
        self.release_key(code);
    }

    pub(crate) fn press_key_text(
        &mut self,
        key: Key,
        code: KeyCode,
        repeat: bool,
        unmodified: Key,
        text: Option<&str>,
    ) {
        super::input::handle_key_press(
            &mut self.host,
            key,
            KeyLocation::Standard,
            PhysicalKey::Code(code),
            repeat,
            unmodified,
            text.map(Into::into),
        );
    }

    pub(crate) fn next_event(&self) -> crate::app_events::AppEvent {
        self.events
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected app event")
    }

    pub(crate) fn deliver_local_paste_reply(&mut self) {
        loop {
            if let crate::app_events::AppEvent::Tab(
                id,
                reply @ super::TabMessage::LocalPasteReady { .. },
            ) = self.next_event()
            {
                assert_eq!(id, self.tab);
                self.host.handle_tab_message(id, reply);
                break;
            }
        }
    }

    pub(crate) fn begin_paste(
        &mut self,
        text: &str,
        destination: super::paste::LocalPasteDestination,
    ) {
        self.set_clipboard(clip41::ClipboardKind::Clipboard, text);
        super::paste::request_local_paste(
            &mut self.host,
            self.tab,
            clip41::ClipboardKind::Clipboard,
            destination,
        );
    }

    pub(crate) fn press_ctrl_c(&mut self) {
        press_ctrl_c(&mut self.host);
    }

    pub(crate) fn focused(
        &mut self,
        focused: bool,
    ) {
        self.host
            .handle_window_event(winit::event::WindowEvent::Focused(focused), false);
    }

    pub(crate) fn route_key(
        &mut self,
        key: Key,
    ) {
        assert_eq!(
            super::input::route_local_input(
                &mut self.host,
                &key,
                super::input::InputSource::Keyboard,
                None,
            ),
            None
        );
    }

    pub(crate) fn configure_grid(
        &mut self,
        cols: u32,
        rows: u32,
        gutter_width: u32,
        presented: bool,
    ) -> u32 {
        let tab = self.tab;
        self.host.set_test_cell_metrics(8, 16, gutter_width);
        if self.host.session.splits.tab_id_for_pane(tab).is_none() {
            self.host
                .session
                .splits
                .add_single_tab(super::TabId(tab.0), tab, None);
        }
        if presented {
            self.host.render.input_state.lock().last_presented_tab = Some(tab);
        }
        let tab_bar = renderer41::layout::tab_bar_height(16);
        self.host.metrics.window_size = (cols * 8 + gutter_width, tab_bar + rows * 16);
        tab_bar
    }

    pub(crate) fn set_cell_metrics(
        &mut self,
        tab_count: usize,
        presented: Option<ViewId>,
    ) {
        self.host.set_test_cell_metrics(8, 16, 0);
        for index in self.host.session.splits.tab_count()..tab_count {
            let id = (index + 1) as u64;
            let view = if index == 0 {
                self.tab
            } else {
                ViewId(id + 1000)
            };
            self.host
                .session
                .splits
                .add_single_tab(super::TabId(id), view, None);
        }
        if let Some(tab) = presented {
            self.host.render.input_state.lock().last_presented_tab = Some(tab);
        }
    }

    pub(crate) fn commit_presented_snapshot(
        &mut self,
        tab: ViewId,
        snapshot: std::sync::Arc<terminal41::TermSnapshot>,
        images: std::sync::Arc<[terminal41::VisibleImage]>,
    ) {
        self.host.input.endpoints[&tab].route.commit_presentation(
            crate::session::PresentedTerminalScene {
                snapshot,
                images,
                blink_sampled_at: std::time::Instant::now(),
            },
        );
        self.host.render.input_state.lock().last_presented_tab = Some(tab);
    }

    pub(crate) fn present_output_snapshot(&self) -> std::sync::Arc<terminal41::TermSnapshot> {
        let snapshot = self
            .endpoint()
            .snapshot_output
            .lock()
            .output_buffer()
            .clone();
        self.endpoint()
            .route
            .commit_presentation(crate::session::PresentedTerminalScene {
                snapshot: std::sync::Arc::clone(&snapshot),
                images: Default::default(),
                blink_sampled_at: std::time::Instant::now(),
            });
        snapshot
    }

    pub(crate) fn present_live_snapshot(&self) -> std::sync::Arc<terminal41::TermSnapshot> {
        let (_, snapshots) = terminal41::terminal_snapshot_buffer(&mut self.terminal().lock());
        let snapshot = snapshots.output_buffer().clone();
        self.endpoint()
            .route
            .commit_presentation(crate::session::PresentedTerminalScene {
                snapshot: std::sync::Arc::clone(&snapshot),
                images: Default::default(),
                blink_sampled_at: std::time::Instant::now(),
            });
        snapshot
    }

    pub(crate) fn viewport_offset(&self) -> u32 {
        self.terminal().lock().viewport_offset()
    }

    pub(crate) fn pending_paste_destination(&self) -> Option<super::paste::LocalPasteDestination> {
        self.endpoint()
            .pending_local_paste
            .as_ref()
            .map(|paste| paste.destination())
    }

    pub(crate) fn cursor_left(&mut self) {
        self.host.handle_window_event(
            winit::event::WindowEvent::CursorLeft {
                device_id: winit::event::DeviceId::dummy(),
            },
            false,
        );
    }

    pub(crate) fn set_modifiers(
        &mut self,
        modifiers: ModifiersState,
    ) {
        self.host.keyboard.modifiers = modifiers;
    }

    pub(crate) fn move_to(
        &mut self,
        x: f64,
        y: f64,
    ) {
        super::mouse::handle_cursor_moved(&mut self.host, x, y, false);
    }

    pub(crate) fn press_mouse(
        &mut self,
        button: winit::event::MouseButton,
    ) {
        super::mouse::handle_mouse_input(&mut self.host, true, button, false);
    }

    pub(crate) fn release_mouse(
        &mut self,
        button: winit::event::MouseButton,
    ) {
        super::mouse::handle_mouse_input(&mut self.host, false, button, false);
    }

    pub(crate) fn click(
        &mut self,
        button: winit::event::MouseButton,
    ) {
        self.press_mouse(button);
        self.release_mouse(button);
    }

    pub(crate) fn click_at(
        &mut self,
        button: winit::event::MouseButton,
        x: f64,
        y: f64,
    ) {
        self.move_to(x, y);
        self.click(button);
    }

    pub(crate) fn left_drag(
        &mut self,
        from: (f64, f64),
        to: (f64, f64),
    ) {
        self.move_to(from.0, from.1);
        self.press_mouse(winit::event::MouseButton::Left);
        self.move_to(to.0, to.1);
        self.release_mouse(winit::event::MouseButton::Left);
    }

    pub(crate) fn wheel(
        &mut self,
        dx: f64,
        dy: f64,
    ) {
        super::mouse::handle_mouse_wheel(&mut self.host, dx, dy, false);
    }

    pub(crate) fn wheel_pixels(
        &mut self,
        dx: f64,
        dy: f64,
    ) {
        super::mouse::handle_mouse_wheel(&mut self.host, dx, dy, true);
    }

    pub(crate) fn press_key(
        &mut self,
        key: Key,
        code: KeyCode,
        repeat: bool,
    ) {
        press_test_key(&mut self.host, key, code, repeat);
    }

    pub(crate) fn release_key(
        &mut self,
        code: KeyCode,
    ) {
        super::keyboard::handle_key_release(&mut self.host, PhysicalKey::Code(code));
    }

    pub(crate) fn endpoint(&self) -> &PaneSession {
        &self.host.input.endpoints[&self.tab]
    }

    pub(crate) fn endpoint_mut(&mut self) -> &mut PaneSession {
        self.host.input.endpoints.get_mut(&self.tab).unwrap()
    }

    pub(crate) fn terminal(&self) -> super::state::SyncedTerminal {
        self.endpoint().terminal.clone()
    }

    pub(crate) fn capture_pty(&mut self) -> Vec<u8> {
        let writer = &mut self.host.input.endpoints.get_mut(&self.tab).unwrap().writer;
        capture_pty_input(
            writer,
            self.reader.as_mut().expect("fixture has no PTY reader"),
            std::time::Duration::from_secs(5),
        )
    }

    pub(crate) fn read_pty_until(
        &mut self,
        expected: &[u8],
    ) -> Vec<u8> {
        read_pty_until(
            self.reader.as_mut().expect("fixture has no PTY reader"),
            expected,
            std::time::Duration::from_secs(5),
        )
    }

    pub(crate) fn opened_link(&self) -> Option<&str> {
        match self
            .host
            .modals
            .permissions
            .active()
            .map(|modal| &modal.request)
        {
            Some(super::PermissionRequest::OpenLink(link)) => Some(link.as_str()),
            _ => None,
        }
    }
}

pub(crate) fn headless_host() -> (
    WindowHost,
    std::sync::mpsc::Receiver<crate::app_events::AppEvent>,
) {
    use std::sync::Arc;
    use std::sync::mpsc;

    let (app_tx, app_rx) = mpsc::channel();
    let config = config41::Config::default();
    let render_settings = crate::renderer::RenderRestartSettings::from_config(&config);
    let proxy = crate::app_events::WindowProxy::headless(app_tx.clone());
    let host_wake = Arc::new(term41::RenderWake::default());
    let mut host = WindowHost::new(WindowHostInit {
        backdrop: super::WindowBackdrop::inactive(1.0),
        window: None,
        startup: StartupState {
            launch_presented: true,
            software_only: true,
            presenter: None,
            present_failures: 0,
            next_redraw: None,
            #[cfg(feature = "hardware-accelerated")]
            start_time: std::time::Instant::now(),
            #[cfg(feature = "hardware-accelerated")]
            app_started: std::time::Instant::now(),
        },
        session: super::WindowSessionInit {
            splits: crate::split_state::TabSplits::default(),
            active_tab_id: super::ViewId(1),
            config,
            render_settings,
            font_system: font41::FontSystem::embedded(16.0, 1),
            fit_initial_fonts: false,
            discover_scripts: false,
            launch_directory: None,
            host_wake,
        },
        endpoints: Default::default(),
        active_tab: None,
        launch_environment: None,
        launch_umask: None,
        history_writer: crate::history_runtime::SharedHistoryWriter::new(
            crate::app_events::WindowEventSender::Headless(app_tx),
        ),
        render: RenderRuntime {
            #[cfg(feature = "hardware-accelerated")]
            frame_ready: None,
            input_state: Default::default(),
            event_proxy: proxy,
        },
        metrics: WindowMetrics {
            monitor_pixels: None,
            window_size: (640, 384),
            pending_resize: None,
            initial_size: None,
            initial_grid: Default::default(),
            test_cell_metrics: None,
        },
    });
    host.mouse.position_known = true;
    host.session.host_wake.take_request();
    (host, app_rx)
}

pub(super) fn drain_history_writer(host: &WindowHost) {
    host.command.history_writer.drain_and_join_for_test();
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
    id: ViewId,
    terminal: Terminal,
    script: &str,
) -> (PaneSession, pty_pipe41::PtyReader) {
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
        std::sync::Arc::new(terminal41::TerminalThread::new()),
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
    id: ViewId,
    terminal: Terminal,
    home: &std::path::Path,
    locale: &str,
) -> (PaneSession, PtyReader) {
    // Bash defaults an unset HISTFILE to ~/.bash_history.
    let script = format!(
        "export HOME={} HISTFILE= HISTSIZE=100 HISTFILESIZE=100 HISTCONTROL= HISTIGNORE= \
         TERM=xterm-256color LC_ALL={locale} INPUTRC=/dev/null PS1='{BASH_PTY_PROMPT}'; unset \
         BASH_ENV ENV PROMPT_COMMAND POSIXLY_CORRECT SHELLOPTS BASHOPTS; exec bash --noprofile \
         --norc -i",
        quote_shell_path(home)
    );
    let (mut endpoint, mut reader) = test_pty(id, terminal, &script);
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
    (endpoint, reader)
}

#[cfg(target_os = "linux")]
pub(super) struct HookedBashPty {
    pub(super) endpoint: PaneSession,
    pub(super) reader: PtyReader,
    pub(super) hooks: hooks41::InstalledHooks,
}

#[cfg(target_os = "linux")]
pub(super) fn hooked_bash_pty(
    id: ViewId,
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
        "BLE_VERSION",
        "BLE_ATTACHED",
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
    let (endpoint, reader) = test_pty_with_options(
        id,
        term.inner,
        PtyLaunchOptions {
            command: Some(LaunchCommand::Argv(argv)),
            environment: Some(&environment),
            cwd: Some(root.to_owned()),
            ..PtyLaunchOptions::default()
        },
        std::sync::Arc::new(terminal41::TerminalThread::new()),
        std::sync::Arc::new(std::sync::OnceLock::from(std::thread::current())),
    );
    HookedBashPty {
        endpoint,
        reader,
        hooks,
    }
}

/// Spawn a raw PTY that echoes input and consume its readiness marker.
#[cfg(unix)]
#[track_caller]
pub(crate) fn ready_echo_pty(
    id: ViewId,
    terminal: Terminal,
) -> (PaneSession, pty_pipe41::PtyReader) {
    let (endpoint, mut reader) =
        test_pty(id, terminal, "stty raw -echo && printf ready && exec cat");
    assert_eq!(
        read_pty_until(&mut reader, b"ready", std::time::Duration::from_secs(5)),
        b"ready",
        "raw echo PTY did not become ready"
    );
    (endpoint, reader)
}

#[cfg(unix)]
pub(super) fn attach_echo_pty(
    host: &mut WindowHost,
    id: ViewId,
    terminal: Terminal,
) -> PtyReader {
    let (endpoint, reader) = ready_echo_pty(id, terminal);
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    reader
}

#[cfg(unix)]
pub(crate) fn echo_editor_pty(
    id: ViewId
) -> (
    WindowHost,
    std::sync::mpsc::Receiver<crate::app_events::AppEvent>,
    PtyReader,
) {
    let mut term = terminal41::test_support::TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("keyboard-test"));
    term.process(b"\x1b[?2004h\x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07");
    term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
    let (mut host, events) = headless_host();
    let reader = attach_echo_pty(&mut host, id, term.inner);
    std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config).enabled =
        true;
    (host, events, reader)
}

#[cfg(unix)]
pub(crate) fn test_pty_with_worker(
    id: ViewId,
    terminal: Terminal,
    script: &str,
    worker: std::sync::Arc<terminal41::TerminalThread>,
) -> (PaneSession, pty_pipe41::PtyReader) {
    let wake = worker.wake.clone();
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
        worker,
        wake,
    )
}

#[cfg(unix)]
fn test_pty_with_options(
    id: ViewId,
    mut terminal: Terminal,
    options: PtyLaunchOptions<'_>,
    worker: std::sync::Arc<terminal41::TerminalThread>,
    thread: impl Into<pty_pipe41::ConsumerWake>,
) -> (PaneSession, pty_pipe41::PtyReader) {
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
        thread,
        |_, _| {},
    )
    .unwrap();
    let (_, snapshot_output) = terminal41::terminal_snapshot_buffer(&mut terminal);
    let mut pane = PaneSession::new_for_test(
        id,
        terminal,
        Arc::new(snapshot_output.into()),
        worker,
        pty,
        writer,
        None,
        crate::output_recording::RecorderControl::new(),
        Default::default(),
        Arc::new(crate::session::SessionRoute::new(Default::default(), false)),
    );
    pane.job_watch = None;
    pane.shell_editor.shell = None;
    (pane, reader)
}

#[cfg(unix)]
pub(crate) fn test_running_pty(
    id: ViewId,
    terminal: Terminal,
    script: &str,
) -> PaneSession {
    use std::sync::Arc;

    let worker = Arc::new(terminal41::TerminalThread::new());
    let (mut pane, reader) = test_pty_with_worker(id, terminal, script, worker.clone());
    let (mut terminal, input_mirror_publisher) = pane.terminal.take_for_worker();
    let (publisher, snapshots) = terminal41::terminal_snapshot_buffer(&mut terminal);
    pane.snapshot_output = Arc::new(snapshots.into());
    let output = pane.recorder.clone();
    let finish = pane.recorder.clone();
    let route = pane.route.clone();
    worker
        .spawn(terminal41::TerminalTaskSpec {
            name: format!("test-terminal-{}", id.0),
            terminal,
            pty_reader: reader,
            pty_resize: Some(pane.pty.resize_handle()),
            snapshot_publisher: publisher,
            input_mirror_publisher,
            snapshot_ready: Box::new(|| {}),
            tee_read: Box::new(move |bytes| output.write_chunk(bytes)),
            deliver_effects: Box::new(|_| {}),
            output_drained: Box::new(move |end| route.finish_output(&finish, end)),
        })
        .unwrap();
    pane
}

#[cfg(unix)]
pub(super) const PTY_MARKER: &[u8] = b"|";

#[cfg(unix)]
pub(super) fn write_pty_marker(writer: &mut pty_pipe41::PtyWriter) {
    writer.write(PTY_MARKER).unwrap();
}

#[cfg(unix)]
pub(crate) fn capture_pty_input(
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

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use commands41::HistoryEntry;
use config41::CommandEditorConfig;

use super::CommandEditorContext;
use super::Confirmation;
use super::HistoryConfirmation;
use super::HistoryConfirmationView;
use super::InputEndpoint;
use super::RecentHistoryKey;
use super::RecentHistoryLoad;
use super::RenderRuntime;
use super::ShellHistoryProvider;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::WindowMessage;
use super::history_deletion::HistoryDeletionLoad;
use super::history_deletion::HistoryDeletionView;
use super::history_deletion::apply_pending_history_deletion_query;
use super::history_deletion::history_deletion_preview;
#[cfg(test)]
use super::history_deletion_view;
use super::scroll_history_deletion_view;
#[cfg(test)]
use super::set_history_deletion_query;
use super::show_toast;
use super::update_history_confirmation_view;
use crate::app::WindowProxy;
use crate::history_runtime;

#[cfg(all(test, unix))]
fn test_history_entries(
    host: &mut WindowHost,
    tab: TabId,
    config: &CommandEditorConfig,
    cwd: Option<&Path>,
) -> Arc<[HistoryEntry]> {
    let mut context = test_editor_context(host, tab);
    context.current_dir = cwd.map(Path::to_owned);
    command_editor_history_entries(host, tab, config, &context)
}

#[cfg(all(test, unix))]
fn test_shell_history_entries(
    host: &mut WindowHost,
    tab: TabId,
    config: &CommandEditorConfig,
) -> Arc<[HistoryEntry]> {
    let context = test_editor_context(host, tab);
    shell_history_entries(host, tab, config, &context)
}

#[cfg(all(test, unix))]
fn test_editor_context(
    host: &WindowHost,
    tab: TabId,
) -> CommandEditorContext {
    let terminal = host.input.endpoints[&tab].terminal.lock();
    super::command_editor_view_context(&terminal).unwrap_or_default()
}

#[cfg(all(test, unix))]
#[test]
fn clearing_directory_history_requires_a_verified_local_report() {
    use terminal41::test_support::TestTerm;

    let root = std::env::temp_dir().join(format!("term41-clear-history-{}", std::process::id()));
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let store = history41::open(&root.join("history.sqlite3")).unwrap();
    history41::store_command(
        &store,
        history_runtime::store_request(
            "keep me".into(),
            cwd.clone(),
            &CommandEditorConfig::default(),
        ),
    )
    .unwrap();
    let (mut host, _) = super::test_support::headless_host();
    let id = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.inner.set_shell_prompt_token(Some("test-token"));
    term.process(format!("\x1b]7;file://remote{}\x07", cwd.display()).as_bytes());
    term.process(b"\x1b]133;A\x07\x1b]133;B;term41=test-token\x07");
    let (endpoint, _pty, _reader) = super::test_support::test_pty(id, term.inner, "exec cat");
    let terminal = endpoint.terminal.clone();
    host.input.endpoints.insert(id, endpoint);
    open_clear_directory_history_confirmation(&mut host, id);
    assert!(host.modals.confirmation.is_none());
    assert_eq!(history41::all_commands(&store).unwrap().len(), 1);

    let local = root.join("local-link");
    let other = root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    history41::store_command(
        &store,
        history_runtime::store_request(
            "other directory".into(),
            other.clone(),
            &CommandEditorConfig::default(),
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink(&cwd, &local).unwrap();
    terminal41::TerminalProcessor::new().process_bytes(
        &mut terminal.lock(),
        format!(
            "\x1b]7;file://localhost{}\x07\x1b]133;P;term41=test-token;file://localhost{}\x07\
             \x1b]133;A\x07\x1b]133;B;term41=test-token\x07",
            local.display(),
            std::fs::canonicalize(&cwd).unwrap().display()
        )
        .as_bytes(),
    );
    std::fs::remove_file(&local).unwrap();
    std::os::unix::fs::symlink(&other, &local).unwrap();
    open_clear_directory_history_confirmation(&mut host, id);
    let Some(Confirmation::History(confirmation)) = host.modals.confirmation.take() else {
        panic!("expected a confirmation for the local prompt directory");
    };
    mutate_history(&store, confirmation, || false).unwrap();
    let remaining = history41::all_commands(&store).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].command, "other directory");
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn clearing_directory_history_displays_invalid_path_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    use terminal41::test_support::TestTerm;

    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let (mut host, _) = super::test_support::headless_host();
    for (id, name, uri_name, escaped) in [
        (TabId(1), b"dir\xfe", "dir%FE", r"dir\xFE"),
        (TabId(2), b"dir\xff", "dir%FF", r"dir\xFF"),
    ] {
        std::fs::create_dir(root.join(OsStr::from_bytes(name))).unwrap();
        let uri = format!("file://localhost{}/{uri_name}", root.display());
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("test-token"));
        term.process(
            format!(
                "\x1b]7;{uri}\x07\x1b]133;P;term41=test-token;{uri}\x07\x1b]133;A\x07\x1b]133;B;\
                 term41=test-token\x07"
            )
            .as_bytes(),
        );
        let (endpoint, _pty, _reader) = super::test_support::test_pty(id, term.inner, "exec cat");
        host.input.endpoints.insert(id, endpoint);
        open_clear_directory_history_confirmation(&mut host, id);
        let state = host.render.input_state.lock();
        let confirmation = state.history_confirmation.as_ref().unwrap();
        assert!(
            confirmation
                .message()
                .ends_with(&format!("/{escaped}\". Escape cancels.")),
            "{}",
            confirmation.message(),
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn forwarded_sessions_offer_only_their_own_shell_history() {
    use crate::app::AppEvent;
    use crate::session;

    let root = tempfile::tempdir().unwrap();
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
    let fonts = font41::FontSystem::new(None, 16.0, 1);
    let mut config = config41::Config::default();
    config.command_editor.deep_history_integration = true;
    for (index, file, command) in [
        (1, "first.history", "echo first window"),
        (2, "second.history", "echo second window"),
    ] {
        let cwd = root.path().join(index.to_string());
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(
            cwd.join(file),
            format!("#1700000000\n{command}\n#1700000001\n"),
        )
        .unwrap();
        let (mut host, events) = super::test_support::headless_host();
        host.render.input_state.lock().command_editor_config = config.command_editor.clone();
        let tab_id = TabId(index);
        let session = session::spawn_session(
            session::SessionRequest {
                id: tab_id,
                cols: 80,
                rows: 24,
                cwd: Some(cwd.clone()),
                command: Some(pty_pipe41::LaunchCommand::Argv(
                    ["bash", "--noprofile", "--norc", "-i"]
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                )),
                environment: Some(
                    vec![
                        ("PATH".into(), path.clone()),
                        ("HOME".into(), cwd.clone().into_os_string()),
                        // Use a shell preference that differs from the PTY.
                        ("SHELL".into(), "/bin/sh".into()),
                        ("HISTFILE".into(), file.into()),
                    ]
                    .into(),
                ),
                umask: None,
                window_sync_epoch: 0,
            },
            &config,
            &fonts,
            Default::default(),
            host.render.event_proxy.event_sender(),
        )
        .unwrap();
        assert_eq!(
            Path::new(session.endpoint.foreground.executable()).file_name(),
            Some(std::ffi::OsStr::new("bash"))
        );
        host.input.endpoints.insert(tab_id, session.endpoint);
        host.input.active_tab = Some(tab_id);
        assert!(test_history_entries(&mut host, tab_id, &config.command_editor, None).is_empty());
        let AppEvent::Tab(id, reply @ TabMessage::ShellHistoryLoaded { .. }) =
            events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected the shell history worker reply");
        };
        assert_eq!(id, tab_id);
        host.handle_tab_message(id, reply);
        let offers = test_history_entries(&mut host, tab_id, &config.command_editor, None);
        assert_eq!(
            offers
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            [command]
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn reported_history_refresh_drops_deleted_file_entries() {
    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    let root = tempfile::tempdir().unwrap();
    let fallback = root.path().join("fallback.history");
    let effective = root.path().join("effective.history");
    std::fs::write(&fallback, "echo fallback\n").unwrap();
    std::fs::write(&effective, "echo effective\n").unwrap();
    let (mut host, events) = super::test_support::headless_host();
    let config = CommandEditorConfig {
        deep_history_integration: true,
        ..Default::default()
    };
    host.render.input_state.lock().command_editor_config = config.clone();
    let mut term = TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("test"));
    term.process(
        format!(
            "\x1b]133;H;term41=test;file://localhost{}\x07\x1b]133;A\x07\x1b]133;B;term41=test\x07",
            effective.display(),
        )
        .as_bytes(),
    );
    let id = TabId(1);
    let (mut endpoint, _pty, _reader) = super::test_support::test_pty(id, term.inner, "exec cat");
    endpoint.hooked_shell = Some(hooks41::Shell::PowerShell);
    endpoint.launch.environment = Some(
        vec![
            ("SHELL".into(), "/bin/bash".into()),
            ("HISTFILE".into(), fallback.into_os_string()),
        ]
        .into(),
    );
    host.input.endpoints.insert(id, endpoint);
    host.input.active_tab = Some(id);
    assert!(test_history_entries(&mut host, id, &config, None).is_empty());
    let AppEvent::Tab(tab, reply @ TabMessage::ShellHistoryLoaded { .. }) =
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected the shell history reply");
    };
    let mut disabled = config.clone();
    disabled.deep_history_integration = false;
    host.render.input_state.lock().command_editor_config = disabled.clone();
    assert!(test_history_entries(&mut host, id, &disabled, None).is_empty());
    host.handle_tab_message(tab, reply);
    assert!(!host.input.endpoints[&id].shell_history.loading);
    assert!(host.input.endpoints[&id].shell_history.next_load.is_none());
    assert!(host.input.endpoints[&id].shell_history.loaded.is_none());

    host.render.input_state.lock().command_editor_config = config.clone();
    assert!(test_history_entries(&mut host, id, &config, None).is_empty());
    let AppEvent::Tab(tab, reply @ TabMessage::ShellHistoryLoaded { .. }) =
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected the shell history reply");
    };
    host.handle_tab_message(tab, reply);
    let offers = test_history_entries(&mut host, id, &config, None);
    assert_eq!(offers.as_ref(), [HistoryEntry::shell("echo effective")]);
    let repeated = test_history_entries(&mut host, id, &config, None);
    assert!(Arc::ptr_eq(&offers, &repeated));

    std::fs::remove_file(&effective).unwrap();
    host.input
        .endpoints
        .get_mut(&id)
        .unwrap()
        .shell_history
        .next_load = None;
    test_history_entries(&mut host, id, &config, None);
    let AppEvent::Tab(tab, reply @ TabMessage::ShellHistoryLoaded { entries: None, .. }) =
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected the shell history refresh to fail after deletion");
    };
    host.handle_tab_message(tab, reply);
    assert!(test_history_entries(&mut host, id, &config, None).is_empty());
}

#[cfg(all(test, unix))]
#[test]
fn history_loaders_leave_room_for_usable_and_shell_only_commands() {
    use std::fmt::Write;

    use commands41::CommandEditor;
    use commands41::EditorInput;
    use commands41::EditorSettings;
    use commands41::apply_input;
    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().canonicalize().unwrap();
    let path = cwd.join("commands.sqlite3");
    let store = history41::open(&path).unwrap();
    let config = CommandEditorConfig {
        deep_history_integration: true,
        max_history: 2,
        ..Default::default()
    };
    for command in [
        "shared older",
        "shared newer",
        "stored\tolder",
        "stored\nnewer",
        "stored\x1bcontrol",
    ] {
        let request = history_runtime::store_request(command.into(), cwd.clone(), &config);
        history41::store_command(&store, request).unwrap();
    }
    let shell_file = cwd.join("psreadline.txt");
    let mut shell_history = String::from("shell only\nshared older\nshared newer\n");
    for index in 0..12 {
        writeln!(shell_history, "shell {index}`\nline").unwrap();
    }
    shell_history.push_str("shell\tolder\nshell`\nnewer\nshell\x1bcontrol\n");
    std::fs::write(&shell_file, shell_history).unwrap();

    let (mut host, events) = super::test_support::headless_host();
    host.render.input_state.lock().command_editor_config = config.clone();
    *host.command.history_writer.borrow_mut() = history_runtime::spawn_history_writer(path, || {});
    assert!(host.command.history_writer.borrow().is_some());
    let id = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("test"));
    term.process(
        format!(
            "\x1b]133;H;term41=test;file://localhost{}\x07\x1b]133;A\x07\x1b]133;B;term41=test\x07",
            shell_file.display(),
        )
        .as_bytes(),
    );
    let (mut endpoint, _pty, _reader) = super::test_support::test_pty(id, term.inner, "exec cat");
    endpoint.hooked_shell = Some(hooks41::Shell::PowerShell);
    endpoint.launch.environment = Some(Arc::default());
    host.input.endpoints.insert(id, endpoint);

    let receive_history = |host: &mut WindowHost| {
        for _ in 0..2 {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                AppEvent::Tab(tab, reply @ TabMessage::ShellHistoryLoaded { .. }) => {
                    host.handle_tab_message(tab, reply);
                }
                AppEvent::Window(_, reply @ WindowMessage::RecentHistoryLoaded { .. }) => {
                    host.handle_message(reply).unwrap();
                }
                _ => panic!("expected a history reply"),
            }
        }
    };

    assert!(test_history_entries(&mut host, id, &config, Some(&cwd)).is_empty());
    receive_history(&mut host);
    let entries = test_history_entries(&mut host, id, &config, Some(&cwd));
    host.input
        .endpoints
        .get_mut(&id)
        .unwrap()
        .shell_history
        .next_load = None;
    for recent in host.command.recent_history.values_mut() {
        recent.next_load = None;
    }
    test_history_entries(&mut host, id, &config, Some(&cwd));
    receive_history(&mut host);
    assert!(Arc::ptr_eq(
        &entries,
        &test_history_entries(&mut host, id, &config, Some(&cwd))
    ));

    let completion_settings = EditorSettings {
        history_entries: entries.clone(),
        max_history: config.max_history,
        allow_multiline_history: true,
        ..Default::default()
    };
    let mut editor = CommandEditor::new();
    apply_input(
        &mut editor,
        EditorInput::Insert("shell ".into()),
        &completion_settings,
    );
    assert_eq!(editor.view(&completion_settings).candidates.len(), 2);

    for (allow_multiline_history, commands) in [
        (false, ["shared newer", "shell only"]),
        (true, ["stored\nnewer", "shell\nnewer"]),
    ] {
        let settings = EditorSettings {
            history_entries: entries.clone(),
            max_history: config.max_history,
            allow_multiline_history,
            ..Default::default()
        };
        let mut editor = CommandEditor::new();
        for command in commands.into_iter().chain([commands[1]]) {
            apply_input(&mut editor, EditorInput::HistoryPrevious, &settings);
            assert_eq!(editor.view(&settings).text, command);
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn atuin_history_tracks_the_verified_provider_directory() {
    use std::os::unix::fs::PermissionsExt;

    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let program = root.join("atuin");
    std::fs::write(
        &program,
        b"#!/bin/sh\nprintf 'echo %s\\000' \"${PWD##*/}\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();

    let (mut host, events) = super::test_support::headless_host();
    let config = CommandEditorConfig {
        deep_history_integration: true,
        ..Default::default()
    };
    host.render.input_state.lock().command_editor_config = config.clone();
    let id = TabId(1);
    let mut term = TestTerm::new_80x24();
    term.set_shell_prompt_token(Some("test"));
    let (endpoint, _pty, _reader) = super::test_support::test_pty(id, term.inner, "exec cat");
    let terminal = endpoint.terminal.clone();
    host.input.endpoints.insert(id, endpoint);

    let report_prompt = |name| {
        let cwd = root.join(name);
        std::fs::create_dir(&cwd).unwrap();
        let uri = format!("file://localhost{}", cwd.display());
        terminal41::TerminalProcessor::new().process_bytes(
            &mut terminal.lock(),
            format!(
                "\x1b]7;{uri}\x07\x1b]133;P;term41=test;{uri}\x07\
                 \x1b]133;H;term41=test;atuin;file://localhost{}\x07\
                 \x1b]133;A\x07\x1b]133;B;term41=test\x07",
                program.display(),
            )
            .as_bytes(),
        );
    };
    let receive_reply = |command| {
        let AppEvent::Tab(tab, reply) = events.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("expected a tab event");
        };
        assert_eq!(tab, id);
        let TabMessage::ShellHistoryLoaded { entries, .. } = &reply else {
            panic!("expected the Atuin history reply");
        };
        assert_eq!(
            entries.as_deref(),
            Some(&[HistoryEntry::shell(command)][..])
        );
        reply
    };

    report_prompt("first");
    assert!(test_shell_history_entries(&mut host, id, &config).is_empty());
    let first = receive_reply("echo first");

    // Reject the result even if no history lookup has seen the new prompt.
    report_prompt("second");
    host.handle_tab_message(id, first);
    assert!(host.input.endpoints[&id].shell_history.loaded.is_none());
    assert!(host.input.endpoints[&id].shell_history.next_load.is_none());
    assert!(test_shell_history_entries(&mut host, id, &config).is_empty());
    host.handle_tab_message(id, receive_reply("echo second"));
    assert_eq!(
        test_shell_history_entries(&mut host, id, &config).as_ref(),
        [HistoryEntry::shell("echo second")]
    );

    // A directory change also invalidates a successful, unexpired cache.
    report_prompt("third");
    assert!(test_shell_history_entries(&mut host, id, &config).is_empty());
    host.handle_tab_message(id, receive_reply("echo third"));
    assert_eq!(
        test_shell_history_entries(&mut host, id, &config).as_ref(),
        [HistoryEntry::shell("echo third")]
    );
}

#[cfg(all(test, unix))]
#[test]
fn bash_and_zsh_use_their_reported_history_files_and_formats() {
    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    let root = tempfile::tempdir().unwrap();
    let inherited = root.path().join("inherited.history");
    std::fs::write(&inherited, "echo inherited\n").unwrap();
    let environment: crate::session::LaunchEnvironment = vec![
        ("SHELL".into(), "/bin/bash".into()),
        ("HISTFILE".into(), inherited.into_os_string()),
    ]
    .into();
    let (mut host, events) = super::test_support::headless_host();
    let config = CommandEditorConfig {
        deep_history_integration: true,
        ..Default::default()
    };
    host.render.input_state.lock().command_editor_config = config.clone();
    let mut capped = b";1700000000\n".to_vec();
    capped.resize(capped.len() + 4 * 1024 * 1024, b'x');
    capped.extend_from_slice(
        b"\npartial command\n;1700000001\necho custom\n#1700000002\nlast line\n\
          ;1700000003\necho ambiguous tail\necho unframed tail\n",
    );
    for (id, format, contents, expected) in [
        (
            TabId(1),
            "bash",
            b"#1700000000\necho bash\n".as_slice(),
            &["echo bash"][..],
        ),
        (
            TabId(2),
            "zsh",
            b": 1700000000:0;echo zsh\n".as_slice(),
            &["echo zsh"][..],
        ),
        (
            TabId(3),
            "bash=3B",
            capped.as_slice(),
            &["echo custom\n#1700000002\nlast line"][..],
        ),
        (
            TabId(4),
            "bash-lines=C3",
            b"echo first\n#1700000001\necho second\n".as_slice(),
            &["echo first", "#1700000001", "echo second"][..],
        ),
        (
            TabId(5),
            "bash-lines=C3",
            b"echo plain prefix\n\xC31700000000\nprintf 'first\n#1700000001\nsecond'\n\
              \xC31700000002\ncat <<'EOF'\necho heredoc payload\nEOF\necho plain tail\n"
                .as_slice(),
            &["echo plain prefix", "printf 'first\n#1700000001\nsecond'"][..],
        ),
        (
            TabId(6),
            "bash-unframed",
            b"printf '%s\\n' 'first\necho only quoted text\nlast'\n".as_slice(),
            &[][..],
        ),
        (
            TabId(7),
            "bash-unframed=3B",
            b"echo unframed prefix\n;1700000000\nprintf 'first\nsecond'\n;1700000001\n\
              echo unframed tail\necho fragment\n"
                .as_slice(),
            &["printf 'first\nsecond'"][..],
        ),
    ] {
        let path = root.path().join(format!("history-{}", id.0));
        std::fs::write(&path, contents).unwrap();
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("history-test"));
        term.process(
            format!(
                "\x1b]133;H;term41=history-test;{format};file://localhost{}\x07\
                 \x1b]133;A\x07\x1b]133;B;term41=history-test\x07",
                path.display(),
            )
            .as_bytes(),
        );
        let (mut endpoint, _pty, _reader) =
            super::test_support::test_pty(id, term.inner, "exec cat");
        endpoint.launch.environment = Some(environment.clone());
        host.input.endpoints.insert(id, endpoint);
        assert!(test_shell_history_entries(&mut host, id, &config).is_empty());
        let AppEvent::Tab(tab, reply @ TabMessage::ShellHistoryLoaded { .. }) =
            events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected the shell history reply");
        };
        assert!(tab == id);
        host.handle_tab_message(tab, reply);
        let entries = test_shell_history_entries(&mut host, id, &config);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            expected,
            "{format}",
        );

        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&id].terminal.lock(),
            b"\x1b]133;H;term41=history-test;disabled\x07\x1b]133;A\x07\x1b]133;B;term41=history-test\x07",
        );
        assert!(test_shell_history_entries(&mut host, id, &config).is_empty());
    }
}

pub(crate) fn history_deletion_is_open(render: &RenderRuntime) -> bool {
    render.input_state.lock().history_deletion.is_some()
}

pub(crate) fn update_history_deletion_query(
    host: &mut WindowHost,
    update: impl FnOnce(&mut String),
) {
    let Some(mut query) = host
        .render
        .input_state
        .lock()
        .history_deletion
        .as_ref()
        .map(|view| view.query().to_owned())
    else {
        return;
    };
    update(&mut query);
    let mut state = host.render.input_state.lock();
    let Some(view) = state.history_deletion.as_mut() else {
        return;
    };
    if query == view.query() {
        return;
    }
    view.set_pending_query(query);
    if matches!(
        view.load,
        HistoryDeletionLoad::Ready | HistoryDeletionLoad::Filtering(_)
    ) {
        view.load = HistoryDeletionLoad::Filtering(host.modals.invalidate_history_lookup());
    }
    drop(state);
    start_history_deletion_filter(host);
    host.notify_interaction_changed();
}

fn start_history_deletion_filter(host: &mut WindowHost) {
    // Keep just the latest requested query in the view while a job is running.
    // Closing or refreshing the dialog does not free the slot until the reply.
    if host.modals.history_filter_in_flight.is_some() {
        return;
    }
    let state = host.render.input_state.lock();
    let Some(view) = state.history_deletion.as_ref() else {
        return;
    };
    let HistoryDeletionLoad::Filtering(generation) = view.load else {
        return;
    };
    let mut snapshot = view.clone();
    drop(state);
    let proxy = host.render.event_proxy.clone();
    match runtime41::spawn_blocking(move || {
        if let Err(error) = apply_pending_history_deletion_query(&mut snapshot) {
            debug!("persistent command history query failed: {error}");
            snapshot.load = HistoryDeletionLoad::Stale;
        }
        proxy.send_event(WindowMessage::HistoryDeletionFiltered(generation, snapshot));
    }) {
        Ok(_) => host.modals.history_filter_in_flight = Some(generation),
        Err(error) => {
            debug!("could not start history filter: {error}");
            if let Some(view) = host.render.input_state.lock().history_deletion.as_mut() {
                view.load = HistoryDeletionLoad::Stale;
            }
            show_toast(host, "Could not schedule persistent history filtering");
        }
    }
}

pub(super) fn finish_history_deletion_filter(
    host: &mut WindowHost,
    generation: u64,
    filtered: HistoryDeletionView,
) {
    if host.modals.history_filter_in_flight != Some(generation) {
        return;
    }
    host.modals.history_filter_in_flight = None;
    let mut state = host.render.input_state.lock();
    if !state
        .history_deletion
        .as_ref()
        .is_some_and(|view| view.load == HistoryDeletionLoad::Filtering(generation))
    {
        drop(state);
        start_history_deletion_filter(host);
        return;
    }
    let failed = filtered.load == HistoryDeletionLoad::Stale;
    let truncated = filtered.truncated_matches;
    let previous = state.history_deletion.replace(filtered);
    drop(state);
    drop(previous);
    if failed {
        show_toast(host, "Could not load persistent history");
    } else if truncated {
        show_toast(
            host,
            "Showing the best 4,000 matches. Narrow the filter to find others.",
        );
    } else {
        host.notify_interaction_changed();
    }
}

pub(crate) enum HistoryDeletionScroll {
    Lines(isize),
    Page { forward: bool },
    Text(renderer41::HistoryDeletionPan),
}

pub(crate) fn scroll_host_history_deletion(
    host: &mut WindowHost,
    scroll: HistoryDeletionScroll,
) {
    let mut state = host.render.input_state.lock();
    let geometry = super::consent_geometry(&state, host.metrics.window_size);
    let Some(view) = state.history_deletion.as_mut() else {
        return;
    };
    if view.load != HistoryDeletionLoad::Ready {
        return;
    }
    let visible_rows = renderer41::overlay::history_deletion_visible_rows(geometry);
    match scroll {
        HistoryDeletionScroll::Text(pan) => {
            if !view.pan_text(geometry, pan) {
                return;
            }
        }
        HistoryDeletionScroll::Lines(delta) => {
            scroll_history_deletion_view(view, delta, visible_rows)
        }
        HistoryDeletionScroll::Page { forward } => {
            let rows = visible_rows as isize;
            scroll_history_deletion_view(view, if forward { rows } else { -rows }, visible_rows);
        }
    }
    drop(state);
    host.notify_interaction_changed();
}

/// Keep one merged snapshot for the active pair of history sources.
#[derive(Default)]
pub(super) struct MergedHistory {
    shell: Arc<[HistoryEntry]>,
    persistent: Arc<[HistoryEntry]>,
    entries: Arc<[HistoryEntry]>,
}

impl MergedHistory {
    fn publish(
        &mut self,
        shell: Arc<[HistoryEntry]>,
        persistent: Arc<[HistoryEntry]>,
    ) -> Arc<[HistoryEntry]> {
        if !Arc::ptr_eq(&self.shell, &shell) || !Arc::ptr_eq(&self.persistent, &persistent) {
            self.entries = if shell.is_empty() {
                persistent.clone()
            } else if persistent.is_empty() {
                shell.clone()
            } else {
                shell.iter().chain(persistent.iter()).cloned().collect()
            };
            self.shell = shell;
            self.persistent = persistent;
        }
        self.entries.clone()
    }
}

#[test]
fn merged_history_reuses_snapshots_and_tracks_same_length_replacements() {
    let mut cache = MergedHistory::default();
    let shell: Arc<[_]> = [HistoryEntry::shell("old shell")].into();
    let persistent: Arc<[_]> = [HistoryEntry::external("old stored")].into();
    let first = cache.publish(shell.clone(), persistent.clone());
    assert!(Arc::ptr_eq(
        &first,
        &cache.publish(shell.clone(), persistent.clone())
    ));
    let shell: Arc<[_]> = [HistoryEntry::shell("new shell")].into();
    let second = cache.publish(shell.clone(), persistent);
    assert_eq!(second[0].command, "new shell");
    let third = cache.publish(shell.clone(), [HistoryEntry::external("new stored")].into());
    assert_eq!(third[1].command, "new stored");
    assert!(Arc::ptr_eq(
        &shell,
        &cache.publish(shell.clone(), Arc::default())
    ));
}

pub(crate) fn command_editor_history_entries(
    host: &mut WindowHost,
    tab_id: TabId,
    config: &CommandEditorConfig,
    context: &CommandEditorContext,
) -> Arc<[HistoryEntry]> {
    let shell = shell_history_entries(host, tab_id, config, context);
    let persistent = persistent_history_entries(host, config.max_history, context);
    host.command.merged_history.publish(shell, persistent)
}

pub(super) fn update_shell_history_provider(endpoint: &mut InputEndpoint) {
    let terminal = endpoint.terminal.lock();
    let reported = terminal.shell_prompt_history_file().cloned();
    let directory = terminal
        .shell_prompt_directory()
        .map(|(_, physical)| physical);
    let provider =
        shell_history_provider(reported, directory, endpoint.launch.directory.as_deref());
    drop(terminal);
    set_shell_history_provider(&mut endpoint.shell_history, provider);
}

fn shell_history_provider(
    reported: Option<terminal41::ShellHistoryFile>,
    physical: Option<&Path>,
    launch_dir: Option<&Path>,
) -> ShellHistoryProvider {
    use terminal41::ShellHistoryFile;

    let directory = if matches!(
        reported,
        Some(ShellHistoryFile::Fish(_) | ShellHistoryFile::Atuin(_))
    ) {
        physical
    } else {
        None
    }
    .or(launch_dir)
    .map(Path::to_owned);
    ShellHistoryProvider {
        reported,
        directory,
    }
}

fn set_shell_history_provider(
    history: &mut super::SessionShellHistory,
    provider: ShellHistoryProvider,
) {
    if history.provider != provider {
        history.provider = provider;
        history.loaded = None;
        history.next_load = None;
    }
}

fn shell_history_entries(
    host: &mut WindowHost,
    tab_id: TabId,
    config: &CommandEditorConfig,
    context: &CommandEditorContext,
) -> Arc<[HistoryEntry]> {
    use shellhist41::BashHistoryFormat;
    use shellhist41::ShellHistorySource;
    use terminal41::ShellHistoryFile;

    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return Arc::default();
    };
    if !config.deep_history_integration {
        endpoint.shell_history.loaded = None;
        endpoint.shell_history.next_load = None;
        return Arc::default();
    }

    let history = &mut endpoint.shell_history;
    let provider = shell_history_provider(
        context.shell_history_file.clone(),
        context.physical_dir.as_deref(),
        endpoint.launch.directory.as_deref(),
    );
    set_shell_history_provider(history, provider);
    let reported = &history.provider.reported;
    let prefer_atuin = reported.is_none()
        || matches!(reported, Some(ShellHistoryFile::Atuin(_)))
        || endpoint.hooked_shell == Some(hooks41::Shell::PowerShell);
    if *reported == Some(ShellHistoryFile::Disabled)
        && (!prefer_atuin
            || !(shellhist41::ShellHistoryContext {
                environment: endpoint.launch.environment.as_deref(),
                cwd: endpoint.launch.directory.as_deref(),
            })
            .has_atuin_session())
    {
        return Arc::default();
    }
    let limit = config.max_history;
    if !history.loading
        && history
            .next_load
            .is_none_or(|(max, at)| max != limit || Instant::now() >= at)
    {
        let proxy = host.render.event_proxy.clone();
        let environment = endpoint.launch.environment.clone();
        let executable = endpoint.foreground.executable().to_owned();
        let provider = history.provider.clone();
        let previous = history
            .loaded
            .as_ref()
            .filter(|(max, _)| *max == limit)
            .map(|(_, entries)| Arc::clone(entries));
        let replay_headroom = utils41::replay_retention::shell_replay_headroom(
            limit,
            endpoint.command_editor.retained_history_len(),
        );
        let worker = runtime41::spawn_blocking(move || {
            let context = shellhist41::ShellHistoryContext {
                environment: environment.as_deref(),
                cwd: provider.directory.as_deref(),
            };
            let mut options = shellhist41::ShellHistoryOptions {
                max_entries: limit,
                replay_headroom: Some(replay_headroom),
                prefer_atuin,
                ..shellhist41::ShellHistoryOptions::default()
            };
            match &provider.reported {
                Some(ShellHistoryFile::Bash(_)) => {
                    options.bash_history_format = BashHistoryFormat::Timestamped;
                }
                Some(ShellHistoryFile::BashLines(_)) => {
                    options.bash_history_format = BashHistoryFormat::Lines;
                }
                Some(ShellHistoryFile::BashCustom {
                    timestamp_marker,
                    history_lines,
                    ..
                }) => {
                    options.bash_timestamp_marker = *timestamp_marker;
                    options.bash_history_format = if *history_lines {
                        BashHistoryFormat::Lines
                    } else {
                        BashHistoryFormat::Timestamped
                    };
                }
                Some(ShellHistoryFile::BashUnframed {
                    timestamp_marker, ..
                }) => {
                    options.bash_timestamp_marker = *timestamp_marker;
                    options.bash_history_format = BashHistoryFormat::Unframed;
                }
                _ => {}
            }
            let entries = match &provider.reported {
                Some(ShellHistoryFile::PowerShell(path)) => {
                    shellhist41::load_reported_shell_history(
                        context,
                        &options,
                        Some((path, ShellHistorySource::PowerShell)),
                    )
                }
                Some(
                    ShellHistoryFile::Bash(path)
                    | ShellHistoryFile::BashLines(path)
                    | ShellHistoryFile::BashUnframed { path, .. }
                    | ShellHistoryFile::BashCustom { path, .. },
                ) => shellhist41::load_reported_shell_history(
                    context,
                    &options,
                    Some((path, ShellHistorySource::Bash)),
                ),
                Some(ShellHistoryFile::Zsh(path)) => shellhist41::load_reported_shell_history(
                    context,
                    &options,
                    Some((path, ShellHistorySource::Zsh)),
                ),
                Some(ShellHistoryFile::Fish(path)) => {
                    shellhist41::load_reported_shell_history_with_shell(
                        context,
                        &options,
                        Some((path, ShellHistorySource::Fish)),
                        Some(executable),
                    )
                }
                Some(ShellHistoryFile::Atuin(path)) => shellhist41::load_reported_shell_history(
                    context,
                    &options,
                    Some((path, ShellHistorySource::Atuin)),
                ),
                Some(ShellHistoryFile::Disabled) => {
                    shellhist41::load_reported_shell_history(context, &options, None)
                }
                None => shellhist41::load_shell_history_for_shell(context, &options, executable),
            }
            .map(|entries| {
                let entries = entries
                    .into_iter()
                    .map(|entry| HistoryEntry::shell(entry.command))
                    .collect();
                reuse_history_entries(previous, entries)
            })
            .inspect_err(|error| debug!("command editor deep history unavailable: {error}"))
            .ok();
            proxy.send_tab_event(
                tab_id,
                TabMessage::ShellHistoryLoaded {
                    limit,
                    provider,
                    entries,
                },
            );
        });
        match worker {
            Ok(_) => history.loading = true,
            Err(error) => {
                debug!("could not start shell history loader: {error}");
                history.next_load = Some((limit, Instant::now() + Duration::from_secs(5)));
            }
        }
    }

    history
        .loaded
        .as_ref()
        .filter(|(max, _)| *max == limit)
        .map_or_else(Arc::default, |(_, entries)| entries.clone())
}

fn persistent_history_entries(
    host: &mut WindowHost,
    limit: usize,
    context: &CommandEditorContext,
) -> Arc<[HistoryEntry]> {
    let Some(current_dir) = context.filesystem_dir() else {
        return Arc::default();
    };
    let key = RecentHistoryKey {
        cwd: current_dir.to_owned(),
        limit,
        physical: context.physical_dir.is_some(),
    };
    let now = Instant::now();
    // Keep the current directory's last good entries through a failed refresh.
    // Other directories need cache space only while loading or during cooldown.
    host.command.recent_history.retain(|cached, recent| {
        *cached == key
            || recent.load != RecentHistoryLoad::Idle
            || recent.next_load.is_some_and(|at| at > now)
    });
    let recent = host.command.recent_history.entry(key.clone()).or_default();
    if recent.load == RecentHistoryLoad::Idle && recent.next_load.is_none_or(|at| at <= now) {
        let proxy = host.render.event_proxy.clone();
        let previous = Arc::clone(&recent.entries);
        let writer = &mut *host.command.history_writer.borrow_mut();
        let submitted = history_writer(writer, &proxy).is_some_and(|writer| {
            writer.submit(move |store| {
                let entries = store
                    .ok()
                    .and_then(|store| {
                        let query = history41::HistoryQuery::cwd(key.cwd.clone(), key.limit);
                        let directory = if key.physical {
                            history41::DirectoryKey::from_physical_path(&key.cwd)
                        } else {
                            history41::DirectoryKey::resolve(&key.cwd)
                        };
                        history41::recent_commands_for_replay(store, query, directory)
                            .map_err(|error| {
                                debug!("persistent command history unavailable: {error}")
                            })
                            .ok()
                    })
                    .map(|entries| {
                        let entries = entries
                            .into_iter()
                            .rev()
                            .map(|entry| HistoryEntry::external(entry.command))
                            .collect();
                        reuse_history_entries(Some(previous), entries)
                    });
                proxy.send_event(WindowMessage::RecentHistoryLoaded { key, entries });
            })
        });
        if submitted {
            recent.load = RecentHistoryLoad::Pending;
        } else {
            recent.next_load = Some(now + RECENT_HISTORY_REFRESH);
        }
    }
    recent.entries.clone()
}

fn reuse_history_entries(
    previous: Option<Arc<[HistoryEntry]>>,
    entries: Vec<HistoryEntry>,
) -> Arc<[HistoryEntry]> {
    match previous {
        Some(previous) if previous.as_ref() == entries.as_slice() => previous,
        _ => entries.into(),
    }
}

pub(super) const RECENT_HISTORY_REFRESH: Duration = Duration::from_secs(1);

#[cfg(all(test, unix))]
#[test]
fn directory_history_loads_independently_and_failure_refreshes_the_active_editor() {
    use crate::app::AppEvent;

    let id = TabId(1);
    let (mut host, events, _pty, _reader) = super::test_support::echo_editor_pty(id);
    let root = tempfile::tempdir().unwrap();
    let mut directories = ["first", "second", "active"].map(|name| root.path().join(name));
    for dir in &mut directories {
        std::fs::create_dir(dir.as_path()).unwrap();
        *dir = dir.canonicalize().unwrap();
    }
    let [first, second, active] = directories;
    let config = CommandEditorConfig {
        enabled: true,
        max_history: 2,
        deep_history_integration: false,
        ..Default::default()
    };
    host.render.input_state.lock().command_editor_config = config.clone();
    *host.command.history_writer.borrow_mut() =
        history_runtime::spawn_history_writer(root.path().join("history.sqlite3"), || {});
    for cwd in [&first, &second] {
        let context = CommandEditorContext {
            current_dir: Some(cwd.clone()),
            ..Default::default()
        };
        assert!(persistent_history_entries(&mut host, config.max_history, &context).is_empty());
    }
    assert_eq!(
        host.command
            .recent_history
            .values()
            .filter(|recent| recent.load == RecentHistoryLoad::Pending)
            .count(),
        2
    );
    terminal41::TerminalProcessor::new().process_bytes(
        &mut host.input.endpoints[&id].terminal.lock(),
        format!(
            "\x1b]7;file://localhost{0}\x07\x1b]133;P;term41=keyboard-test;file://localhost{0}\x07\
             \x1b]133;A\x07$ \x1b]133;B;term41=keyboard-test\x07",
            active.display(),
        )
        .as_bytes(),
    );
    let AppEvent::Window(_, WindowMessage::RecentHistoryLoaded { key, .. }) =
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected directory history");
    };
    assert_eq!(key.cwd, first);
    host.handle_message(WindowMessage::RecentHistoryLoaded { key, entries: None })
        .unwrap();

    let active_key = RecentHistoryKey {
        cwd: active,
        limit: config.max_history,
        physical: true,
    };
    assert!(host.command.recent_history[&active_key].load == RecentHistoryLoad::Pending);
    host.handle_message(WindowMessage::RecentHistoryLoaded {
        key: active_key.clone(),
        entries: None,
    })
    .unwrap();
    assert!(host.command.recent_history[&active_key].load == RecentHistoryLoad::Idle);
}

pub(crate) fn enqueue_persistent_command_history(
    host: &mut WindowHost,
    mut request: history41::StoreCommandRequest,
    key: history41::DirectoryKey,
) {
    request.retention = history_runtime::configured_retention(
        config41::config()
            .command_editor
            .max_persistent_history_per_dir,
    );
    let proxy = host.render.event_proxy.clone();
    let queued = {
        let mut writer = host.command.history_writer.borrow_mut();
        history_writer(&mut writer, &proxy).is_some_and(|writer| {
            let proxy = proxy.clone();
            writer.enqueue_for_directory(request, Some(key), move |error| {
                proxy.send_event(WindowMessage::ShowToast(format!(
                    "Could not save command history: {error}"
                )));
            })
        })
    };
    if !queued {
        show_toast(host, "Could not schedule command history write");
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn invalid_startup_retention_preserves_history_on_write_until_confirmed() {
    use std::path::PathBuf;
    use std::sync::mpsc;

    const TEST_ROOT: &str = "TERM41_TEST_INVALID_HISTORY_RETENTION_ROOT";
    let Some(root) = std::env::var_os(TEST_ROOT).map(PathBuf::from) else {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "window_host::history_actions::invalid_startup_retention_preserves_history_on_write_until_confirmed",
            ])
            .env(TEST_ROOT, root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let config_dir = root.join("config/term41");
    let config_path = config_dir.join("config.toml");
    let invalid = "[command_editor]\nmax_persistent_history_per_dir = '5'";
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(&config_path, invalid).unwrap();

    let db_path = history_runtime::history_db_path().unwrap();
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let cwd = root.canonicalize().unwrap();
    let key = history41::DirectoryKey::from_physical_path(&cwd);
    let defaults = CommandEditorConfig::default();
    let seed_count = defaults.max_persistent_history_per_dir + 1;
    let seed_config = CommandEditorConfig {
        max_persistent_history_per_dir: seed_count,
        ..defaults.clone()
    };
    let store = history41::open(&db_path).unwrap();
    for index in 0..seed_count {
        let request =
            history_runtime::store_request(format!("old {index}"), cwd.clone(), &seed_config);
        history41::store_command_in_directory(&store, request, key.clone()).unwrap();
    }
    drop(store);

    let (changed, changes) = mpsc::channel();
    let (_, startup) = config41::init_config(move |change| {
        let _ = changed.send(change);
    });
    assert_eq!(startup.persistent_history_trim, None);
    let (mut host, _events) = super::test_support::headless_host();
    let mut save = |command: &str, expected_local, expected_global, expected_oldest: &str| {
        let request = history_runtime::store_request(command.into(), cwd.clone(), &defaults);
        enqueue_persistent_command_history(&mut host, request, key.clone());
        super::test_support::drain_history_writer(&host);

        let store = history41::open(&db_path).unwrap();
        let recent = history41::recent_commands_in_directory(
            &store,
            history41::HistoryQuery {
                cwd: cwd.clone(),
                limit: seed_count + 3,
                include_global_fallback: false,
            },
            key.clone(),
        )
        .unwrap();
        assert_eq!(recent.len(), expected_local);
        assert_eq!(recent.first().unwrap().command, command);
        assert_eq!(recent.last().unwrap().command, expected_oldest);
        let global = history41::recent_commands(
            &store,
            history41::HistoryQuery::cwd(cwd.join("unvisited"), seed_count + 3),
        )
        .unwrap();
        assert_eq!(global.len(), expected_global);
        assert_eq!(global.first().unwrap().command, command);
    };
    save("first write", seed_count + 1, seed_count + 1, "old 0");

    let reload = |contents| {
        let staged = config_dir.join("staged.toml");
        std::fs::write(&staged, contents).unwrap();
        std::fs::rename(staged, &config_path).unwrap();
        changes.recv_timeout(Duration::from_secs(5)).unwrap()
    };
    let change = reload(format!("opacity = 0.5\n{invalid}"));
    assert_eq!(change.persistent_history_trim, None);
    assert_eq!(config41::config().opacity, 0.5);
    save(
        "after invalid reload",
        seed_count + 2,
        seed_count + 2,
        "old 0",
    );

    let change = reload("[command_editor]\nmax_persistent_history_per_dir = 1".into());
    assert_eq!(change.persistent_history_trim, Some(1));
    save("after confirmed reload", 1, 20, "after confirmed reload");
}

fn history_writer<'a>(
    writer: &'a mut Option<history_runtime::HistoryWriter>,
    proxy: &WindowProxy,
) -> Option<&'a mut history_runtime::HistoryWriter> {
    let proxy = proxy.clone();
    history_runtime::shared_history_writer(writer, move || proxy.history_changed())
}

pub(crate) fn open_clear_all_history_confirmation(host: &mut WindowHost) {
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::ClearAll));
    update_history_confirmation_view(
        host,
        Some(HistoryConfirmationView::new(
            "Clear all history?".to_owned(),
            "Enter clears all persistent command history. Escape cancels.".to_owned(),
        )),
    );
}

pub(crate) fn open_clear_directory_history_confirmation(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    let Some((cwd, physical)) = target
        .terminal
        .lock()
        .shell_prompt_directory()
        .map(|(logical, physical)| (logical.to_owned(), physical.to_owned()))
    else {
        show_toast(host, "Verified local directory is not available");
        return;
    };
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::ClearDirectory(
        history41::DirectoryKey::from_physical_path(&physical),
    )));
    // Path debug formatting escapes invalid bytes without conflating them.
    let directory = if cwd == physical {
        format!("{cwd:?}")
    } else {
        format!("{cwd:?} ({physical:?})")
    };
    update_history_confirmation_view(
        host,
        Some(HistoryConfirmationView::new(
            "Clear directory history?".to_owned(),
            format!("Enter clears persistent history for {directory}. Escape cancels."),
        )),
    );
}

pub(crate) fn open_history_deletion(host: &mut WindowHost) {
    let generation = host.modals.invalidate_history_lookup();
    host.modals.history_deletion_opening = queue_history_deletion_load(host, generation);
    if host.modals.history_deletion_opening {
        host.mouse.wheel.reset();
    } else {
        show_toast(host, "Could not schedule persistent history lookup");
    }
}

fn queue_history_deletion_load(
    host: &WindowHost,
    generation: u64,
) -> bool {
    let proxy = host.render.event_proxy.clone();
    let mut writer = host.command.history_writer.borrow_mut();
    history_writer(&mut writer, &proxy).is_some_and(|writer| {
        writer.submit(move |store| {
            let preview = store
                .map_err(|error| format!("Persistent history is not available: {error}"))
                .and_then(|store| {
                    history_deletion_preview(store).map_err(|error| {
                        debug!("persistent command history query failed: {error}");
                        "Could not load persistent history".to_owned()
                    })
                });
            proxy.send_event(WindowMessage::AllHistoryLoaded(generation, preview));
        })
    })
}

pub(crate) fn refresh_history_deletion(host: &mut WindowHost) {
    if host.modals.history_deletion_opening {
        open_history_deletion(host);
        return;
    }
    let generation = host.modals.invalidate_history_lookup();
    let mut state = host.render.input_state.lock();
    let Some(view) = state.history_deletion.as_mut() else {
        return;
    };
    let queued = queue_history_deletion_load(host, generation);
    view.invalidate_presentation();
    view.load = if queued {
        HistoryDeletionLoad::Pending(generation)
    } else {
        HistoryDeletionLoad::Stale
    };
    drop(state);
    if matches!(
        host.modals.confirmation,
        Some(Confirmation::History(HistoryConfirmation::DeleteEntries(_)))
    ) {
        host.modals.confirmation = None;
        update_history_confirmation_view(host, None);
    }
    if !queued {
        show_toast(host, "Could not schedule persistent history lookup");
    }
}

pub(crate) fn show_history_deletion(
    host: &mut WindowHost,
    generation: u64,
    loaded: Result<HistoryDeletionView, String>,
) {
    let mut state = host.render.input_state.lock();
    if let Some(view) = state.history_deletion.as_mut() {
        if view.load != HistoryDeletionLoad::Pending(generation) {
            return;
        }
        match loaded {
            Ok(mut refreshed) => {
                let query = view.query().to_owned();
                if !query.is_empty() {
                    refreshed.set_pending_query(query);
                    refreshed.load =
                        HistoryDeletionLoad::Filtering(host.modals.invalidate_history_lookup());
                }
                let previous = state.history_deletion.replace(refreshed);
                drop(state);
                drop(previous);
                start_history_deletion_filter(host);
                host.notify_interaction_changed();
            }
            Err(message) => {
                view.load = HistoryDeletionLoad::Stale;
                drop(state);
                show_toast(host, message);
            }
        }
        return;
    }
    drop(state);
    if !host.modals.history_deletion_opening || generation != host.modals.history_lookup_generation
    {
        return;
    }
    host.modals.invalidate_history_lookup();
    if super::modal_input_owner(host).is_some() {
        return;
    }
    match loaded {
        Ok(view) if view.entries.is_empty() => show_toast(host, "Persistent history is empty"),
        Ok(view) => {
            super::stop_selection_drag(&mut host.mouse);
            let has_older_entries = view.has_older_entries();
            host.render.input_state.lock().history_deletion = Some(view);
            if has_older_entries {
                show_toast(
                    host,
                    "Showing the newest 4,000 entries. Type to search all history.",
                );
            } else {
                host.notify_interaction_changed();
            }
        }
        Err(message) => show_toast(host, message),
    }
}

pub(crate) fn close_history_deletion(host: &mut WindowHost) {
    host.modals.invalidate_history_lookup();
    let previous = host.render.input_state.lock().history_deletion.take();
    drop(previous);
    if host.modals.confirmation.is_none() {
        // A database refresh can return from confirmation to the filter
        // while a window-close request is waiting behind the dialog.
        super::show_pending_close_confirmation(host);
    }
    host.notify_interaction_changed();
}

pub(crate) fn submit_history_mutation(
    host: &mut WindowHost,
    confirmation: HistoryConfirmation,
) {
    let proxy = host.render.event_proxy.clone();
    let queued = {
        let mut writer = host.command.history_writer.borrow_mut();
        history_writer(&mut writer, &proxy).is_some_and(|writer| {
            let cancel_cleanup = writer.cleanup_cancellation();
            writer.submit(move |store| {
                let result = store
                    .map_err(|error| format!("Persistent history is not available: {error}"))
                    .and_then(|store| mutate_history(store, confirmation, cancel_cleanup));
                if result.is_ok() {
                    proxy.history_changed();
                }
                proxy.send_event(WindowMessage::HistoryMutationFinished(result));
            })
        })
    };
    if !queued {
        show_toast(host, "Could not schedule persistent history change");
    }
}

fn mutate_history(
    store: &history41::HistoryStore,
    confirmation: HistoryConfirmation,
    cancel_cleanup: impl FnMut() -> bool + Send + 'static,
) -> Result<String, String> {
    let deleting_entries = matches!(&confirmation, HistoryConfirmation::DeleteEntries(_));
    let result = match confirmation {
        HistoryConfirmation::ClearAll => {
            history41::clear_all_with_cleanup_cancel(store, cancel_cleanup)
        }
        HistoryConfirmation::ClearDirectory(key) => history41::clear_directory(store, &key),
        HistoryConfirmation::DeleteEntries(selection) => {
            history41::delete_entries(store, &selection.into_keys())
        }
    };
    let outcome = result.map_err(|error| {
        debug!("persistent command history change failed: {error}");
        "Could not change persistent history".to_owned()
    })?;
    let message = if deleting_entries {
        format!("Deleted {} history entries", outcome.deleted_entries)
    } else {
        "History cleared".to_owned()
    };
    if let Some(error) = outcome.cleanup_error {
        debug!("persistent history cleanup failed after deletion: {error}");
        return Ok(format!("{message}, but database cleanup failed"));
    }
    Ok(message)
}

pub(crate) fn delete_displayed_history_entries(host: &mut WindowHost) {
    let state = host.render.input_state.lock();
    let Some(view) = state.history_deletion.as_ref() else {
        return;
    };
    match view.load {
        HistoryDeletionLoad::Ready => {}
        HistoryDeletionLoad::Pending(_) | HistoryDeletionLoad::Filtering(_) => return,
        HistoryDeletionLoad::Stale => {
            drop(state);
            refresh_history_deletion(host);
            return;
        }
    }
    if view.query().trim().is_empty() {
        drop(state);
        show_toast(host, "Type a filter before reviewing history deletion");
        return;
    }
    if view.displayed.is_empty() {
        drop(state);
        show_toast(host, "No matching history entries");
        return;
    }
    let geometry = super::consent_geometry(&state, host.metrics.window_size);
    if !view.was_presented_at(geometry) {
        drop(state);
        let message = if renderer41::overlay::history_deletion_visible_rows(geometry) == 0 {
            "Resize the window to review matching history entries"
        } else {
            "Review the matching history entries before pressing Enter"
        };
        show_toast(host, message);
        return;
    }
    let selection = view.displayed_selection();
    let truncated = view.truncated_matches;
    drop(state);
    let count = selection.len();
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::DeleteEntries(
        selection,
    )));
    update_history_confirmation_view(
        host,
        Some(HistoryConfirmationView::new(
            format!("Delete {count} history entries?"),
            if truncated {
                "Enter deletes only the listed matches. More matches remain. Escape cancels."
            } else {
                "Enter deletes the listed matches. Escape cancels."
            }
            .to_owned(),
        )),
    );
}

#[cfg(test)]
#[test]
fn history_mutation_uses_the_selected_snapshot_after_refiltering() {
    let dir = tempfile::tempdir().unwrap();
    let store = history41::open(&dir.path().join("history.sqlite3")).unwrap();
    let cwd = Path::new("/work");
    let directory_key = history41::DirectoryKey::from_physical_path(cwd);
    for command in ["cargo build", "cargo test"] {
        history41::store_command_in_directory(
            &store,
            history_runtime::store_request(
                command.into(),
                cwd.to_owned(),
                &CommandEditorConfig::default(),
            ),
            directory_key.clone(),
        )
        .unwrap();
    }
    let mut view = history_deletion_view(history41::all_commands(&store).unwrap());
    set_history_deletion_query(&mut view, "build".into());
    let selection = view.displayed_selection();
    assert_eq!(selection.len(), 1);
    set_history_deletion_query(&mut view, "test".into());
    drop(view);

    let confirmation = HistoryConfirmation::DeleteEntries(selection);
    assert_eq!(
        mutate_history(&store, confirmation, || false).unwrap(),
        "Deleted 1 history entries"
    );
    let remaining = history41::all_commands(&store).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].command, "cargo test");
}

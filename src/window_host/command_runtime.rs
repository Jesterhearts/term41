use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use commands41::CommandLineView;
use commands41::EditorSettings;
use commands41::ShellSyntax;
use config41::CommandEditorConfig;

use super::RenderRuntime;
use super::TabId;
use super::WindowHost;
use super::WindowMessage;
use super::command_editor_history_entries;
use super::command_editor_view;
use super::command_editor_view_open_for_input_tab;
use super::paste::DeferredEditorAction;
use super::paste::EDITOR_PASTE_UNAVAILABLE;
use super::paste::EditorPasteOutcome;
use super::paste::MAX_EDITOR_PASTE_BYTES;
use super::paste::PasteTerminalState;
use super::paste::pending_editor_actions;
use super::path_completion::path_completion_request;
use super::path_completion::start_path_completion;
use super::shell_editing::ShellEditPolicy;
use super::shell_editing::prepare_editor_paste;
use crate::command_catalog::CatalogKey;
use crate::window_host::CommandMessage;
use crate::window_host::interaction::show_toast;

impl WindowHost {
    pub(in crate::window_host) fn handle_command_message(
        &mut self,
        message: CommandMessage,
    ) {
        match message {
            CommandMessage::RecentHistoryLoaded { key, entries } => {
                super::editor_history::finish_recent_history_load(self, key, entries);
            }
            CommandMessage::AllHistoryLoaded(generation, entries) => {
                super::history_actions::show_history_deletion(self, generation, entries);
            }
            CommandMessage::HistoryDeletionFiltered(generation, view) => {
                super::history_actions::finish_history_deletion_filter(self, generation, view);
            }
            CommandMessage::HistoryMutationFinished(result) => {
                let message = result.unwrap_or_else(|message| message);
                show_toast(self, message);
            }
            CommandMessage::CatalogLoaded(catalog) => {
                self.command.catalogs.finish(catalog);
                refresh_command_editor_view(self);
            }
            CommandMessage::EditorConfigChanged => {
                for endpoint in self.input.endpoints.values_mut() {
                    endpoint.command_editor.invalidate_completions();
                }
                // An input event may have published a view using the old config
                // after the renderer cleared the candidates.
                self.render
                    .input_state
                    .lock()
                    .invalidate_command_editor_completion_views();
                refresh_command_editor_view(self);
            }
            CommandMessage::PathCompletionLoaded {
                tab_id,
                generation,
                result,
            } => {
                super::path_completion::finish_path_completion(self, tab_id, generation, result);
            }
        }
    }
}

pub(super) fn command_editor_config(render: &RenderRuntime) -> Arc<CommandEditorConfig> {
    Arc::clone(&render.input_state.lock().command_editor_config)
}

pub(crate) fn command_editor_is_open_for_tab(
    render: &RenderRuntime,
    tab_id: TabId,
) -> bool {
    let state = render.input_state.lock();
    command_editor_view_open_for_input_tab(&state, Some(tab_id))
}

pub(crate) fn set_command_editor_view(
    host: &mut WindowHost,
    tab_id: TabId,
    mut view: Option<CommandLineView>,
    settings: Option<&EditorSettings>,
    policy: super::shell_editing::ShellEditPolicy,
    expected: Option<PasteTerminalState>,
) -> Result<bool, &'static str> {
    let (sync_result, editor_active) = if let Some(view) = &mut view
        && let Some(target) = host.input.endpoints.get_mut(&tab_id)
    {
        let result =
            crate::window_host::shell_editing::sync_shell_input(target, view, policy, expected);
        (
            result,
            crate::window_host::shell_editing::shell_editing_active(target),
        )
    } else {
        (Ok(false), false)
    };
    let restored_settings;
    let settings = match sync_result {
        Ok(true) if editor_active => settings,
        Ok(_) => {
            view = None;
            None
        }
        Err(_) => {
            (view, restored_settings) = command_editor_view_and_settings(host, tab_id);
            restored_settings.as_ref()
        }
    };
    if host.input.active_tab == Some(tab_id) {
        let request = view
            .as_ref()
            .and(settings)
            .and_then(|settings| path_completion_request(host, tab_id, settings));
        host.command.path_completions.update(tab_id, request);
        start_path_completion(host, Instant::now());
    }
    {
        let mut state = host.render.input_state.lock();
        if let Some(view) = view {
            state.command_editor_views.insert(tab_id, view);
        } else {
            state.command_editor_views.remove(&tab_id);
        }
        super::interaction::remove_inactive_editors(&host.input, &mut state);
    }
    host.redraw_interaction(host.input.active_tab);
    sync_result
}

pub(crate) fn refresh_command_editor_view(host: &mut WindowHost) {
    let Some(tab_id) = host.input.active_tab else {
        host.command.path_completions.clear();
        host.render.input_state.lock().command_editor_views.clear();
        host.notify_interaction_changed();
        return;
    };
    refresh_command_editor_view_for_tab(host, tab_id);
}

pub(crate) fn refresh_command_editor_view_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let (view, settings) = command_editor_view_and_settings(host, tab_id);
    if let Err(error) = set_command_editor_view(
        host,
        tab_id,
        view,
        settings.as_ref(),
        ShellEditPolicy::Refresh,
        None,
    ) {
        show_toast(host, error);
    }
}

fn command_editor_view_and_settings(
    host: &mut WindowHost,
    tab_id: TabId,
) -> (Option<CommandLineView>, Option<EditorSettings>) {
    let config = command_editor_config(&host.render);
    let settings = command_editor_settings_for_view(host, tab_id, &config);
    let view = settings.as_ref().and_then(|settings| {
        let target = host.input.endpoints.get_mut(&tab_id)?;
        Some(command_editor_view(
            &mut target.command_editor,
            settings,
            config.vim_mode,
        ))
    });
    (view, settings)
}

pub(super) fn command_editor_settings_for_view(
    host: &mut WindowHost,
    tab_id: TabId,
    config: &CommandEditorConfig,
) -> Option<EditorSettings> {
    if !config.enabled {
        return None;
    }
    let target = host.input.endpoints.get_mut(&tab_id)?;
    let context = super::shell_editing::prompt_editor_snapshot(
        target,
        super::shell_editing::PromptEditorAccess::View,
    )
    .context?;
    prepare_command_editor_settings(host, tab_id, config, context, false)
}

#[cfg(test)]
pub(super) fn insert_command_editor_text(
    host: &mut WindowHost,
    tab_id: TabId,
    text: String,
) -> Result<EditorPasteOutcome, &'static str> {
    insert_command_editor_paste(host, tab_id, text, None)
}

pub(super) fn insert_command_editor_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    text: String,
    expected: Option<PasteTerminalState>,
) -> Result<EditorPasteOutcome, &'static str> {
    let config = command_editor_config(&host.render);
    if !config.enabled {
        return Err(EDITOR_PASTE_UNAVAILABLE);
    }
    let endpoint = host
        .input
        .endpoints
        .get_mut(&tab_id)
        .ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    let (target, context) =
        prepare_editor_paste(endpoint, expected)?.ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    if let Some(actions) = pending_editor_actions(endpoint) {
        actions.push(DeferredEditorAction::Paste { text, target });
        return Ok(EditorPasteOutcome::Queued);
    }

    // Count the original bytes so newline normalization also stays bounded.
    if endpoint.command_editor.len_after_insert(text.len()) > MAX_EDITOR_PASTE_BYTES {
        return Err("Paste exceeds the command editor size limit");
    }
    let settings = prepare_command_editor_settings(host, tab_id, &config, context, false)
        .ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    let endpoint = host
        .input
        .endpoints
        .get_mut(&tab_id)
        .ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    commands41::apply_input(
        &mut endpoint.command_editor,
        super::command_editor::editor_paste_input(text),
        &settings,
    );
    let view = command_editor_view(&mut endpoint.command_editor, &settings, config.vim_mode);
    if set_command_editor_view(
        host,
        tab_id,
        Some(view),
        Some(&settings),
        ShellEditPolicy::Paste,
        Some(target),
    )? {
        Ok(EditorPasteOutcome::Applied)
    } else {
        Err(EDITOR_PASTE_UNAVAILABLE)
    }
}

fn editor_command_words(
    host: &mut WindowHost,
    tab_id: TabId,
    config: &CommandEditorConfig,
    current_dir: Option<&Path>,
) -> crate::command_catalog::CommandCatalog {
    let Some(endpoint) = host.input.endpoints.get(&tab_id) else {
        return Default::default();
    };
    let key = CatalogKey::new(
        config,
        endpoint.launch.environment.as_deref(),
        current_dir,
        endpoint.hooked_shell,
    );
    let proxy = host.render.event_proxy.clone();
    host.command.catalogs.get_or_load(key, |key| {
        runtime41::spawn_blocking(move || {
            let catalog = crate::command_catalog::CommandCatalog::load(key);
            proxy.send_event(WindowMessage::Command(CommandMessage::CatalogLoaded(
                catalog,
            )));
        })
        .is_ok()
    })
}

pub(super) fn prepare_command_editor_settings(
    host: &mut WindowHost,
    tab_id: TabId,
    config: &CommandEditorConfig,
    context: super::CommandEditorContext,
    retry_path_completion: bool,
) -> Option<EditorSettings> {
    let catalog = editor_command_words(host, tab_id, config, context.filesystem_dir());
    let history_entries = command_editor_history_entries(host, tab_id, config, &context);
    if retry_path_completion {
        host.command
            .path_completions
            .retry_exhausted_request(tab_id);
    }
    let target = host.input.endpoints.get(&tab_id)?;
    let shell = target.hooked_shell;
    let allow_multiline_history = context.can_replay_multiline(shell);
    Some(EditorSettings {
        completion_words: config.completions.clone(),
        command_words: catalog.names(),
        command_paths: catalog.paths(),
        command_completions: config.command_completions.clone(),
        history_entries,
        vim_mode: config.vim_mode,
        current_dir: context.physical_dir.or(context.current_dir),
        home_dir: session_completion_home(target),
        max_history: config.max_history,
        allow_multiline_history,
        syntax: shell_syntax(shell),
        path_completion: host.command.path_completions.source(tab_id),
    })
}

pub(crate) fn session_completion_home(target: &super::InputEndpoint) -> Option<PathBuf> {
    shellhist41::ShellHistoryContext {
        environment: target.launch.environment.as_deref(),
        cwd: None,
    }
    .home_directory()
}

fn shell_syntax(shell: Option<hooks41::Shell>) -> ShellSyntax {
    match shell {
        Some(hooks41::Shell::Fish) => ShellSyntax::Fish,
        Some(hooks41::Shell::Nushell) => ShellSyntax::Nushell,
        Some(hooks41::Shell::PowerShell) => ShellSyntax::PowerShell,
        _ => ShellSyntax::Posix,
    }
}

pub(crate) fn toggle_command_editor(host: &mut WindowHost) {
    let enabled = {
        let mut state = host.render.input_state.lock();
        std::sync::Arc::make_mut(&mut state.command_editor_config).enabled =
            !state.command_editor_config.enabled;
        if !state.command_editor_config.enabled {
            state.command_editor_views.clear();
        }
        state.command_editor_config.enabled
    };
    if !enabled {
        for target in host.input.endpoints.values_mut() {
            crate::window_host::shell_editing::suspend_shell_editing(target);
        }
    }
    refresh_command_editor_view(host);
    let active_target = host
        .input
        .active_tab
        .and_then(|id| host.input.endpoints.get(&id));
    let message = if !enabled {
        "Command editor: off"
    } else if active_target.is_some_and(|target| {
        target
            .hooked_shell
            .is_none_or(|shell| shell == hooks41::Shell::Nushell)
            && !target.terminal.lock().has_seen_authenticated_shell_prompt()
    }) {
        "Command editor needs a new tab with shell hooks"
    } else if active_target
        .is_some_and(crate::window_host::shell_editing::shell_editing_suspended_at_current_prompt)
    {
        "Command editor: on, resumes at the next empty shell prompt"
    } else {
        "Command editor: on"
    };
    show_toast(host, message);
}

#[cfg(test)]
mod tests {
    use commands41::CommandEditor;
    use commands41::apply_input;
    #[cfg(unix)]
    use terminal41::test_support::TestTerm;

    #[cfg(unix)]
    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::test_pty;
    use super::*;

    #[cfg(unix)]
    #[test]
    fn configured_completions_reuse_the_snapshot_until_a_nested_argument_changes() {
        use commands41::EditorInput;

        let id = TabId(1);
        let (mut host, _events) = headless_host();
        let (endpoint, _pty, _reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(id, endpoint);
        let mut config = CommandEditorConfig {
            command_completions: [config41::CommandCompletionConfig {
                command: "cargo".into(),
                subcommands: vec![config41::SubcommandCompletionConfig {
                    name: "test".into(),
                    arguments: vec!["--lib".into()],
                }],
            }]
            .into(),
            ..Default::default()
        };
        let settings =
            prepare_command_editor_settings(&mut host, id, &config, Default::default(), false)
                .unwrap();
        assert!(Arc::ptr_eq(
            &settings.command_completions,
            &config.command_completions
        ));
        let mut editor = CommandEditor::new();
        apply_input(
            &mut editor,
            EditorInput::Insert("cargo test --".into()),
            &settings,
        );
        assert_eq!(
            editor.displayed_view(&settings).completion.as_deref(),
            Some("lib")
        );

        Arc::make_mut(&mut config.command_completions)[0].subcommands[0].arguments[0] =
            "--doc".into();
        let updated =
            prepare_command_editor_settings(&mut host, id, &config, Default::default(), false)
                .unwrap();
        assert!(Arc::ptr_eq(
            &updated.command_completions,
            &config.command_completions
        ));
        assert_eq!(
            settings.command_completions[0].subcommands[0].arguments,
            ["--lib"]
        );
        apply_input(&mut editor, EditorInput::Complete, &updated);
        assert_eq!(editor.view(&updated).text, "cargo test --doc");
    }

    #[cfg(unix)]
    #[test]
    fn enabling_editor_explains_when_the_active_tab_needs_hooks() {
        let id = TabId(1);
        for (hooked_shell, token, markers, expect_editor, expect_hooks_warning) in [
            (None, None, b"".as_slice(), false, true),
            (None, None, b"\x1b]133;A\x07\x1b]133;B\x07", false, true),
            (Some(hooks41::Shell::Nushell), None, b"", false, true),
            (Some(hooks41::Shell::Bash), Some("test"), b"", false, false),
            (
                None,
                Some("test"),
                b"\x1b]133;A\x07\x1b]133;B;term41=test\x07",
                true,
                false,
            ),
            (
                None,
                Some("test"),
                b"\x1b]133;A\x07\x1b]133;B;term41=test\x07\x1b]133;C\x07",
                false,
                false,
            ),
        ] {
            let (mut host, _events) = super::super::test_support::headless_host();
            let mut terminal = TestTerm::new_80x24();
            terminal.set_shell_prompt_token(token);
            terminal.process(markers);
            let (mut endpoint, _pty, _reader) =
                super::super::test_support::test_pty(id, terminal.inner, "exec cat");
            endpoint.hooked_shell = hooked_shell;
            host.input.active_tab = Some(id);
            host.input.endpoints.insert(id, endpoint);
            std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
                .enabled = false;

            toggle_command_editor(&mut host);

            assert!(command_editor_config(&host.render).enabled);
            assert_eq!(
                command_editor_is_open_for_tab(&host.render, id),
                expect_editor
            );
            let state = host.render.input_state.lock();
            assert_eq!(
                state.toast.as_ref().unwrap().text,
                if expect_hooks_warning {
                    "Command editor needs a new tab with shell hooks"
                } else {
                    "Command editor: on"
                },
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn reenabling_editor_explains_when_editing_resumes() {
        let id = TabId(1);
        let (mut host, _events) = headless_host();
        let mut terminal = TestTerm::new_80x24();
        terminal.set_shell_prompt_token(Some("test"));
        terminal.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test\x07");
        let (endpoint, _pty, _reader) = test_pty(id, terminal.inner, "exec cat");
        host.input.active_tab = Some(id);
        host.input.endpoints.insert(id, endpoint);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        refresh_command_editor_view(&mut host);
        assert!(command_editor_is_open_for_tab(&host.render, id));

        toggle_command_editor(&mut host);
        toggle_command_editor(&mut host);

        assert!(command_editor_config(&host.render).enabled);
        assert!(!command_editor_is_open_for_tab(&host.render, id));
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Command editor: on, resumes at the next empty shell prompt"
        );

        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&id].terminal.lock(),
            b"\r\n\x1b]133;A\x07$ \x1b]133;B;term41=test\x07",
        );
        refresh_command_editor_view(&mut host);
        assert!(command_editor_is_open_for_tab(&host.render, id));
    }
}

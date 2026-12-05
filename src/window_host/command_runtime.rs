use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use commands41::CommandLineView;
use commands41::EditorSettings;
use commands41::HistoryEntry;
use config41::CommandEditorConfig;
use winit::window::Window;

use super::CommandPaletteAccept;
use super::CommandPaletteInvocation;
use super::InputRuntime;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::WindowHost;
use super::WindowMessage;
use super::command_editor_history_entries;
use super::command_editor_view;
use super::command_editor_view_context;
use super::command_editor_view_open_for_input_tab;
use super::command_palette_selected_invocation;
use super::command_palette_view;
use super::complete_command_palette_selection;
use super::move_command_palette_selection;
use super::notify_interaction_changed;
use super::set_command_palette_query;
use super::show_toast;

pub(crate) fn command_editor_config(render: &RenderRuntime) -> CommandEditorConfig {
    render.input_state.lock().command_editor_config.clone()
}

pub(crate) fn command_palette_is_open(render: &RenderRuntime) -> bool {
    render.input_state.lock().command_palette.is_some()
}

pub(crate) fn open_command_palette(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    render.input_state.lock().command_palette = Some(command_palette_view());
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn close_command_palette(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    render.input_state.lock().command_palette = None;
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn move_host_command_palette_selection(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    delta: isize,
) {
    let mut state = render.input_state.lock();
    let Some(view) = state.command_palette.as_mut() else {
        return;
    };
    move_command_palette_selection(view, delta);
    drop(state);
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn update_command_palette_query(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    update: impl FnOnce(&mut String),
) {
    let mut state = render.input_state.lock();
    let Some(view) = state.command_palette.as_mut() else {
        return;
    };
    let mut query = view.query.clone();
    update(&mut query);
    set_command_palette_query(view, query);
    drop(state);
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn complete_host_command_palette_selection(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    let mut state = render.input_state.lock();
    let Some(view) = state.command_palette.as_mut() else {
        return;
    };
    if complete_command_palette_selection(view) {
        drop(state);
        notify_interaction_changed(input, render, startup, window);
    }
}

pub(crate) fn accept_command_palette_selection(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) -> Option<CommandPaletteInvocation> {
    let mut state = render.input_state.lock();
    let view = state.command_palette.as_mut()?;
    match command_palette_selected_invocation(view)? {
        CommandPaletteAccept::Ready(invocation) => {
            state.command_palette = None;
            drop(state);
            notify_interaction_changed(input, render, startup, window);
            Some(invocation)
        }
        CommandPaletteAccept::NeedsArgument => {
            let completed = complete_command_palette_selection(view);
            drop(state);
            if completed {
                notify_interaction_changed(input, render, startup, window);
            }
            None
        }
    }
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
) -> Result<(), &'static str> {
    let sync_result = if let Some(view) = &view
        && let Some(target) = host.input.endpoints.get_mut(&tab_id)
    {
        super::sync_shell_input(target, view)
    } else {
        Ok(())
    };
    if sync_result.is_err() {
        view = command_editor_view_for_tab(host, tab_id);
    }
    {
        let mut state = host.render.input_state.lock();
        if let Some(view) = view {
            state.command_editor_views.insert(tab_id, view);
        } else {
            state.command_editor_views.remove(&tab_id);
        }
    }
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
    sync_result
}

pub(crate) fn refresh_command_editor_view(host: &mut WindowHost) {
    let Some(tab_id) = host.input.active_tab else {
        host.render.input_state.lock().command_editor_views.clear();
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
        return;
    };
    refresh_command_editor_view_for_tab(host, tab_id);
}

pub(crate) fn refresh_command_editor_view_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let view = command_editor_view_for_tab(host, tab_id);
    if let Err(error) = set_command_editor_view(host, tab_id, view) {
        show_toast(host, error);
    }
}

pub(crate) fn command_editor_view_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) -> Option<CommandLineView> {
    let config = command_editor_config(&host.render);
    if !config.enabled {
        return None;
    }
    let target = host.input.endpoints.get_mut(&tab_id)?;
    super::adopt_shell_input(target);
    if !super::shell_editing_active(target) {
        return None;
    }
    let command_words = editor_command_words(host, &config);
    let context = {
        let target = host.input.endpoints.get(&tab_id)?;
        let terminal = target.terminal.lock();
        command_editor_view_context(&terminal)
    }?;
    let history_entries =
        command_editor_history_entries(host, &config, context.current_dir.as_deref());
    let target = host.input.endpoints.get_mut(&tab_id)?;
    let settings = command_editor_settings(
        &config,
        target.hooked_shell,
        context.current_dir,
        command_words,
        history_entries,
    );
    command_editor_view(&mut target.command_editor, &settings, config.vim_mode)
}

pub(crate) fn editor_command_words(
    host: &mut WindowHost,
    config: &CommandEditorConfig,
) -> Arc<[String]> {
    let stale = host
        .command
        .catalog_updated
        .is_none_or(|loaded| loaded.elapsed() >= Duration::from_secs(5));
    if !host.command.catalog_loading && (stale || !host.command.catalog.matches_config(config)) {
        let config = config.clone();
        let proxy = host.render.event_proxy.clone();
        let worker = thread::Builder::new()
            .name("command-catalog".into())
            .spawn(move || {
                let catalog = crate::command_catalog::CommandCatalog::from_config(&config);
                proxy.send_event(WindowMessage::CommandCatalogLoaded(catalog));
            });
        host.command.catalog_loading = worker.is_ok();
    }
    host.command.catalog.names()
}

pub(crate) fn command_editor_settings(
    config: &CommandEditorConfig,
    shell: Option<hooks41::Shell>,
    current_dir: Option<PathBuf>,
    command_words: Arc<[String]>,
    history_entries: Vec<HistoryEntry>,
) -> EditorSettings {
    EditorSettings {
        completion_words: config.completions.clone(),
        command_words,
        command_completions: command_completion_settings(config),
        history_entries,
        current_dir,
        max_history: config.max_history,
        escape_character: shell.map_or('\\', hooks41::Shell::escape_character),
        path_completion_syntax: match shell {
            Some(hooks41::Shell::Nushell) => commands41::PathCompletionSyntax::Nushell,
            _ => commands41::PathCompletionSyntax::ShellEscapes,
        },
    }
}

fn command_completion_settings(config: &CommandEditorConfig) -> Vec<commands41::CommandCompletion> {
    config
        .command_completions
        .iter()
        .map(|completion| commands41::CommandCompletion {
            command: completion.command.clone(),
            subcommands: completion
                .subcommands
                .iter()
                .map(|subcommand| commands41::SubcommandCompletion {
                    name: subcommand.name.clone(),
                    arguments: subcommand.arguments.clone(),
                })
                .collect(),
        })
        .collect()
}

pub(crate) fn toggle_command_editor(host: &mut WindowHost) {
    let enabled = {
        let mut state = host.render.input_state.lock();
        state.command_editor_config.enabled = !state.command_editor_config.enabled;
        if !state.command_editor_config.enabled {
            state.command_editor_views.clear();
        }
        state.command_editor_config.enabled
    };
    for target in host.input.endpoints.values_mut() {
        if !enabled {
            super::suspend_shell_editing(target);
        }
    }
    refresh_command_editor_view(host);
    show_toast(
        host,
        format!("Command editor: {}", if enabled { "on" } else { "off" }),
    );
}

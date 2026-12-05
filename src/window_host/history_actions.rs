use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use commands41::HistoryEntry;
use config41::CommandEditorConfig;
use winit::window::Window;

use super::Confirmation;
use super::HistoryConfirmation;
use super::HistoryConfirmationView;
use super::InputRuntime;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::WindowHost;
use super::WindowMessage;
use super::history_deletion_view;
use super::notify_interaction_changed;
use super::scroll_history_deletion_view;
use super::set_history_deletion_query;
use super::show_toast;
use super::update_history_confirmation_view;
use crate::history_runtime;

pub(crate) fn history_deletion_is_open(render: &RenderRuntime) -> bool {
    render.input_state.lock().history_deletion.is_some()
}

pub(crate) fn update_history_deletion_query(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    update: impl FnOnce(&mut String),
) {
    let mut state = render.input_state.lock();
    let Some(view) = state.history_deletion.as_mut() else {
        return;
    };
    let mut query = view.query.clone();
    update(&mut query);
    set_history_deletion_query(view, query);
    drop(state);
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn scroll_host_history_deletion(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    delta: isize,
) {
    let mut state = render.input_state.lock();
    let cell_h = state.cell_height.max(1);
    let visible_rows = window.map_or(1, |window| {
        renderer41::overlay::history_deletion_visible_rows(
            window.inner_size().height as f32,
            renderer41::layout::tab_bar_height(cell_h) as f32,
            cell_h as f32,
        )
        .max(1)
    });
    let Some(view) = state.history_deletion.as_mut() else {
        return;
    };
    scroll_history_deletion_view(view, delta, visible_rows);
    drop(state);
    notify_interaction_changed(input, render, startup, window);
}

pub(crate) fn command_editor_history_entries(
    host: &mut WindowHost,
    config: &CommandEditorConfig,
    current_dir: Option<&std::path::Path>,
) -> Vec<HistoryEntry> {
    let mut entries = shell_history_entries(host, config);
    entries.extend(persistent_history_entries(host, config, current_dir));
    entries
}

pub(crate) fn shell_history_entries(
    host: &mut WindowHost,
    config: &CommandEditorConfig,
) -> Vec<HistoryEntry> {
    if !config.deep_history_integration {
        host.command.shell_history_entries.clear();
        host.command.shell_history_limit = None;
        return Vec::new();
    }

    let limit = config.max_history;
    if host.command.shell_history_limit != Some(limit) && !host.command.shell_history_loading {
        let proxy = host.render.event_proxy.clone();
        let worker = thread::Builder::new()
            .name("shell-history".into())
            .spawn(move || {
                let entries =
                    shellhist41::load_current_shell_history(&shellhist41::ShellHistoryOptions {
                        max_entries: limit,
                        ..shellhist41::ShellHistoryOptions::default()
                    })
                    .map(|entries| {
                        entries
                            .into_iter()
                            .map(|entry| HistoryEntry::external(entry.command))
                            .collect()
                    })
                    .unwrap_or_else(|error| {
                        debug!("command editor deep history unavailable: {error}");
                        Vec::new()
                    });
                proxy.send_event(WindowMessage::ShellHistoryLoaded { limit, entries });
            });
        match worker {
            Ok(_) => host.command.shell_history_loading = true,
            Err(error) => {
                debug!("could not start shell history loader: {error}");
                host.command.shell_history_limit = Some(limit);
            }
        }
    }

    host.command.shell_history_entries.clone()
}

fn persistent_history_entries(
    host: &mut WindowHost,
    config: &CommandEditorConfig,
    current_dir: Option<&std::path::Path>,
) -> Vec<HistoryEntry> {
    let Some(current_dir) = current_dir else {
        return Vec::new();
    };
    let limit = config.max_history;
    let cached = host
        .command
        .recent_history
        .as_ref()
        .filter(|recent| recent.cwd == current_dir && recent.limit == limit);
    let entries = cached.map_or_else(Vec::new, |recent| recent.entries.clone());
    if !host.command.recent_history_loading
        && cached.is_none_or(|recent| recent.received_at.elapsed() >= Duration::from_secs(1))
    {
        let cwd = current_dir.to_owned();
        let proxy = host.render.event_proxy.clone();
        let writer = &mut *host.command.history_writer.borrow_mut();
        host.command.recent_history_loading = history_writer(writer).is_some_and(|writer| {
            writer.submit(move |store| {
                let entries = store
                    .and_then(|store| {
                        history41::recent_commands(
                            store,
                            history41::HistoryQuery {
                                cwd: cwd.clone(),
                                limit,
                                include_global_fallback: true,
                            },
                        )
                        .map_err(|error| debug!("persistent command history unavailable: {error}"))
                        .ok()
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .rev()
                    .map(|entry| HistoryEntry::external(entry.command))
                    .collect();
                proxy.send_event(WindowMessage::RecentHistoryLoaded {
                    cwd,
                    limit,
                    entries,
                });
            })
        });
    }
    entries
}

pub(crate) fn enqueue_persistent_command_history(
    host: &mut WindowHost,
    command: String,
    cwd: PathBuf,
    config: &CommandEditorConfig,
) {
    let mut writer = host.command.history_writer.borrow_mut();
    let Some(writer) = history_writer(&mut writer) else {
        return;
    };
    writer.enqueue(history_runtime::store_request(command, cwd, config));
}

fn history_writer(
    writer: &mut Option<history_runtime::HistoryWriter>
) -> Option<&mut history_runtime::HistoryWriter> {
    if writer.is_none() {
        *writer =
            history_runtime::history_db_path().and_then(history_runtime::spawn_history_writer);
    }
    writer.as_mut()
}

pub(crate) fn open_clear_all_history_confirmation(host: &mut WindowHost) {
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::ClearAll));
    update_history_confirmation_view(
        host,
        Some(HistoryConfirmationView {
            title: "Clear all history?".to_owned(),
            message: "Enter clears all persistent command history. Escape cancels.".to_owned(),
        }),
    );
}

pub(crate) fn open_clear_directory_history_confirmation(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    let Some(cwd) = target.terminal.lock().metadata.current_directory.clone() else {
        show_toast(host, "Current directory is not available");
        return;
    };
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::ClearDirectory(
        cwd.clone(),
    )));
    update_history_confirmation_view(
        host,
        Some(HistoryConfirmationView {
            title: "Clear directory history?".to_owned(),
            message: format!(
                "Enter clears persistent history for {}. Escape cancels.",
                cwd.display()
            ),
        }),
    );
}

pub(crate) fn open_history_deletion(host: &mut WindowHost) {
    let proxy = host.render.event_proxy.clone();
    let queued = {
        let mut writer = host.command.history_writer.borrow_mut();
        history_writer(&mut writer).is_some_and(|writer| {
            writer.submit(move |store| {
                let entries = store
                    .ok_or_else(|| "Persistent history is not available".to_owned())
                    .and_then(|store| {
                        history41::all_commands(store).map_err(|error| {
                            debug!("persistent command history query failed: {error}");
                            "Could not load persistent history".to_owned()
                        })
                    });
                proxy.send_event(WindowMessage::AllHistoryLoaded(entries));
            })
        })
    };
    if !queued {
        show_toast(host, "Could not schedule persistent history lookup");
    }
}

pub(crate) fn show_history_deletion(
    host: &mut WindowHost,
    entries: Result<Vec<history41::StoredHistoryEntry>, String>,
) {
    match entries {
        Ok(entries) if entries.is_empty() => show_toast(host, "Persistent history is empty"),
        Ok(entries) => {
            host.render.input_state.lock().history_deletion = Some(history_deletion_view(entries));
            notify_interaction_changed(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
        }
        Err(message) => show_toast(host, message),
    }
}

pub(crate) fn close_history_deletion(host: &mut WindowHost) {
    host.render.input_state.lock().history_deletion = None;
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

pub(crate) fn submit_history_mutation(
    host: &mut WindowHost,
    confirmation: HistoryConfirmation,
) {
    let proxy = host.render.event_proxy.clone();
    let queued = {
        let mut writer = host.command.history_writer.borrow_mut();
        history_writer(&mut writer).is_some_and(|writer| {
            writer.submit(move |store| {
                let result = store
                    .ok_or_else(|| "Persistent history is not available".to_owned())
                    .and_then(|store| mutate_history(store, confirmation));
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
) -> Result<String, String> {
    let result = match confirmation {
        HistoryConfirmation::ClearAll => {
            history41::clear_all(store).map(|_| "History cleared".to_owned())
        }
        HistoryConfirmation::ClearDirectory(cwd) => {
            history41::clear_cwd(store, &cwd).map(|_| "History cleared".to_owned())
        }
        HistoryConfirmation::DeleteEntries(keys) => history41::delete_entries(store, &keys)
            .map(|_| format!("Deleted {} history entries", keys.len())),
    };
    result.map_err(|error| {
        debug!("persistent command history change failed: {error}");
        "Could not change persistent history".to_owned()
    })
}

pub(crate) fn delete_displayed_history_entries(host: &mut WindowHost) {
    let Some(view) = host.render.input_state.lock().history_deletion.clone() else {
        return;
    };
    close_history_deletion(host);
    if view.query.trim().is_empty() {
        show_toast(host, "History deletion canceled");
        return;
    }
    let keys: Vec<_> = view
        .displayed
        .iter()
        .filter_map(|idx| view.entries.get(*idx))
        .map(|entry| entry.key.clone())
        .collect();
    if keys.is_empty() {
        show_toast(host, "No matching history entries");
        return;
    }
    let count = keys.len();
    host.modals.confirmation = Some(Confirmation::History(HistoryConfirmation::DeleteEntries(
        keys,
    )));
    update_history_confirmation_view(
        host,
        Some(HistoryConfirmationView {
            title: format!("Delete {count} history entries?"),
            message: "Enter deletes the matching entries. Escape cancels.".to_owned(),
        }),
    );
}

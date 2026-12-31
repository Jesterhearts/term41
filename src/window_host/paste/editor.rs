use smol_str::SmolStr;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;

use super::PendingPasteInput;
use super::show_paste_cancellation;
use crate::window_host::PaneSession;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::command_runtime::EDITOR_PASTE_UNAVAILABLE;
use crate::window_host::command_runtime::apply_command_editor_paste;
use crate::window_host::command_runtime::apply_prepared_editor_paste;
use crate::window_host::command_runtime::editor_paste_target;
use crate::window_host::input::editor::EditorInputOrigin;
use crate::window_host::input::editor::handle_command_editor_input;
use crate::window_host::interaction::show_toast;
use crate::window_host::terminal_state::PasteTerminalState;

pub(in crate::window_host) fn insert_command_editor_paste(
    host: &mut WindowHost,
    tab_id: ViewId,
    text: String,
    expected: Option<PasteTerminalState>,
) -> Result<EditorPasteOutcome, &'static str> {
    let target = editor_paste_target(host, tab_id, expected)?;
    let endpoint = host
        .input
        .endpoints
        .get_mut(&tab_id)
        .ok_or(EDITOR_PASTE_UNAVAILABLE)?;
    if let Some(actions) = pending_editor_actions(endpoint) {
        actions.push(DeferredEditorAction::Paste {
            text,
            target: target.terminal,
        });
        return Ok(EditorPasteOutcome::Queued);
    }
    apply_prepared_editor_paste(host, tab_id, text, target)?;
    Ok(EditorPasteOutcome::Applied)
}

#[cfg(test)]
pub(in crate::window_host) fn insert_command_editor_text(
    host: &mut WindowHost,
    tab_id: ViewId,
    text: String,
) -> Result<EditorPasteOutcome, &'static str> {
    insert_command_editor_paste(host, tab_id, text, None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::window_host) enum EditorPasteOutcome {
    Applied,
    Queued,
}

pub(in crate::window_host) enum DeferredEditorAction {
    Key {
        key: Key,
        produced_text: Option<SmolStr>,
        modifiers: ModifiersState,
        origin: EditorInputOrigin,
    },
    Paste {
        text: String,
        target: PasteTerminalState,
    },
}

pub(in crate::window_host) fn pending_editor_actions(
    endpoint: &mut PaneSession
) -> Option<&mut Vec<DeferredEditorAction>> {
    let pending = endpoint.pending_local_paste.as_mut()?;
    match &mut pending.input {
        PendingPasteInput::Editor { actions, .. } => Some(actions),
        _ => None,
    }
}

pub(super) fn replay_editor_actions(
    host: &mut WindowHost,
    tab_id: ViewId,
    target: PasteTerminalState,
    actions: Vec<DeferredEditorAction>,
) {
    let mut actions = actions.into_iter();
    while let Some(action) = actions.next() {
        let endpoint = &host.input.endpoints[&tab_id];
        if !endpoint.paste_target_matches_mirror(target, &endpoint.input_mirror()) {
            show_toast(
                host,
                "Queued editor actions canceled because the terminal state changed",
            );
            break;
        }
        let result = match action {
            DeferredEditorAction::Key {
                key,
                modifiers,
                origin,
                produced_text,
            } => handle_command_editor_input(
                host,
                tab_id,
                &key,
                modifiers,
                produced_text.as_ref(),
                origin.replayed(),
                Some(target),
            ),
            DeferredEditorAction::Paste { text, target } => {
                apply_command_editor_paste(host, tab_id, text, Some(target)).map(|()| true)
            }
        };
        match result {
            Ok(true)
                if crate::window_host::shell_editing::shell_editing_active(
                    &host.input.endpoints[&tab_id],
                ) => {}
            Ok(false) => {
                show_toast(
                    host,
                    "Queued input canceled: a key requires native shell editing",
                );
                break;
            }
            Ok(true) => {
                if actions.len() != 0 {
                    show_toast(
                        host,
                        "Queued editor actions canceled after leaving the editor",
                    );
                }
                break;
            }
            Err(error) => {
                show_paste_cancellation(host, error, actions.len() != 0);
                break;
            }
        }
    }
}

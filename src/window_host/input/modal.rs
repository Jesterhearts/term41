use unicode_segmentation::UnicodeSegmentation;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

use super::InputSource;
use crate::window_host as host;
use crate::window_host::ModalInput;
use crate::window_host::PermissionDecision;
use crate::window_host::PermissionRequest;
use crate::window_host::RecordingPopupState;
use crate::window_host::TabId;
use crate::window_host::WindowHost;
use crate::window_host::accept_command_palette_selection;
use crate::window_host::actions::dispatch_action;
use crate::window_host::cancel_confirmation;
use crate::window_host::close_command_palette;
use crate::window_host::close_history_deletion;
use crate::window_host::command_palette_is_open;
use crate::window_host::complete_host_command_palette_selection;
use crate::window_host::confirm_dialog;
use crate::window_host::delete_displayed_history_entries;
use crate::window_host::dismiss_recording_popup;
use crate::window_host::history_actions::HistoryDeletionScroll;
use crate::window_host::history_deletion_is_open;
use crate::window_host::move_host_command_palette_selection;
use crate::window_host::permission_key_decision;
use crate::window_host::plain_control_character_key;
use crate::window_host::scroll_host_history_deletion;
use crate::window_host::settle_permission_modal;
use crate::window_host::update_command_palette_query;
use crate::window_host::update_history_deletion_query;

pub(super) fn handle_modal_input(
    host: &mut WindowHost,
    owner: ModalInput,
    key: &Key,
    field_key: &Key,
    modifiers: ModifiersState,
    source: InputSource,
) {
    match owner {
        ModalInput::Permission if source != InputSource::Ime => {
            handle_permission_modal_key(host, key);
        }
        ModalInput::Confirmation if source != InputSource::Ime => {
            handle_history_confirmation_key(host, key);
        }
        ModalInput::WindowPicker => {
            host::handle_window_picker_key(host, key);
        }
        ModalInput::CommandPalette => {
            if let Some(tab_id) = host.input.active_tab {
                handle_command_palette_key(host, tab_id, field_key, modifiers);
            }
        }
        ModalInput::HistoryDeletion => {
            handle_history_deletion_key(host, field_key, modifiers);
        }
        ModalInput::Recording if source != InputSource::Ime => {
            handle_recording_popup_key(host, key);
        }
        _ => {}
    }
}

pub(crate) fn handle_recording_popup_key(
    host: &mut WindowHost,
    key: &Key,
) -> bool {
    let Some(popup) = host.modals.recording_popup.as_ref() else {
        return false;
    };
    if *key == Key::Named(NamedKey::Enter) {
        let state = host.render.input_state.lock();
        let geometry = host::interaction::consent_geometry(&state, host.metrics.window_size);
        if !state
            .recording_popup
            .as_ref()
            .is_some_and(|view| view.was_presented_at(geometry, state.gutter_width as f32))
        {
            return true;
        }
    }
    match popup {
        RecordingPopupState::PendingStart { tab_id, path } => match key {
            Key::Named(NamedKey::Enter) => {
                host::prepare_recording_start(host, *tab_id, path.clone());
                true
            }
            Key::Named(NamedKey::Escape) => {
                dismiss_recording_popup(
                    &mut host.modals,
                    &host.input,
                    &mut host.render,
                    &host.startup,
                    host.window.as_ref(),
                );
                true
            }
            _ => false,
        },
        RecordingPopupState::PendingClose { .. } => match key {
            Key::Named(NamedKey::Enter) => {
                host::recording::confirm_recording_close(host);
                true
            }
            Key::Named(NamedKey::Escape) => {
                host::recording::cancel_recording_close(host);
                true
            }
            _ => false,
        },
        RecordingPopupState::FinishingWindow { .. } => match key {
            Key::Named(NamedKey::Enter) => {
                host::recording::abandon_recordings_and_close(host);
                true
            }
            Key::Named(NamedKey::Escape) => true,
            _ => false,
        },
    }
}

fn handle_permission_modal_key(
    host: &mut WindowHost,
    key: &Key,
) {
    if host.modals.permission_modal.is_none() || !host::permissions::permission_input_focused(host)
    {
        return;
    }
    let modifiers = host.keyboard.modifiers | host.keyboard.physical_modifiers.modifiers();
    if modifiers.is_empty() {
        match key {
            Key::Named(NamedKey::ArrowRight | NamedKey::PageDown) => {
                host::permissions::navigate_permission_modal(host, true);
                return;
            }
            Key::Named(NamedKey::ArrowLeft | NamedKey::PageUp) => {
                host::permissions::navigate_permission_modal(host, false);
                return;
            }
            _ => {}
        }
    }
    let decision = if plain_control_character_key(key, modifiers, "c")
        && host
            .modals
            .permission_modal
            .as_ref()
            .is_some_and(|modal| matches!(modal.request, PermissionRequest::RawPaste { .. }))
    {
        PermissionDecision::Deny
    } else if let Some(decision) = permission_key_decision(key, modifiers) {
        decision
    } else {
        return;
    };
    if decision == PermissionDecision::Allow && !host::permissions::permission_approval_ready(host)
    {
        return;
    }
    settle_permission_modal(host, decision);
}

fn handle_history_confirmation_key(
    host: &mut WindowHost,
    key: &Key,
) {
    match key {
        Key::Named(NamedKey::Enter) => confirm_dialog(host),
        Key::Named(NamedKey::Escape) => cancel_confirmation(host),
        _ => {}
    }
}

pub(super) fn handle_history_deletion_key(
    host: &mut WindowHost,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if host.modals.history_deletion_opening {
        if *key == Key::Named(NamedKey::Escape) {
            close_history_deletion(host);
        }
        return true;
    }
    if !history_deletion_is_open(&host.render) {
        return false;
    }

    match key {
        Key::Named(NamedKey::Escape) => close_history_deletion(host),
        Key::Named(NamedKey::Enter) => delete_displayed_history_entries(host),
        Key::Named(NamedKey::ArrowUp) => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Lines(-1))
        }
        Key::Named(NamedKey::ArrowDown) => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Lines(1))
        }
        Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight) => {
            let forward = *key == Key::Named(NamedKey::ArrowRight);
            let pan = if modifiers.shift_key() {
                renderer41::HistoryDeletionPan::Page { forward }
            } else {
                renderer41::HistoryDeletionPan::Columns(if forward { 1 } else { -1 })
            };
            scroll_host_history_deletion(host, HistoryDeletionScroll::Text(pan));
        }
        Key::Named(NamedKey::Home | NamedKey::End) => scroll_host_history_deletion(
            host,
            HistoryDeletionScroll::Text(renderer41::HistoryDeletionPan::Edge {
                forward: *key == Key::Named(NamedKey::End),
            }),
        ),
        Key::Named(NamedKey::PageUp) => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Page { forward: false })
        }
        Key::Named(NamedKey::PageDown) => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Page { forward: true })
        }
        _ => {
            if let Some(edit) = query_edit(key, modifiers) {
                update_history_deletion_query(
                    &host.input,
                    &mut host.render,
                    &host.startup,
                    host.window.as_ref(),
                    |query| edit.apply(query),
                );
            }
        }
    }
    true
}

pub(crate) fn handle_command_palette_key(
    host: &mut WindowHost,
    tab_id: TabId,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if !command_palette_is_open(&host.render) {
        return false;
    }

    let action = match key {
        Key::Named(NamedKey::Escape) => {
            close_command_palette(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
            None
        }
        Key::Named(NamedKey::ArrowUp) => {
            move_host_command_palette_selection(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                -1,
            );
            None
        }
        Key::Named(NamedKey::ArrowDown) => {
            move_host_command_palette_selection(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
                1,
            );
            None
        }
        Key::Named(NamedKey::Tab) => {
            complete_host_command_palette_selection(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            );
            None
        }
        Key::Named(NamedKey::Enter) if visible_command_palette_selection(host) => {
            accept_command_palette_selection(
                &host.input,
                &mut host.render,
                &host.startup,
                host.window.as_ref(),
            )
        }
        _ => {
            if let Some(edit) = query_edit(key, modifiers) {
                update_command_palette_query(
                    &host.input,
                    &mut host.render,
                    &host.startup,
                    host.window.as_ref(),
                    |query| edit.apply(query),
                );
            }
            None
        }
    };

    if let Some(invocation) = action {
        dispatch_action(host, invocation, tab_id);
    }
    true
}

fn visible_command_palette_selection(host: &WindowHost) -> bool {
    let state = host.render.input_state.lock();
    let (width, height) = host.metrics.window_size;
    state.command_palette.as_ref().is_some_and(|palette| {
        renderer41::overlay::command_palette_can_accept(
            &palette.render_view(),
            (state.cell_width as f32, state.cell_height as f32),
            (width as f32, height as f32),
            renderer41::layout::tab_bar_height(state.cell_height) as f32,
        )
    })
}

enum QueryEdit<'a> {
    Backspace,
    Append(&'a str),
}

impl QueryEdit<'_> {
    fn apply(
        self,
        query: &mut String,
    ) {
        match self {
            Self::Append(text) => query.push_str(text),
            Self::Backspace => {
                if let Some((start, _)) = query.grapheme_indices(true).next_back() {
                    query.truncate(start);
                }
            }
        }
    }
}

fn query_edit(
    key: &Key,
    modifiers: ModifiersState,
) -> Option<QueryEdit<'_>> {
    if *key == Key::Named(NamedKey::Backspace) {
        return Some(QueryEdit::Backspace);
    }
    if modifiers.intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER) {
        return None;
    }
    match key {
        Key::Named(NamedKey::Space) => Some(QueryEdit::Append(" ")),
        Key::Character(text) => Some(QueryEdit::Append(text)),
        _ => None,
    }
}

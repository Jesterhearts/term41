use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

use super::InputSource;
use super::text_query_edit;
use crate::window_host as host;
use crate::window_host::ModalInput;
use crate::window_host::PermissionDecision;
use crate::window_host::PermissionRequest;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::actions::dispatch_action;
use crate::window_host::command_palette::accept_command_palette_selection;
use crate::window_host::command_palette::close_command_palette;
use crate::window_host::command_palette::complete_host_command_palette_selection;
use crate::window_host::command_palette::move_host_command_palette_selection;
use crate::window_host::command_palette::update_command_palette_query;
use crate::window_host::history_actions::HistoryDeletionScroll;
use crate::window_host::history_actions::close_history_deletion;
use crate::window_host::history_actions::delete_displayed_history_entries;
use crate::window_host::history_actions::scroll_host_history_deletion;
use crate::window_host::history_actions::update_history_deletion_query;
use crate::window_host::modals::cancel_confirmation;
use crate::window_host::modals::confirm_dialog;
use crate::window_host::permission_dispatch::settle_permission_modal;
use crate::window_host::permissions::permission_key_decision;
use crate::window_host::plain_control_character_key;
use crate::window_host::recording::handle_recording_popup_key;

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

fn handle_permission_modal_key(
    host: &mut WindowHost,
    key: &Key,
) {
    if host.modals.permissions.active().is_none()
        || !host::permission_dispatch::permission_input_focused(host)
    {
        return;
    }
    let modifiers = host.keyboard.effective_modifiers();
    if modifiers.is_empty() {
        match key {
            Key::Named(NamedKey::ArrowRight | NamedKey::PageDown) => {
                host::permission_dispatch::navigate_permission_modal(host, true);
                return;
            }
            Key::Named(NamedKey::ArrowLeft | NamedKey::PageUp) => {
                host::permission_dispatch::navigate_permission_modal(host, false);
                return;
            }
            _ => {}
        }
    }
    let decision = if plain_control_character_key(key, modifiers, "c")
        && host
            .modals
            .permissions
            .active()
            .is_some_and(|modal| matches!(modal.request, PermissionRequest::RawPaste { .. }))
    {
        PermissionDecision::Deny
    } else if let Some(decision) = permission_key_decision(key, modifiers) {
        decision
    } else {
        return;
    };
    if decision == PermissionDecision::Allow
        && !host::permission_dispatch::permission_approval_ready(host)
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
    if crate::window_host::history_actions::history_deletion_is_opening(host) {
        if *key == Key::Named(NamedKey::Escape) {
            close_history_deletion(host);
        }
        return true;
    }
    if host.modals.history_deletion.state().is_none() {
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
            if let Some(edit) = text_query_edit(key, modifiers, true) {
                update_history_deletion_query(host, |query| edit.apply(query));
            }
        }
    }
    true
}

pub(crate) fn handle_command_palette_key(
    host: &mut WindowHost,
    tab_id: ViewId,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    if host.modals.command_palette().is_none() {
        return false;
    }

    let action = match key {
        Key::Named(NamedKey::Escape) => {
            close_command_palette(host);
            None
        }
        Key::Named(NamedKey::ArrowUp) => {
            move_host_command_palette_selection(host, -1);
            None
        }
        Key::Named(NamedKey::ArrowDown) => {
            move_host_command_palette_selection(host, 1);
            None
        }
        Key::Named(NamedKey::Tab) => {
            complete_host_command_palette_selection(host);
            None
        }
        Key::Named(NamedKey::Enter) if visible_command_palette_selection(host) => {
            accept_command_palette_selection(host)
        }
        _ => {
            if let Some(edit) = text_query_edit(key, modifiers, true) {
                update_command_palette_query(host, |query| edit.apply(query));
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
    super::super::command_palette::palette_can_accept(
        host,
        super::super::command_palette::PaletteOverlay::Command,
    )
}

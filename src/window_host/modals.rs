use std::sync::Arc;
use std::time::Instant;

use super::HistoryConfirmationView;
use super::ModalInput;
use super::ViewId;
use super::WindowHost;
use super::history_actions::submit_history_mutation;
use super::interaction::InteractionResetScope;
use super::interaction::show_toast;
use super::state::CloseConfirmationScope;
use super::state::Confirmation;
use super::state::HistoryDeletionSlot;
use super::state::ModalViews;
use super::state::PaletteModal;
use super::state::PendingCloseConfirmation;
use super::state::RecordingPopupSlot;

pub(crate) fn open_close_window_confirmation(
    host: &mut WindowHost,
    tabs: Vec<ViewId>,
    scope: CloseConfirmationScope,
) {
    if matches!(&host.modals.confirmation, Some(Confirmation::CloseWindow(reviewed)) if *reviewed == tabs)
        && host.modals.close_confirmation_scope == scope
    {
        return;
    }
    let after_history_review = matches!(
        host.modals.confirmation,
        Some(Confirmation::History(
            super::HistoryConfirmation::DeleteEntries(_)
        ))
    );
    host.modals.pending_close_confirmation = Some(PendingCloseConfirmation {
        tabs,
        scope,
        after_history_review,
    });
    advance_pending_modals(host);
}

pub(super) fn prepare_modal_open(host: &mut WindowHost) {
    host.reset_transient_interaction(InteractionResetScope::ModalOpen);
}

pub(super) fn advance_pending_modals(host: &mut WindowHost) {
    if host.modals.permissions.active().is_some() || host.modals.recording.close_pending() {
        return;
    }
    if matches!(
        host.modals.confirmation,
        None | Some(Confirmation::CloseWindow(_))
    ) && let Some(close) = host.modals.pending_close_confirmation.take_if(|close| {
        // A database refresh can return from deletion consent to the
        // filter. Keep the close queued until that review is dismissed.
        !close.after_history_review || host.modals.history_deletion.state().is_none()
    }) {
        show_close_window_confirmation(host, close.tabs, close.scope);
        return;
    }
    if host.modals.pending_download.is_none()
        && !matches!(host.modals.confirmation, Some(Confirmation::CloseWindow(_)))
    {
        super::permission_dispatch::show_next_permission_modal(host);
    }
}

fn show_close_window_confirmation(
    host: &mut WindowHost,
    tabs: Vec<ViewId>,
    scope: CloseConfirmationScope,
) {
    // A key queued for a starting tab cannot answer a later confirmation.
    host.cancel_pending_tab_input("Queued input canceled when the close confirmation opened");
    let count = tabs.len();
    host.modals.confirmation = Some(Confirmation::CloseWindow(tabs));
    host.modals.close_confirmation_scope = scope;
    let detail = match scope {
        CloseConfirmationScope::Window => {
            "Enter closes this window and its sessions. Escape cancels."
        }
        CloseConfirmationScope::Tab => "Enter closes this tab and its sessions. Escape cancels.",
    };
    host.set_history_confirmation_view(Some(HistoryConfirmationView::new(
        if count == 1 {
            "Close the new terminal session?".to_owned()
        } else {
            format!("Close {count} terminal sessions?")
        },
        detail.to_owned(),
    )));
}

pub(super) fn open_restore_workspace_confirmation(
    host: &mut WindowHost,
    slot: crate::workspace::WorkspaceSlot,
) {
    host.cancel_pending_tab_input("Queued input canceled for workspace restore confirmation");
    let detail = format!(
        "Restore \"{}\"? Enter restores this saved layout. Escape cancels.",
        slot.display_name()
    );
    host.modals.confirmation = Some(Confirmation::RestoreWorkspace(slot));
    host.set_history_confirmation_view(Some(HistoryConfirmationView::new(
        "Restore saved workspace layout?".into(),
        detail,
    )));
}

pub(super) fn open_delete_workspace_confirmation(
    host: &mut WindowHost,
    slot: crate::workspace::WorkspaceSlot,
    revision: crate::workspace::WorkspaceSlotRevision,
) {
    host.cancel_pending_tab_input("Queued input canceled for workspace deletion confirmation");
    let detail = format!(
        "Delete \"{}\"? Enter deletes this saved layout. Escape cancels.",
        slot.display_name()
    );
    host.modals.confirmation = Some(Confirmation::DeleteWorkspace(slot, revision));
    host.set_history_confirmation_view(Some(HistoryConfirmationView::new(
        "Delete saved workspace layout?".into(),
        detail,
    )));
}

pub(super) fn review_limits(host: &mut WindowHost) {
    let limits = config41::config_snapshot().pending_limits;
    let mut fields = Vec::new();
    if let Some(lines) = limits.scrollback {
        fields.push(format!("{lines} scrollback lines per tab"));
    }
    if let Some(count) = limits.commands {
        fields.push(format!("{count} recent commands"));
    }
    if let Some(count) = limits.per_directory {
        fields.push(format!("{count} saved commands per directory"));
    }
    if fields.is_empty() {
        show_toast(host, "No pending history limits");
        return;
    }
    host.cancel_pending_tab_input("Queued input canceled for history review");
    host.modals.confirmation = Some(Confirmation::Limits(limits));
    host.set_history_confirmation_view(Some(HistoryConfirmationView::new(
        "Discard older history in all windows?".into(),
        format!(
            "Keep {}. Enter applies these limits. Escape cancels.",
            fields.join(", ")
        ),
    )));
}

pub(crate) fn confirm_dialog(host: &mut WindowHost) {
    if !host.dialog_accept_ready(ModalInput::Confirmation) {
        return;
    }
    let Some(confirmation) = host.modals.confirmation.take() else {
        return;
    };
    host.set_history_confirmation_view(None);
    match confirmation {
        Confirmation::Limits(limits) => {
            if let Some(change) = config41::apply_history_limits(limits) {
                host.render.event_proxy.config_changed(change);
            } else {
                show_toast(host, "History limits changed. Review them again.");
            }
        }
        Confirmation::CloseWindow(tabs) => host.confirm_window_close(&tabs),
        Confirmation::History(confirmation) => {
            if matches!(confirmation, super::HistoryConfirmation::DeleteEntries(_)) {
                host.dismiss_history_deletion();
            }
            submit_history_mutation(host, confirmation);
        }
        Confirmation::RestoreWorkspace(slot) => {
            host.render.event_proxy.send_lifecycle_event(
                crate::app_events::WindowLifecycleEvent::RestoreWorkspaceLayout(
                    crate::workspace::WorkspaceRestoreTarget::Slot(slot),
                ),
            );
        }
        Confirmation::DeleteWorkspace(slot, revision) => {
            host.render.event_proxy.send_lifecycle_event(
                crate::app_events::WindowLifecycleEvent::DeleteWorkspaceLayout(
                    slot,
                    Some(revision),
                ),
            );
        }
    }
    advance_pending_modals(host);
}

pub(crate) fn cancel_confirmation(host: &mut WindowHost) {
    let confirmation = host.modals.confirmation.take();
    host.set_history_confirmation_view(None);
    if matches!(confirmation, Some(Confirmation::CloseWindow(_))) {
        host.modals.pending_close_confirmation = None;
        host.cancel_window_close_confirmation();
    }
    if matches!(
        confirmation,
        Some(Confirmation::History(
            super::HistoryConfirmation::DeleteEntries(_)
        ))
    ) {
        host.dismiss_history_deletion();
    }
    advance_pending_modals(host);
}

impl WindowHost {
    /// Return whether the given modal has been presented at the current window
    /// geometry and is ready to accept confirmation input.
    pub(crate) fn dialog_accept_ready(
        &self,
        modal: ModalInput,
    ) -> bool {
        let layout = self.layout_metrics();
        let geometry = layout.consent_geometry(self.metrics.window_size);
        let state = self.render.input_state.lock();
        match modal {
            ModalInput::Permission => state
                .modals
                .permission
                .as_ref()
                .is_some_and(|view| view.approval_ready(geometry, Instant::now())),
            ModalInput::Confirmation => state
                .modals
                .confirmation
                .as_ref()
                .is_some_and(|view| view.was_presented_at(geometry)),
            ModalInput::HistoryDeletion => matches!(
                &state.modals.history_deletion,
                Some(HistoryDeletionSlot::Open(view)) if view.was_presented_at(geometry)
            ),
            ModalInput::Recording => state.modals.recording.as_ref().is_some_and(|slot| {
                slot.view()
                    .was_presented_at(geometry, layout.gutter_width as f32)
            }),
            ModalInput::CommandPalette | ModalInput::WindowPicker | ModalInput::WorkspacePicker => {
                let overlay = match modal {
                    ModalInput::CommandPalette => super::command_palette::PaletteOverlay::Command,
                    ModalInput::WindowPicker => {
                        super::command_palette::PaletteOverlay::WindowPicker
                    }
                    ModalInput::WorkspacePicker => {
                        super::command_palette::PaletteOverlay::WorkspacePicker
                    }
                    _ => unreachable!(),
                };
                state.modals.palette_view(overlay).is_some_and(|view| {
                    renderer41::overlay::command_palette_can_accept(
                        view,
                        geometry.cell,
                        geometry.surface,
                        geometry.tab_bar_h,
                    )
                })
            }
        }
    }

    fn update_modal_views(
        &mut self,
        opens: impl FnOnce(&ModalViews) -> bool,
        apply: impl FnOnce(&mut ModalViews),
    ) {
        {
            let input_state = Arc::clone(&self.render.input_state);
            let mut state = input_state.lock();
            if opens(&state.modals) {
                drop(state);
                prepare_modal_open(self);
                state = input_state.lock();
            } else {
                super::mouse::cancel_overlay_mouse_press(&mut self.mouse);
            }
            apply(&mut state.modals);
        }
        self.notify_interaction_changed();
    }

    pub(super) fn set_history_confirmation_view(
        &mut self,
        view: Option<HistoryConfirmationView>,
    ) {
        let opening = view.is_some();
        self.update_modal_views(
            |modals| opening && modals.confirmation.is_none(),
            |modals| modals.confirmation = view,
        );
    }

    pub(super) fn sync_history_deletion_view(&mut self) {
        let view = self.modals.history_deletion.render_slot();
        let opening = view.is_some();
        self.update_modal_views(
            |modals| opening && modals.history_deletion.is_none(),
            |modals| modals.history_deletion = view,
        );
    }

    pub(super) fn begin_history_deletion_opening(&mut self) -> u64 {
        self.modals.history_deletion.close();
        self.update_modal_views(
            |modals| modals.history_deletion.is_none(),
            |modals| modals.history_deletion = Some(HistoryDeletionSlot::Opening),
        );
        self.modals.history_deletion.begin_opening()
    }

    pub(super) fn dismiss_history_deletion(&mut self) {
        self.modals.invalidate_history_lookup();
        self.modals.history_deletion.close();
        self.sync_history_deletion_view();
        advance_pending_modals(self);
    }

    pub(super) fn set_permission_view(
        &mut self,
        view: renderer41::PermissionModal,
    ) {
        self.update_modal_views(
            |modals| modals.permission.is_none(),
            |modals| modals.permission = Some(view),
        );
    }

    pub(super) fn dismiss_permission_view(&mut self) {
        self.update_modal_views(|_| false, |modals| modals.permission = None);
        advance_pending_modals(self);
    }

    pub(super) fn set_recording_popup_view(
        &mut self,
        view: RecordingPopupSlot,
    ) {
        self.update_modal_views(
            |modals| modals.recording.is_none(),
            |modals| modals.recording = Some(view),
        );
    }

    pub(super) fn dismiss_recording_view(&mut self) {
        self.update_modal_views(|_| false, |modals| modals.recording = None);
    }

    pub(super) fn sync_palette_view(&mut self) {
        let view = self.modals.palette.as_ref().map(PaletteModal::render_slot);
        let overlay = view.as_ref().map(|slot| slot.overlay);
        self.update_modal_views(
            |modals| {
                overlay.is_some_and(|overlay| {
                    modals.palette.as_ref().map(|current| current.overlay) != Some(overlay)
                })
            },
            |modals| modals.palette = view,
        );
    }

    pub(super) fn dismiss_palette(&mut self) {
        self.modals.palette = None;
        self.sync_palette_view();
        advance_pending_modals(self);
    }
}

#[cfg(test)]
#[test]
fn repeated_window_close_requests_share_one_confirmation() {
    let (mut host, _) = super::test_support::headless_host();
    let tabs = vec![ViewId(1), ViewId(2)];

    open_close_window_confirmation(&mut host, tabs.clone(), CloseConfirmationScope::Window);
    open_close_window_confirmation(&mut host, tabs, CloseConfirmationScope::Window);
    assert!(host.modals.confirmation.is_some());

    cancel_confirmation(&mut host);
    assert!(host.modals.confirmation.is_none());
    assert!(host.modals.pending_close_confirmation.is_none());
    assert!(host.render.input_state.lock().modals.confirmation.is_none());
}

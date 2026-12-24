use std::sync::Arc;

use super::HistoryConfirmationView;
use super::TabId;
use super::WindowHost;
use super::geometry::consent_geometry;
use super::history_actions::close_history_deletion;
use super::history_actions::submit_history_mutation;
use super::interaction::InteractionResetScope;
use super::interaction::send;
use super::interaction::show_toast;
use super::state::CloseMessage;
use super::state::Confirmation;
use super::state::HistoryDeletionSlot;
use super::state::PendingCloseConfirmation;
use super::state::RecordingPopupSlot;
use crate::renderer::RenderEvent;

pub(crate) fn open_close_window_confirmation(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    if matches!(&host.modals.confirmation, Some(Confirmation::CloseWindow(reviewed)) if *reviewed == tabs)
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
        after_history_review,
    });
    advance_pending_modals(host);
}

pub(super) fn prepare_modal_open(host: &mut WindowHost) {
    host.reset_transient_interaction(InteractionResetScope::ModalOpen);
}

pub(super) fn advance_pending_modals(host: &mut WindowHost) {
    if host.modals.permission_modal.is_some() || host.modals.recording.close_pending() {
        return;
    }
    if matches!(
        host.modals.confirmation,
        None | Some(Confirmation::CloseWindow(_))
    ) && let Some(close) = host.modals.pending_close_confirmation.take_if(|close| {
        // A database refresh can return from deletion consent to the
        // filter. Keep the close queued until that review is dismissed.
        !close.after_history_review || host.modals.history_deletion.is_none()
    }) {
        show_close_window_confirmation(host, close.tabs);
        return;
    }
    if host.modals.pending_download.is_none()
        && !matches!(host.modals.confirmation, Some(Confirmation::CloseWindow(_)))
        && let Some((tab_id, request)) = host.modals.queued_permission_requests.pop_front()
    {
        super::permissions::show_permission_modal(host, tab_id, request);
    }
}

fn show_close_window_confirmation(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    // A key queued for a starting tab cannot answer a later confirmation.
    host.cancel_pending_tab_input("Queued input canceled when the close confirmation opened");
    let count = tabs.len();
    host.modals.confirmation = Some(Confirmation::CloseWindow(tabs));
    host.set_history_confirmation_view(Some(HistoryConfirmationView::new(
        if count == 1 {
            "Close the new terminal session?".to_owned()
        } else {
            format!("Close {count} terminal sessions?")
        },
        "Enter closes this window and its sessions. Escape cancels.".to_owned(),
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
    let visible = {
        let state = host.render.input_state.lock();
        state.history_confirmation.as_ref().is_some_and(|view| {
            view.was_presented_at(consent_geometry(&state, host.metrics.window_size))
        })
    };
    if !visible {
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
        Confirmation::CloseWindow(tabs) => {
            send(&host.render, RenderEvent::CloseWindowConfirmed(tabs))
        }
        Confirmation::History(confirmation) => {
            if matches!(confirmation, super::HistoryConfirmation::DeleteEntries(_)) {
                close_history_deletion(host);
            }
            submit_history_mutation(host, confirmation);
        }
    }
    advance_pending_modals(host);
}

pub(crate) fn cancel_confirmation(host: &mut WindowHost) {
    if matches!(host.modals.confirmation, Some(Confirmation::CloseWindow(_))) {
        host.modals.pending_close_confirmation = None;
        send(&host.render, RenderEvent::CloseWindowConfirmationCanceled);
    }
    let confirmation = host.modals.confirmation.take();
    host.set_history_confirmation_view(None);
    if matches!(
        confirmation,
        Some(Confirmation::History(
            super::HistoryConfirmation::DeleteEntries(_)
        ))
    ) {
        close_history_deletion(host);
    }
    advance_pending_modals(host);
}

enum ModalViewUpdate {
    Confirmation(Option<HistoryConfirmationView>),
    HistoryDeletion(Option<HistoryDeletionSlot>),
    Permission(Option<renderer41::PermissionModal>),
    Recording(Option<RecordingPopupSlot>),
    Palette(Option<Arc<renderer41::CommandPaletteView>>),
    Picker(Option<Arc<renderer41::CommandPaletteView>>),
}

impl ModalViewUpdate {
    fn opens_slot(
        &self,
        state: &super::InputState,
    ) -> bool {
        match self {
            Self::Confirmation(view) => view.is_some() && state.history_confirmation.is_none(),
            Self::HistoryDeletion(view) => view.is_some() && state.history_deletion.is_none(),
            Self::Permission(view) => view.is_some() && state.permission_modal.is_none(),
            Self::Recording(view) => view.is_some() && state.recording_popup.is_none(),
            Self::Palette(view) => view.is_some() && state.command_palette.is_none(),
            Self::Picker(view) => view.is_some() && state.window_picker.is_none(),
        }
    }
}

impl WindowHost {
    fn sync_modal_views(
        &mut self,
        update: ModalViewUpdate,
    ) {
        {
            let input_state = Arc::clone(&self.render.input_state);
            let mut state = input_state.lock();
            if update.opens_slot(&state) {
                drop(state);
                prepare_modal_open(self);
                state = input_state.lock();
            } else {
                super::mouse::cancel_overlay_mouse_press(&mut self.mouse);
            }
            match update {
                ModalViewUpdate::Confirmation(view) => state.history_confirmation = view,
                ModalViewUpdate::HistoryDeletion(view) => {
                    self.modals.history_deletion_opening =
                        matches!(view, Some(HistoryDeletionSlot::Opening));
                    state.history_deletion = view;
                }
                ModalViewUpdate::Permission(view) => state.permission_modal = view,
                ModalViewUpdate::Recording(view) => {
                    self.modals.recording_popup = view.as_ref().map(RecordingPopupSlot::kind);
                    state.recording_popup = view;
                }
                ModalViewUpdate::Palette(view) => state.command_palette = view,
                ModalViewUpdate::Picker(view) => {
                    if self.modals.command_palette.is_none() {
                        state.command_palette = None;
                    }
                    state.window_picker = view;
                }
            }
        }
        self.notify_interaction_changed();
    }

    pub(super) fn set_history_confirmation_view(
        &mut self,
        view: Option<HistoryConfirmationView>,
    ) {
        self.sync_modal_views(ModalViewUpdate::Confirmation(view));
    }

    pub(super) fn set_history_deletion_view(
        &mut self,
        view: Option<HistoryDeletionSlot>,
    ) {
        self.sync_modal_views(ModalViewUpdate::HistoryDeletion(view));
    }

    pub(super) fn dismiss_history_deletion(&mut self) {
        self.modals.invalidate_history_lookup();
        self.modals.history_deletion = None;
        self.set_history_deletion_view(None);
        advance_pending_modals(self);
    }

    pub(super) fn set_permission_view(
        &mut self,
        view: renderer41::PermissionModal,
    ) {
        self.sync_modal_views(ModalViewUpdate::Permission(Some(view)));
    }

    pub(super) fn dismiss_permission_view(&mut self) {
        self.sync_modal_views(ModalViewUpdate::Permission(None));
        advance_pending_modals(self);
    }

    pub(super) fn set_recording_popup_view(
        &mut self,
        view: RecordingPopupSlot,
    ) {
        self.sync_modal_views(ModalViewUpdate::Recording(Some(view)));
    }

    pub(super) fn dismiss_recording_view(&mut self) {
        self.sync_modal_views(ModalViewUpdate::Recording(None));
    }

    pub(super) fn sync_command_palette_view(&mut self) {
        let view = self
            .modals
            .command_palette
            .as_ref()
            .map(|palette| Arc::new(palette.render_view()));
        self.sync_modal_views(ModalViewUpdate::Palette(view));
    }

    pub(super) fn dismiss_command_palette(&mut self) {
        self.modals.command_palette = None;
        self.sync_command_palette_view();
        advance_pending_modals(self);
    }

    pub(super) fn sync_window_picker_view(&mut self) {
        let view = self
            .modals
            .window_picker
            .as_ref()
            .map(|picker| Arc::new(picker.render_view()));
        self.sync_modal_views(ModalViewUpdate::Picker(view));
    }

    pub(super) fn dismiss_window_picker_view(&mut self) {
        self.sync_window_picker_view();
        advance_pending_modals(self);
    }
}

impl WindowHost {
    pub(in crate::window_host) fn handle_close_message(
        &mut self,
        message: CloseMessage,
    ) {
        match message {
            CloseMessage::CancelTabClosures(tabs) => {
                for id in tabs {
                    self.input.closing_tabs.remove(&id);
                }
            }
            CloseMessage::ReviewQuitRecordings(tabs) => {
                super::recording::review_quit_recordings(self, tabs);
            }
            CloseMessage::FinalizeQuitRecordings(tabs) => {
                super::recording::finalize_quit_recordings(self, tabs);
            }
            CloseMessage::ShowWindowConfirmation(tabs) => {
                open_close_window_confirmation(self, tabs);
            }
            CloseMessage::FinalizeWindowRecordings { tabs } => {
                super::recording::finalize_recordings_before_close(self, tabs);
            }
            CloseMessage::FinalizeTabRecordings(close) => {
                super::recording::finalize_tab_recordings(self, close);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn repeated_window_close_requests_share_one_confirmation() {
    let (mut host, _) = super::test_support::headless_host();
    let tabs = vec![TabId(1), TabId(2)];

    open_close_window_confirmation(&mut host, tabs.clone());
    open_close_window_confirmation(&mut host, tabs);
    assert!(host.modals.confirmation.is_some());

    cancel_confirmation(&mut host);
    assert!(host.modals.confirmation.is_none());
    assert!(host.modals.pending_close_confirmation.is_none());
    assert!(
        host.render
            .input_state
            .lock()
            .history_confirmation
            .is_none()
    );
}

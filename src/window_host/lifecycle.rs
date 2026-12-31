use std::time::Instant;

use terminal41::KittyKeys;

use super::ImeOwner;
use super::InputEndpoint;
use super::TabDrag;
use super::TabId;
use super::ViewId;
use super::WindowHost;
use crate::app_events::WindowAddress;
use crate::app_events::WindowProxy;

impl WindowHost {
    pub(crate) fn address(&self) -> WindowAddress {
        self.render.event_proxy.address()
    }

    pub(crate) fn event_proxy(&self) -> &WindowProxy {
        &self.render.event_proxy
    }

    pub(crate) fn has_view(
        &self,
        id: ViewId,
    ) -> bool {
        self.input.endpoints.contains_key(&id)
    }

    /// Whether this window owns only `tab_id` (checking both renderer split
    /// state and installed input endpoints so an in-flight second tab awaiting
    /// its `Open` message is not discarded).
    pub(crate) fn only_has_tab(
        &self,
        tab_id: TabId,
        views: &[ViewId],
    ) -> bool {
        let splits = &self.render.input_state.lock().splits;
        if splits.tab_count() > 0 && (splits.tab_count() != 1 || splits.tab(tab_id).is_none()) {
            return false;
        }
        !self.input.endpoints.is_empty() && self.input.endpoints.keys().all(|id| views.contains(id))
    }

    pub(crate) fn has_tab(
        &self,
        id: TabId,
    ) -> bool {
        let panes = self.render.input_state.lock().splits.panes_in_tab(id);
        !panes.is_empty()
            && panes.iter().all(|view| {
                self.input.endpoints.contains_key(view) && !self.input.closing_tabs.contains(view)
            })
    }

    pub(crate) fn tab_count(&self) -> usize {
        let count = self.render.input_state.lock().splits.tab_count();
        if count > 0 {
            count
        } else {
            self.input.endpoints.len()
        }
    }

    pub(crate) fn view_endpoint(
        &self,
        id: ViewId,
    ) -> Option<&InputEndpoint> {
        self.input.endpoints.get(&id)
    }

    pub(crate) fn tab_endpoint(
        &self,
        id: TabId,
    ) -> Option<&InputEndpoint> {
        let view = self
            .render
            .input_state
            .lock()
            .splits
            .focused_pane_of_tab(id)?;
        self.input.endpoints.get(&view)
    }

    pub(crate) fn active_tab_drag(&self) -> Option<TabDrag> {
        self.render.input_state.lock().tab_drag
    }

    pub(crate) fn mouse_pos(&self) -> (f64, f64) {
        self.mouse.pos
    }

    pub(crate) fn is_launch_presented(&self) -> bool {
        self.startup.launch_presented
    }

    pub(crate) fn mark_launch_presented(&mut self) {
        if self.session.should_exit {
            return;
        }
        let was_presented = self.startup.launch_presented;
        self.startup.launch_presented = true;
        self.session.awaiting_transfer_presentation = false;
        if !was_presented {
            super::input::sync_url_hover_modifiers(self);
            if self.mouse.position_known {
                super::mouse::refresh_pointer_hover(self);
            }
        }
        self.drain_child_exit_notifications();
    }

    pub(crate) fn launch_presentation_failure(&self) -> Option<&'static str> {
        (!self.is_launch_presented()
            && self.startup.software_only
            && self.startup.present_failures >= super::MAX_PRESENT_FAILURES)
            .then_some("software: could not present the first frame")
    }

    pub(crate) fn is_toast_free(&self) -> bool {
        self.toast_deadline().is_none()
    }

    pub(crate) fn toast_deadline(&self) -> Option<Instant> {
        self.modals.toast_deadline
    }

    pub(crate) fn show_toast(
        &mut self,
        message: impl Into<String>,
    ) {
        crate::window_host::interaction::show_toast(self, message);
    }

    pub(crate) fn set_lock_keys(
        &mut self,
        keys: KittyKeys,
    ) {
        self.keyboard.lock_keys = keys;
    }

    #[cfg(test)]
    pub(crate) fn lock_keys(&self) -> KittyKeys {
        self.keyboard.lock_keys
    }

    #[cfg(test)]
    pub(crate) fn keyboard_modifiers(&self) -> winit::keyboard::ModifiersState {
        self.keyboard.modifiers
    }

    pub(crate) fn cancel_startup_preedit(
        &mut self,
        active: bool,
    ) {
        self.keyboard.ime_owner = Some(ImeOwner::Canceled);
        self.keyboard.ime_preedit_active = active;
    }

    pub(crate) fn is_focused(&self) -> bool {
        self.input.window_focused
    }

    pub(crate) fn history_ui_active(&self) -> bool {
        self.modals.history_deletion.state().is_some()
            || super::command_editor_view_open_for_input_tab(
                &self.render.input_state.lock(),
                self.input.active_tab,
            )
    }
}

use std::sync::Arc;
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
use crate::renderer::RenderEvent;
use crate::session::SessionView;
use crate::tab_transfer::TabTransfer;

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

    pub(crate) fn install_moved_endpoint(
        &mut self,
        id: ViewId,
        endpoint: InputEndpoint,
    ) {
        // The receiving renderer owns the tab before its first frame.
        *endpoint.route.view.lock() = SessionView {
            host_wake: self.render.thread_handle.clone(),
            gpu_wake: None,
            startup_redraw: None,
        };
        self.input.endpoints.insert(id, endpoint);
    }

    pub(crate) fn is_launch_presented(&self) -> bool {
        self.startup.launch_presented
    }

    pub(crate) fn mark_launch_presented(&mut self) {
        self.startup.launch_presented = true;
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

    pub(crate) fn queue_config_reload(
        &self,
        change: config41::ConfigChange,
    ) {
        if self.render.config_reload.queue(change) {
            self.notify_renderer();
        }
    }

    pub(crate) fn send_to_renderer(
        &self,
        event: RenderEvent,
    ) {
        crate::window_host::interaction::send(&self.render, event);
    }

    pub(crate) fn send_transfer(
        &self,
        transfer: TabTransfer,
    ) -> bool {
        if self.render.transfer_tx.send(transfer).is_err() {
            return false;
        }
        self.notify_renderer();
        true
    }

    pub(crate) fn renderer_wake(&self) -> &Arc<term41::RenderWake> {
        &self.render.thread_handle
    }

    pub(crate) fn notify_renderer(&self) {
        self.renderer_wake().notify();
    }

    pub(crate) fn is_focused(&self) -> bool {
        self.input.window_focused
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn set_focused_for_test(
        &mut self,
        focused: bool,
    ) {
        self.input.window_focused = focused;
    }

    pub(crate) fn history_ui_active(&self) -> bool {
        self.modals.history_deletion.state().is_some()
            || super::command_editor_view_open_for_input_tab(
                &self.render.input_state.lock(),
                self.input.active_tab,
            )
    }
}

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use renderer41::PreeditState;
use renderer41::TabContextMenu;
use winit::window::Window;

use super::InputRuntime;
use super::RenderRuntime;
use super::StartupState;
use super::ToastView;
use super::ViewId;
use super::WindowHost;
use crate::renderer::RenderEvent;

pub(super) fn layout_snapshot(render: &RenderRuntime) -> super::geometry::LayoutMetrics {
    super::geometry::LayoutMetrics::from(&*render.input_state.lock())
}

pub(crate) fn send(
    render: &RenderRuntime,
    ev: RenderEvent,
) {
    let _ = render.event_tx.send(ev);
    render.thread_handle.notify();
}

pub(crate) fn update_preedit(
    host: &WindowHost,
    preedit: Option<PreeditState>,
) {
    host.render.input_state.lock().preedit = preedit;
    host.notify_interaction_changed();
}

pub(crate) fn update_hovered_tab_bar_button(
    render: &RenderRuntime,
    hovered_button: Option<renderer41::TabBarHover>,
) -> bool {
    let mut state = render.input_state.lock();
    let changed = state.hovered_tab_bar_button != hovered_button;
    state.hovered_tab_bar_button = hovered_button;
    changed
}

pub(crate) fn update_tab_context_menu(
    render: &RenderRuntime,
    menu: Option<TabContextMenu>,
) {
    render.input_state.lock().tab_context_menu = menu;
}

pub(crate) fn update_gutter_popup(
    render: &RenderRuntime,
    popup: Option<renderer41::GutterPopup>,
) {
    render.input_state.lock().gutter_popup = popup;
}

impl WindowHost {
    pub(super) fn set_cursor_icon(
        &mut self,
        icon: winit::window::CursorIcon,
    ) {
        if self.mouse.last_cursor == Some(icon) {
            return;
        }
        self.mouse.last_cursor = Some(icon);
        if let Some(window) = &self.window {
            window.set_cursor(icon);
        }
    }

    pub(crate) fn set_tab_drag_cursor(
        &mut self,
        cursor: winit::window::CustomCursor,
    ) {
        // The next system icon must replace the custom drag cursor.
        self.mouse.last_cursor = None;
        if let Some(window) = &self.window {
            window.set_cursor(cursor);
        }
    }

    pub(super) fn redraw_interaction(
        &self,
        snapshot_tab: Option<ViewId>,
    ) {
        redraw_interaction(
            &self.input,
            &self.render,
            &self.startup,
            self.window.as_ref(),
            snapshot_tab,
        );
    }

    pub(super) fn redraw_pointer(&self) {
        self.redraw_interaction(None);
    }

    pub(super) fn redraw_after_forwarded_key(
        &self,
        snapshot_tab: Option<ViewId>,
    ) {
        // Echo wakes the renderer when the terminal publishes it. Only local
        // changes need a frame before then, including for keys with no echo.
        let removed_editor =
            remove_inactive_editors(&self.input, &mut self.render.input_state.lock());
        if snapshot_tab.is_none() && !removed_editor {
            return;
        }
        redraw_interaction(
            &self.input,
            &self.render,
            &self.startup,
            self.window.as_ref(),
            snapshot_tab,
        );
    }

    pub(super) fn notify_interaction_changed(&self) {
        notify_interaction_changed(
            &self.input,
            &self.render,
            &self.startup,
            self.window.as_ref(),
        );
    }
}

pub(crate) fn notify_interaction_changed(
    input: &InputRuntime,
    render: &RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    remove_inactive_editors(input, &mut render.input_state.lock());
    redraw_interaction(input, render, startup, window, input.active_tab);
}

pub(super) fn remove_inactive_editors(
    input: &InputRuntime,
    state: &mut super::InputState,
) -> bool {
    let views = &mut state.command_editor_views;
    let before = views.len();
    views.retain(|tab_id, _| {
        input
            .endpoints
            .get(tab_id)
            .is_some_and(crate::window_host::shell_editing::shell_editing_active)
    });
    views.len() != before
}

fn redraw_interaction(
    input: &InputRuntime,
    render: &RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    snapshot_tab: Option<ViewId>,
) {
    if let Some(target) = snapshot_tab.and_then(|tab| input.endpoints.get(&tab)) {
        target.terminal_thread.notify();
    }
    render.thread_handle.notify();
    if startup.presenter.is_some()
        && let Some(window) = window
    {
        window.request_redraw();
    }
}

pub(crate) fn update_toast_view(
    host: &mut WindowHost,
    toast: Option<ToastView>,
) {
    host.render.input_state.lock().toast = toast;
    host.notify_interaction_changed();
}

pub(crate) fn show_toast(
    host: &mut WindowHost,
    text: impl Into<String>,
) {
    host.modals.toast_deadline = Some(Instant::now() + Duration::from_secs(2));
    update_toast_view(host, Some(ToastView { text: text.into() }));
}

pub(in crate::window_host) enum PtyWriteKind {
    Input,
    Reply,
}

impl WindowHost {
    pub(super) fn show_pty_write_error(
        &mut self,
        error: std::io::Error,
        kind: PtyWriteKind,
    ) {
        show_toast(self, pty_write_error_message(error.kind(), kind));
    }
}

fn pty_write_error_message(
    error: std::io::ErrorKind,
    kind: PtyWriteKind,
) -> &'static str {
    let queue_full = error == std::io::ErrorKind::WouldBlock;
    match (kind, queue_full) {
        (PtyWriteKind::Input, true) => "Terminal input was dropped: the queue is full",
        (PtyWriteKind::Input, false) => "Terminal input was dropped: the writer is closed",
        (PtyWriteKind::Reply, true) => "Terminal replies were dropped: the input queue is full",
        (PtyWriteKind::Reply, false) => "Terminal replies were dropped: the writer is closed",
    }
}

pub(super) enum InteractionResetScope {
    ModalOpen,
    TabSwitch,
    FocusLost { keep_tab_drag: bool },
    CursorLeft,
}

impl WindowHost {
    pub(super) fn reset_transient_interaction(
        &mut self,
        scope: InteractionResetScope,
    ) {
        super::mouse::cancel_overlay_mouse_press(&mut self.mouse);
        let close_popups = matches!(
            scope,
            InteractionResetScope::ModalOpen | InteractionResetScope::TabSwitch
        );
        if close_popups {
            self.modals.invalidate_history_lookup();
        }
        if !matches!(scope, InteractionResetScope::CursorLeft) {
            super::selection::stop_selection_drag(&mut self.mouse);
            self.mouse.divider_drag = None;
        }
        if !matches!(scope, InteractionResetScope::ModalOpen) {
            self.mouse.last_motion_position = None;
        }
        self.mouse.wheel.reset();

        let gutter = {
            let mut state = self.render.input_state.lock();
            if close_popups && std::mem::take(&mut self.modals.history_deletion_opening) {
                state.history_deletion = None;
            }
            match scope {
                InteractionResetScope::ModalOpen => {}
                InteractionResetScope::TabSwitch => {
                    self.mouse.last_click_cell = None;
                    self.mouse.last_click_time = None;
                    if self.keyboard.ime_owner.is_some() {
                        state.preedit = None;
                    }
                }
                InteractionResetScope::FocusLost { keep_tab_drag } => {
                    self.keyboard.ime_preedit_active = false;
                    if matches!(
                        self.keyboard.ime_owner,
                        Some(super::ImeOwner::Tab { .. } | super::ImeOwner::PendingTab)
                    ) {
                        self.keyboard.ime_owner = Some(super::ImeOwner::Canceled);
                        state.preedit = None;
                    }
                    if !keep_tab_drag {
                        state.tab_drag = None;
                    }
                    state.hovered_tab_bar_button = None;
                    state.image_hover_pointer = None;
                    state.pointer_in_resize_border = false;
                    state.url_hover_modifiers = super::state::UrlHoverModifiers::default();
                }
                InteractionResetScope::CursorLeft => {
                    self.mouse.position_known = false;
                    state.hovered_tab_bar_button = None;
                    state.image_hover_pointer = None;
                    state.pointer_in_resize_border = false;
                    if let Some(modal) = state.permission_modal.as_mut() {
                        modal.hovered = None;
                    }
                    if let Some(menu) = state.tab_context_menu.as_mut() {
                        menu.hovered_item = None;
                    }
                    if let Some(popup) = state.gutter_popup.as_mut() {
                        popup.hovered_item = None;
                    }
                }
            }
            if close_popups {
                state.tab_context_menu = None;
                state.gutter_popup.take()
            } else {
                None
            }
        };

        if let Some(gutter) = gutter
            && let Some(endpoint) = self.input.endpoints.get(&gutter.view_id)
        {
            super::selection::clear_endpoint_selection(endpoint);
        }
    }
}

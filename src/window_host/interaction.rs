use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use renderer41::PreeditState;
use renderer41::TabContextMenu;
use terminal41::view;
use winit::window::Window;

use super::HistoryConfirmationView;
use super::InputRuntime;
use super::LayoutMetrics;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::ToastView;
use super::WindowHost;
use super::submit_history_mutation;
use crate::renderer::RenderEvent;
use crate::window_host::state::Confirmation;

pub(crate) fn send(
    render: &RenderRuntime,
    ev: RenderEvent,
) {
    let _ = render.event_tx.send(ev);
    render.thread_handle.notify();
}

pub(super) fn layout_snapshot(render: &RenderRuntime) -> LayoutMetrics {
    LayoutMetrics::from(&*render.input_state.lock())
}

pub(crate) fn open_close_window_confirmation(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    if host.modals.permission_modal.is_some()
        || matches!(
            host.modals.confirmation,
            Some(Confirmation::History(_) | Confirmation::Limits(_))
        )
    {
        host.modals.pending_close_confirmation = Some(tabs);
        return;
    }
    // A key queued for a starting tab cannot answer a later confirmation.
    host.cancel_pending_tab_input("Queued input canceled when the close confirmation opened");
    let count = tabs.len();
    host.modals.confirmation = Some(Confirmation::CloseWindow(tabs));
    update_history_confirmation_view(
        host,
        Some(HistoryConfirmationView::new(
            if count == 1 {
                "Close the new terminal session?".to_owned()
            } else {
                format!("Close {count} terminal sessions?")
            },
            "Enter closes this window and its sessions. Escape cancels.".to_owned(),
        )),
    );
}

pub(super) fn review_limits(host: &mut WindowHost) {
    let limits = config41::config().pending_limits;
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
    update_history_confirmation_view(
        host,
        Some(HistoryConfirmationView::new(
            "Discard older history in all windows?".into(),
            format!(
                "Keep {}. Enter applies these limits. Escape cancels.",
                fields.join(", ")
            ),
        )),
    );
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
    update_history_confirmation_view(host, None);
    match confirmation {
        Confirmation::Limits(limits) => {
            if let Some(change) = config41::apply_history_limits(limits) {
                host.render.event_proxy.config_changed(change);
            } else {
                show_toast(host, "History limits changed. Review them again.");
            }
            show_pending_close_confirmation(host);
            super::show_next_permission(host);
        }
        Confirmation::CloseWindow(tabs) => {
            send(&host.render, RenderEvent::CloseWindowConfirmed(tabs))
        }
        Confirmation::History(confirmation) => {
            if matches!(confirmation, super::HistoryConfirmation::DeleteEntries(_)) {
                super::close_history_deletion(host);
            }
            submit_history_mutation(host, confirmation);
            show_pending_close_confirmation(host);
        }
    }
}

pub(crate) fn consent_geometry(
    state: &super::InputState,
    window_size: (u32, u32),
) -> renderer41::card::ConsentGeometry {
    LayoutMetrics::from(state).consent_geometry(window_size)
}

pub(crate) fn cancel_confirmation(host: &mut WindowHost) {
    if matches!(host.modals.confirmation, Some(Confirmation::CloseWindow(_))) {
        send(&host.render, RenderEvent::CloseWindowConfirmationCanceled);
    }
    if matches!(
        host.modals.confirmation,
        Some(Confirmation::History(
            super::HistoryConfirmation::DeleteEntries(_)
        ))
    ) {
        super::close_history_deletion(host);
    }
    host.modals.confirmation = None;
    update_history_confirmation_view(host, None);
    show_pending_close_confirmation(host);
    super::show_next_permission(host);
}

pub(crate) fn show_pending_close_confirmation(host: &mut WindowHost) {
    if let Some(tabs) = host.modals.pending_close_confirmation.take() {
        open_close_window_confirmation(host, tabs);
    }
}

pub(crate) fn window_is_expanded(window: &Window) -> bool {
    window.is_maximized() || window.fullscreen().is_some()
}

pub(crate) fn request_window_grid_size(
    host: &mut WindowHost,
    cols: u32,
    rows: u32,
) {
    let layout = layout_snapshot(&host.render);
    let size = grid_window_pixels(
        (cols, rows),
        (layout.cell_width, layout.cell_height),
        layout.gutter_width,
    );
    host.request_inner_size(size.into());
}

pub(super) fn grid_window_pixels(
    (cols, rows): (u32, u32),
    (cell_width, cell_height): (u32, u32),
    gutter_width: u32,
) -> (u32, u32) {
    (
        cols.saturating_mul(cell_width).saturating_add(gutter_width),
        rows.saturating_mul(cell_height)
            .saturating_add(renderer41::layout::tab_bar_height(cell_height)),
    )
}

pub(crate) fn request_window_size_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    if host.window.as_deref().is_some_and(window_is_expanded) {
        return;
    }
    let Some(endpoint) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    let (cols, rows) = {
        let terminal = endpoint.terminal.lock();
        (
            terminal.viewport().cols,
            view::total_rows(terminal.active(), terminal.viewport()),
        )
    };
    let LayoutMetrics {
        cell_width,
        cell_height,
        gutter_width,
        ..
    } = layout_snapshot(&host.render);
    if !window_fits_grid(
        host.metrics.window_size,
        (cols, rows),
        (cell_width, cell_height),
        gutter_width,
    ) {
        request_window_grid_size(host, cols, rows);
    }
}

fn window_fits_grid(
    (width, height): (u32, u32),
    (cols, rows): (u32, u32),
    (cell_width, cell_height): (u32, u32),
    gutter_width: u32,
) -> bool {
    let content_width = width.saturating_sub(gutter_width);
    let content_height = height.saturating_sub(renderer41::layout::tab_bar_height(cell_height));
    (
        content_width.checked_div(cell_width),
        content_height.checked_div(cell_height),
    ) == (Some(cols), Some(rows))
}

#[cfg(test)]
#[test]
fn switching_tabs_only_resizes_when_the_current_window_does_not_fit_the_grid() {
    let size = (12 + 80 * 8 + 3, 24 + 24 * 16 + 5);
    assert!(window_fits_grid(size, (80, 24), (8, 16), 12));
    assert!(!window_fits_grid(size, (81, 24), (8, 16), 12));
    assert!(!window_fits_grid(size, (80, 23), (8, 16), 12));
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
    pub(super) fn redraw_pointer(&self) {
        redraw_interaction(
            &self.input,
            &self.render,
            &self.startup,
            self.window.as_ref(),
            None,
        );
    }

    pub(super) fn redraw_after_forwarded_key(
        &self,
        snapshot_tab: Option<TabId>,
    ) {
        // Echo wakes the renderer when the terminal publishes it. Only local
        // changes need a frame before then, including for keys with no echo.
        let removed_editor = remove_inactive_editors(&self.input, &self.render);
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
    remove_inactive_editors(input, render);
    redraw_interaction(input, render, startup, window, input.active_tab);
}

fn remove_inactive_editors(
    input: &InputRuntime,
    render: &RenderRuntime,
) -> bool {
    let mut state = render.input_state.lock();
    let views = &mut state.command_editor_views;
    let before = views.len();
    views.retain(|tab_id, _| {
        input
            .endpoints
            .get(tab_id)
            .is_some_and(super::shell_editing_active)
    });
    views.len() != before
}

fn redraw_interaction(
    input: &InputRuntime,
    render: &RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
    snapshot_tab: Option<TabId>,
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

pub(crate) fn update_history_confirmation_view(
    host: &mut WindowHost,
    modal: Option<HistoryConfirmationView>,
) {
    if modal.is_some() {
        host.modals.invalidate_history_lookup();
        super::stop_selection_drag(&mut host.mouse);
    }
    host.render.input_state.lock().history_confirmation = modal;
    host.notify_interaction_changed();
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

pub(in crate::window_host) fn show_pty_write_error(
    host: &mut WindowHost,
    error: std::io::Error,
    kind: PtyWriteKind,
) {
    let queue_full = error.kind() == std::io::ErrorKind::WouldBlock;
    let message = match (kind, queue_full) {
        (PtyWriteKind::Input, true) => "Terminal input was dropped: the queue is full",
        (PtyWriteKind::Input, false) => "Terminal input was dropped: the writer is closed",
        (PtyWriteKind::Reply, true) => "Terminal replies were dropped: the input queue is full",
        (PtyWriteKind::Reply, false) => "Terminal replies were dropped: the writer is closed",
    };
    show_toast(host, message);
}

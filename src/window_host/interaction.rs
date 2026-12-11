use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use config41::keybindings::Keybindings;
use terminal41::view;
use winit::window::Window;

use super::Confirmation;
use super::HistoryConfirmationView;
use super::InputEndpoint;
use super::InputRuntime;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::ToastView;
use super::WindowHost;
use super::submit_history_mutation;
use crate::renderer;
use crate::renderer::PreeditState;
use crate::renderer::RenderEvent;
use crate::renderer::TabContextMenu;
use crate::unpark_thread_if_started;

pub(crate) fn send(
    render: &mut RenderRuntime,
    ev: RenderEvent,
) {
    let _ = render.event_tx.send(ev);
    if let Some(thread) = render.thread_handle.get() {
        thread.unpark();
    }
}

pub(crate) fn active_input_target(input: &mut InputRuntime) -> Option<&mut InputEndpoint> {
    let tab_id = input.active_tab?;
    input.endpoints.get_mut(&tab_id)
}

pub(crate) fn layout_snapshot(render: &RenderRuntime) -> (u32, u32, u32, usize) {
    let state = render.input_state.lock();
    (
        state.cell_width,
        state.cell_height,
        state.gutter_width,
        state.tab_count,
    )
}

pub(crate) fn keybindings(render: &RenderRuntime) -> Keybindings {
    render.input_state.lock().keybindings.clone()
}

pub(crate) fn open_close_window_confirmation(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    if host.modals.permission_modal.is_some()
        || matches!(host.modals.confirmation, Some(Confirmation::History(_)))
    {
        host.modals.pending_close_confirmation = Some(tabs);
        return;
    }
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
        Confirmation::CloseWindow(tabs) => {
            send(&mut host.render, RenderEvent::CloseWindowConfirmed(tabs))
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

pub(super) fn consent_geometry(
    state: &super::InputState,
    (width, height): (u32, u32),
) -> renderer41::card::ConsentGeometry {
    renderer41::card::ConsentGeometry {
        cell: (state.cell_width as f32, state.cell_height as f32),
        surface: (width as f32, height as f32),
        tab_bar_h: if state.tab_count > 0 {
            renderer41::layout::tab_bar_height(state.cell_height) as f32
        } else {
            0.0
        },
    }
}

pub(crate) fn cancel_confirmation(host: &mut WindowHost) {
    if matches!(host.modals.confirmation, Some(Confirmation::CloseWindow(_))) {
        restore_recording_close_tab(host);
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

pub(super) fn restore_recording_close_tab(host: &mut WindowHost) {
    if let Some(tab) = host.modals.recording_close_tab.take() {
        host.input.closing_tabs.remove(&tab);
        if host.input.active_tab.is_none() && host.input.endpoints.contains_key(&tab) {
            super::events::activate_input_tab(host, Some(tab));
        }
    }
}

pub(crate) fn show_pending_close_confirmation(host: &mut WindowHost) {
    if let Some(tabs) = host.modals.pending_close_confirmation.take() {
        open_close_window_confirmation(host, tabs);
    }
}

pub(crate) fn request_window_grid_size(
    host: &mut WindowHost,
    cols: u32,
    rows: u32,
) {
    let (cell_width, cell_height, gutter_width, _) = layout_snapshot(&host.render);
    let width = cols.saturating_mul(cell_width).saturating_add(gutter_width);
    let height = rows
        .saturating_mul(cell_height)
        .saturating_add(renderer41::layout::tab_bar_height(cell_height));
    host.request_inner_size(winit::dpi::PhysicalSize::new(width, height));
}

pub(crate) fn request_window_size_for_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    if host
        .window
        .as_ref()
        .is_some_and(|window| window.is_maximized() || window.fullscreen().is_some())
    {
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
    let (cell_width, cell_height, gutter_width, _) = layout_snapshot(&host.render);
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
    host: &mut WindowHost,
    preedit: Option<PreeditState>,
) {
    host.render.input_state.lock().preedit = preedit;
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

pub(crate) fn update_hovered_tab_bar_button(
    render: &RenderRuntime,
    hovered_button: Option<renderer::TabBarHover>,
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
    popup: Option<renderer::GutterPopup>,
) {
    render.input_state.lock().gutter_popup = popup;
}

pub(crate) fn notify_interaction_changed(
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    render
        .input_state
        .lock()
        .command_editor_views
        .retain(|tab_id, _| {
            input
                .endpoints
                .get(tab_id)
                .is_some_and(super::shell_editing_active)
        });
    publish_active_input_snapshot(input);
    if let Some(thread) = render.thread_handle.get() {
        thread.unpark();
    }
    if startup.presenter.is_some()
        && let Some(window) = window
    {
        window.request_redraw();
    }
}

pub(crate) fn publish_active_input_snapshot(input: &InputRuntime) {
    let Some(tab_id) = input.active_tab else {
        return;
    };
    let Some(target) = input.endpoints.get(&tab_id) else {
        return;
    };
    unpark_thread_if_started(&target.terminal_thread);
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
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

pub(crate) fn update_toast_view(
    host: &mut WindowHost,
    toast: Option<ToastView>,
) {
    host.render.input_state.lock().toast = toast;
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

pub(crate) fn show_toast(
    host: &mut WindowHost,
    text: impl Into<String>,
) {
    host.modals.toast_deadline = Some(Instant::now() + Duration::from_secs(2));
    update_toast_view(host, Some(ToastView { text: text.into() }));
}

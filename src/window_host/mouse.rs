mod wheel;

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use clip41::ClipboardKind;
use config41::keybindings::Action;
use renderer41::GutterCopyAction;
use renderer41::GutterMenuAction;
use renderer41::GutterPopupLayout;
use renderer41::GutterPopupText;
use renderer41::TabMenuAction;
use renderer41::TabMenuLayout;
use renderer41::build_tab_bar_layout;
use terminal41::HostInput;
use terminal41::HostMouse;
use terminal41::MouseButton as TermMouseButton;
use terminal41::MouseEventKind;
use terminal41::MouseModifiers;
use terminal41::PasteMode;
use terminal41::apply_host_input;
use terminal41::host;
use terminal41::prompt::CommandBlockCommand;
use terminal41::prompt::CommandTextSource;
use terminal41::prompt::command_block_view_for_screen_row;
use terminal41::prompt::rerun_text_for_prompt;
use terminal41::selection::SelectionMode;
use terminal41::selection::extend_document_selection;
use terminal41::selection::extend_rendered_selection;
use terminal41::selection::start_document_selection;
use terminal41::selection::start_rendered_selection;
use terminal41::view;
pub(crate) use wheel::WheelScroll;
pub(crate) use wheel::handle_mouse_wheel;
use winit::event::MouseButton;
use winit::keyboard::ModifiersState;
#[cfg(not(target_os = "macos"))]
use winit::window::ResizeDirection;

use super::InputEndpoint;
use super::InputRuntime;
use super::InputState;
use super::KeyboardRuntime;
use super::LocalPasteDestination;
use super::ModalInput;
use super::MouseReportPosition;
use super::MouseRuntime;
use super::PermissionDecision;
use super::PermissionRequest;
use super::PopupRerunPasteTarget;
use super::RenderRuntime;
use super::TabDrag;
use super::TabId;
use super::WindowButton;
use super::WindowHost;
use super::WindowMetrics;
use super::active_input_target;
use super::clear_command_editor_selection_for_tab;
use super::command_editor_config;
use super::command_editor_mouse_paste_kind;
use super::command_editor_settings_for_view;
use super::command_editor_view_open_for_input_tab;
use super::copy_active_selection_to_clipboard;
use super::extend_selection_to_mouse;
use super::input::emit_popup_rerun_paste;
use super::insert_command_editor_paste;
use super::keyboard::show_pty_input_error;
use super::layout_snapshot;
use super::paste::EditorPasteOutcome;
use super::paste::PasteTerminalState;
use super::refresh_selection_autoscroll_direction;
use super::request_permission;
use super::send;
use super::settle_permission_modal;
use super::show_toast;
use super::stop_selection_drag;
use super::update_gutter_popup;
use super::update_hovered_tab_bar_button;
use super::update_permission_hover;
use super::update_tab_context_menu;
use crate::app::WindowLifecycleEvent;
use crate::renderer;
use crate::renderer::PermissionChoice;
use crate::renderer::RenderEvent;
use crate::renderer::TabContextMenu;
use crate::renderer::TabReorderDestination;

/// Maximum time between clicks that still count as part of a sequence.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

pub(crate) fn handle_cursor_moved(
    host: &mut WindowHost,
    x: f64,
    y: f64,
    over_another_bar: bool,
) {
    host.mouse.pos = (x, y);
    host.mouse.position_known = true;
    if let Some(owner) = super::modal_input_owner(host) {
        host.mouse.last_motion_position = None;
        update_pointer_for_hit(host, None);
        if owner == ModalInput::Permission {
            update_permission_hover(
                host,
                permission_button_at(&host.render, &host.metrics, x, y).map(|(choice, _)| choice),
            );
        }
        return;
    }
    let (tab_drag, image_hover_changed) = {
        let mut state = host.render.input_state.lock();
        let old_tooltip = state.tooltip_pointer();
        state.image_hover_pointer = Some((x as f32, y as f32));
        (
            state.tab_drag,
            state.image_tooltips_possible && old_tooltip != state.tooltip_pointer(),
        )
    };
    let hit = pointer_hit_at(host);
    let hovered_button = if tab_drag.is_none() && !matches!(hit, PointerHit::Popup(_)) {
        tab_bar_hover_at(&host.mouse, &host.render, &host.metrics)
    } else {
        None
    };
    let tab_hover_changed = update_hovered_tab_bar_button(&host.render, hovered_button);

    let menu_hover_changed = {
        let mut state = host.render.input_state.lock();
        let mut changed = false;
        if let Some(menu) = state.tab_context_menu.as_mut() {
            let hovered_item = match hit {
                PointerHit::Popup(PopupHit::Tab(_, _, idx)) => Some(idx),
                _ => None,
            };
            changed |= menu.hovered_item != hovered_item;
            menu.hovered_item = hovered_item;
        }
        if let Some(popup) = state.gutter_popup.as_mut() {
            let hovered_item = match hit {
                PointerHit::Popup(PopupHit::Gutter(_, idx)) => Some(idx),
                _ => None,
            };
            changed |= popup.hovered_item != hovered_item;
            popup.hovered_item = hovered_item;
        }
        changed
    };
    let hover_changed = tab_hover_changed || menu_hover_changed || image_hover_changed;

    if matches!(hit, PointerHit::Popup(_)) {
        host.mouse.last_motion_position = None;
        if hover_changed {
            host.redraw_pointer();
        }
        return;
    }

    if tab_drag.is_some() {
        let in_bar = !over_another_bar && tab_drop_in_bar(host, (x, y));
        update_tab_drag(host, in_bar);
        if in_bar && let Some(w) = &host.window {
            w.set_cursor(winit::window::CursorIcon::Grabbing);
        }
        host.redraw_pointer();
        return;
    }

    update_pointer_for_hit(host, Some(hit));

    if !active_mouse_tab_is_presented(host) {
        host.mouse.last_motion_position = None;
        if hover_changed {
            host.redraw_pointer();
        }
        return;
    }

    let over_status = matches!(hit, PointerHit::Status);
    if over_status {
        refresh_selection_autoscroll_direction(host);
    }

    if !over_status && host.mouse.left_drag_active && extend_selection_to_mouse(host) {
        host.mouse.selection_drag_moved = true;
        refresh_selection_autoscroll_direction(host);
        host.notify_interaction_changed();
        return;
    }

    if hover_changed {
        host.redraw_pointer();
    }

    if over_status || matches!(hit, PointerHit::Find(_)) {
        host.mouse.last_motion_position = None;
        return;
    }

    if let Some((pos, motion_position)) = app_mouse_motion_at(host, (x, y)) {
        if host.mouse.last_motion_position == Some(motion_position) {
            return;
        }
        let buttons = &host.mouse.mouse_buttons;
        let press = [
            (MouseButton::Left, buttons.left),
            (MouseButton::Middle, buttons.middle),
            (MouseButton::Right, buttons.right),
        ]
        .into_iter()
        .find_map(|(button, held)| {
            let press = host.mouse.reported_presses.get(&button)?;
            (held && Some(press.tab) == host.input.active_tab && !press.delivery.input.discarded())
                .then_some((button, press.delivery.clone()))
        });
        let button = press
            .as_ref()
            .and_then(|(button, _)| terminal_mouse_button(*button))
            .unwrap_or(TermMouseButton::None);
        let Some(tab) = host.input.active_tab else {
            return;
        };
        let sent = send_reported_mouse_button(
            host,
            tab,
            button,
            MouseEventKind::Motion,
            pos,
            press.as_ref().map(|(_, delivery)| delivery),
            None,
        );
        if sent.is_some()
            && let Some((button, _)) = press
            && let Some(press) = host.mouse.reported_presses.get_mut(&button)
        {
            press.last_position = pos;
        }
        host.mouse.last_motion_position = sent.map(|_| motion_position);
        return;
    }

    host.mouse.last_motion_position = None;
}

pub(crate) fn right_click_command_editor(host: &mut WindowHost) -> bool {
    let Some(tab_id) = host.input.active_tab else {
        return false;
    };
    if copy_active_selection_to_clipboard(host, tab_id, ClipboardKind::Clipboard, true, true)
        .is_some()
    {
        return true;
    }
    super::request_editor_paste(host, tab_id, ClipboardKind::Clipboard)
}

pub(crate) fn paste_command_editor_selection(
    host: &mut WindowHost,
    kind: ClipboardKind,
) -> bool {
    let Some(tab_id) = host.input.active_tab else {
        return false;
    };
    super::request_editor_paste(host, tab_id, kind)
}

fn permission_button_at(
    render: &RenderRuntime,
    metrics: &WindowMetrics,
    x: f64,
    y: f64,
) -> Option<(PermissionChoice, renderer41::card::ConsentGeometry)> {
    let state = render.input_state.lock();
    let geometry = super::interaction::consent_geometry(&state, metrics.window_size);
    state
        .permission_modal
        .as_ref()?
        .button_at(geometry, (x as f32, y as f32), Instant::now())
        .map(|choice| (choice, geometry))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MouseHandling {
    Handled,
    Unhandled,
}

pub(crate) fn handle_mouse_input(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
    over_another_bar: bool,
) {
    if pressed && !host.mouse.position_known {
        return;
    }
    if !pressed {
        host.mouse.mouse_buttons.set(button, false);
        if let Some(press) = host.mouse.reported_presses.remove(&button) {
            let position = if host.mouse.position_known
                && host.input.active_tab == Some(press.tab)
                && active_mouse_tab_is_presented(host)
                && search_bar_tab_at_pointer(host).is_none()
            {
                app_mouse_report_position_at(host, host.mouse.pos.0, host.mouse.pos.1)
                    .unwrap_or(press.last_position)
            } else {
                press.last_position
            };
            if let Some(button) = terminal_mouse_button(button) {
                send_reported_mouse_button(
                    host,
                    press.tab,
                    button,
                    MouseEventKind::Release,
                    position,
                    Some(&press.delivery),
                    Some(press.release),
                );
            }
            return;
        }
    }
    if let Some(owner) = super::modal_input_owner(host) {
        stop_selection_drag(&mut host.mouse);
        #[cfg(not(target_os = "macos"))]
        if handle_window_resize(host, pressed, button) {
            return;
        }
        if !pressed && button == MouseButton::Left {
            let drag = host.render.input_state.lock().tab_drag.take();
            if drag.is_some() {
                finish_tab_drag(host);
            }
        }
        handle_modal_mouse_input(host, owner, pressed, button);
        return;
    }
    host.mouse.palette_pressed_row = None;
    if pressed && update_hovered_tab_bar_button(&host.render, None) {
        host.notify_interaction_changed();
    }
    if !pressed && button == MouseButton::Left {
        let drag = host.render.input_state.lock().tab_drag.take();
        if let Some(drag) = drag {
            finish_tab_drag(host);
            if over_another_bar || !tab_drop_in_bar(host, host.mouse.pos) {
                host.render
                    .event_proxy
                    .send_lifecycle_event(WindowLifecycleEvent::DropTab(
                        drag.tab_id,
                        host.mouse.pos,
                    ));
            }
            return;
        }
    }
    let Some(term_button) = terminal_mouse_button(button) else {
        return;
    };
    // Popups can cover the tab bar in short windows. Give their visible rows
    // priority over the chrome and keep them usable while the next tab loads.
    let popup_hit = if pressed {
        popup_hit_at(
            &host.render.input_state.lock(),
            &host.metrics,
            host.mouse.pos,
        )
    } else {
        None
    };
    if let Some(hit) = popup_hit {
        host.mouse.mouse_buttons.set(button, true);
        handle_popup_mouse_input(host, true, button, PointerHit::Popup(hit));
        return;
    }
    #[cfg(not(target_os = "macos"))]
    if handle_window_resize(host, pressed, button) {
        return;
    }
    host.mouse.mouse_buttons.set(button, pressed);

    if handle_window_mouse_input(host, pressed, button) == MouseHandling::Handled
        || handle_tab_bar_mouse_input(host, pressed, button) == MouseHandling::Handled
    {
        return;
    }
    let terminal_ready = !pressed || active_mouse_tab_is_presented(host);
    let hit = if terminal_ready {
        pointer_hit_at(host)
    } else {
        PointerHit::Other
    };
    if handle_popup_mouse_input(host, pressed, button, hit) == MouseHandling::Handled
        || !terminal_ready
        || handle_search_mouse_input(host, pressed, button, hit) == MouseHandling::Handled
        || matches!(hit, PointerHit::Status) && pressed
    {
        return;
    }
    if pressed {
        host.mouse.last_motion_position = None;
    }
    if finish_mouse_selection(host, pressed, button) == MouseHandling::Handled
        || (pressed
            && report_mouse_press_to_app(host, button, term_button) == MouseHandling::Handled)
        || handle_editor_mouse_input(host, pressed, button) == MouseHandling::Handled
    {
        return;
    }
    handle_terminal_mouse_input(host, pressed, button);
}

fn active_mouse_tab_is_presented(host: &WindowHost) -> bool {
    let presented = host.render.input_state.lock().last_presented_tab;
    if host.input.active_tab == presented {
        return true;
    }
    if let Some(window) = &host.window {
        window.request_redraw();
    }
    host.window.is_none() && presented.is_none()
}

fn terminal_mouse_button(button: MouseButton) -> Option<TermMouseButton> {
    match button {
        MouseButton::Left => Some(TermMouseButton::Left),
        MouseButton::Middle => Some(TermMouseButton::Middle),
        MouseButton::Right => Some(TermMouseButton::Right),
        _ => None,
    }
}

pub(crate) fn release_tab_mouse_buttons(
    host: &mut WindowHost,
    tab: TabId,
) {
    for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
        if host
            .mouse
            .reported_presses
            .get(&button)
            .is_some_and(|press| press.tab == tab)
        {
            let press = host.mouse.reported_presses.remove(&button).unwrap();
            host.mouse.mouse_buttons.set(button, false);
            if let Some(button) = terminal_mouse_button(button) {
                send_reported_mouse_button(
                    host,
                    tab,
                    button,
                    MouseEventKind::Release,
                    press.last_position,
                    Some(&press.delivery),
                    Some(press.release),
                );
            }
        }
    }
    host.mouse.last_motion_position = None;
}

fn handle_modal_mouse_input(
    host: &mut WindowHost,
    owner: ModalInput,
    pressed: bool,
    button: MouseButton,
) {
    if owner == ModalInput::Permission && host.modals.permission_modal.is_some() {
        if button == MouseButton::Left {
            let button = permission_button_at(
                &host.render,
                &host.metrics,
                host.mouse.pos.0,
                host.mouse.pos.1,
            );
            let focused = super::permissions::permission_input_focused(host);
            let modal = host.modals.permission_modal.as_mut().unwrap();
            if pressed {
                modal.pressed = button.filter(|_| focused);
            } else if let Some((choice, _)) = modal
                .pressed
                .take()
                .filter(|pressed| focused && Some(*pressed) == button)
            {
                match choice {
                    PermissionChoice::Allow => {
                        settle_permission_modal(host, PermissionDecision::Allow)
                    }
                    PermissionChoice::Deny => {
                        settle_permission_modal(host, PermissionDecision::Deny)
                    }
                    PermissionChoice::Previous => {
                        super::permissions::navigate_permission_modal(host, false)
                    }
                    PermissionChoice::Next => {
                        super::permissions::navigate_permission_modal(host, true)
                    }
                }
            }
        }
    } else if owner == ModalInput::WindowPicker {
        super::handle_window_picker_mouse(host, pressed, button);
    } else if owner == ModalInput::CommandPalette && button == MouseButton::Left {
        let tab = {
            let mut state = host.render.input_state.lock();
            let cell = (state.cell_width as f32, state.cell_height as f32);
            let size = host.metrics.window_size;
            let bar_height = renderer41::layout::tab_bar_height(state.cell_height) as f32;
            let hit = state.command_palette.as_mut().and_then(|palette| {
                let row = renderer41::overlay::command_palette_row_at(
                    &palette.render_view(),
                    cell,
                    (size.0 as f32, size.1 as f32),
                    bar_height,
                    (host.mouse.pos.0 as f32, host.mouse.pos.1 as f32),
                )?;
                Some((palette, row))
            });
            if pressed {
                host.mouse.palette_pressed_row = hit
                    .zip(host.input.active_tab)
                    .map(|((palette, row), tab)| palette.press_row(row, tab));
                None
            } else {
                let press = host.mouse.palette_pressed_row.take();
                hit.zip(press).and_then(|((palette, row), press)| {
                    palette.release_row(row, press, host.input.active_tab)
                })
            }
        };
        if let Some(tab_id) = tab {
            super::handle_command_palette_key(
                host,
                tab_id,
                &winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter),
                winit::keyboard::ModifiersState::empty(),
            );
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn handle_window_resize(
    host: &WindowHost,
    pressed: bool,
    button: MouseButton,
) -> bool {
    host.window.as_ref().is_some_and(|window| {
        try_window_resize(
            pressed,
            button,
            host.mouse.pos,
            host.metrics.window_size,
            |direction| {
                !super::window_is_expanded(window) && window.drag_resize_window(direction).is_ok()
            },
        )
    })
}

#[cfg(not(target_os = "macos"))]
fn try_window_resize(
    pressed: bool,
    button: MouseButton,
    position: (f64, f64),
    size: (u32, u32),
    start: impl FnOnce(ResizeDirection) -> bool,
) -> bool {
    pressed && button == MouseButton::Left && resize_direction_at(position, size).is_some_and(start)
}

fn toggle_maximize(host: &WindowHost) {
    let Some(window) = &host.window else { return };
    if window.fullscreen().is_some() {
        window.set_fullscreen(None);
    } else {
        window.set_maximized(!window.is_maximized());
    }
}

fn handle_window_mouse_input(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) -> MouseHandling {
    if pressed
        && button == MouseButton::Left
        && let Some(btn) = window_button_at(&host.mouse, &host.render, &host.metrics)
    {
        match btn {
            WindowButton::Close => send(&mut host.render, RenderEvent::Action(Action::CloseWindow)),
            WindowButton::Maximize => toggle_maximize(host),
            WindowButton::Minimize => {
                if let Some(w) = &host.window {
                    w.set_minimized(true);
                }
            }
        }
        return MouseHandling::Handled;
    }
    MouseHandling::Unhandled
}

fn handle_tab_bar_mouse_input(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) -> MouseHandling {
    if pressed
        && button == MouseButton::Left
        && is_on_new_tab_button(&host.mouse, &host.render, &host.metrics)
    {
        close_gutter_popup(&host.render, &mut host.input);
        update_tab_context_menu(&host.render, None);
        super::actions::open_tab_in_current_directory(host);
        host.notify_interaction_changed();
        return MouseHandling::Handled;
    }

    if pressed
        && button == MouseButton::Left
        && (is_in_titlebar_drag_region(&host.mouse, &host.render, &host.metrics)
            || is_in_tab_bar(&host.mouse, &host.render))
    {
        if is_in_titlebar_drag_region(&host.mouse, &host.render, &host.metrics) {
            let now = Instant::now();
            let double_click = host
                .mouse
                .last_titlebar_click
                .is_some_and(|(time, (x, y))| {
                    let (current_x, current_y) = host.mouse.pos;
                    now.duration_since(time) <= MULTI_CLICK_WINDOW
                        && (x - current_x).hypot(y - current_y) <= 4.0
                });
            if double_click {
                toggle_maximize(host);
            } else if let Some(w) = &host.window
                && w.fullscreen().is_none()
            {
                let _ = w.drag_window();
            }
            host.mouse.last_titlebar_click = (!double_click).then_some((now, host.mouse.pos));
        }
        if is_in_tab_bar(&host.mouse, &host.render) {
            close_gutter_popup(&host.render, &mut host.input);
            update_tab_context_menu(&host.render, None);
            if let Some((tab_id, left)) = tab_at_mouse(&host.mouse, &host.render, &host.metrics) {
                host.render.input_state.lock().tab_drag = Some(TabDrag {
                    tab_id,
                    grab_offset: host.mouse.pos.0 as f32 - left,
                    left,
                    in_bar: true,
                });
                super::events::select_input_tab(host, tab_id);
            }
            host.notify_interaction_changed();
        }
        return MouseHandling::Handled;
    }

    if pressed && button == MouseButton::Middle && is_in_tab_bar(&host.mouse, &host.render) {
        close_gutter_popup(&host.render, &mut host.input);
        update_tab_context_menu(&host.render, None);
        if let Some((tab_id, _)) = tab_at_mouse(&host.mouse, &host.render, &host.metrics) {
            super::events::request_close_tab(host, tab_id);
        }
        host.notify_interaction_changed();
        return MouseHandling::Handled;
    }

    if pressed && button == MouseButton::Right && is_in_tab_bar(&host.mouse, &host.render) {
        let has_menu = host.render.input_state.lock().tab_context_menu.is_some();
        if has_menu {
            update_tab_context_menu(&host.render, None);
            if let Some(w) = &host.window {
                let pos = winit::dpi::PhysicalPosition::new(
                    host.mouse.pos.0 as i32,
                    host.mouse.pos.1 as i32,
                );
                w.show_window_menu(pos);
            }
        } else if let Some((tab_id, _)) = tab_at_mouse(&host.mouse, &host.render, &host.metrics) {
            close_gutter_popup(&host.render, &mut host.input);
            update_tab_context_menu(
                &host.render,
                Some(TabContextMenu {
                    tab_id,
                    x: host.mouse.pos.0 as f32,
                    hovered_item: None,
                }),
            );
        }
        host.notify_interaction_changed();
        return MouseHandling::Handled;
    }
    MouseHandling::Unhandled
}

fn handle_popup_mouse_input(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
    hit: PointerHit,
) -> MouseHandling {
    if !pressed {
        return MouseHandling::Unhandled;
    }
    let left_press = button == MouseButton::Left;
    if let PointerHit::Popup(hit) = hit {
        if left_press {
            match hit {
                PopupHit::Tab(action, tab_id, _) => {
                    update_tab_context_menu(&host.render, None);
                    execute_tab_menu_action(host, action, tab_id);
                    host.notify_interaction_changed();
                }
                PopupHit::Gutter(action, _) if active_mouse_tab_is_presented(host) => {
                    execute_popup_action(host, action);
                }
                PopupHit::Gutter(..) => {}
            }
        }
        return MouseHandling::Handled;
    }

    let (tab_open, gutter_open) = {
        let mut state = host.render.input_state.lock();
        (
            state.tab_context_menu.take().is_some(),
            state.gutter_popup.is_some(),
        )
    };
    let in_gutter = left_press && matches!(hit, PointerHit::Gutter);
    let opened = in_gutter && open_gutter_popup(host);
    let dismiss_gutter = gutter_open && (left_press || button == MouseButton::Middle) && !opened;
    if dismiss_gutter {
        close_gutter_popup(&host.render, &mut host.input);
    }
    if tab_open || dismiss_gutter || opened {
        host.notify_interaction_changed();
    }
    if in_gutter || dismiss_gutter || tab_open {
        MouseHandling::Handled
    } else {
        MouseHandling::Unhandled
    }
}

fn handle_search_mouse_input(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
    hit: PointerHit,
) -> MouseHandling {
    let PointerHit::Find(tab_id) = hit else {
        return MouseHandling::Unhandled;
    };
    if pressed {
        let kind = match button {
            MouseButton::Right => Some(ClipboardKind::Clipboard),
            MouseButton::Middle => Some(ClipboardKind::Primary),
            _ => None,
        };
        if let Some(kind) = kind
            && host
                .input
                .endpoints
                .get(&tab_id)
                .is_some_and(|target| target.terminal.lock().search().is_active())
        {
            super::request_local_paste(host, tab_id, kind, LocalPasteDestination::Search);
        }
    } else if button == MouseButton::Left && host.mouse.left_drag_active {
        return MouseHandling::Unhandled;
    }
    MouseHandling::Handled
}

fn search_bar_tab_at_pointer(host: &WindowHost) -> Option<TabId> {
    let tab_id = host.input.active_tab?;
    let target = host.input.endpoints.get(&tab_id)?;
    let presented_rows = target
        .route
        .presented_scene()
        .as_ref()
        .filter(|scene| scene.snapshot.search_active)
        .map(|scene| scene.snapshot.total_rows);
    if presented_rows.is_some_and(|rows| search_bar_contains_pointer(host, rows)) {
        return Some(tab_id);
    }
    let terminal = target.terminal.lock();
    (!terminal_scene_is_frozen(target, &terminal)
        && terminal.search().is_active()
        && search_bar_contains_pointer(
            host,
            view::total_rows(terminal.active(), terminal.viewport()),
        ))
    .then_some(tab_id)
}

fn search_bar_contains_pointer(
    host: &WindowHost,
    rows: u32,
) -> bool {
    let (_, cell_h, _, tab_count) = layout_snapshot(&host.render);
    let tab_bar = if tab_count > 0 {
        renderer41::layout::tab_bar_height(cell_h)
    } else {
        0
    };
    let available_h = host.metrics.window_size.1.saturating_sub(tab_bar);
    let pitch = renderer41::layout::terminal_cell_pitch(available_h, cell_h, rows, true);
    let bounds = renderer41::overlay::search_bar_y(rows, pitch, tab_bar as f32);
    (0.0..f64::from(host.metrics.window_size.0)).contains(&host.mouse.pos.0)
        && (f64::from(bounds.start)..f64::from(bounds.end)).contains(&host.mouse.pos.1)
}

fn handle_editor_mouse_input(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) -> MouseHandling {
    let command_editor_open = {
        let state = host.render.input_state.lock();
        command_editor_view_open_for_input_tab(&state, host.input.active_tab)
    };
    if let Some(kind) = command_editor_mouse_paste_kind(command_editor_open, pressed, button) {
        let handled = match kind {
            ClipboardKind::Clipboard => right_click_command_editor(host),
            ClipboardKind::Primary => paste_command_editor_selection(host, ClipboardKind::Primary),
        };
        if handled {
            host.notify_interaction_changed();
            return MouseHandling::Handled;
        }
    }
    MouseHandling::Unhandled
}

fn finish_mouse_selection(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) -> MouseHandling {
    if !pressed && button == MouseButton::Left && host.mouse.left_drag_active {
        stop_selection_drag(&mut host.mouse);
        if let Some(target) = active_input_target(&mut host.input) {
            let mut terminal = target.terminal.lock();
            let (presented, captured) = target.route.with_presentation(|presented, selection| {
                let captured = selection.clone();
                if captured
                    .as_ref()
                    .is_some_and(|selection| selection.text().is_none())
                {
                    selection.take();
                }
                (presented.cloned(), captured)
            });
            let text = if let Some(selection) = captured.as_ref() {
                selection.text().map(str::to_owned)
            } else {
                super::selection::captured_or_live_text(target, &terminal, presented)
            };
            if let Some(text) = text {
                terminal.clipboard.set_primary_selection(text);
            } else {
                terminal.clear_selection();
            }
        }
        host.notify_interaction_changed();
        return MouseHandling::Handled;
    }
    MouseHandling::Unhandled
}

fn report_mouse_press_to_app(
    host: &mut WindowHost,
    button: MouseButton,
    term_button: TermMouseButton,
) -> MouseHandling {
    let Some(tab) = host.input.active_tab else {
        return MouseHandling::Unhandled;
    };
    let layout = layout_snapshot(&host.render);
    let Some(target) = host.input.endpoints.get_mut(&tab) else {
        return MouseHandling::Unhandled;
    };
    let pos = {
        let terminal = target.terminal.lock();
        if effective_mouse_modifiers(&host.keyboard).shift_key()
            && !terminal.modes.reports_shift_mouse()
        {
            return MouseHandling::Unhandled;
        }
        let tracking = host::mouse_tracking_enabled(terminal.modes.mouse_tracking);
        if mouse_report_scene(target, &terminal).blocks_local_input(tracking) {
            // A click intended for the application must not turn into a local
            // paste.
            return MouseHandling::Handled;
        }
        if !tracking {
            return MouseHandling::Unhandled;
        }
        mouse_report_position_on_live_scene(
            target,
            &terminal,
            layout,
            host.metrics.window_size.1,
            host.mouse.pos,
        )
    };
    let Some(pos) = pos else {
        return MouseHandling::Unhandled;
    };
    // A release can also cross a DEC locator filter. Reserve space for
    // both reports, including ten-digit pixel coordinates and page numbers.
    const MAX_MOUSE_REPORT_BYTES: usize = 88;
    let release = match target.writer.reserve_write(MAX_MOUSE_REPORT_BYTES) {
        Ok(release) => release,
        Err(error) => {
            show_pty_input_error(host, error);
            return MouseHandling::Handled;
        }
    };
    if let Some(delivery) = send_reported_mouse_button(
        host,
        tab,
        term_button,
        MouseEventKind::Press,
        pos,
        None,
        None,
    ) {
        host.mouse.reported_presses.insert(
            button,
            super::ReportedMousePress {
                tab,
                last_position: pos,
                delivery,
                release,
            },
        );
    }
    MouseHandling::Handled
}

fn send_reported_mouse_button(
    host: &mut WindowHost,
    tab: TabId,
    button: TermMouseButton,
    kind: MouseEventKind,
    pos: MouseReportPosition,
    delivery: Option<&super::MouseDelivery>,
    reservation: Option<pty_pipe41::WriteReservation>,
) -> Option<super::MouseDelivery> {
    let mods = mouse_modifiers(&host.keyboard);
    let target = host.input.endpoints.get_mut(&tab)?;
    let input = HostInput::Mouse(HostMouse {
        kind,
        button,
        col: pos.col,
        row: pos.row,
        pixel_x: pos.pixel_x,
        pixel_y: pos.pixel_y,
        mods,
    });
    let (bytes, locator, pointer_changed) = {
        let mut terminal = target.terminal.lock();
        // The parser can switch screens between hit testing and encoding.
        if kind != MouseEventKind::Release
            && matches!(
                mouse_report_scene(target, &terminal),
                MouseReportScene::Stale { .. }
            )
        {
            return None;
        }
        // A silent locator press must never generate an xterm drag or
        // release if the application switches protocols while held.
        let locator = matches!(
            terminal.modes.mouse_tracking,
            terminal41::MouseTracking::Locator { .. }
        );
        if delivery.is_some_and(|press| press.locator != locator) {
            return None;
        }
        let before = terminal.modes.pointer;
        let bytes = apply_host_input(&mut terminal, input).host_bytes;
        (bytes, locator, before != terminal.modes.pointer)
    };
    // A one-shot locator can finish without another mouse motion. Refresh
    // after dropping the terminal lock, even if writing the report fails.
    if pointer_changed && host.input.active_tab == Some(tab) {
        update_pointer(host);
    }
    if bytes.is_empty() {
        host.notify_interaction_changed();
        // DECSLE can select releases without presses. Keep routing this
        // button to its original tab even when the press wrote no bytes.
        return (locator && kind == MouseEventKind::Press).then_some(super::MouseDelivery {
            locator,
            input: Default::default(),
        });
    }
    let target = host.input.endpoints.get_mut(&tab)?;
    let sent = if let Some(delivery) = delivery {
        let result = if let Some(reservation) = reservation {
            target
                .writer
                .write_reserved_followup(&delivery.input, reservation, &bytes)
        } else {
            target.writer.write_followup(&delivery.input, &bytes, true)
        };
        result.map(|_| delivery.input.clone())
    } else {
        super::shell_editing::write_shell_handoff(target, |writer| writer.write_tracked(&bytes))
    };
    let sent = match sent {
        Ok(delivery) => delivery,
        Err(error) => {
            show_pty_input_error(host, error);
            return None;
        }
    };
    target.terminal_thread.notify();
    host.notify_interaction_changed();
    Some(super::MouseDelivery {
        locator,
        input: sent,
    })
}

struct SelectionClick {
    cell: (u32, u32),
    count: u32,
}

impl SelectionClick {
    fn at(
        mouse: &MouseRuntime,
        cell: (u32, u32),
    ) -> Self {
        Self {
            cell,
            count: next_click_count(mouse, cell),
        }
    }

    fn mode(&self) -> SelectionMode {
        match self.count {
            2 => SelectionMode::Word,
            3 => SelectionMode::Line,
            _ => SelectionMode::Char,
        }
    }
}

enum SelectionGesture {
    Start(SelectionClick),
    Extend,
}

enum SelectionSurface {
    Live,
    Captured,
}

fn begin_selection_drag(
    host: &mut WindowHost,
    tab_id: TabId,
    gesture: SelectionGesture,
    surface: SelectionSurface,
) {
    let extended = matches!(gesture, SelectionGesture::Extend);
    if let SelectionGesture::Start(click) = gesture {
        host.mouse.click_count = click.count;
        host.mouse.last_click_cell = Some(click.cell);
        host.mouse.last_click_time = Some(Instant::now());
    }
    clear_command_editor_selection_for_tab(host, tab_id);
    host.mouse.left_drag_active = true;
    host.mouse.selection_drag_moved = extended;
    match surface {
        SelectionSurface::Live => {
            refresh_selection_autoscroll_direction(host);
        }
        SelectionSurface::Captured => super::clear_selection_autoscroll(&mut host.mouse),
    }
    host.notify_interaction_changed();
}

pub(super) fn handle_terminal_mouse_input(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) {
    if pressed && status_line_at_pointer(host, host.mouse.pos.1) {
        return;
    }
    match (button, pressed) {
        (MouseButton::Left, true) => {
            let Some(tab_id) = host.input.active_tab else {
                return;
            };
            let (col, viewport_row) = cell_at(host, host.mouse.pos.0, host.mouse.pos.1);
            let Some(target) = host.input.endpoints.get(&tab_id) else {
                return;
            };
            let mut terminal = target.terminal.lock();
            let frozen = terminal_output_is_synchronized(target, &terminal);
            let last_presented_tab = host.render.input_state.lock().last_presented_tab;
            let modifiers = effective_mouse_modifiers(&host.keyboard);
            let shift = modifiers.shift_key();
            let press = target.route.with_presentation(|presented, captured| {
                if host.window.is_some()
                    && (last_presented_tab != Some(tab_id) || presented.is_none())
                {
                    return SelectionPress::AwaitingFrame;
                }
                if frozen
                    || presented.is_some_and(|scene| {
                        scene.is_synchronized()
                            || !terminal.matches_render_snapshot(&scene.snapshot)
                    })
                    || shift && captured.is_some()
                {
                    let gesture = presented.and_then(|scene| {
                        capture_mouse_press(host, &terminal, &scene.snapshot, captured, shift)
                    });
                    return SelectionPress::Captured(gesture);
                }
                captured.take();
                SelectionPress::Live(presented.map(|scene| scene.snapshot.clone()))
            });
            let snapshot = match press {
                SelectionPress::AwaitingFrame => {
                    if let Some(window) = &host.window {
                        window.request_redraw();
                    }
                    return;
                }
                SelectionPress::Captured(gesture) => {
                    if let Some(gesture) = gesture {
                        terminal.clear_selection();
                        drop(terminal);
                        begin_selection_drag(host, tab_id, gesture, SelectionSurface::Captured);
                    }
                    return;
                }
                SelectionPress::Live(snapshot) => snapshot,
            };
            let prompt = sticky_prompt_at_pointer(target, &terminal, viewport_row);
            if modifiers.control_key() {
                let link = if let Some(prompt) = &prompt {
                    view::hyperlink_in_row(&prompt.row, &terminal.hyperlinks, col)
                } else {
                    view::rendered_hyperlink_at(
                        terminal.active(),
                        terminal.viewport(),
                        &terminal.hyperlinks,
                        terminal.on_alt_screen(),
                        viewport_row,
                        col,
                    )
                };
                if let Some(url) = link.map(str::to_owned) {
                    drop(terminal);
                    if url.split_once("://").is_some_and(|(scheme, rest)| {
                        !rest.is_empty()
                            && (scheme.eq_ignore_ascii_case("https")
                                || scheme.eq_ignore_ascii_case("http"))
                    }) {
                        request_permission(host, tab_id, PermissionRequest::OpenLink(url));
                    }
                    return;
                }
            }
            if shift
                && let Some(selection) =
                    extend_mouse_selection(target, &terminal, (col, viewport_row), true)
            {
                terminal.set_selection(Some(selection));
                host.mouse.live_drag_anchor = snapshot.and_then(|snapshot| {
                    terminal41::selection::CapturedSelection::from_live(snapshot, &terminal)
                });
                drop(terminal);
                begin_selection_drag(
                    host,
                    tab_id,
                    SelectionGesture::Extend,
                    SelectionSurface::Live,
                );
                return;
            }
            let click = SelectionClick::at(&host.mouse, (col, viewport_row));
            let mode = click.mode();
            let selection = if let Some(prompt) = prompt {
                start_document_selection(terminal.active(), prompt.rendered_row, col, mode)
            } else {
                start_rendered_selection(
                    terminal.active(),
                    terminal.viewport(),
                    terminal.on_alt_screen(),
                    col,
                    viewport_row,
                    mode,
                )
            };
            host.mouse.live_drag_anchor =
                snapshot
                    .filter(|_| selection.is_some())
                    .and_then(|snapshot| {
                        let (col, _, row) = captured_selection_cell(host, &snapshot)?;
                        terminal41::selection::CapturedSelection::start(snapshot, row, col, mode)
                    });
            terminal.set_selection(selection);
            drop(terminal);
            begin_selection_drag(
                host,
                tab_id,
                SelectionGesture::Start(click),
                SelectionSurface::Live,
            );
        }
        (MouseButton::Left, false) => {}
        (MouseButton::Middle, true) => {
            if let Some(tab_id) = host.input.active_tab {
                super::request_local_paste(
                    host,
                    tab_id,
                    ClipboardKind::Primary,
                    LocalPasteDestination::Terminal,
                );
            }
        }
        (MouseButton::Right, true) => {
            if let Some(tab_id) = host.input.active_tab
                && copy_active_selection_to_clipboard(
                    host,
                    tab_id,
                    ClipboardKind::Clipboard,
                    true,
                    false,
                )
                .is_none()
            {
                super::request_local_paste(
                    host,
                    tab_id,
                    ClipboardKind::Clipboard,
                    LocalPasteDestination::Terminal,
                );
            }
            host.notify_interaction_changed();
        }
        _ => {}
    }
}

enum SelectionPress {
    AwaitingFrame,
    Captured(Option<SelectionGesture>),
    Live(Option<Arc<terminal41::TermSnapshot>>),
}

pub(super) fn terminal_scene_is_frozen(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
) -> bool {
    target
        .route
        .presented_scene()
        .as_ref()
        .is_some_and(crate::session::PresentedTerminalScene::is_synchronized)
        || terminal_output_is_synchronized(target, terminal)
}

pub(super) fn terminal_output_is_synchronized(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
) -> bool {
    terminal41::host::synchronized_update_active(terminal.modes.synchronized_update_since)
        || target
            .snapshot_output
            .lock()
            .output_buffer()
            .synchronized_update_active
}

fn capture_mouse_press(
    host: &WindowHost,
    terminal: &terminal41::Terminal,
    snapshot: &Arc<terminal41::TermSnapshot>,
    captured: &mut Option<Arc<terminal41::selection::CapturedSelection>>,
    shift: bool,
) -> Option<SelectionGesture> {
    use terminal41::selection::CapturedSelection;

    let (col, display_row, row) = captured_selection_cell(host, snapshot)?;
    let extended = if shift {
        captured
            .as_ref()
            .and_then(|selection| selection.extend(snapshot.clone(), row, col, true))
            .or_else(|| {
                CapturedSelection::from_live(snapshot.clone(), terminal)?.extend(
                    snapshot.clone(),
                    row,
                    col,
                    true,
                )
            })
    } else {
        None
    };
    let (selection, gesture) = if let Some(selection) = extended {
        (selection, SelectionGesture::Extend)
    } else {
        let click = SelectionClick::at(&host.mouse, (col, display_row));
        let selection = CapturedSelection::start(snapshot.clone(), row, col, click.mode())?;
        (selection, SelectionGesture::Start(click))
    };
    *captured = Some(Arc::new(selection));
    Some(gesture)
}

pub(super) fn captured_selection_cell(
    host: &WindowHost,
    snapshot: &terminal41::TermSnapshot,
) -> Option<(u32, u32, u32)> {
    let (cell_w, cell_h, gutter, tab_count) = layout_snapshot(&host.render);
    let tab_bar = if tab_count > 0 {
        renderer41::layout::tab_bar_height(cell_h)
    } else {
        0
    };
    let pitch = renderer41::layout::FrameLayout::snapshot_row_pitch(
        cell_h,
        tab_count > 0,
        host.metrics.window_size.1,
        snapshot,
    );
    let (x, y) = host.mouse.pos;
    let terminal_bottom = f64::from(tab_bar) + f64::from(pitch) * f64::from(snapshot.viewport_rows);
    if status_line_contains_y(snapshot.status_line_row, tab_bar, pitch, y)
        || !host.mouse.left_drag_active && y >= terminal_bottom
    {
        return None;
    }
    let (left, pitch_x) = renderer41::layout::terminal_columns(
        cell_w,
        gutter,
        snapshot.viewport_cols,
        snapshot.on_alt_screen,
    );
    let col =
        font_grid_pixel((x as u32).saturating_sub(left), pitch_x, cell_w.max(1)) / cell_w.max(1);
    let row = (((y.max(0.0) as u32).saturating_sub(tab_bar) as f32 + 0.5) / pitch) as u32;
    let col = col.min(snapshot.viewport_cols.saturating_sub(1));
    let display_row = row.min(snapshot.viewport_rows.saturating_sub(1));
    let offset = renderer41::layout::terminal_block_y_offset_rows(&snapshot.rows, snapshot);
    let row = snapshot.rows.iter().find(|row| {
        row.screen_row < snapshot.viewport_rows
            && renderer41::layout::snapshot_display_row(row.screen_row, snapshot, offset)
                == display_row
    })?;
    Some((col, display_row, row.screen_row))
}

fn sticky_prompt_at_pointer<'a>(
    target: &InputEndpoint,
    terminal: &'a terminal41::Terminal,
    viewport_row: u32,
) -> Option<view::StickyPrompt<'a>> {
    if viewport_row != 0 || terminal.on_alt_screen() || terminal.viewport().rows <= 1 {
        return None;
    }
    let snapshot = target.snapshot_output.lock();
    let snapshot = snapshot.output_buffer();
    if !renderer41::frame_state::sticky_prompt_can_cover_top_row(snapshot) {
        return None;
    }
    view::sticky_prompt_above_view(
        terminal.active(),
        terminal.viewport(),
        snapshot.viewport_rows,
    )
}

pub(crate) fn extend_mouse_selection(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    (col, row): (u32, u32),
    restart_at_start: bool,
) -> Option<terminal41::selection::Selection> {
    let selection = terminal.selection()?;
    let restarted;
    let selection = if restart_at_start {
        restarted = selection.restart_at_ordered_start();
        &restarted
    } else {
        selection
    };
    if let Some(prompt) = sticky_prompt_at_pointer(target, terminal, row) {
        extend_document_selection(selection, terminal.active(), prompt.rendered_row, col)
    } else {
        extend_rendered_selection(
            selection,
            terminal.active(),
            terminal.viewport(),
            terminal.on_alt_screen(),
            col,
            row,
        )
    }
}

pub(crate) fn execute_tab_menu_action(
    host: &mut WindowHost,
    action: TabMenuAction,
    tab_id: TabId,
) {
    match action {
        TabMenuAction::NewTab => {
            super::events::open_input_tab_from(host, tab_id);
        }
        TabMenuAction::CloseTab => super::events::request_close_tab(host, tab_id),
        TabMenuAction::CloseOtherTabs => {
            super::events::request_close_other_tabs(host, tab_id);
        }
        TabMenuAction::MoveTabToNewWindow => {
            host.render
                .event_proxy
                .send_lifecycle_event(WindowLifecycleEvent::MoveTab(
                    tab_id,
                    super::TabDestination::NewWindow(None),
                ));
        }
    }
}

pub(crate) fn close_gutter_popup(
    render: &RenderRuntime,
    input: &mut InputRuntime,
) {
    let popup = render.input_state.lock().gutter_popup.take();
    if let Some(popup) = popup
        && let Some(target) = input.endpoints.get_mut(&popup.tab_id)
    {
        let mut terminal = target.terminal.lock();
        terminal.clear_selection();
        target.route.take_captured_selection();
    }
}

fn format_duration(d: Duration) -> String {
    let seconds = d.as_secs();
    if seconds == 0 {
        return format!("{:.0}ms", d.as_secs_f64() * 1000.0);
    }
    if seconds < 60 {
        return format!("{:.1}s", d.as_secs_f64());
    }

    let seconds = seconds + u64::from(seconds < 3600 && d.subsec_millis() >= 500);
    let minutes = seconds / 60;
    if minutes < 60 {
        format!("{minutes}m {}s", seconds % 60)
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

fn open_gutter_popup(host: &mut WindowHost) -> bool {
    let Some(tab_id) = host.input.active_tab else {
        return false;
    };
    let layout = layout_snapshot(&host.render);
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return false;
    };
    let mut guard = target.terminal.lock();
    let terminal = &mut *guard;
    if terminal_scene_is_frozen(target, terminal) {
        return false;
    }
    // Command text is read from the live terminal, so only use a row that
    // belongs to the frame the user clicked.
    let presented = target.route.presented_scene();
    let state = host.render.input_state.lock();
    let frame_missing =
        host.window.is_some() && (state.last_presented_tab != Some(tab_id) || presented.is_none());
    let previous_popup_tab = state.gutter_popup.as_ref().map(|popup| popup.tab_id);
    drop(state);
    let frame_stale = presented
        .as_ref()
        .is_some_and(|scene| !terminal.matches_render_snapshot(&scene.snapshot));
    if frame_missing || frame_stale {
        if let Some(window) = &host.window {
            window.request_redraw();
        }
        return false;
    }
    let screen_row =
        terminal_mouse_position(terminal, layout, host.metrics.window_size.1, host.mouse.pos).row;
    let Some(block) = command_block_view_for_screen_row(
        terminal.active(),
        terminal.viewport(),
        screen_row,
        &terminal.metadata.command_metas,
    ) else {
        return false;
    };
    drop(presented);
    target.route.take_captured_selection();
    if previous_popup_tab == Some(tab_id) {
        terminal.clear_selection();
    }
    terminal.select_command_for_prompt(block.prompt);
    let duration_text = block.duration.map(format_duration);
    let rerun = rerun_text_for_prompt(
        block.prompt,
        &terminal.metadata.command_metas,
        terminal.active(),
    );
    drop(guard);
    if previous_popup_tab.is_some_and(|previous| previous != tab_id) {
        close_gutter_popup(&host.render, &mut host.input);
    }
    clear_command_editor_selection_for_tab(host, tab_id);
    update_gutter_popup(
        &host.render,
        Some(renderer::GutterPopup {
            tab_id,
            text: Arc::new(GutterPopupText {
                rerun,
                command: block.command,
                command_and_output: block.command_and_output,
                output: block.output,
            }),
            anchor_x: host.mouse.pos.0.max(0.0) as f32,
            anchor_y: host.mouse.pos.1.max(0.0) as f32,
            duration_text,
            hovered_item: None,
        }),
    );
    true
}

fn prepare_popup_rerun(
    host: &mut WindowHost,
    tab_id: TabId,
) -> Option<PasteTerminalState> {
    let target = host.input.endpoints.get_mut(&tab_id)?;
    let mut terminal = target.terminal.lock();
    let state = PasteTerminalState::capture(&terminal, target);
    terminal.clear_selection();
    target.route.take_captured_selection();
    Some(state)
}

fn popup_copy_command_text(command: CommandBlockCommand) -> String {
    match command.source {
        CommandTextSource::Observed => command.text.trim().to_owned(),
        CommandTextSource::UntrustedMetadata => command.text,
    }
}

fn popup_rerun_paste(
    text: String,
    editor_available: bool,
    bracketed_paste_enabled: bool,
) -> Option<(String, PopupRerunPasteTarget)> {
    if editor_available {
        return Some((text, PopupRerunPasteTarget::Editor));
    }

    if bracketed_paste_enabled {
        return Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Bracketed)));
    }

    if text.contains(char::is_control) {
        return None;
    }

    Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Terminal)))
}

fn execute_popup_action(
    host: &mut WindowHost,
    action: GutterMenuAction,
) {
    let popup = host.render.input_state.lock().gutter_popup.take();
    let Some(popup) = popup else {
        return;
    };
    let tab_id = popup.tab_id;
    if host.input.active_tab != Some(tab_id) {
        return;
    }
    let text = &popup.text;
    match action {
        GutterMenuAction::Rerun => {
            let Some(expected) = prepare_popup_rerun(host, tab_id) else {
                return;
            };
            let Some(cmd) = text.rerun.clone() else {
                host.notify_interaction_changed();
                return;
            };
            let config = command_editor_config(&host.render);
            let editor_available =
                command_editor_settings_for_view(host, tab_id, &config).is_some();
            if let Some((text, target)) =
                popup_rerun_paste(cmd, editor_available, expected.bracketed())
            {
                match target {
                    PopupRerunPasteTarget::Editor => {
                        let message =
                            match insert_command_editor_paste(host, tab_id, text, Some(expected)) {
                                Ok(EditorPasteOutcome::Applied) => {
                                    "Pasted command into editor; review before Enter"
                                }
                                Ok(EditorPasteOutcome::Queued) => {
                                    "Command paste queued; wait for the prompt before pressing \
                                     Enter"
                                }
                                Err(error) => error,
                            };
                        show_toast(host, message);
                    }
                    PopupRerunPasteTarget::Terminal(mode) => {
                        let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
                            return;
                        };
                        let message = match emit_popup_rerun_paste(target, expected, &text, mode) {
                            Ok(()) => "Pasted command; review before Enter",
                            Err(error) => error,
                        };
                        show_toast(host, message);
                    }
                }
            } else {
                show_toast(
                    host,
                    "Rerun needs bracketed paste or the editor for commands with control \
                     characters. Use Copy Command instead.",
                );
            }
        }
        GutterMenuAction::Copy(copy) => {
            let proxy = host.render.event_proxy.clone();
            let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
                return;
            };
            let accepted = {
                let terminal = target.terminal.lock();
                let screen = terminal.active();
                let text = match copy {
                    GutterCopyAction::Command => text.command.clone().map(popup_copy_command_text),
                    GutterCopyAction::CommandAndOutput => text.command_and_output.clone(),
                    GutterCopyAction::Output => text.output.clone(),
                };
                let clear = terminal.selection().cloned().and_then(|selection| {
                    let text = terminal41::selection::selection_text(Some(&selection), screen)?;
                    Some((
                        super::selection::CopySelection::Terminal {
                            selection,
                            revision: terminal.selection_revision(),
                        },
                        text,
                    ))
                });
                text.is_some_and(|text| {
                    terminal.clipboard.write_text_async(
                        vec![ClipboardKind::Clipboard],
                        text,
                        move |outcome| {
                            proxy.send_tab_event(
                                tab_id,
                                super::TabMessage::SelectionCopied { outcome, clear },
                            )
                        },
                    )
                })
            };
            if !accepted {
                show_toast(host, "Could not copy the command block");
            }
        }
    }
    host.notify_interaction_changed();
}

pub(crate) fn mouse_modifiers(keyboard: &KeyboardRuntime) -> MouseModifiers {
    let modifiers = effective_mouse_modifiers(keyboard);
    MouseModifiers {
        shift: modifiers.shift_key(),
        alt: modifiers.alt_key(),
        ctrl: modifiers.control_key(),
    }
}

pub(crate) fn effective_mouse_modifiers(keyboard: &KeyboardRuntime) -> ModifiersState {
    keyboard.modifiers | keyboard.physical_modifiers.modifiers()
}

pub(crate) fn next_click_count(
    mouse: &MouseRuntime,
    cell: (u32, u32),
) -> u32 {
    let within_window = mouse
        .last_click_time
        .is_some_and(|t| t.elapsed() <= MULTI_CLICK_WINDOW);
    let same_cell = mouse.last_click_cell == Some(cell);
    if within_window && same_cell && mouse.click_count < 3 {
        mouse.click_count + 1
    } else {
        1
    }
}

pub(crate) fn cell_at(
    host: &mut WindowHost,
    x: f64,
    y: f64,
) -> (u32, u32) {
    let pos = mouse_report_position_at(host, x, y);
    (pos.col, pos.row)
}

pub(crate) fn mouse_report_position_at(
    host: &mut WindowHost,
    x: f64,
    y: f64,
) -> MouseReportPosition {
    let layout = layout_snapshot(&host.render);
    let Some(target) = active_input_target(&mut host.input) else {
        return MouseReportPosition {
            col: 0,
            row: 0,
            pixel_x: 0,
            pixel_y: 0,
        };
    };
    let terminal = target.terminal.lock();
    terminal_mouse_position(&terminal, layout, host.metrics.window_size.1, (x, y))
}

/// Mouse protocols use the integer cell dimensions reported to the terminal.
fn font_grid_pixel(
    pixel: u32,
    pitch: f32,
    nominal: u32,
) -> u32 {
    ((pixel as f64 + 0.5) * f64::from(nominal) / f64::from(pitch)) as u32
}

fn mouse_report_position_from_pixels(
    raw_x: u32,
    raw_y: u32,
    cell_w: u32,
    cell_h: u32,
    (gutter_w, pitch_x): (u32, f32),
    cols: u32,
    rows: u32,
    terminal_row_offset: u32,
    pitch_y: f32,
) -> MouseReportPosition {
    let cell_w = cell_w.max(1);
    let cell_h = cell_h.max(1);
    let cols = cols.max(1);
    let rows = rows.max(1);
    let tab_bar = renderer41::layout::tab_bar_height(cell_h);
    let pixel_x = font_grid_pixel(raw_x.saturating_sub(gutter_w), pitch_x, cell_w)
        .min(cols.saturating_mul(cell_w).saturating_sub(1));
    let pixel_y = font_grid_pixel(raw_y.saturating_sub(tab_bar), pitch_y, cell_h)
        .saturating_add(terminal_row_offset.saturating_mul(cell_h))
        .min(rows.saturating_mul(cell_h).saturating_sub(1));

    MouseReportPosition {
        col: (pixel_x / cell_w).min(cols.saturating_sub(1)),
        row: (pixel_y / cell_h).min(rows.saturating_sub(1)),
        pixel_x,
        pixel_y,
    }
}

fn terminal_mouse_position(
    terminal: &terminal41::Terminal,
    (cell_w, cell_h, gutter_w, _): (u32, u32, u32, usize),
    window_height: u32,
    (x, y): (f64, f64),
) -> MouseReportPosition {
    let (left, pitch_x) = renderer41::layout::terminal_columns(
        cell_w,
        gutter_w,
        terminal.viewport().cols,
        terminal.on_alt_screen(),
    );
    mouse_report_position_from_pixels(
        x.max(0.0) as u32,
        y.max(0.0) as u32,
        cell_w,
        cell_h,
        (left, pitch_x),
        terminal.viewport().cols.max(1),
        terminal.viewport().rows.max(1),
        0,
        terminal_cell_pitch(terminal, cell_h, window_height),
    )
}

pub(crate) fn terminal_cell_pitch(
    terminal: &terminal41::Terminal,
    cell_h: u32,
    window_height: u32,
) -> f32 {
    renderer41::layout::terminal_cell_pitch(
        window_height.saturating_sub(renderer41::layout::tab_bar_height(cell_h)),
        cell_h,
        terminal41::view::total_rows(terminal.active(), terminal.viewport()),
        terminal.search().is_active(),
    )
}

pub(crate) fn app_mouse_report_position_at(
    host: &mut WindowHost,
    x: f64,
    y: f64,
) -> Option<MouseReportPosition> {
    if status_line_at_pointer(host, y) {
        return None;
    }
    let layout = layout_snapshot(&host.render);
    let window_height = host.metrics.window_size.1;
    let target = active_input_target(&mut host.input)?;
    let terminal = target.terminal.lock();
    app_mouse_report_position_for_target(target, &terminal, layout, window_height, (x, y))
}

fn app_mouse_report_position_for_target(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    layout: (u32, u32, u32, usize),
    window_height: u32,
    position: (f64, f64),
) -> Option<MouseReportPosition> {
    if matches!(
        mouse_report_scene(target, terminal),
        MouseReportScene::Stale { .. }
    ) {
        return None;
    }
    mouse_report_position_on_live_scene(target, terminal, layout, window_height, position)
}

fn mouse_report_position_on_live_scene(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    (cell_w, cell_h, gutter_w, _): (u32, u32, u32, usize),
    window_height: u32,
    (x, y): (f64, f64),
) -> Option<MouseReportPosition> {
    let tab_bar = renderer41::layout::tab_bar_height(cell_h);
    let available_h = window_height.saturating_sub(tab_bar);
    let pitch = terminal_cell_pitch(terminal, cell_h, window_height);
    let viewport = terminal.viewport();
    let (left, pitch_x) = renderer41::layout::terminal_columns(
        cell_w,
        gutter_w,
        viewport.cols,
        terminal.on_alt_screen(),
    );
    if !(f64::from(left)..f64::from(gutter_w.saturating_add(cell_w.saturating_mul(viewport.cols))))
        .contains(&x)
        || !(f64::from(tab_bar)
            ..f64::from(tab_bar)
                + (f64::from(viewport.rows) * f64::from(pitch)).min(f64::from(available_h)))
            .contains(&y)
    {
        return None;
    }
    let pos = mouse_report_position_from_pixels(
        x as u32,
        y as u32,
        cell_w,
        cell_h,
        (left, pitch_x),
        viewport.cols,
        viewport.rows,
        0,
        pitch,
    );
    let report_pos = app_mouse_report_position_for_terminal(terminal, pos, cell_h)?;
    if sticky_prompt_at_pointer(target, terminal, pos.row).is_some() {
        return None;
    }
    Some(report_pos)
}

enum MouseReportScene {
    Current,
    Stale { displayed_tracking: bool },
}

impl MouseReportScene {
    fn blocks_local_input(
        &self,
        live_tracking: bool,
    ) -> bool {
        matches!(self, Self::Stale { displayed_tracking } if live_tracking || *displayed_tracking)
    }
}

fn mouse_report_scene(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
) -> MouseReportScene {
    // Tracking can change before a new frame is presented, even outside
    // synchronized output.
    let presented = target.route.presented_scene();
    let Some(scene) = presented.as_ref() else {
        drop(presented);
        return if terminal_scene_is_frozen(target, terminal) {
            MouseReportScene::Stale {
                displayed_tracking: false,
            }
        } else {
            MouseReportScene::Current
        };
    };
    let snapshot = &scene.snapshot;
    let viewport = terminal.viewport();
    if snapshot.on_alt_screen == terminal.on_alt_screen()
        && snapshot.mouse_tracking == terminal.modes.mouse_tracking
        && snapshot.viewport_cols == viewport.cols
        && snapshot.viewport_rows == viewport.rows
        && snapshot.viewport_offset == view::viewport_offset(terminal.active())
        && snapshot.total_rows == view::total_rows(terminal.active(), viewport)
        && snapshot.search_active == terminal.search().is_active()
    {
        MouseReportScene::Current
    } else {
        MouseReportScene::Stale {
            displayed_tracking: host::mouse_tracking_enabled(snapshot.mouse_tracking),
        }
    }
}

pub(crate) fn app_mouse_report_position_for_terminal(
    terminal: &terminal41::Terminal,
    pos: MouseReportPosition,
    cell_h: u32,
) -> Option<MouseReportPosition> {
    let row = terminal.host_mouse_row_at_viewport_row(pos.row)?;
    let cell_h = cell_h.max(1);
    let pixel_y = row
        .saturating_mul(cell_h)
        .saturating_add(pos.pixel_y % cell_h)
        .min(
            terminal
                .viewport()
                .rows
                .max(1)
                .saturating_mul(cell_h)
                .saturating_sub(1),
        );
    Some(MouseReportPosition {
        row,
        pixel_y,
        ..pos
    })
}

fn app_mouse_motion_at(
    host: &mut WindowHost,
    position: (f64, f64),
) -> Option<(MouseReportPosition, (u32, u32))> {
    let layout = layout_snapshot(&host.render);
    let window_height = host.metrics.window_size.1;
    let is_shift = effective_mouse_modifiers(&host.keyboard).shift_key();
    let target = active_input_target(&mut host.input)?;
    let terminal = target.terminal.lock();
    let reports_mouse = if is_shift {
        terminal.modes.reports_shift_mouse()
    } else {
        host::mouse_tracking_enabled(terminal.modes.mouse_tracking)
    };
    if !reports_mouse {
        return None;
    }
    let pos =
        app_mouse_report_position_for_target(target, &terminal, layout, window_height, position)?;
    let pixel_reporting = match terminal.modes.mouse_tracking {
        terminal41::MouseTracking::Locator { pixels, .. } => pixels,
        _ => terminal.modes.mouse_encoding == terminal41::MouseEncoding::SgrPixels,
    };
    let key = if pixel_reporting {
        (pos.pixel_x, pos.pixel_y)
    } else {
        (pos.col, pos.row)
    };
    Some((pos, key))
}

pub(crate) fn is_in_tab_bar(
    mouse: &MouseRuntime,
    render: &RenderRuntime,
) -> bool {
    mouse_in_tab_bar(mouse, &render.input_state.lock())
}

fn mouse_in_tab_bar(
    mouse: &MouseRuntime,
    state: &InputState,
) -> bool {
    let cell_height = state
        .presented_tab_bar
        .as_ref()
        .map_or(state.cell_height, |bar| bar.cell_height);
    (mouse.pos.1.max(0.0) as u32) < renderer41::layout::tab_bar_height(cell_height)
}

pub(crate) fn window_button_at(
    mouse: &MouseRuntime,
    render: &RenderRuntime,
    metrics: &WindowMetrics,
) -> Option<WindowButton> {
    match tab_bar_hover_at(mouse, render, metrics) {
        Some(renderer::TabBarHover::Minimize) => Some(WindowButton::Minimize),
        Some(renderer::TabBarHover::Maximize) => Some(WindowButton::Maximize),
        Some(renderer::TabBarHover::Close) => Some(WindowButton::Close),
        _ => None,
    }
}

pub(crate) fn tab_at_mouse(
    mouse: &MouseRuntime,
    render: &RenderRuntime,
    metrics: &WindowMetrics,
) -> Option<(TabId, f32)> {
    let state = render.input_state.lock();
    if !mouse_in_tab_bar(mouse, &state) {
        return None;
    }
    let mx = mouse.pos.0.max(0.0) as f32;
    let layout = tab_bar_input_layout(&state, metrics);
    let idx = layout
        .tabs
        .iter()
        .position(|tab| mx >= tab.x && mx < tab.x + tab.width)?;
    let tab_id = if let Some(bar) = &state.presented_tab_bar {
        // The dragged tab can overlap another slot. Wait for the settled bar.
        if bar.has_dragged_tab {
            return None;
        }
        bar.slots[idx]?
    } else {
        *state.tab_order.get(idx)?
    };
    state
        .tab_order
        .contains(&tab_id)
        .then_some((tab_id, layout.tabs[idx].x))
}

pub(crate) fn tab_drag_target_at_x(
    current_idx: usize,
    drag_left: f32,
    tab_count: usize,
    surface_width: f32,
    cell_width: f32,
) -> Option<usize> {
    let layout = build_tab_bar_layout(tab_count, surface_width, cell_width);
    let current = layout.tabs.get(current_idx)?;
    if current.width <= 0.0 {
        return None;
    }

    let center_x = drag_left + current.width * 0.5;
    Some(
        layout
            .tabs
            .iter()
            .position(|tab| center_x < tab.x + tab.width)
            .unwrap_or(tab_count - 1),
    )
}

fn update_tab_drag(
    host: &mut WindowHost,
    in_bar: bool,
) {
    let (tab_id, destination) = {
        let mut state = host.render.input_state.lock();
        let Some(drag) = &mut state.tab_drag else {
            return;
        };
        drag.in_bar = in_bar;
        if !in_bar {
            return;
        }
        drag.left = host.mouse.pos.0 as f32 - drag.grab_offset;
        let drag = *drag;
        let Some(from_idx) = state
            .tab_order
            .iter()
            .position(|tab_id| *tab_id == drag.tab_id)
        else {
            state.tab_drag = None;
            return;
        };
        let Some(to_idx) = tab_drag_target_at_x(
            from_idx,
            drag.left,
            state.tab_order.len(),
            host.metrics.window_size.0 as f32,
            state.cell_width as f32,
        ) else {
            return;
        };
        let anchor = state.tab_order[to_idx];
        let destination = match to_idx.cmp(&from_idx) {
            std::cmp::Ordering::Less => TabReorderDestination::Before(anchor),
            std::cmp::Ordering::Greater => TabReorderDestination::After(anchor),
            std::cmp::Ordering::Equal => return,
        };
        renderer::move_tab(&mut state.tab_order, from_idx, to_idx);
        (drag.tab_id, destination)
    };
    renderer::reorder_tab(&mut host.startup.tabs, |tab| tab.id, tab_id, destination);
    send(
        &mut host.render,
        RenderEvent::ReorderTab {
            tab_id,
            destination,
        },
    );
}

pub(crate) fn finish_tab_drag(host: &mut WindowHost) {
    host.render.input_state.lock().tab_drag = None;
    host.mouse.mouse_buttons.set(MouseButton::Left, false);
    update_pointer(host);
    host.notify_interaction_changed();
}

pub(crate) fn tab_drop_in_bar(
    host: &WindowHost,
    (x, y): (f64, f64),
) -> bool {
    let (_, cell_h, _, _) = layout_snapshot(&host.render);
    (0.0..f64::from(host.metrics.window_size.0)).contains(&x)
        && (0.0..f64::from(renderer41::layout::tab_bar_height(cell_h))).contains(&y)
}

pub(crate) fn tab_drop_before(
    host: &WindowHost,
    dragged: TabId,
    x: f64,
) -> Option<TabId> {
    let state = host.render.input_state.lock();
    let mut other_tabs = state.tab_order.iter().copied().filter(|id| *id != dragged);
    let index = renderer41::paint::tab_drop_slot_index(
        other_tabs.clone().count(),
        host.metrics.window_size.0 as f32,
        state.cell_width as f32,
        x as f32,
    );
    other_tabs.nth(index)
}

pub(crate) fn is_on_new_tab_button(
    mouse: &MouseRuntime,
    render: &RenderRuntime,
    metrics: &WindowMetrics,
) -> bool {
    matches!(
        tab_bar_hover_at(mouse, render, metrics),
        Some(renderer::TabBarHover::NewTab)
    )
}

pub(crate) fn is_in_titlebar_drag_region(
    mouse: &MouseRuntime,
    render: &RenderRuntime,
    metrics: &WindowMetrics,
) -> bool {
    let state = render.input_state.lock();
    mouse_in_tab_bar(mouse, &state)
        && !state
            .presented_tab_bar
            .as_ref()
            .is_some_and(|bar| bar.has_dragged_tab)
        && tab_bar_input_layout(&state, metrics)
            .hover_at(mouse.pos.0 as f32)
            .is_none()
}

pub(crate) fn tab_bar_hover_at(
    mouse: &MouseRuntime,
    render: &RenderRuntime,
    metrics: &WindowMetrics,
) -> Option<renderer::TabBarHover> {
    let state = render.input_state.lock();
    if mouse.pos.1 < 0.0 || !mouse_in_tab_bar(mouse, &state) {
        return None;
    }
    tab_bar_input_layout(&state, metrics).hover_at(mouse.pos.0 as f32)
}

fn tab_bar_input_layout(
    state: &InputState,
    metrics: &WindowMetrics,
) -> renderer41::TabBarLayout {
    let (count, width, cell_width) = state.presented_tab_bar.as_ref().map_or(
        (state.tab_count, metrics.window_size.0, state.cell_width),
        |bar| (bar.slots.len(), bar.surface_width, bar.cell_width),
    );
    build_tab_bar_layout(count, width as f32, cell_width as f32)
}

#[cfg(not(target_os = "macos"))]
fn resize_direction_at(
    (x, y): (f64, f64),
    (width, height): (u32, u32),
) -> Option<ResizeDirection> {
    const BORDER: f64 = 5.0;
    let left = x < BORDER;
    let right = x >= f64::from(width) - BORDER;
    let top = y < BORDER;
    let bottom = y >= f64::from(height) - BORDER;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(ResizeDirection::NorthWest),
        (_, true, true, _) => Some(ResizeDirection::NorthEast),
        (true, _, _, true) => Some(ResizeDirection::SouthWest),
        (_, true, _, true) => Some(ResizeDirection::SouthEast),
        (true, _, _, _) => Some(ResizeDirection::West),
        (_, true, _, _) => Some(ResizeDirection::East),
        (_, _, true, _) => Some(ResizeDirection::North),
        (_, _, _, true) => Some(ResizeDirection::South),
        _ => None,
    }
}

pub(super) fn update_pointer(host: &WindowHost) {
    let hit = super::modal_input_owner(host)
        .is_none()
        .then(|| pointer_hit_at(host));
    update_pointer_for_hit(host, hit);
}

fn update_pointer_for_hit(
    host: &WindowHost,
    hit: Option<PointerHit>,
) {
    #[cfg(target_os = "macos")]
    let direction: Option<winit::window::ResizeDirection> = None;
    #[cfg(not(target_os = "macos"))]
    let direction = host
        .window
        .as_ref()
        .filter(|window| !super::window_is_expanded(window))
        .and_then(|_| resize_direction_at(host.mouse.pos, host.metrics.window_size));
    let icon = if let Some(direction) = direction {
        direction.into()
    } else if matches!(hit, Some(PointerHit::Other))
        && !is_in_tab_bar(&host.mouse, &host.render)
        && let Some(tab) = host.input.active_tab
        && let Some(target) = host.input.endpoints.get(&tab)
    {
        target.terminal.lock().modes.pointer
    } else {
        winit::window::CursorIcon::Default
    };
    #[cfg(test)]
    host.mouse.last_cursor.set(Some(icon));
    if let Some(window) = &host.window {
        window.set_cursor(icon);
    }
}

#[derive(Clone, Copy)]
enum PointerHit {
    Popup(PopupHit),
    Find(TabId),
    Status,
    Gutter,
    Other,
}

fn pointer_hit_at(host: &WindowHost) -> PointerHit {
    let pos = host.mouse.pos;
    let gutter_width = {
        let state = host.render.input_state.lock();
        if let Some(hit) = popup_hit_at(&state, &host.metrics, pos) {
            return PointerHit::Popup(hit);
        }
        state.gutter_width
    };
    if let Some(tab_id) = search_bar_tab_at_pointer(host) {
        PointerHit::Find(tab_id)
    } else if status_line_at_pointer(host, pos.1) {
        PointerHit::Status
    } else if (0.0..f64::from(gutter_width.min(host.metrics.window_size.0))).contains(&pos.0)
        && (0.0..f64::from(host.metrics.window_size.1)).contains(&pos.1)
        && !displayed_alt_screen(host)
    {
        PointerHit::Gutter
    } else {
        PointerHit::Other
    }
}

fn displayed_alt_screen(host: &WindowHost) -> bool {
    let Some(target) = host
        .input
        .active_tab
        .and_then(|tab| host.input.endpoints.get(&tab))
    else {
        return false;
    };
    if let Some(scene) = target.route.presented_scene().as_ref() {
        return scene.snapshot.on_alt_screen;
    }
    target.terminal.lock().on_alt_screen()
}

pub(super) fn status_line_at_pointer(
    host: &WindowHost,
    y: f64,
) -> bool {
    let Some(target) = host
        .input
        .active_tab
        .and_then(|tab| host.input.endpoints.get(&tab))
    else {
        return false;
    };
    let (_, cell_h, _, tab_count) = layout_snapshot(&host.render);
    let tab_bar = if tab_count > 0 {
        renderer41::layout::tab_bar_height(cell_h)
    } else {
        0
    };
    let window_height = host.metrics.window_size.1;
    if let Some(scene) = target.route.presented_scene().as_ref() {
        let snapshot = &scene.snapshot;
        let pitch = renderer41::layout::FrameLayout::snapshot_row_pitch(
            cell_h,
            tab_count > 0,
            window_height,
            snapshot,
        );
        return status_line_contains_y(snapshot.status_line_row, tab_bar, pitch, y);
    }
    let terminal = target.terminal.lock();
    let row = view::status_line_visible(terminal.active()).then_some(terminal.viewport().rows);
    let pitch = renderer41::layout::terminal_cell_pitch(
        window_height.saturating_sub(tab_bar),
        cell_h,
        view::total_rows(terminal.active(), terminal.viewport()),
        terminal.search().is_active(),
    );
    status_line_contains_y(row, tab_bar, pitch, y)
}

fn status_line_contains_y(
    row: Option<u32>,
    tab_bar: u32,
    pitch: f32,
    y: f64,
) -> bool {
    row.is_some_and(|row| {
        let top = f64::from(tab_bar as f32 + pitch * row as f32);
        (top..top + f64::from(pitch)).contains(&y)
    })
}

#[derive(Clone, Copy)]
enum PopupHit {
    Tab(TabMenuAction, TabId, usize),
    Gutter(GutterMenuAction, usize),
}

fn popup_hit_at(
    state: &InputState,
    metrics: &WindowMetrics,
    (x, y): (f64, f64),
) -> Option<PopupHit> {
    if let Some(menu) = &state.tab_context_menu {
        let layout = TabMenuLayout::new(
            menu.x,
            (state.cell_width as f32, state.cell_height as f32),
            renderer41::layout::tab_bar_height(state.cell_height) as f32,
            (metrics.window_size.0 as f32, metrics.window_size.1 as f32),
        );
        let (action, idx) = layout.item_at((x as f32, y as f32))?;
        return Some(PopupHit::Tab(action, menu.tab_id, idx));
    }
    if state.gutter_width == 0 {
        return None;
    }
    let (window_w, window_h) = metrics.window_size;
    let layout = GutterPopupLayout::new(
        state.gutter_popup.as_ref()?,
        (state.cell_width as f32, state.cell_height as f32),
        renderer41::layout::tab_bar_height(state.cell_height) as f32,
        state.gutter_width as f32,
        (window_w as f32, window_h as f32),
    );
    let (action, idx) = layout.item_at((x as f32, y as f32))?;
    Some(PopupHit::Gutter(action, idx))
}

#[cfg(test)]
mod tab_drag_tests {
    use super::*;

    #[test]
    fn middle_click_closes_the_tab_under_the_pointer_before_tab_removal_is_repainted() {
        use crate::renderer::tab_presentation::PresentedTabBar;
        use crate::renderer::tab_presentation::TabBarPresentation;

        let (mut host, _) = super::super::test_support::headless_host();
        let (sender, events) = std::sync::mpsc::channel();
        host.render.event_tx = sender;
        host.metrics.window_size = (400, 120);
        let [a, b, c] = [TabId(1), TabId(2), TabId(3)];
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.last_presented_tab = Some(a);
            let (slots, entries) = TabBarPresentation::capture(&state).entries(
                [a, b, c].into_iter().map(|id| (id, None, None)),
                a,
                None,
            );
            state.presented_tab_bar = Some(PresentedTabBar::new(400, 8, 16, slots, &entries));
            state.tab_order = vec![b, c];
            state.tab_count = 2;
        }
        let old_b = build_tab_bar_layout(3, 400.0, 8.0).tabs[1];
        let x = old_b.x + old_b.width * 0.9;
        assert_eq!(
            build_tab_bar_layout(2, 400.0, 8.0).hover_at(x),
            Some(renderer::TabBarHover::Tab(1))
        );

        handle_cursor_moved(&mut host, 20.0, 10.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Middle, false);
        handle_mouse_input(&mut host, false, MouseButton::Middle, false);
        assert!(host.input.closing_tabs.is_empty());

        handle_cursor_moved(&mut host, f64::from(x), 10.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Middle, false);
        handle_mouse_input(&mut host, false, MouseButton::Middle, false);
        assert!(matches!(events.try_recv(), Ok(RenderEvent::CloseTab(id)) if id == b));
        assert!(host.input.closing_tabs.contains(&b));
        assert!(!host.input.closing_tabs.contains(&c));
    }

    #[test]
    fn tab_menu_actions_work_during_launch_even_over_the_tab_bar() {
        let tab = TabId(1);
        for height in [120, 48] {
            let (mut host, _) = super::super::test_support::headless_host();
            let (sender, events) = std::sync::mpsc::channel();
            host.render.event_tx = sender;
            {
                let mut state = host.render.input_state.lock();
                state.cell_width = 8;
                state.cell_height = 16;
                state.tab_order = vec![tab];
                state.tab_count = 1;
                state.last_presented_tab = Some(tab);
            }
            host.metrics.window_size = (400, height);
            super::super::events::open_input_tab(&mut host);
            assert!(matches!(
                events.try_recv(),
                Ok(RenderEvent::SpawnNewTab(..))
            ));
            assert!(host.input.active_tab.is_none());

            handle_cursor_moved(&mut host, 20.0, 10.0, false);
            handle_mouse_input(&mut host, true, MouseButton::Right, false);
            assert!(host.render.input_state.lock().tab_context_menu.is_some());
            let (x, y, _, row_h) = TabMenuLayout::new(
                20.0,
                (8.0, 16.0),
                renderer41::layout::tab_bar_height(16) as f32,
                (400.0, height as f32),
            )
            .item_rows()
            .find_map(|(item, bounds)| {
                matches!(item.action, TabMenuAction::CloseTab).then_some(bounds)
            })
            .unwrap();
            handle_cursor_moved(
                &mut host,
                f64::from(x + 4.0),
                f64::from(y + row_h / 2.0),
                false,
            );
            handle_mouse_input(&mut host, true, MouseButton::Left, false);

            assert!(host.render.input_state.lock().tab_context_menu.is_none());
            assert!(matches!(events.try_recv(), Ok(RenderEvent::CloseTab(id)) if id == tab));
        }
    }

    #[test]
    fn tab_drag_stays_put_until_its_center_crosses_a_tab_boundary() {
        assert_eq!(tab_drag_target_at_x(1, 50.0, 3, 460.0, 10.0), Some(1));
        assert_eq!(tab_drag_target_at_x(1, 149.0, 3, 460.0, 10.0), Some(1));
    }

    #[test]
    fn tab_drag_moves_to_crossed_and_outer_tabs() {
        assert_eq!(tab_drag_target_at_x(1, 49.0, 3, 460.0, 10.0), Some(0));
        assert_eq!(tab_drag_target_at_x(1, 150.0, 3, 460.0, 10.0), Some(2));
        assert_eq!(tab_drag_target_at_x(2, -80.0, 3, 460.0, 10.0), Some(0));
        assert_eq!(tab_drag_target_at_x(0, 500.0, 3, 460.0, 10.0), Some(2));
    }

    #[test]
    fn tab_drag_ignores_missing_and_zero_width_tab_regions() {
        assert_eq!(tab_drag_target_at_x(3, 0.0, 3, 460.0, 10.0), None);
        assert_eq!(tab_drag_target_at_x(0, 0.0, 3, 10.0, 10.0), None);
    }

    #[test]
    fn dragging_the_last_tab_can_reorder_after_an_earlier_tab_exits() {
        let (mut host, _) = super::super::test_support::headless_host();
        let (sender, events) = std::sync::mpsc::channel();
        host.render.event_tx = sender;
        let first = TabId(1);
        let second = TabId(2);
        let dragged = TabId(3);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 10;
            state.tab_order = vec![first, second, dragged];
            state.tab_drag = Some(TabDrag {
                tab_id: dragged,
                grab_offset: 8.0,
                left: 200.0,
                in_bar: true,
            });
            state.tab_order.remove(0);
        }
        host.mouse.pos.0 = 8.0;
        update_tab_drag(&mut host, true);
        let state = host.render.input_state.lock();
        assert_eq!(state.tab_order, [dragged, second]);
        assert_eq!(state.tab_drag.unwrap().left_for(dragged), Some(0.0));
        assert!(matches!(
            events.try_recv(),
            Ok(RenderEvent::ReorderTab {
                tab_id,
                destination: TabReorderDestination::Before(anchor),
            }) if tab_id == dragged && anchor == second
        ));
        drop(state);

        host.mouse.pos.0 = f64::from(host.metrics.window_size.0);
        update_tab_drag(&mut host, true);
        assert_eq!(host.render.input_state.lock().tab_order, [second, dragged]);
        assert!(matches!(
            events.try_recv(),
            Ok(RenderEvent::ReorderTab {
                tab_id,
                destination: TabReorderDestination::After(anchor),
            }) if tab_id == dragged && anchor == second
        ));
    }
}

#[cfg(all(test, unix))]
fn set_mouse_grid(
    host: &WindowHost,
    tab_count: usize,
    presented: Option<TabId>,
) {
    let mut state = host.render.input_state.lock();
    state.cell_width = 8;
    state.cell_height = 16;
    state.tab_count = tab_count;
    if let Some(tab) = presented {
        state.last_presented_tab = Some(tab);
    }
}

#[cfg(all(test, unix))]
fn install_active_tab(
    host: &mut WindowHost,
    tab: TabId,
    endpoint: InputEndpoint,
    gutter_width: u32,
) {
    assert!(host.input.endpoints.is_empty());
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    set_mouse_grid(host, 1, None);
    let mut state = host.render.input_state.lock();
    state.tab_order = vec![tab];
    state.gutter_width = gutter_width;
}

#[cfg(test)]
mod tests {
    use terminal41::test_support::TestTerm;

    use super::*;
    #[cfg(unix)]
    use crate::window_host::test_support::attach_echo_pty;
    #[cfg(unix)]
    use crate::window_host::test_support::capture_pty_input;
    #[cfg(unix)]
    use crate::window_host::test_support::headless_host;
    #[cfg(unix)]
    use crate::window_host::test_support::read_pty_until;
    #[cfg(unix)]
    use crate::window_host::test_support::ready_echo_pty;
    #[cfg(unix)]
    use crate::window_host::test_support::reserve_remaining_input;
    #[cfg(unix)]
    use crate::window_host::test_support::test_pty;

    #[test]
    fn duration_rounding_carries_to_the_next_minute_or_hour() {
        for (millis, expected) in [
            (119_499, "1m 59s"),
            (119_600, "2m 0s"),
            (3_599_499, "59m 59s"),
            (3_599_500, "1h 0m"),
            (3_659_999, "1h 0m"),
        ] {
            assert_eq!(format_duration(Duration::from_millis(millis)), expected);
        }
    }

    #[test]
    fn extra_pixels_preserve_columns_and_adjust_rows() {
        // After the gutter and tab bar, 43 x 65 pixels hold 4 x 3 cells.
        let hit =
            |x, y| mouse_report_position_from_pixels(x, y, 10, 20, (8, 10.0), 4, 3, 0, 65.0 / 3.0);
        assert_eq!((hit(17, 51).col, hit(17, 51).row), (0, 0));
        assert_eq!((hit(18, 52).col, hit(18, 52).row), (1, 1));
        assert_eq!((hit(50, 94).col, hit(50, 94).row), (3, 2));
    }

    #[test]
    fn mouse_position_adds_visible_terminal_row_offset() {
        assert_eq!(
            mouse_report_position_from_pixels(28, 30, 10, 20, (8, 10.0), 80, 24, 0, 20.0),
            MouseReportPosition {
                col: 2,
                row: 0,
                pixel_x: 20,
                pixel_y: 0,
            }
        );
        assert_eq!(
            mouse_report_position_from_pixels(28, 30, 10, 20, (8, 10.0), 80, 24, 3, 20.0),
            MouseReportPosition {
                col: 2,
                row: 3,
                pixel_x: 20,
                pixel_y: 60,
            }
        );
    }

    #[test]
    fn popup_copy_trims_observed_command() {
        let text = popup_copy_command_text(CommandBlockCommand {
            text: " cargo test \r".into(),
            source: CommandTextSource::Observed,
        });
        assert_eq!(text, "cargo test");
    }

    #[test]
    fn popup_copy_preserves_metadata() {
        let text = popup_copy_command_text(CommandBlockCommand {
            text: "cargo test\ncargo publish".into(),
            source: CommandTextSource::UntrustedMetadata,
        });
        assert_eq!(text, "cargo test\ncargo publish");
    }

    #[test]
    fn popup_rerun_pastes_single_line_raw_without_bracketed_mode() {
        let paste = popup_rerun_paste(" cargo test ".into(), false, false);
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Terminal)))
                if text == " cargo test "
        ));
    }

    #[test]
    fn popup_rerun_pastes_to_editor_when_available() {
        let paste = popup_rerun_paste("cargo test\ncargo publish".into(), true, true);
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Editor))
                if text == "cargo test\ncargo publish"
        ));
    }

    #[test]
    fn popup_rerun_pastes_bracketed_when_mode_is_enabled() {
        let paste = popup_rerun_paste("cargo test".into(), false, true);
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Bracketed)))
                if text == "cargo test"
        ));
    }

    #[test]
    fn popup_rerun_rejects_controls_without_editor_or_bracketed_paste() {
        for control in ('\0'..='\x1f').chain('\x7f'..='\u{9f}') {
            let command = format!("cargo{control}test");
            assert!(
                popup_rerun_paste(command, false, false).is_none(),
                "{control:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cursor_motion_only_wakes_for_visible_hover_or_selection_changes() {
        use std::future::Future;
        use std::task::Context;
        use std::task::Waker;

        use term41::Redraw;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"some text");
        let (mut endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let snapshot_wake = Arc::new(tokio::sync::Notify::new());
        endpoint.terminal_thread = snapshot_wake.clone().into();
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        set_mouse_grid(&host, 1, Some(tab));
        let took_snapshot_wake = || {
            std::pin::pin!(snapshot_wake.notified())
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        };
        let redraw = host.render.thread_handle.clone();
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size.1 = tab_bar + 24 * 16;
        // The main screen bottom-aligns its single rendered row.
        let text_y = f64::from(host.metrics.window_size.1 - 8);
        for x in [10.0, 12.0, 16.0] {
            handle_cursor_moved(&mut host, x, text_y, false);
            assert_eq!(redraw.take_request(), Redraw::None);
            assert!(!took_snapshot_wake());
        }
        assert_eq!(
            host.render.input_state.lock().image_hover_pointer,
            Some((16.0, text_y as f32))
        );

        let layout = build_tab_bar_layout(1, host.metrics.window_size.0 as f32, 8.0);
        let button = layout.buttons[2];
        let chrome_x = f64::from(button.x + button.width / 2.0);
        handle_cursor_moved(&mut host, chrome_x, 1.0, false);
        assert_eq!(redraw.take_request(), Redraw::Immediate);
        handle_cursor_moved(&mut host, chrome_x, 2.0, false);
        assert_eq!(redraw.take_request(), Redraw::None);
        assert!(!took_snapshot_wake());

        host.render.input_state.lock().image_tooltips_possible = true;
        handle_cursor_moved(&mut host, 10.0, text_y, false);
        assert_eq!(redraw.take_request(), Redraw::Immediate);
        handle_cursor_moved(&mut host, 12.0, text_y, false);
        assert_eq!(redraw.take_request(), Redraw::Immediate);
        handle_cursor_moved(&mut host, 12.0, text_y, false);
        assert_eq!(redraw.take_request(), Redraw::None);
        assert!(!took_snapshot_wake());

        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.mouse.left_drag_active);
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .selection()
                .is_some()
        );
        redraw.take_request();
        took_snapshot_wake();
        handle_cursor_moved(&mut host, 42.0, text_y, false);
        assert!(host.mouse.selection_drag_moved);
        assert_eq!(redraw.take_request(), Redraw::Immediate);
        assert!(took_snapshot_wake());
    }

    #[test]
    fn palette_click_cancels_if_the_row_changes_or_the_cursor_leaves() {
        let (mut host, _) = crate::window_host::test_support::headless_host();
        let tab = TabId(1);
        host.input.active_tab = Some(tab);
        host.metrics.window_size = (640, 408);
        host.mouse.pos = (
            320.0,
            81.0 + f64::from(renderer41::layout::tab_bar_height(16)),
        );
        host.mouse.position_known = true;
        let query = |host: &mut WindowHost, text: &str| {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            let palette = state
                .command_palette
                .get_or_insert_with(crate::window_host::command_palette_view);
            crate::window_host::set_command_palette_query(palette, text.to_owned());
            palette.items[0].action
        };
        assert_eq!(query(&mut host, "close"), Action::CloseActiveTab);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.mouse.palette_pressed_row.is_some());
        assert_eq!(query(&mut host, "copy"), Action::Copy);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(host.render.input_state.lock().command_palette.is_some());

        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        host.handle_window_event(
            winit::event::WindowEvent::CursorLeft {
                device_id: winit::event::DeviceId::dummy(),
            },
            false,
        );
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(host.render.input_state.lock().command_palette.is_some());

        let (x, y) = host.mouse.pos;
        handle_cursor_moved(&mut host, x, y, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(host.render.input_state.lock().command_palette.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn mouse_release_is_queued_even_when_all_other_input_capacity_is_reserved() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        set_mouse_grid(&host, 1, None);
        host.metrics.window_size = (640, 408);
        host.mouse.pos = (12.0, 40.0);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert_eq!(read_pty_until(&mut reader, b"M", timeout), b"\x1b[<0;2;2M");
        let other_input =
            reserve_remaining_input(&mut host.input.endpoints.get_mut(&tab).unwrap().writer);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        drop(other_input);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, timeout),
            b"\x1b[<0;2;2m|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shift_escape_reports_click_drag_release_and_wheel_to_the_pty() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1049;1002;1006h\x1b[>1s");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        set_mouse_grid(&host, 1, None);
        host.metrics.window_size = (640, 408);
        host.keyboard.modifiers = ModifiersState::SHIFT;
        handle_cursor_moved(&mut host, 12.0, 40.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 28.0, 40.0, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[<4;2;2M\x1b[<36;4;2M\x1b[<4;4;2m\x1b[<68;4;2M|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn mouse_release_over_chrome_uses_the_last_reported_drag_position() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1049;1002;1006h");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        set_mouse_grid(&host, 1, None);
        host.metrics.window_size = (640, 408);
        handle_cursor_moved(&mut host, 12.0, 40.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 28.0, 40.0, false);
        handle_cursor_moved(&mut host, 36.0, 8.0, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[<0;2;2M\x1b[<32;4;2M\x1b[<0;4;2m|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn mouse_press_reports_full_pty_input_queue() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1049;1000;1006h");
        let (mut endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let _reservations = reserve_remaining_input(&mut endpoint.writer);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        set_mouse_grid(&host, 1, None);
        host.metrics.window_size = (640, 408);
        host.mouse.pos = (12.0, 40.0);

        handle_mouse_input(&mut host, true, MouseButton::Left, false);

        assert!(host.mouse.reported_presses.is_empty());
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Terminal input was dropped: the queue is full"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejected_mouse_press_preserves_pending_shell_history() {
        use crate::window_host::shell_editing::tests::assert_submitted_command_recalled;
        use crate::window_host::shell_editing::tests::endpoint_with_pending_submission;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1000h\x1b[?1006h");
        let (mut endpoint, _pty) = endpoint_with_pending_submission(tab, term);
        let reservations = reserve_remaining_input(&mut endpoint.writer);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let position = MouseReportPosition {
            col: 1,
            row: 1,
            pixel_x: 8,
            pixel_y: 16,
        };
        assert!(
            send_reported_mouse_button(
                &mut host,
                tab,
                TermMouseButton::Left,
                MouseEventKind::Press,
                position,
                None,
                None,
            )
            .is_none()
        );
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Terminal input was dropped: the queue is full"
        );
        drop(reservations);
        assert_submitted_command_recalled(host.input.endpoints.get_mut(&tab).unwrap());
    }

    #[test]
    fn app_mouse_position_maps_rendered_blocks_to_active_rows() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);
        term.process(b"one");
        term.process(b"\x1b]133;A\x07two");
        term.process(b"\x1b]133;A\x07three");

        assert_eq!(
            app_mouse_report_position_for_terminal(
                &term.inner,
                MouseReportPosition {
                    col: 3,
                    row: 4,
                    pixel_x: 30,
                    pixel_y: 87,
                },
                20,
            ),
            Some(MouseReportPosition {
                col: 3,
                row: 0,
                pixel_x: 30,
                pixel_y: 7,
            })
        );
        assert_eq!(
            app_mouse_report_position_for_terminal(
                &term.inner,
                MouseReportPosition {
                    col: 3,
                    row: 2,
                    pixel_x: 30,
                    pixel_y: 47,
                },
                20,
            ),
            None
        );
    }

    #[test]
    fn mouse_modifiers_include_keyboard_event_state_when_modifier_event_lags() {
        use winit::event::ElementState;
        use winit::keyboard::Key;
        use winit::keyboard::KeyCode;
        use winit::keyboard::NamedKey;
        use winit::keyboard::PhysicalKey;

        use super::super::input::sync_modifier_key_from_keyboard_event;

        let mut keyboard = KeyboardRuntime::default();

        sync_modifier_key_from_keyboard_event(
            &mut keyboard,
            PhysicalKey::Code(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            ElementState::Pressed,
        );

        assert!(effective_mouse_modifiers(&keyboard).shift_key());
        assert!(mouse_modifiers(&keyboard).shift);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn edge_press_is_handled_only_if_custom_resize_starts() {
        for started in [false, true] {
            assert_eq!(
                try_window_resize(
                    true,
                    MouseButton::Left,
                    (1.0, 1.0),
                    (100, 80),
                    |direction| {
                        assert_eq!(direction, ResizeDirection::NorthWest);
                        started
                    }
                ),
                started
            );
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn custom_resize_only_attempts_left_presses_on_edges() {
        for (pressed, button, position) in [
            (false, MouseButton::Left, (1.0, 1.0)),
            (true, MouseButton::Right, (1.0, 1.0)),
            (true, MouseButton::Left, (50.0, 40.0)),
        ] {
            assert!(!try_window_resize(
                pressed,
                button,
                position,
                (100, 80),
                |_| { panic!("unexpected resize request") }
            ));
        }
    }

    #[test]
    fn client_close_button_receives_click_at_top_edge() {
        let (mut host, _) = crate::window_host::test_support::headless_host();
        let (tx, rx) = std::sync::mpsc::channel();
        host.render.event_tx = tx;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let layout = build_tab_bar_layout(0, host.metrics.window_size.0 as f32, 8.0);
        let close = layout.buttons[2];
        host.mouse.pos = (f64::from(close.x + close.width / 2.0), 1.0);

        handle_mouse_input(&mut host, true, MouseButton::Left, false);

        assert!(matches!(
            rx.try_recv(),
            Ok(RenderEvent::Action(Action::CloseWindow))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn gutter_copy_uses_clicked_command_after_archive_reflow() {
        use terminal41::prompt::command_block_document;

        for (action, expected) in [
            (GutterCopyAction::Command, "b"),
            (GutterCopyAction::CommandAndOutput, "bok"),
            (GutterCopyAction::Output, "ok"),
        ] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new(6, 8, 100, 16, 8);
            term.set_shell_prompt_token(Some("local"));
            term.clipboard = clip41::Clipboard::in_memory();
            term.process(
                b"\x1b]133;A\x07$ \x1b]133;B\x07a\x1b]133;C\x070123456789abcd\x1b]133;D;0\x07",
            );
            term.process(
                b"\x1b]133;A\x07$ \x1b]133;B;term41=local\x07b\x1b]133;C\x07ok\x1b]133;D;0\x07",
            );
            term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07c\x1b]133;C\x07no\x1b]133;D;0\x07");
            term.process(b"\x1b]133;A\x07$ next");
            term.set_viewport_offset(u32::MAX);
            let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
            let terminal = endpoint.terminal.clone();
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let tab_bar = renderer41::layout::tab_bar_height(16);
            host.metrics.window_size = (48, tab_bar + 8 * 16);
            host.render.input_state.lock().cell_height = 16;
            host.mouse.pos = (0.0, f64::from(tab_bar + 4 * 16 + 8));

            assert!(open_gutter_popup(&mut host));
            {
                let state = host.render.input_state.lock();
                let popup = state.gutter_popup.as_ref().unwrap();
                assert_eq!(popup.text.rerun.as_deref(), Some("b"));
            }
            {
                let mut terminal = terminal.lock();
                terminal.resize(20, 8);
                let document =
                    command_block_document(terminal.active(), &terminal.metadata.command_metas);
                assert_eq!(document.blocks[2].prompt.rendered_row, 4);
                assert_eq!(document.blocks[2].output.as_deref(), Some("no"));
            }

            execute_popup_action(&mut host, GutterMenuAction::Copy(action));
            assert_eq!(
                terminal
                    .lock()
                    .clipboard
                    .get(ClipboardKind::Clipboard)
                    .as_deref(),
                Some(expected),
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn gutter_click_waits_for_the_displayed_frame_to_match_the_live_rows() {
        use crate::session::PresentedTerminalScene;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07a\x1b]133;C\x07\x1b]133;D;0\x07\r\n");
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07b\x1b]133;C\x07\x1b]133;D;0\x07\r\n");
        term.process(b"\x1b]133;A\x07$ next");
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let displayed = PresentedTerminalScene {
            snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
            images: Default::default(),
            blink_sampled_at: Instant::now(),
        };
        endpoint.route.commit_presentation(displayed.clone());
        let next_snapshot = {
            let mut terminal = endpoint.terminal.lock();
            terminal41::TerminalProcessor::new().process_bytes(&mut terminal, b"\r\n");
            let (_, snapshot) = terminal41::terminal_snapshot_buffer(&mut terminal);
            snapshot.output_buffer().clone()
        };
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut layout = host.render.input_state.lock();
            layout.cell_width = 8;
            layout.cell_height = 16;
            layout.gutter_width = 12;
            layout.tab_count = 1;
            layout.last_presented_tab = Some(tab);
        }
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (172, tab_bar + 3 * 16);
        handle_cursor_moved(&mut host, 8.0, f64::from(tab_bar + 8), false);
        let click = |host: &mut WindowHost| {
            handle_mouse_input(host, true, MouseButton::Left, false);
            handle_mouse_input(host, false, MouseButton::Left, false);
        };

        click(&mut host);
        assert!(host.render.input_state.lock().gutter_popup.is_none());

        host.input.endpoints[&tab]
            .route
            .commit_presentation(PresentedTerminalScene {
                snapshot: next_snapshot,
                ..displayed
            });
        click(&mut host);
        let state = host.render.input_state.lock();
        let popup = state.gutter_popup.as_ref().unwrap();
        assert_eq!(popup.text.command.as_ref().unwrap().text, "b");
        assert!(popup.text.rerun.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn find_band_is_not_a_gutter_target_and_still_dismisses_the_menu() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard
            .set(ClipboardKind::Clipboard, "find clipboard");
        term.clipboard.set(ClipboardKind::Primary, "find primary");
        term.process(
            b"\x1b]133;A\x07$ \x1b]133;B\x07ab\r\n\x1b]133;C\x07one\r\ntwo\r\nthree\r\n\x1b]133;D;0\x07",
        );
        term.process(b"\x1b]133;A\x07$ next");
        term.set_viewport_offset(u32::MAX);
        term.update_search(view::SearchAction::Open);
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let terminal = endpoint.terminal.clone();
        install_active_tab(&mut host, tab, endpoint, 12);
        let find_top = f64::from(renderer41::layout::tab_bar_height(16) + 4 * 16);
        host.metrics.window_size = (172, find_top as u32 + 16);
        let click = |host: &mut WindowHost| {
            handle_mouse_input(host, true, MouseButton::Left, false);
            handle_mouse_input(host, false, MouseButton::Left, false);
        };

        handle_cursor_moved(&mut host, 8.0, find_top, false);
        click(&mut host);
        assert!(host.render.input_state.lock().gutter_popup.is_none());
        assert!(terminal.lock().selection().is_none());
        assert!(!host.mouse.left_drag_active);

        handle_cursor_moved(&mut host, 8.0, find_top - 1.0, false);
        click(&mut host);
        assert!(host.render.input_state.lock().gutter_popup.is_some());
        assert!(terminal.lock().selection().is_some());

        handle_cursor_moved(&mut host, 32.0, find_top, false);
        assert_eq!(
            host.render
                .input_state
                .lock()
                .gutter_popup
                .as_ref()
                .unwrap()
                .hovered_item,
            Some(2)
        );
        handle_mouse_wheel(&mut host, 0.0, -1.0, false);
        assert!(host.render.input_state.lock().gutter_popup.is_some());
        handle_cursor_moved(&mut host, 8.0, find_top, false);
        assert!(
            host.render
                .input_state
                .lock()
                .gutter_popup
                .as_ref()
                .unwrap()
                .hovered_item
                .is_none()
        );
        handle_mouse_wheel(&mut host, 0.0, -1.0, false);
        assert!(host.render.input_state.lock().gutter_popup.is_some());
        click(&mut host);
        assert!(host.render.input_state.lock().gutter_popup.is_none());
        assert!(terminal.lock().selection().is_none());

        for button in [MouseButton::Right, MouseButton::Middle] {
            handle_mouse_input(&mut host, true, button, false);
            handle_mouse_input(&mut host, false, button, false);
            assert!(matches!(
                host.input.endpoints[&tab]
                    .pending_local_paste
                    .as_ref()
                    .map(|paste| paste.destination()),
                Some(LocalPasteDestination::Search)
            ));
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .pending_local_paste = None;
        }

        handle_cursor_moved(&mut host, 32.0, find_top - 1.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.mouse.left_drag_active);
        handle_cursor_moved(&mut host, 32.0, find_top, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(!host.mouse.left_drag_active);
    }

    #[cfg(unix)]
    #[test]
    fn closed_find_row_consumes_clicks_until_the_next_presentation() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Primary, "primary text");
        term.update_search(view::SearchAction::Open);
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let displayed = crate::session::PresentedTerminalScene {
            snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
            images: Default::default(),
            blink_sampled_at: Instant::now(),
        };
        assert!(displayed.snapshot.search_active);
        endpoint.route.commit_presentation(displayed.clone());
        let closed = {
            let mut terminal = endpoint.terminal.lock();
            terminal.update_search(view::SearchAction::Close);
            let (_, snapshots) = terminal41::terminal_snapshot_buffer(&mut terminal);
            crate::session::PresentedTerminalScene {
                snapshot: snapshots.output_buffer().clone(),
                ..displayed
            }
        };
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        set_mouse_grid(&host, 1, Some(tab));
        let find_top = f64::from(renderer41::layout::tab_bar_height(16) + 4 * 16);
        host.metrics.window_size = (160, find_top as u32 + 16);
        handle_cursor_moved(&mut host, 40.0, find_top + 2.0, false);
        for button in [MouseButton::Middle, MouseButton::Right] {
            handle_mouse_input(&mut host, true, button, false);
            handle_mouse_input(&mut host, false, button, false);
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
        }

        host.input.endpoints[&tab].route.commit_presentation(closed);
        handle_mouse_input(&mut host, true, MouseButton::Middle, false);
        assert!(matches!(
            host.input.endpoints[&tab]
                .pending_local_paste
                .as_ref()
                .map(|paste| paste.destination()),
            Some(LocalPasteDestination::Terminal)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn single_content_row_hits_output_instead_of_the_pinned_prompt() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(16, 2, 100, 16, 8);
        term.clipboard = clip41::Clipboard::in_memory();
        term.process(b"\x1b[1$~\x1b]133;A\x07$ prompt\r\noutput");
        assert_eq!(term.viewport().rows, 1);
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let terminal = endpoint.terminal.clone();
        install_active_tab(&mut host, tab, endpoint, 12);
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (140, tab_bar + 32);
        let text_y = f64::from(tab_bar + 8);
        assert!(app_mouse_report_position_at(&mut host, 16.0, text_y).is_some());
        handle_cursor_moved(&mut host, 16.0, text_y, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 56.0, text_y, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            terminal
                .lock()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("output")
        );
    }

    #[cfg(unix)]
    #[test]
    fn mouse_selection_hits_live_row_when_a_command_homes_the_cursor() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.clipboard = clip41::Clipboard::in_memory();
        term.process(
            b"\x1b]133;A\x07$ long\x1b]133;B\x07\r\n\x1b]133;C\x07out1\r\nout2\r\nout3\r\nout4\x1b[H",
        );
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let terminal = endpoint.terminal.clone();
        assert_eq!(
            endpoint.snapshot_output.lock().output_buffer().input_caret,
            Some((0, 0))
        );
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut layout = host.render.input_state.lock();
            layout.tab_count = 1;
            layout.cell_width = 8;
            layout.cell_height = 16;
        }
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (64, tab_bar + 3 * 16);
        let text_y = f64::from(tab_bar + 8);

        handle_cursor_moved(&mut host, 4.0, text_y, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 28.0, text_y, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);

        assert_eq!(
            terminal
                .lock()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("out2")
        );
    }

    #[cfg(unix)]
    #[test]
    fn status_row_does_not_forward_mouse_input_to_the_terminal() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.clipboard = clip41::Clipboard::in_memory();
        term.process(b"\x1b[1$~one\r\ntwo\r\nthree\r\n\x1b]8;;https://example.com\x07last row\x1b]8;;\x07\x1b[?1000;1006h");
        assert_eq!(term.viewport().rows, 3);
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let timeout = Duration::from_secs(5);
        let terminal = endpoint.terminal.clone();
        install_active_tab(&mut host, tab, endpoint, 12);
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (172, tab_bar + 67);
        let status_top = f64::from(tab_bar) + 3.0 * 16.75;
        let status_y = status_top + 3.0;
        let text_y = status_top - 3.0;
        assert!(!status_line_at_pointer(&host, status_top - 0.01));
        assert!(status_line_at_pointer(&host, status_top));
        assert!(!status_line_at_pointer(&host, status_top + 16.75));

        let click = |host: &mut WindowHost| {
            handle_mouse_input(host, true, MouseButton::Left, false);
            handle_mouse_input(host, false, MouseButton::Left, false);
        };
        handle_cursor_moved(&mut host, 20.0, status_y, false);
        let snapshot = host.input.endpoints[&tab]
            .snapshot_output
            .lock()
            .output_buffer()
            .clone();
        host.mouse.left_drag_active = true;
        assert!(captured_selection_cell(&host, &snapshot).is_none());
        host.mouse.left_drag_active = false;
        assert!(app_mouse_report_position_at(&mut host, 20.0, status_y).is_none());
        click(&mut host);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        assert_eq!(view::viewport_offset(terminal.lock().active()), 0);
        assert!(terminal.lock().selection().is_none());
        assert!(!host.mouse.left_drag_active);

        handle_cursor_moved(&mut host, 20.0, text_y, false);
        click(&mut host);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[<0;2;3M\x1b[<0;2;3m\x1b[<64;2;3M|"
        );

        terminal41::TerminalProcessor::new().process_bytes(&mut terminal.lock(), b"\x1b[?1000l");
        host.keyboard.modifiers = ModifiersState::CONTROL;
        handle_cursor_moved(&mut host, 20.0, status_y, false);
        click(&mut host);
        assert_eq!(host.mouse.click_count, 0);
        assert!(super::super::modal_input_owner(&host).is_none());
        assert!(terminal.lock().selection().is_none());
        host.keyboard.modifiers = ModifiersState::empty();

        handle_cursor_moved(&mut host, 20.0, text_y, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 36.0, text_y, false);
        assert!(host.mouse.selection_drag_moved);
        let selection = terminal.lock().selection().cloned().unwrap();
        handle_cursor_moved(&mut host, 68.0, status_y, false);
        assert_eq!(terminal.lock().selection(), Some(&selection));
        assert_eq!(host.mouse.selection_autoscroll_direction, None);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(!host.mouse.left_drag_active);

        host.keyboard.physical_modifiers.control_left = true;
        handle_cursor_moved(&mut host, 20.0, text_y, false);
        click(&mut host);
        assert!(matches!(
            super::super::modal_input_owner(&host),
            Some(ModalInput::Permission)
        ));

        host.input.endpoints[&tab].route.commit_presentation(
            crate::session::PresentedTerminalScene {
                snapshot,
                images: Arc::from([]),
                blink_sampled_at: Instant::now(),
            },
        );
        terminal41::TerminalProcessor::new().process_bytes(&mut terminal.lock(), b"\x1b[0$~");
        assert!(!view::status_line_visible(terminal.lock().active()));
        assert!(status_line_at_pointer(&host, status_y));
    }

    #[cfg(unix)]
    #[test]
    fn status_row_motion_uses_the_default_cursor_and_resets_reporting() {
        use winit::window::CursorIcon;

        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b[1$~one\r\ntwo\r\nthree\x1b[?1003;1006h\x1b]22;text\x07");
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        install_active_tab(&mut host, tab, endpoint, 12);
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (172, tab_bar + 64);

        let text_y = f64::from(tab_bar + 40);
        handle_cursor_moved(&mut host, 20.0, text_y, false);
        assert_eq!(host.mouse.last_cursor.get(), Some(CursorIcon::Text));
        assert_eq!(host.mouse.last_motion_position, Some((1, 2)));
        handle_cursor_moved(&mut host, 20.0, f64::from(tab_bar + 56), false);
        assert_eq!(host.mouse.last_cursor.get(), Some(CursorIcon::Default));
        assert_eq!(host.mouse.last_motion_position, None);
        handle_cursor_moved(&mut host, 20.0, text_y, false);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[<35;2;3M\x1b[<35;2;3M|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn motion_in_the_same_cell_is_reported_to_each_selected_tab() {
        use crate::window_host::select_input_tab;

        let (mut host, _) = headless_host();
        let first = TabId(1);
        let second = TabId(2);
        let spawn = |tab| {
            let mut term = TestTerm::new(10, 3, 100, 16, 8);
            term.process(b"one\r\ntwo\r\nthree\x1b[?1003;1006h");
            ready_echo_pty(tab, term.inner)
        };
        let (first_endpoint, _first_pty, mut first_reader) = spawn(first);
        let (second_endpoint, _second_pty, mut second_reader) = spawn(second);
        host.input.endpoints.insert(first, first_endpoint);
        host.input.endpoints.insert(second, second_endpoint);
        host.input.active_tab = Some(first);
        {
            let mut state = host.render.input_state.lock();
            state.tab_order = vec![first, second];
            state.tab_count = 2;
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (80, tab_bar + 48);

        handle_cursor_moved(&mut host, 10.0, f64::from(tab_bar + 8), false);
        handle_cursor_moved(&mut host, 11.0, f64::from(tab_bar + 8), false);
        select_input_tab(&mut host, second);
        handle_cursor_moved(&mut host, 11.0, f64::from(tab_bar + 8), false);

        for (tab, reader) in [(first, &mut first_reader), (second, &mut second_reader)] {
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, reader, Duration::from_secs(5)),
                b"\x1b[<35;2;1M|"
            );
        }
    }

    fn report_position(
        term: &TestTerm,
        row: u32,
    ) -> Option<(u32, u32)> {
        let pos = MouseReportPosition {
            col: 3,
            row,
            pixel_x: 33,
            pixel_y: row * 20 + 7,
        };
        app_mouse_report_position_for_terminal(term, pos, 20).map(|pos| (pos.row, pos.pixel_y))
    }

    #[test]
    fn app_mouse_position_excludes_plain_scrollback_but_reports_visible_live_rows() {
        let mut term = TestTerm::new(10, 3, 100, 20, 10);
        term.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");

        assert_eq!(report_position(&term, 0), Some((0, 7)));
        assert_eq!(term.scroll_viewport_up(1), 1);
        assert_eq!(report_position(&term, 0), None);
        assert_eq!(report_position(&term, 1), Some((0, 7)));
        assert_eq!(report_position(&term, 2), Some((1, 27)));
    }

    #[test]
    fn app_mouse_position_excludes_history_within_the_active_command_block() {
        let mut term = TestTerm::new(10, 5, 100, 20, 10);
        term.process(b"old\x1b]133;A\x07one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven");

        assert_eq!(report_position(&term, 0), Some((0, 7)));
        assert_eq!(report_position(&term, 4), Some((4, 87)));
        assert_eq!(term.scroll_viewport_up(4), 4);
        for row in 0..4 {
            assert_eq!(report_position(&term, row), None);
        }
        assert_eq!(report_position(&term, 4), Some((0, 7)));
    }

    #[test]
    fn app_mouse_position_excludes_padding_above_a_short_primary_screen() {
        let mut term = TestTerm::new(10, 5, 100, 20, 10);
        term.process(b"live");

        assert_eq!(report_position(&term, 3), None);
        assert_eq!(report_position(&term, 4), Some((0, 7)));
        assert_eq!(report_position(&term, 5), None);
    }

    #[test]
    fn app_mouse_position_uses_display_coordinates_in_dec_page_memory() {
        let mut term = TestTerm::new(10, 6, 100, 20, 10);
        term.process(b"\x1b[72tABCDE\r\nFGHIJ\x1b[6;1H\n");
        assert_eq!(term.row_text(0).trim_end(), "FGHIJ");
        assert_eq!(report_position(&term, 0), Some((0, 7)));
        assert_eq!(report_position(&term, 5), Some((5, 107)));

        term.process(b"\x1b[2 P\x1b[Hsecond");
        assert_eq!(term.row_text(0).trim_end(), "second");
        assert_eq!(report_position(&term, 0), Some((0, 7)));
        assert_eq!(report_position(&term, 6), None);
    }

    #[test]
    fn app_mouse_position_uses_display_coordinates_on_the_alternate_screen() {
        let mut term = TestTerm::new(10, 3, 100, 20, 10);
        term.process(b"primary\x1b[?1049halt");
        term.resize(10, 5);

        assert!(term.on_alt_screen());
        assert_eq!(report_position(&term, 0), Some((0, 7)));
        assert_eq!(report_position(&term, 4), Some((4, 87)));
        assert_eq!(report_position(&term, 5), None);
    }

    #[cfg(unix)]
    #[test]
    fn alternate_screen_uses_the_gutter_for_mouse_reports() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"\x1b[?1049h");
        let (_, captured) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let (endpoint, _pty, _reader) = ready_echo_pty(tab, term.inner);
        install_active_tab(&mut host, tab, endpoint, 12);
        host.metrics.window_size = (76, 72);
        host.mouse.pos = (0.0, 30.0);
        assert!(matches!(pointer_hit_at(&host), PointerHit::Other));
        for (x, col, pixel) in [(0, 0, 0), (8, 0, 7), (9, 1, 8), (75, 7, 63)] {
            let hit = app_mouse_report_position_at(&mut host, f64::from(x), 30.0).unwrap();
            assert_eq!((hit.col, hit.pixel_x), (col, pixel));
        }
        assert!(app_mouse_report_position_at(&mut host, 76.0, 30.0).is_none());
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b[?1049l",
        );
        assert!(matches!(pointer_hit_at(&host), PointerHit::Gutter));
        assert!(app_mouse_report_position_at(&mut host, 0.0, 30.0).is_none());
        // A selection can still refer to the frame from before the switch.
        host.mouse.pos = (9.0, 30.0);
        assert_eq!(
            captured_selection_cell(&host, captured.output_buffer()),
            Some((1, 0, 0))
        );
    }

    #[cfg(unix)]
    #[test]
    fn pty_alternate_scroll_respects_screen_tracking_and_local_overrides() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\x1b[?1007h");
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        install_active_tab(&mut host, tab, endpoint, 8);
        let timeout = Duration::from_secs(5);

        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (88, tab_bar + 48);
        let terminal = host.input.endpoints[&tab].terminal.clone();
        let mut processor = terminal41::TerminalProcessor::new();
        let mut process = |bytes: &[u8]| {
            processor.process_bytes(&mut terminal.lock(), bytes);
        };

        host.mouse.pos = (12.0, f64::from(tab_bar + 8));
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        assert_eq!(view::viewport_offset(terminal.lock().active()), 1);
        process(b"\x1b[?1049h\x1b[?1007l");
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        process(b"\x1b[?1007;1006h");
        handle_mouse_wheel(&mut host, 1.0, 0.0, false);
        handle_mouse_wheel(&mut host, 0.0, 8.0, true);
        handle_mouse_wheel(&mut host, 0.0, 8.0, true);
        handle_mouse_wheel(&mut host, 0.0, -2.0, false);
        host.keyboard.modifiers = ModifiersState::SHIFT;
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.keyboard.modifiers = ModifiersState::empty();
        // The former gutter now belongs to column one.
        host.mouse.pos = (4.0, f64::from(tab_bar + 8));
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.mouse.pos = (12.0, 2.0);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.mouse.pos = (12.0, f64::from(tab_bar + 8));
        host.modals.history_deletion_opening = true;
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.modals.history_deletion_opening = false;
        process(b"\x1b[?1000h");
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.keyboard.modifiers = ModifiersState::SHIFT;
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.keyboard.modifiers = ModifiersState::empty();
        process(b"\x1b[?1000l\x1b[?1h");
        handle_mouse_wheel(&mut host, 0.0, -1.0, false);
        process(b"\x1b[?1049l");
        handle_mouse_wheel(&mut host, 0.0, -1.0, false);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[A\x1b[B\x1b[B\x1b[A\x1b[<64;2;1M\x1bOB|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn one_shot_locator_refreshes_the_window_cursor_without_motion() {
        use winit::window::CursorIcon;
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        let mut config = config41::Config::default();
        config.compatibility.default_pointer = CursorIcon::Text;
        config.compatibility.grabbed_pointer = CursorIcon::Crosshair;
        term.apply_settings((&config).into());
        term.process(b"\x1b[?1049h\x1b[2'z\x1b[1'{");
        let (endpoint, _pty, _reader) = ready_echo_pty(tab, term.inner);
        install_active_tab(&mut host, tab, endpoint, 0);
        set_mouse_grid(&host, 1, Some(tab));
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (80, tab_bar + 48);
        host.mouse.pos = (12.0, f64::from(tab_bar + 24));
        update_pointer(&host);
        assert_eq!(host.mouse.last_cursor.get(), Some(CursorIcon::Crosshair));
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert_eq!(host.mouse.last_cursor.get(), Some(CursorIcon::Text));
    }

    #[cfg(unix)]
    #[test]
    fn pty_locator_forwards_release_only_events() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"\x1b[?1049h\x1b[1'z\x1b[3'{");
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        install_active_tab(&mut host, tab, endpoint, 0);
        set_mouse_grid(&host, 1, Some(tab));
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (80, tab_bar + 48);
        host.mouse.pos = (12.0, f64::from(tab_bar + 24));
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.mouse.reported_presses.contains_key(&MouseButton::Left));
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b[?1000;1006h",
        );
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", Duration::from_secs(5)),
            b"\x1b[A\x1b[3;0;2;2;1&w|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pty_mouse_reports_skip_history_and_encode_live_clicks_and_horizontal_wheels() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.clipboard = clip41::Clipboard::in_memory();
        term.process(b"\x1b]133;A\x07one\r\ntwo\r\nthree\r\nfour\r\nfive\x1b[?1002h\x1b[?1006h");
        assert_eq!(term.scroll_viewport_up(1), 1);
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        install_active_tab(&mut host, tab, endpoint, 0);
        let timeout = Duration::from_secs(5);

        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (80, tab_bar + 48);
        let click = |host: &mut WindowHost, y: u32| {
            host.mouse.pos = (12.0, f64::from(y));
            handle_mouse_input(host, true, MouseButton::Left, false);
            handle_mouse_input(host, false, MouseButton::Left, false);
        };
        click(&mut host, tab_bar + 8);
        click(&mut host, tab_bar + 24);
        assert!(app_mouse_report_position_at(&mut host, 12.0, f64::from(tab_bar + 8)).is_none());
        handle_mouse_wheel(&mut host, 1.0, 0.0, false);
        handle_mouse_wheel(&mut host, -8.0, 0.0, true);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 12.0, f64::from(tab_bar + 40), false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        let offset = |host: &WindowHost| {
            view::viewport_offset(host.input.endpoints[&tab].terminal.lock().active())
        };
        assert_eq!(offset(&host), 1);

        host.keyboard.modifiers = ModifiersState::SHIFT;
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        assert_eq!(offset(&host), 2);
        handle_mouse_wheel(&mut host, 0.0, -1.0, false);
        assert_eq!(offset(&host), 1);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 28.0, f64::from(tab_bar + 40), false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("our")
        );
        host.input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", timeout),
            b"\x1b[<0;2;1M\x1b[<0;2;1m\x1b[<66;2;1M\x1b[<67;2;1M\x1b[<0;2;1M\x1b[<32;2;2M\x1b[<0;2;2m|"
        );
    }
}

#[cfg(all(test, unix))]
mod displayed_selection_tests {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use super::*;
    use crate::window_host::test_support::attach_echo_pty;
    use crate::window_host::test_support::capture_pty_input;
    use crate::window_host::test_support::headless_host;
    use crate::window_host::test_support::ready_echo_pty;
    use crate::window_host::test_support::test_pty;

    #[test]
    fn right_click_outside_tab_context_menu_dismisses_it_without_pasting() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "clipboard");
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        install_active_tab(&mut host, tab, endpoint, 0);
        host.render.input_state.lock().last_presented_tab = Some(tab);
        host.metrics.window_size = (640, 408);
        let right_click = |host: &mut WindowHost| {
            handle_mouse_input(host, true, MouseButton::Right, false);
            handle_mouse_input(host, false, MouseButton::Right, false);
        };
        handle_cursor_moved(&mut host, 20.0, 10.0, false);
        right_click(&mut host);
        assert!(host.render.input_state.lock().tab_context_menu.is_some());

        handle_cursor_moved(&mut host, 400.0, 200.0, false);
        right_click(&mut host);
        assert!(host.render.input_state.lock().tab_context_menu.is_none());
        assert!(host.input.endpoints[&tab].pending_local_paste.is_none());

        right_click(&mut host);
        assert!(host.input.endpoints[&tab].pending_local_paste.is_some());
    }

    fn tracking_exit_during_presentation_lag(
        synchronized: bool,
        resumes_editor: bool,
    ) {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        if resumes_editor {
            term.set_shell_prompt_token(Some("test"));
            term.process(b"\x1b[?1049h");
        }
        term.process(b"\x1b[?1003;1006hvisible");
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "clipboard");
        term.clipboard.set_primary_selection("primary".into());
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let scene = crate::session::PresentedTerminalScene {
            snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
            images: Default::default(),
            blink_sampled_at: Instant::now(),
        };
        let visible_row =
            renderer41::layout::terminal_block_y_offset_rows(&scene.snapshot.rows, &scene.snapshot);
        endpoint.route.commit_presentation(scene);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        set_mouse_grid(&host, 1, Some(tab));
        let bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (640, bar + 384);
        host.mouse.pos = (12.0, f64::from(bar + 16 * visible_row + 8));
        host.mouse.position_known = true;

        {
            let endpoint = &host.input.endpoints[&tab];
            let mut terminal = endpoint.terminal.lock();
            let mut processor = terminal41::TerminalProcessor::new();
            if synchronized {
                processor.process_bytes(&mut terminal, b"\x1b[?2026h");
            }
            processor.process_bytes(&mut terminal, b"\x1b[?1003l");
            if resumes_editor {
                processor.process_bytes(
                    &mut terminal,
                    b"\x1b[?1049l\x1b]133;A\x07$ \x1b]133;B;term41=test\x07",
                );
            }
            assert_eq!(terminal_scene_is_frozen(endpoint, &terminal), synchronized);
        }
        if resumes_editor {
            host.render.input_state.lock().command_editor_config.enabled = true;
            crate::window_host::refresh_command_editor_view(&mut host);
            assert!(command_editor_view_open_for_input_tab(
                &host.render.input_state.lock(),
                Some(tab)
            ));
        }
        for button in [MouseButton::Right, MouseButton::Middle] {
            handle_mouse_input(&mut host, true, button, false);
            handle_mouse_input(&mut host, false, button, false);
            assert!(
                host.input.endpoints[&tab].pending_local_paste.is_none(),
                "{button:?} requested a local paste while the displayed app still tracked clicks"
            );
        }
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"|"
        );
        if resumes_editor {
            let endpoint = &host.input.endpoints[&tab];
            let (_, snapshots) =
                terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
            endpoint
                .route
                .commit_presentation(crate::session::PresentedTerminalScene {
                    snapshot: snapshots.output_buffer().clone(),
                    images: Default::default(),
                    blink_sampled_at: Instant::now(),
                });
            handle_mouse_input(&mut host, true, MouseButton::Middle, false);
            assert!(matches!(
                host.input.endpoints[&tab]
                    .pending_local_paste
                    .as_ref()
                    .map(|paste| paste.destination()),
                Some(LocalPasteDestination::Editor)
            ));
        }
    }

    #[test]
    fn tracking_exit_during_ordinary_presentation_lag_suppresses_paste() {
        tracking_exit_during_presentation_lag(false, false);
    }

    #[test]
    fn tracking_exit_during_synchronized_presentation_lag_suppresses_paste() {
        tracking_exit_during_presentation_lag(true, false);
    }

    #[test]
    fn displayed_tracking_app_owns_paste_buttons_after_the_editor_resumes() {
        tracking_exit_during_presentation_lag(false, true);
    }

    #[test]
    fn synchronized_mouse_reports_require_the_displayed_screen() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1003;1006hvisible");
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "clipboard");
        term.clipboard.set_primary_selection("primary".into());
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let presented = crate::session::PresentedTerminalScene {
            snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
            images: Default::default(),
            blink_sampled_at: Instant::now(),
        };
        let visible_row = renderer41::layout::terminal_block_y_offset_rows(
            &presented.snapshot.rows,
            &presented.snapshot,
        );
        endpoint.route.commit_presentation(presented);
        let mut processor = terminal41::TerminalProcessor::new();
        let process = |host: &WindowHost, processor: &mut terminal41::TerminalProcessor, bytes| {
            processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), bytes);
        };
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        set_mouse_grid(&host, 1, None);
        let bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (640, bar + 384);
        let y = f64::from(bar + 16 * visible_row + 8);

        process(&host, &mut processor, b"\x1b[?2026h");
        handle_cursor_moved(&mut host, 12.0, y, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        process(&host, &mut processor, b"\x1b[?1049h");
        handle_cursor_moved(&mut host, 20.0, y, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        for button in [MouseButton::Right, MouseButton::Middle] {
            handle_mouse_input(&mut host, true, button, false);
            handle_mouse_input(&mut host, false, button, false);
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
        }
        process(&host, &mut processor, b"\x1b[?1003l");
        handle_mouse_input(&mut host, true, MouseButton::Right, false);
        handle_mouse_input(&mut host, false, MouseButton::Right, false);
        assert!(host.input.endpoints[&tab].pending_local_paste.is_none());

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[<35;2;1M\x1b[<0;2;1M\x1b[<0;2;1m|"
        );
    }

    #[test]
    fn clicks_and_wheels_wait_for_the_selected_tab_to_be_presented() {
        let (mut host, _) = headless_host();
        let first = TabId(1);
        let tab = TabId(2);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1049;1003;1006h");
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "clipboard");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        set_mouse_grid(&host, 2, Some(first));
        let bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (640, bar + 384);
        handle_cursor_moved(&mut host, 12.0, f64::from(bar + 8), false);
        let click = |host: &mut WindowHost, button| {
            handle_mouse_input(host, true, button, false);
            handle_mouse_input(host, false, button, false);
        };
        click(&mut host, MouseButton::Right);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.keyboard.modifiers = ModifiersState::SHIFT;
        click(&mut host, MouseButton::Right);
        assert!(host.input.endpoints[&tab].pending_local_paste.is_none());

        host.keyboard.modifiers = ModifiersState::empty();
        host.render.input_state.lock().last_presented_tab = Some(tab);
        click(&mut host, MouseButton::Right);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[<2;2;1M\x1b[<2;2;1m\x1b[<64;2;1M|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_mouse_selection_copies_the_displayed_word() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        term.process(b"visible text\x1b[?2026h\rprivate text");
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let (scene, _) = crate::session::scene_for_synchronized_update(
            endpoint.snapshot_output.lock().output_buffer(),
            None,
        );
        let scene = scene.unwrap();
        assert!(
            !endpoint
                .terminal
                .lock()
                .matches_render_snapshot(&scene.snapshot)
        );
        endpoint.route.commit_presentation(scene.clone());
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        {
            let mut layout = host.render.input_state.lock();
            layout.cell_width = 8;
            layout.cell_height = 16;
            layout.gutter_width = 0;
            layout.tab_count = 1;
        }
        host.metrics.window_size = (640, 408);
        let offset =
            renderer41::layout::terminal_block_y_offset_rows(&scene.snapshot.rows, &scene.snapshot);
        host.mouse.pos = (9.0, 25.0 + 16.0 * f64::from(offset));

        for _ in 0..2 {
            handle_terminal_mouse_input(&mut host, true, MouseButton::Left);
            assert!(host.mouse.left_drag_active);
            handle_mouse_input(&mut host, false, MouseButton::Left, false);
        }
        let endpoint = &host.input.endpoints[&tab];
        assert_eq!(
            endpoint
                .terminal
                .lock()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("visible")
        );
        let mut painted = (*scene.snapshot).clone();
        crate::session::captured_selection_for_scene(&endpoint.route, &scene)
            .unwrap()
            .apply_highlights(&mut painted);
        assert_eq!(
            painted.rows[0]
                .selected
                .iter()
                .filter(|&&selected| selected)
                .count(),
            7
        );

        host.mouse.last_click_time = None;
        handle_terminal_mouse_input(&mut host, true, MouseButton::Left);
        host.mouse.pos.0 = 9.0 * 8.0;
        assert!(extend_selection_to_mouse(&mut host));
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        let endpoint = &host.input.endpoints[&tab];
        assert_eq!(
            endpoint
                .terminal
                .lock()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("isible te")
        );

        endpoint
            .route
            .commit_presentation(crate::session::PresentedTerminalScene {
                snapshot: std::sync::Arc::new((*scene.snapshot).clone()),
                ..scene.clone()
            });
        assert!(endpoint.route.captured_selection().is_some());

        let changed = {
            let (_, snapshot) = terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
            snapshot.output_buffer().clone()
        };
        endpoint
            .route
            .commit_presentation(crate::session::PresentedTerminalScene {
                snapshot: changed,
                ..scene
            });
        assert!(endpoint.route.captured_selection().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_output_clearing_a_displayed_selection_does_not_enable_right_click_paste() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "do not paste");
        term.process(b"visible text");
        let selection = start_document_selection(term.active(), 0, 0, SelectionMode::Word);
        term.set_selection(selection);
        assert!(term.has_selection());
        term.process(b"\x1b[?2026h\x1b[2J");
        assert!(!term.has_selection());
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let (scene, _) = crate::session::scene_for_synchronized_update(
            endpoint.snapshot_output.lock().output_buffer(),
            None,
        );
        let scene = scene.unwrap();
        assert!(
            scene
                .snapshot
                .rows
                .iter()
                .any(|row| row.selected.contains(&true))
        );
        endpoint.route.commit_presentation(scene);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        set_mouse_grid(&host, 1, Some(tab));
        let bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (640, bar + 384);
        handle_cursor_moved(&mut host, 20.0, f64::from(bar + 8), false);
        handle_mouse_input(&mut host, true, MouseButton::Right, false);
        handle_mouse_input(&mut host, false, MouseButton::Right, false);

        let endpoint = &host.input.endpoints[&tab];
        assert!(endpoint.pending_local_paste.is_none());
        assert_eq!(
            endpoint
                .terminal
                .lock()
                .clipboard
                .get(ClipboardKind::Clipboard)
                .as_deref(),
            Some("do not paste")
        );
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_presentation_lag_selects_only_displayed_text() {
        for (update, keep_highlight) in [
            (b"\x1b[2;1Hupdated".as_slice(), true),
            (b"\x1b[1;1Hprivate".as_slice(), false),
        ] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.clipboard = clip41::Clipboard::in_memory();
            term.process(b"visible text\r\nsecond row");
            let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
            let scene = crate::session::PresentedTerminalScene {
                snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
                images: Default::default(),
                blink_sampled_at: std::time::Instant::now(),
            };
            endpoint.route.commit_presentation(scene.clone());
            let next_scene = {
                let mut terminal = endpoint.terminal.lock();
                terminal41::TerminalProcessor::new().process_bytes(&mut terminal, update);
                assert!(!terminal_scene_is_frozen(&endpoint, &terminal));
                assert!(!terminal.matches_render_snapshot(&scene.snapshot));
                let (_, snapshot) = terminal41::terminal_snapshot_buffer(&mut terminal);
                crate::session::PresentedTerminalScene {
                    snapshot: snapshot.output_buffer().clone(),
                    ..scene.clone()
                }
            };
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            {
                let mut layout = host.render.input_state.lock();
                layout.cell_width = 8;
                layout.cell_height = 16;
                layout.gutter_width = 0;
                layout.tab_count = 1;
                layout.last_presented_tab = Some(tab);
            }
            host.metrics.window_size = (640, 408);
            let offset = renderer41::layout::terminal_block_y_offset_rows(
                &scene.snapshot.rows,
                &scene.snapshot,
            );
            host.mouse.pos = (9.0, 25.0 + 16.0 * f64::from(offset));

            host.mouse.position_known = true;

            for _ in 0..2 {
                handle_mouse_input(&mut host, true, MouseButton::Left, false);
                assert!(host.mouse.left_drag_active);
                handle_mouse_input(&mut host, false, MouseButton::Left, false);
            }
            assert!(
                copy_active_selection_to_clipboard(
                    &mut host,
                    tab,
                    ClipboardKind::Clipboard,
                    false,
                    false,
                )
                .is_some()
            );
            let endpoint = &host.input.endpoints[&tab];
            assert!(endpoint.terminal.lock().selection().is_none());
            for kind in [ClipboardKind::Primary, ClipboardKind::Clipboard] {
                assert_eq!(
                    endpoint.terminal.lock().clipboard.get(kind).as_deref(),
                    Some("visible")
                );
            }

            let mut painted = (*next_scene.snapshot).clone();
            let selection =
                crate::session::captured_selection_for_scene(&endpoint.route, &next_scene);
            assert_eq!(selection.is_some(), keep_highlight);
            if let Some(selection) = selection {
                selection.apply_highlights(&mut painted);
                assert_eq!(
                    painted.rows[0]
                        .selected
                        .iter()
                        .filter(|&&selected| selected)
                        .count(),
                    7
                );
            }
            endpoint.route.commit_presentation(next_scene);
            assert_eq!(
                endpoint.route.captured_selection().is_some(),
                keep_highlight
            );
            if keep_highlight {
                host.keyboard.physical_modifiers.shift_left = true;
                host.mouse.pos = (49.0, host.mouse.pos.1 + 16.0);
                handle_mouse_input(&mut host, true, MouseButton::Left, false);
                assert!(host.mouse.selection_drag_moved);
                handle_mouse_input(&mut host, false, MouseButton::Left, false);
                assert_eq!(
                    host.input.endpoints[&tab]
                        .terminal
                        .lock()
                        .clipboard
                        .get(ClipboardKind::Primary)
                        .as_deref(),
                    Some("visible text\nupdated")
                );
            }
        }
    }

    #[test]
    fn captured_drag_resumes_autoscroll_when_presentation_catches_up() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let lines = (0..25)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        term.process(lines.as_bytes());
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let scene = crate::session::PresentedTerminalScene {
            snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
            images: Default::default(),
            blink_sampled_at: Instant::now(),
        };
        endpoint.route.commit_presentation(scene.clone());
        let current_scene = {
            let mut terminal = endpoint.terminal.lock();
            terminal41::TerminalProcessor::new().process_bytes(&mut terminal, b"\rnew bottom row");
            assert!(!terminal.matches_render_snapshot(&scene.snapshot));
            let (_, snapshot) = terminal41::terminal_snapshot_buffer(&mut terminal);
            crate::session::PresentedTerminalScene {
                snapshot: snapshot.output_buffer().clone(),
                ..scene
            }
        };
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        set_mouse_grid(&host, 1, Some(tab));
        let bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (640, bar + 384);
        handle_cursor_moved(&mut host, 41.0, f64::from(bar + 24), false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 1.0, f64::from(bar + 1), false);
        host.tick();

        let endpoint = &host.input.endpoints[&tab];
        assert!(host.mouse.selection_drag_moved);
        assert!(endpoint.route.captured_selection().is_some());
        assert_eq!(view::viewport_offset(endpoint.terminal.lock().active()), 0);
        assert!(host.mouse.selection_autoscroll_next.is_some());
        endpoint.route.commit_presentation(current_scene);

        host.mouse.selection_autoscroll_next = Some(Instant::now());
        host.tick();
        let endpoint = &host.input.endpoints[&tab];
        assert_eq!(view::viewport_offset(endpoint.terminal.lock().active()), 1);
        assert!(endpoint.route.captured_selection().is_none());
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("line 0\nline 1\nline 2")
        );
    }

    #[cfg(unix)]
    #[test]
    fn autoscrolled_drag_can_return_inside_with_its_origin_offscreen() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.clipboard = clip41::Clipboard::in_memory();
        let lines = (0..10)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        term.process(lines.as_bytes());
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let scene = crate::session::PresentedTerminalScene {
            snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
            images: Default::default(),
            blink_sampled_at: Instant::now(),
        };
        endpoint.route.commit_presentation(scene.clone());
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        set_mouse_grid(&host, 1, Some(tab));
        let bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (160, bar + 48);
        handle_cursor_moved(&mut host, 41.0, f64::from(bar + 24), false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 1.0, f64::from(bar + 4), false);
        for _ in 0..4 {
            host.mouse.selection_autoscroll_next = Some(Instant::now());
            host.tick();
        }

        let endpoint = &host.input.endpoints[&tab];
        let snapshot = {
            let mut terminal = endpoint.terminal.lock();
            assert_eq!(view::viewport_offset(terminal.active()), 4);
            let (_, snapshots) = terminal41::terminal_snapshot_buffer(&mut terminal);
            snapshots.output_buffer().clone()
        };
        endpoint
            .route
            .commit_presentation(crate::session::PresentedTerminalScene { snapshot, ..scene });
        host.mouse.selection_autoscroll_next = Some(Instant::now());
        host.tick();
        assert_eq!(
            view::viewport_offset(host.input.endpoints[&tab].terminal.lock().active()),
            5
        );

        // The middle row still displays line 4 even though live has scrolled
        // one more row. Move inside it and release before another frame.
        handle_cursor_moved(&mut host, 41.0, f64::from(bar + 24), false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("4\nline 5\nline 6\nline 7\nline 8")
        );
    }

    #[test]
    fn drag_started_live_copies_the_displayed_row_after_output_changes() {
        drag_started_live_copies_the_displayed_row(false);
    }

    #[test]
    fn drag_started_live_extends_on_the_displayed_scene_during_synchronized_output() {
        drag_started_live_copies_the_displayed_row(true);
    }

    fn drag_started_live_copies_the_displayed_row(synchronized: bool) {
        for drag_before_update in [false, true] {
            let (mut host, _) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.clipboard = clip41::Clipboard::in_memory();
            term.process(b"visible text\r\nsecond row");
            let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
            let scene = crate::session::PresentedTerminalScene {
                snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
                images: Default::default(),
                blink_sampled_at: Instant::now(),
            };
            assert!(
                endpoint
                    .terminal
                    .lock()
                    .matches_render_snapshot(&scene.snapshot)
            );
            let offset = renderer41::layout::terminal_block_y_offset_rows(
                &scene.snapshot.rows,
                &scene.snapshot,
            );
            endpoint.route.commit_presentation(scene);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            {
                let mut layout = host.render.input_state.lock();
                layout.cell_width = 8;
                layout.cell_height = 16;
                layout.gutter_width = 0;
                layout.tab_count = 1;
                layout.last_presented_tab = Some(tab);
            }
            host.metrics.window_size = (640, 408);
            let first_row_y = 25.0 + 16.0 * f64::from(offset);
            handle_cursor_moved(&mut host, 1.0, first_row_y, false);
            handle_mouse_input(&mut host, true, MouseButton::Left, false);
            assert!(host.mouse.left_drag_active);
            if drag_before_update {
                handle_cursor_moved(&mut host, 25.0, first_row_y, false);
                assert!(host.mouse.selection_drag_moved);
            }
            let endpoint = &host.input.endpoints[&tab];
            assert!(endpoint.route.captured_selection().is_none());
            {
                let mut terminal = endpoint.terminal.lock();
                let mut processor = terminal41::TerminalProcessor::new();
                if synchronized {
                    processor.process_bytes(&mut terminal, b"\x1b[?2026h\x1b[1;1Hhidden");
                }
                processor.process_bytes(&mut terminal, b"\x1b[2;1Hsecret");
            }

            handle_cursor_moved(&mut host, 41.0, first_row_y + 16.0, false);
            handle_mouse_input(&mut host, false, MouseButton::Left, false);
            assert_eq!(
                host.input.endpoints[&tab]
                    .terminal
                    .lock()
                    .clipboard
                    .get(ClipboardKind::Primary)
                    .as_deref(),
                Some("visible text\nsecond")
            );
        }
    }
}

mod chrome;
mod gutter_popup;
mod reporting;
mod wheel;

use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

use clip41::ClipboardKind;
#[cfg(test)]
use config41::keybindings::Action;
#[cfg(test)]
use renderer41::GutterCopyAction;
#[cfg(test)]
use renderer41::GutterMenuAction;
use renderer41::PermissionChoice;
use renderer41::TabMenuAction;
#[cfg(test)]
use renderer41::TabMenuLayout;
#[cfg(test)]
use renderer41::build_tab_bar_layout;
use terminal41::MouseButton as TermMouseButton;
use terminal41::MouseEventKind;
#[cfg(test)]
use terminal41::PasteMode;
use terminal41::Terminal;
#[cfg(test)]
use terminal41::prompt::CommandBlockCommand;
#[cfg(test)]
use terminal41::prompt::CommandTextSource;
#[cfg(test)]
use terminal41::selection::SelectionMode;
#[cfg(test)]
use terminal41::selection::start_document_selection;
use terminal41::view;
pub(crate) use wheel::WheelScroll;
pub(crate) use wheel::handle_mouse_wheel;
use winit::event::MouseButton;
#[cfg(test)]
use winit::keyboard::ModifiersState;
#[cfg(all(test, not(target_os = "macos")))]
use winit::window::ResizeDirection;

use self::chrome::PointerChromeSnapshot;
pub(super) use self::chrome::active_pane_rect;
use self::chrome::capture_pointer_button;
#[cfg(test)]
use self::chrome::capture_pointer_chrome;
use self::chrome::capture_pointer_move;
use self::chrome::divider_cursor_icon;
pub(crate) use self::chrome::finish_tab_drag;
use self::chrome::handle_tab_bar_mouse_input;
#[cfg(not(target_os = "macos"))]
use self::chrome::handle_window_resize;
use self::chrome::in_drop_bar;
pub(super) use self::chrome::pointer_on_window_resize_border;
#[cfg(test)]
use self::chrome::tab_drag_target_at_x;
pub(crate) use self::chrome::tab_drop_before;
pub(crate) use self::chrome::tab_drop_in_bar;
#[cfg(all(test, not(target_os = "macos")))]
use self::chrome::try_window_resize;
pub(super) use self::chrome::update_pointer;
use self::chrome::update_pointer_for_hit;
use self::chrome::update_tab_drag;
use self::chrome::window_resize_direction;
use self::gutter_popup::PopupHit;
pub(super) use self::gutter_popup::close_gutter_popup;
use self::gutter_popup::execute_popup_action;
#[cfg(test)]
use self::gutter_popup::format_duration;
use self::gutter_popup::open_gutter_popup;
#[cfg(test)]
use self::gutter_popup::popup_copy_command_text;
#[cfg(test)]
use self::gutter_popup::popup_rerun_paste;
use self::reporting::app_mouse_motion_at;
#[cfg(test)]
use self::reporting::app_mouse_report_position_at;
#[cfg(test)]
use self::reporting::app_mouse_report_position_for_terminal;
use self::reporting::app_mouse_report_position_in_rect;
#[cfg(test)]
use self::reporting::mouse_modifiers;
use self::reporting::mouse_report;
use self::reporting::release_reported_mouse_button;
pub(super) use self::reporting::release_tab_mouse_buttons;
use self::reporting::report_mouse_press_to_app;
use self::reporting::send_reported_mouse_button;
use self::reporting::terminal_mouse_button;
use super::InputEndpoint;
#[cfg(test)]
use super::KeyboardRuntime;
use super::ModalInput;
#[cfg(test)]
use super::MouseReportPosition;
use super::PermissionDecision;
#[cfg(test)]
use super::PopupRerunPasteTarget;
#[cfg(test)]
use super::TabDrag;
use super::TabId;
use super::ViewId;
use super::WindowHost;
#[cfg(test)]
use super::command_editor_view_open_for_input_tab;
use super::selection::SelectionExtension;
use super::selection::SelectionPointer;
#[cfg(test)]
use super::selection::captured_selection_cell;
use super::selection::extend_pointer_selection;
#[cfg(test)]
use super::selection::extend_selection_to_mouse;
use super::selection::finish_mouse_selection;
use super::selection::pointer_autoscroll_direction;
use super::selection::pointer_over_status;
use super::selection::set_selection_autoscroll_direction;
use super::selection::start_terminal_selection;
#[cfg(test)]
use super::selection::status_line_at_pointer;
use super::selection::terminal_output_is_synchronized;
#[cfg(test)]
use super::selection::terminal_scene_is_frozen;
use crate::app_events::WindowLifecycleEvent;
#[cfg(test)]
use crate::renderer::RenderEvent;
#[cfg(test)]
use crate::renderer::TabReorderDestination;
use crate::session::PresentedTerminalScene;
use crate::window_host::geometry::LayoutMetrics;
#[cfg(test)]
use crate::window_host::interaction::layout_snapshot;
use crate::window_host::interaction::update_tab_context_menu;
use crate::window_host::paste::LocalPasteDestination;
use crate::window_host::permission_dispatch::settle_permission_modal;
use crate::window_host::selection::copy_active_selection_to_clipboard;
use crate::window_host::selection::stop_selection_drag;

pub(crate) fn handle_cursor_moved(
    host: &mut WindowHost,
    x: f64,
    y: f64,
    over_another_bar: bool,
) {
    host.mouse.pos = (x, y);
    host.mouse.position_known = true;
    let resize_direction = window_resize_direction(host);
    let (chrome, hover_changed) = capture_pointer_move(host, resize_direction.is_some());
    if chrome.modal.is_some() || chrome.popup_hit.is_some() {
        host.mouse.last_motion_position = None;
        if chrome.modal.is_some() {
            update_pointer_for_hit(
                host,
                None,
                chrome.in_tab_bar,
                Default::default(),
                resize_direction,
            );
        }
        if hover_changed {
            host.redraw_pointer();
        }
        return;
    }

    if chrome.tab_drag.is_some() {
        let in_bar =
            !over_another_bar && in_drop_bar(chrome.layout, host.metrics.window_size, (x, y));
        update_tab_drag(host, in_bar);
        if in_bar {
            host.set_cursor_icon(winit::window::CursorIcon::Grabbing);
        }
        host.redraw_pointer();
        return;
    }

    if let Some((tab_id, divider)) = host.mouse.divider_drag {
        let constraints = crate::split_state::layout_constraints(
            chrome.layout.cell_width,
            chrome.layout.cell_height,
            chrome.layout.gutter_width,
            chrome.pane_divider_width,
        );
        let ratio = term41::split::divider_ratio_at(divider, x, y, constraints);
        super::interaction::send(
            &host.render,
            crate::renderer::RenderEvent::SetDividerRatio {
                tab_id,
                node_id: divider.node_id,
                ratio,
            },
        );
        host.set_cursor_icon(divider_cursor_icon(divider.axis));
        return;
    }

    let motion = move_terminal_pointer(host, chrome);
    update_pointer_for_hit(
        host,
        Some(motion.hit),
        chrome.in_tab_bar,
        motion.icon,
        resize_direction,
    );
    if let Some(error) = motion.error {
        host.show_pty_write_error(error, super::interaction::PtyWriteKind::Input);
    }
    if motion.changed {
        host.notify_interaction_changed();
    } else if hover_changed {
        host.redraw_pointer();
    }
}

struct PointerMotion {
    hit: PointerHit,
    icon: winit::window::CursorIcon,
    changed: bool,
    error: Option<std::io::Error>,
}

fn move_terminal_pointer(
    host: &mut WindowHost,
    chrome: PointerChromeSnapshot,
) -> PointerMotion {
    let mut motion = PointerMotion {
        hit: PointerHit::Other,
        icon: Default::default(),
        changed: false,
        error: None,
    };
    let active_press = host
        .input
        .active_tab
        .is_some_and(|active| reported_motion_press(&host.mouse, active).is_some());
    let locked_to_active = host.mouse.left_drag_active || active_press;
    if !locked_to_active && let term41::split::SplitHit::Divider(divider) = chrome.split_hit {
        if let Some(prev) = host.mouse.hovered_pane.take() {
            super::events::notify_pointer_left(host, prev);
        }
        host.mouse.last_motion_position = None;
        motion.hit = PointerHit::Divider(divider.axis);
        motion.icon = divider_cursor_icon(divider.axis);
        return motion;
    }
    let (tab, pane_rect, pane_presented) = if !locked_to_active
        && let term41::split::SplitHit::Pane { view_id, rect } = chrome.split_hit
    {
        (view_id, rect, chrome.hit_pane_presented)
    } else {
        let Some(active) = host.input.active_tab else {
            return motion;
        };
        (
            active,
            chrome.active_pane_rect,
            chrome.active_pane_presented,
        )
    };
    if let Some(prev) = host.mouse.hovered_pane.replace(tab)
        && prev != tab
    {
        super::events::notify_pointer_left(host, prev);
    }
    let ready = pane_is_presented(host, pane_presented, chrome.last_presented_tab);
    let Some(target) = host.input.endpoints.get_mut(&tab) else {
        return motion;
    };
    let pointer = SelectionPointer {
        mouse: &host.mouse,
        layout: chrome.layout,
        rect: pane_rect,
    };
    let modifiers = reporting::mouse_modifiers(&host.keyboard);
    let shared_terminal = Arc::clone(&target.terminal);
    let mut terminal = shared_terminal.lock();
    let (selection, report, autoscroll) = target.route.with_presentation(|scene, captured| {
        let snapshot = PointerTerminalSnapshot::capture(target, &terminal, scene, pointer);
        motion.hit =
            terminal_pointer_hit(tab, chrome.layout, pane_rect, pointer.mouse.pos, snapshot);
        if !ready {
            return (SelectionExtension::Unchanged, None, None);
        }
        if matches!(motion.hit, PointerHit::Status) {
            return (SelectionExtension::Unchanged, None, None);
        }
        let selection = if pointer.mouse.left_drag_active && host.input.active_tab == Some(tab) {
            extend_pointer_selection(pointer, target, &mut terminal, scene, captured)
        } else {
            SelectionExtension::Unchanged
        };
        let report = if selection == SelectionExtension::Unchanged
            && !matches!(motion.hit, PointerHit::Find(_))
        {
            app_mouse_motion_at(target, &terminal, scene, pointer, modifiers.shift)
        } else {
            None
        };
        let autoscroll = if selection != SelectionExtension::Unchanged {
            pointer_autoscroll_direction(pointer, target, &terminal, scene, captured.is_some())
        } else {
            None
        };
        (selection, report, autoscroll)
    });
    if matches!(motion.hit, PointerHit::Status) {
        set_selection_autoscroll_direction(&mut host.mouse, None);
    }
    if selection != SelectionExtension::Unchanged {
        set_selection_autoscroll_direction(&mut host.mouse, autoscroll);
        host.mouse.selection_drag_moved = true;
        motion.changed = true;
    } else if let Some((position, motion_key)) = report {
        let motion_key = (tab, motion_key);
        if host.mouse.last_motion_position != Some(motion_key) {
            let press = reported_motion_press(&host.mouse, tab);
            let button = press
                .and_then(|(button, _)| terminal_mouse_button(button))
                .unwrap_or(TermMouseButton::None);
            let report = send_reported_mouse_button(
                target,
                &mut terminal,
                mouse_report(MouseEventKind::Motion, button, position, modifiers),
                press.map(|(_, delivery)| delivery),
                None,
            );
            motion.changed = report.wrote_bytes || report.pointer_changed;
            match report.delivery {
                Ok(Some(_)) => {
                    if let Some((button, _)) = press
                        && let Some(original) = host.mouse.reported_presses.get_mut(&button)
                    {
                        original.last_position = position;
                    }
                    host.mouse.last_motion_position = Some(motion_key);
                }
                Ok(None) => host.mouse.last_motion_position = None,
                Err(error) => {
                    host.mouse.last_motion_position = None;
                    motion.error = Some(error);
                }
            }
        }
    } else {
        host.mouse.last_motion_position = None;
    }
    motion.icon = terminal.pane().modes.pointer;
    drop(terminal);
    if selection == SelectionExtension::Live {
        super::selection::clear_command_editor_selection_for_tab(host, tab);
    }
    motion
}

fn reported_motion_press(
    mouse: &super::state::MouseRuntime,
    tab: ViewId,
) -> Option<(MouseButton, &super::MouseDelivery)> {
    let buttons = &mouse.mouse_buttons;
    [
        (MouseButton::Left, buttons.left),
        (MouseButton::Middle, buttons.middle),
        (MouseButton::Right, buttons.right),
    ]
    .into_iter()
    .find_map(|(button, held)| {
        let press = mouse.reported_presses.get(&button)?;
        (held && press.tab == tab && !press.delivery.input.discarded())
            .then_some((button, &press.delivery))
    })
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
    let (mut chrome, hover_cleared) = capture_pointer_button(host, pressed);
    if !pressed {
        host.mouse.mouse_buttons.set(button, false);
        if button == MouseButton::Left && host.mouse.divider_drag.take().is_some() {
            update_pointer(host);
            return;
        }
        if let Some(press) = host.mouse.reported_presses.remove(&button) {
            let position = if host.mouse.position_known
                && host.input.active_tab == Some(press.tab)
                && pane_is_presented(
                    host,
                    chrome.active_pane_presented,
                    chrome.last_presented_tab,
                )
                && !matches!(
                    pointer_hit_for_pane(host, chrome, press.tab, chrome.active_pane_rect).0,
                    PointerHit::Find(_)
                ) {
                app_mouse_report_position_in_rect(
                    host,
                    chrome.layout,
                    chrome.active_pane_rect,
                    host.mouse.pos.0,
                    host.mouse.pos.1,
                )
                .unwrap_or(press.last_position)
            } else {
                press.last_position
            };
            if let Some(button) = terminal_mouse_button(button) {
                release_reported_mouse_button(
                    host,
                    press.tab,
                    button,
                    position,
                    &press.delivery,
                    press.release,
                );
            }
            return;
        }
    }
    if let Some(owner) = chrome.modal {
        stop_selection_drag(&mut host.mouse);
        #[cfg(not(target_os = "macos"))]
        if handle_window_resize(host, pressed, button) {
            return;
        }
        if !pressed && button == MouseButton::Left && chrome.tab_drag.is_some() {
            finish_tab_drag(host);
        }
        handle_modal_mouse_input(host, chrome, owner, pressed, button);
        return;
    }
    cancel_overlay_mouse_press(&mut host.mouse);
    if hover_cleared {
        host.notify_interaction_changed();
    }
    if !pressed
        && button == MouseButton::Left
        && let Some(drag) = chrome.tab_drag
    {
        finish_tab_drag(host);
        if over_another_bar || !in_drop_bar(chrome.layout, host.metrics.window_size, host.mouse.pos)
        {
            host.render
                .event_proxy
                .send_lifecycle_event(WindowLifecycleEvent::DropTab(drag.tab_id, host.mouse.pos));
        }
        return;
    }
    let Some(term_button) = terminal_mouse_button(button) else {
        return;
    };
    // Popups can cover the tab bar in short windows. Give their visible rows
    // priority over the chrome and keep them usable while the next tab loads.
    if pressed && let Some(hit) = chrome.popup_hit {
        host.mouse.mouse_buttons.set(button, true);
        handle_popup_mouse_input(host, chrome, true, button, PointerHit::Popup(hit));
        return;
    }
    #[cfg(not(target_os = "macos"))]
    if handle_window_resize(host, pressed, button) {
        return;
    }
    host.mouse.mouse_buttons.set(button, pressed);

    if pressed && handle_tab_bar_mouse_input(host, chrome, button) {
        return;
    }
    if pressed
        && button == MouseButton::Left
        && !chrome.tab_menu_open
        && chrome.gutter_popup_tab.is_none()
        && let term41::split::SplitHit::Divider(divider) = chrome.split_hit
        && let Some(tab_id) = chrome.split_tab_id
    {
        host.mouse.divider_drag = Some((tab_id, divider));
        host.set_cursor_icon(divider_cursor_icon(divider.axis));
        host.notify_interaction_changed();
        return;
    }
    if pressed
        && !chrome.tab_menu_open
        && let term41::split::SplitHit::Pane { view_id, rect } = chrome.split_hit
        && host.input.active_tab != Some(view_id)
    {
        super::events::select_input_pane(host, view_id);
        if host.input.active_tab != Some(view_id) {
            return;
        }
        chrome.active_pane_rect = rect;
        chrome.active_pane_presented = chrome.hit_pane_presented;
        chrome.editor_open =
            super::command_runtime::command_editor_is_open_for_tab(&host.render, view_id);
    }
    let terminal_ready = !pressed
        || pane_is_presented(
            host,
            chrome.active_pane_presented,
            chrome.last_presented_tab,
        );
    let hit = if !terminal_ready {
        PointerHit::Other
    } else if let term41::split::SplitHit::Divider(divider) = chrome.split_hit {
        PointerHit::Divider(divider.axis)
    } else {
        match host.input.active_tab {
            Some(active) => pointer_hit_for_pane(host, chrome, active, chrome.active_pane_rect).0,
            None => PointerHit::Other,
        }
    };
    if handle_popup_mouse_input(host, chrome, pressed, button, hit) == MouseHandling::Handled
        || !terminal_ready
        || handle_search_mouse_input(host, pressed, button, hit) == MouseHandling::Handled
        || matches!(hit, PointerHit::Status | PointerHit::Divider(_)) && pressed
    {
        return;
    }
    if pressed {
        host.mouse.last_motion_position = None;
    }
    if finish_mouse_selection(host, pressed, button)
        || (pressed
            && report_mouse_press_to_app(
                host,
                chrome.layout,
                chrome.active_pane_rect,
                button,
                term_button,
            ) == MouseHandling::Handled)
    {
        return;
    }
    if !pressed {
        return;
    }
    match button {
        MouseButton::Left => {
            if let Some((tab, url)) = start_terminal_selection(
                host,
                chrome.layout,
                chrome.active_pane_rect,
                chrome.active_pane_presented,
            ) && terminal41::is_openable_url(&url)
            {
                super::permission_dispatch::request_permission(
                    host,
                    tab,
                    super::PermissionRequest::OpenLink(url),
                );
            }
        }
        MouseButton::Right | MouseButton::Middle => {
            paste_or_copy_at_pointer(host, button, chrome.editor_open)
        }
        _ => {}
    }
}

fn paste_or_copy_at_pointer(
    host: &mut WindowHost,
    button: MouseButton,
    editor_open: bool,
) {
    let Some(tab_id) = host.input.active_tab else {
        return;
    };
    let kind = if button == MouseButton::Right {
        ClipboardKind::Clipboard
    } else {
        ClipboardKind::Primary
    };
    if button == MouseButton::Right
        && copy_active_selection_to_clipboard(host, tab_id, kind, true, editor_open).is_some()
    {
        host.notify_interaction_changed();
        return;
    }
    if editor_open && crate::window_host::paste::request_editor_paste(host, tab_id, kind) {
        host.notify_interaction_changed();
        return;
    }
    crate::window_host::paste::request_local_paste(
        host,
        tab_id,
        kind,
        LocalPasteDestination::Terminal,
    );
    if button == MouseButton::Right {
        host.notify_interaction_changed();
    }
}

fn pane_is_presented(
    host: &WindowHost,
    pane_presented: bool,
    last_presented_tab: Option<ViewId>,
) -> bool {
    if pane_presented {
        return true;
    }
    if let Some(window) = &host.window {
        window.request_redraw();
    }
    host.window.is_none() && last_presented_tab.is_none()
}

pub(super) fn cancel_overlay_mouse_press(mouse: &mut super::state::MouseRuntime) {
    mouse.overlay_mouse_press = None;
}

fn handle_modal_mouse_input(
    host: &mut WindowHost,
    chrome: PointerChromeSnapshot,
    owner: ModalInput,
    pressed: bool,
    button: MouseButton,
) {
    if owner == ModalInput::WindowPicker {
        super::handle_window_picker_mouse(host, pressed, button);
        return;
    }
    if button != MouseButton::Left {
        return;
    }
    match owner {
        ModalInput::Permission => handle_permission_mouse(host, chrome, pressed),
        ModalInput::CommandPalette => handle_palette_mouse(host, pressed),
        _ => cancel_overlay_mouse_press(&mut host.mouse),
    }
}

fn handle_permission_mouse(
    host: &mut WindowHost,
    chrome: PointerChromeSnapshot,
    pressed: bool,
) {
    use super::state::OverlayMousePress;

    let button = chrome
        .permission_button
        .filter(|_| super::permission_dispatch::permission_input_focused(host));
    if pressed {
        host.mouse.overlay_mouse_press =
            button.map(|(choice, geometry)| OverlayMousePress::Permission(choice, geometry));
        return;
    }
    let Some(OverlayMousePress::Permission(choice, geometry)) =
        host.mouse.overlay_mouse_press.take()
    else {
        return;
    };
    if button != Some((choice, geometry)) {
        return;
    }
    match choice {
        PermissionChoice::Allow => settle_permission_modal(host, PermissionDecision::Allow),
        PermissionChoice::Deny => settle_permission_modal(host, PermissionDecision::Deny),
        PermissionChoice::Previous => {
            super::permission_dispatch::navigate_permission_modal(host, false)
        }
        PermissionChoice::Next => super::permission_dispatch::navigate_permission_modal(host, true),
    }
}

fn handle_palette_mouse(
    host: &mut WindowHost,
    pressed: bool,
) {
    use super::command_palette::PaletteClick;
    use super::command_palette::PaletteOverlay;
    use super::command_palette::palette_click;

    let Some(PaletteClick::Row(row)) = palette_click(host, PaletteOverlay::Command, pressed) else {
        return;
    };
    let Some(tab) = host.input.active_tab else {
        return;
    };
    let Some(palette) = host.modals.command_palette_mut() else {
        return;
    };
    if palette.selected != row {
        palette.selected = row;
        host.sync_palette_view();
    }
    if let Some(invocation) = super::command_palette::accept_command_palette_selection(host) {
        super::actions::dispatch_action(host, invocation, tab);
    }
}

fn handle_popup_mouse_input(
    host: &mut WindowHost,
    chrome: PointerChromeSnapshot,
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
                PopupHit::Gutter(action, _)
                    if pane_is_presented(
                        host,
                        chrome.active_pane_presented,
                        chrome.last_presented_tab,
                    ) =>
                {
                    execute_popup_action(host, action);
                }
                PopupHit::Gutter(..) => {}
            }
        }
        return MouseHandling::Handled;
    }

    let tab_open = chrome.tab_menu_open;
    let gutter_open = chrome.gutter_popup_tab.is_some();
    if tab_open {
        update_tab_context_menu(&host.render, None);
    }
    let in_gutter = left_press && matches!(hit, PointerHit::Gutter);
    let opened = in_gutter && open_gutter_popup(host, chrome);
    let dismiss_gutter = gutter_open && (left_press || button == MouseButton::Middle) && !opened;
    if dismiss_gutter {
        close_gutter_popup(&host.render, &host.input);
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
            crate::window_host::paste::request_local_paste(
                host,
                tab_id,
                kind,
                LocalPasteDestination::Search,
            );
        }
    } else if button == MouseButton::Left && host.mouse.left_drag_active {
        return MouseHandling::Unhandled;
    }
    MouseHandling::Handled
}

fn search_bar_tab_at_pointer(
    tab: ViewId,
    layout: LayoutMetrics,
    pane_rect: view41::ViewRect,
    pos: (f64, f64),
    rows: Option<u32>,
) -> Option<ViewId> {
    let rows = rows?;
    let pitch = layout.pane_row_pitch(pane_rect.height, rows, true);
    let bounds = renderer41::overlay::search_bar_y(rows, pitch, pane_rect.y as f32);
    ((f64::from(pane_rect.x)..f64::from(pane_rect.right())).contains(&pos.0)
        && (f64::from(bounds.start)..f64::from(bounds.end)).contains(&pos.1))
    .then_some(tab)
}

pub(crate) fn execute_tab_menu_action(
    host: &mut WindowHost,
    action: TabMenuAction,
    tab_id: TabId,
) {
    match action {
        TabMenuAction::NewTabToRight => {
            super::events::open_input_tab_after(host, tab_id);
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

#[derive(Clone, Copy)]
enum PointerHit {
    Popup(PopupHit),
    Divider(term41::split::SplitAxis),
    Find(ViewId),
    Status,
    Gutter,
    Other,
}

#[derive(Clone, Copy)]
struct PointerTerminalSnapshot {
    displayed_search_rows: Option<u32>,
    live_search_rows: Option<u32>,
    over_status: bool,
    alt_screen: bool,
}

impl PointerTerminalSnapshot {
    fn capture(
        target: &InputEndpoint,
        terminal: &Terminal,
        scene: Option<&PresentedTerminalScene>,
        pointer: SelectionPointer<'_>,
    ) -> Self {
        let displayed_search_rows = scene
            .filter(|scene| scene.snapshot.search_active)
            .map(|scene| scene.snapshot.total_rows);
        let live_search_rows = (terminal.search().is_active()
            && !scene.is_some_and(PresentedTerminalScene::is_synchronized)
            && !terminal_output_is_synchronized(target, terminal))
        .then(|| view::total_rows(terminal.active(), terminal.viewport()));
        Self {
            displayed_search_rows,
            live_search_rows,
            over_status: pointer_over_status(
                terminal,
                scene,
                pointer.layout,
                pointer.rect,
                pointer.mouse.pos.1,
            ),
            alt_screen: scene.map_or_else(
                || terminal.on_alt_screen(),
                |scene| scene.snapshot.on_alt_screen,
            ),
        }
    }
}

fn pointer_hit_at(
    host: &WindowHost,
    chrome: PointerChromeSnapshot,
) -> (PointerHit, winit::window::CursorIcon) {
    if let Some(hit) = chrome.popup_hit {
        return (PointerHit::Popup(hit), Default::default());
    }
    if let term41::split::SplitHit::Divider(divider) = chrome.split_hit {
        return (
            PointerHit::Divider(divider.axis),
            divider_cursor_icon(divider.axis),
        );
    }
    let (tab, rect) = match chrome.split_hit {
        term41::split::SplitHit::Pane { view_id, rect } => (view_id, rect),
        _ => {
            let Some(active) = host.input.active_tab else {
                return (PointerHit::Other, Default::default());
            };
            (active, chrome.active_pane_rect)
        }
    };
    pointer_hit_for_pane(host, chrome, tab, rect)
}

fn pointer_hit_for_pane(
    host: &WindowHost,
    chrome: PointerChromeSnapshot,
    tab: ViewId,
    pane_rect: view41::ViewRect,
) -> (PointerHit, winit::window::CursorIcon) {
    if let Some(hit) = chrome.popup_hit {
        return (PointerHit::Popup(hit), Default::default());
    }
    let Some(target) = host.input.endpoints.get(&tab) else {
        return (PointerHit::Other, Default::default());
    };
    let terminal = target.terminal.lock();
    let scene = target.route.presented_scene();
    let pointer = SelectionPointer {
        mouse: &host.mouse,
        layout: chrome.layout,
        rect: pane_rect,
    };
    let snapshot = PointerTerminalSnapshot::capture(target, &terminal, scene.as_ref(), pointer);
    (
        terminal_pointer_hit(tab, chrome.layout, pane_rect, host.mouse.pos, snapshot),
        terminal.pane().modes.pointer,
    )
}

fn terminal_pointer_hit(
    tab: ViewId,
    layout: LayoutMetrics,
    pane_rect: view41::ViewRect,
    pos: (f64, f64),
    snapshot: PointerTerminalSnapshot,
) -> PointerHit {
    let gutter_right = pane_rect
        .x
        .saturating_add(layout.gutter_width.min(pane_rect.width));
    if let Some(tab_id) =
        search_bar_tab_at_pointer(tab, layout, pane_rect, pos, snapshot.displayed_search_rows)
            .or_else(|| {
                search_bar_tab_at_pointer(tab, layout, pane_rect, pos, snapshot.live_search_rows)
            })
    {
        PointerHit::Find(tab_id)
    } else if snapshot.over_status {
        PointerHit::Status
    } else if (f64::from(pane_rect.x)..f64::from(gutter_right)).contains(&pos.0)
        && (f64::from(pane_rect.y)..f64::from(pane_rect.bottom())).contains(&pos.1)
        && !snapshot.alt_screen
    {
        PointerHit::Gutter
    } else {
        PointerHit::Other
    }
}

#[cfg(test)]
mod tab_drag_tests {
    use super::*;

    #[test]
    fn middle_click_closes_the_tab_under_the_pointer_before_tab_removal_is_repainted() {
        use crate::renderer::tab_presentation::FramePresentationState;
        use crate::renderer::tab_presentation::PresentedTabBar;

        let (mut host, _) = super::super::test_support::headless_host();
        let (sender, events) = std::sync::mpsc::channel();
        host.render.event_tx = sender;
        host.metrics.window_size = (400, 120);
        let [a, b, c] = [TabId(10), TabId(20), TabId(30)];
        let [a_view, b_view, c_view] = [ViewId(1), ViewId(2), ViewId(3)];
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.last_presented_tab = Some(a_view);
            let (slots, entries) = FramePresentationState::capture(&mut state, None, false)
                .entries([a, b, c].into_iter().map(|id| (id, None, None)), a, None);
            state.presented_tab_bar = Some(PresentedTabBar::new(400, 8, 16, slots, &entries));
            state.splits.add_single_tab(b, b_view, None);
            state.splits.add_single_tab(c, c_view, None);
            state.tab_order = vec![b, c];
            state.tab_count = 2;
        }
        let old_b = build_tab_bar_layout(3, 400.0, 8.0).tabs[1];
        let x = old_b.x + old_b.width * 0.9;
        assert_eq!(
            build_tab_bar_layout(2, 400.0, 8.0).hover_at(x),
            Some(renderer41::TabBarHover::Tab(1))
        );

        handle_cursor_moved(&mut host, 20.0, 10.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Middle, false);
        handle_mouse_input(&mut host, false, MouseButton::Middle, false);
        assert!(host.input.closing_tabs.is_empty());

        handle_cursor_moved(&mut host, f64::from(x), 10.0, false);
        handle_mouse_input(&mut host, true, MouseButton::Middle, false);
        handle_mouse_input(&mut host, false, MouseButton::Middle, false);
        assert!(
            matches!(events.try_recv(), Ok(RenderEvent::CloseTab(request)) if request.tab_id == b)
        );
        assert!(host.input.closing_tabs.contains(&b_view));
        assert!(!host.input.closing_tabs.contains(&c_view));
    }

    #[test]
    fn tab_menu_actions_work_during_launch_even_over_the_tab_bar() {
        let tab = TabId(10);
        let view = ViewId(1);
        for height in [120, 48] {
            let (mut host, _) = super::super::test_support::headless_host();
            let (sender, events) = std::sync::mpsc::channel();
            host.render.event_tx = sender;
            {
                let mut state = host.render.input_state.lock();
                state.cell_width = 8;
                state.cell_height = 16;
                state.splits.add_single_tab(tab, view, None);
                state.tab_order = vec![tab];
                state.tab_count = 1;
                state.last_presented_tab = Some(view);
            }
            host.metrics.window_size = (400, height);
            super::super::events::open_input_tab(&mut host);
            assert!(matches!(
                events.try_recv(),
                Ok(RenderEvent::SpawnNewTab { .. })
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
            assert!(
                matches!(events.try_recv(), Ok(RenderEvent::CloseTab(request)) if request.tab_id == tab)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn tab_menu_new_tab_to_right_anchors_on_the_right_clicked_tab() {
        use terminal41::test_support::TestTerm;

        use crate::renderer::NewTabPlacement;
        use crate::window_host::TabLifecycleMessage;
        use crate::window_host::WindowMessage;
        use crate::window_host::test_support::ready_echo_pty;

        let (mut host, _) = super::super::test_support::headless_host();
        let (sender, events) = std::sync::mpsc::channel();
        host.render.event_tx = sender;
        host.metrics.window_size = (400, 120);

        let [tab_a, tab_b, tab_c] = [TabId(10), TabId(20), TabId(30)];
        let [view_a, view_b, view_c] = [ViewId(1), ViewId(2), ViewId(3)];
        let (mut endpoint_a, _pty_a, _reader_a) =
            ready_echo_pty(view_a, TestTerm::new_80x24().inner);
        let (mut endpoint_b, _pty_b, _reader_b) =
            ready_echo_pty(view_b, TestTerm::new_80x24().inner);
        let (mut endpoint_c, _pty_c, _reader_c) =
            ready_echo_pty(view_c, TestTerm::new_80x24().inner);
        endpoint_a.launch.umask = Some(0o011);
        endpoint_b.launch.umask = Some(0o022);
        endpoint_c.launch.umask = Some(0o033);
        host.input.endpoints.insert(view_a, endpoint_a);
        host.input.endpoints.insert(view_b, endpoint_b);
        host.input.endpoints.insert(view_c, endpoint_c);
        // Keep tab_c active while right-clicking tab_a.
        host.input.active_tab = Some(view_c);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.splits.add_single_tab(tab_a, view_a, None);
            state.splits.add_single_tab(tab_b, view_b, None);
            state.splits.add_single_tab(tab_c, view_c, None);
            state.tab_order = vec![tab_a, tab_b, tab_c];
            state.tab_count = 3;
            state.last_presented_tab = Some(view_c);
        }

        let layout = build_tab_bar_layout(3, 400.0, 8.0);
        let click_menu_new_tab = |host: &mut WindowHost, tab_index: usize| {
            let tab_region = layout.tabs[tab_index];
            let anchor_x = tab_region.x + tab_region.width * 0.5;
            handle_cursor_moved(host, f64::from(anchor_x), 10.0, false);
            handle_mouse_input(host, true, MouseButton::Right, false);
            assert!(host.render.input_state.lock().tab_context_menu.is_some());
            let (x, y, _, row_h) = TabMenuLayout::new(
                anchor_x,
                (8.0, 16.0),
                renderer41::layout::tab_bar_height(16) as f32,
                (400.0, 120.0),
            )
            .item_rows()
            .find_map(|(item, bounds)| {
                matches!(item.action, TabMenuAction::NewTabToRight).then_some(bounds)
            })
            .unwrap();
            handle_cursor_moved(host, f64::from(x + 4.0), f64::from(y + row_h / 2.0), false);
            handle_mouse_input(host, true, MouseButton::Left, false);
        };

        // Right-clicking non-active tab_a opens after tab_a using tab_a's
        // launch settings.
        click_menu_new_tab(&mut host, 0);
        let RenderEvent::SpawnNewTab {
            launch: first_launch,
            focus_request: first_request,
            placement: first_placement,
        } = events.try_recv().unwrap()
        else {
            panic!("expected a SpawnNewTab event for tab_a");
        };
        assert_eq!(first_placement, NewTabPlacement::After(tab_a));
        assert_eq!(first_launch.umask, Some(0o011));

        // While the first launch is still pending, right-clicking tab_b queues
        // an open anchored after tab_b, and replays it with that placement when
        // the first tab opens.
        click_menu_new_tab(&mut host, 1);
        assert!(events.try_recv().is_err());

        let (opened_endpoint, _pty_opened, _reader_opened) =
            ready_echo_pty(ViewId(4), TestTerm::new_80x24().inner);
        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::Open {
            focus_request: first_request,
            tab_id: ViewId(4),
            endpoint: Box::new(opened_endpoint),
            start_terminal: crate::session::PendingTerminalWorker::for_test(
                crate::session::TestTerminalStart::Ready,
            ),
        }))
        .unwrap();

        let RenderEvent::SpawnNewTab {
            launch: second_launch,
            placement: second_placement,
            ..
        } = events.try_recv().unwrap()
        else {
            panic!("expected the queued SpawnNewTab event for tab_b");
        };
        assert_eq!(second_placement, NewTabPlacement::After(tab_b));
        assert_eq!(second_launch.umask, Some(0o022));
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
    presented: Option<ViewId>,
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
    tab: ViewId,
    endpoint: InputEndpoint,
    gutter_width: u32,
) {
    assert!(host.input.endpoints.is_empty());
    host.input.endpoints.insert(tab, endpoint);
    host.input.active_tab = Some(tab);
    set_mouse_grid(host, 1, None);
    let mut state = host.render.input_state.lock();
    state.splits.add_single_tab(TabId(tab.0), tab, None);
    state.tab_order = state.splits.tab_ids();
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
        let tab = ViewId(1);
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
        let tab = ViewId(1);
        host.input.active_tab = Some(tab);
        host.metrics.window_size = (640, 408);
        host.mouse.pos = (
            320.0,
            81.0 + f64::from(renderer41::layout::tab_bar_height(16)),
        );
        host.mouse.position_known = true;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        crate::window_host::command_palette::open_command_palette(&mut host);
        let query = |host: &mut WindowHost, text: &str| {
            crate::window_host::command_palette::update_command_palette_query(host, |query| {
                *query = text.to_owned()
            });
            host.modals.command_palette().unwrap().items[0].action
        };
        assert_eq!(query(&mut host, "close"), Action::CloseActiveTab);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.mouse.overlay_mouse_press.is_some());
        assert_eq!(query(&mut host, "copy"), Action::Copy);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(
            host.render
                .input_state
                .lock()
                .modals
                .command_palette()
                .is_some()
        );

        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        host.handle_window_event(
            winit::event::WindowEvent::CursorLeft {
                device_id: winit::event::DeviceId::dummy(),
            },
            false,
        );
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(
            host.render
                .input_state
                .lock()
                .modals
                .command_palette()
                .is_some()
        );

        let (x, y) = host.mouse.pos;
        handle_cursor_moved(&mut host, x, y, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        let (width, height) = host.metrics.window_size;
        host.handle_resize(winit::dpi::PhysicalSize::new(width, height + 1));
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(
            host.render
                .input_state
                .lock()
                .modals
                .command_palette()
                .is_some()
        );

        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(
            host.render
                .input_state
                .lock()
                .modals
                .command_palette()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn mouse_release_is_queued_even_when_all_other_input_capacity_is_reserved() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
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
        let tab = ViewId(1);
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
        let tab = ViewId(1);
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
        let tab = ViewId(1);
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
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1000h\x1b[?1006h");
        let (mut endpoint, _pty) = endpoint_with_pending_submission(tab, term);
        let reservations = reserve_remaining_input(&mut endpoint.writer);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let target = host.input.endpoints.get_mut(&tab).unwrap();
        let terminal = Arc::clone(&target.terminal);
        let report = send_reported_mouse_button(
            target,
            &mut terminal.lock(),
            mouse_report(
                MouseEventKind::Press,
                TermMouseButton::Left,
                MouseReportPosition {
                    col: 1,
                    row: 1,
                    pixel_x: 8,
                    pixel_y: 16,
                },
                mouse_modifiers(&host.keyboard),
            ),
            None,
            None,
        );
        assert!(reporting::finish_mouse_report(&mut host, tab, report).is_none());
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

        assert!(keyboard.effective_modifiers().shift_key());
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
            state.tab_count = 1;
        }
        let layout = build_tab_bar_layout(1, host.metrics.window_size.0 as f32, 8.0);
        let close = layout.buttons[2];
        host.mouse.pos = (f64::from(close.x + close.width / 2.0), 1.0);

        handle_mouse_input(&mut host, true, MouseButton::Left, false);

        assert!(matches!(
            rx.try_recv(),
            Ok(RenderEvent::Action(
                crate::window_host::RenderAction::CloseWindow
            ))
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
            let tab = ViewId(1);
            let mut term = TestTerm::new(6, 8, 100, 16, 8);
            term.set_shell_prompt_token(Some("local"));
            term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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

            let chrome = capture_pointer_chrome(&host);
            assert!(open_gutter_popup(&mut host, chrome));
            {
                let state = host.render.input_state.lock();
                let popup = state.gutter_popup.as_ref().unwrap();
                assert_eq!(popup.text.rerun.as_deref(), Some("b"));
            }
            {
                let mut terminal = terminal.lock();
                terminal.resize(20, 8);
                let document = command_block_document(
                    terminal.active(),
                    &terminal.pane().metadata.command_metas,
                );
                assert_eq!(document.blocks[2].prompt.rendered_row, 4);
                assert_eq!(document.blocks[2].output.as_deref(), Some("no"));
            }

            execute_popup_action(&mut host, GutterMenuAction::Copy(action));
            assert_eq!(
                terminal
                    .lock()
                    .pane()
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
        let tab = ViewId(1);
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
        let tab = ViewId(1);
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "find clipboard");
        term.pane()
            .clipboard
            .set(ClipboardKind::Primary, "find primary");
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
        let tab = ViewId(1);
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Primary, "primary text");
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
        let tab = ViewId(1);
        let mut term = TestTerm::new(16, 2, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.process(b"\x1b[1$~\x1b]133;A\x07$ prompt\r\noutput");
        assert_eq!(term.viewport().rows, 1);
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        let terminal = endpoint.terminal.clone();
        install_active_tab(&mut host, tab, endpoint, 12);
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (140, tab_bar + 32);
        let text_y = f64::from(tab_bar + 8);
        assert!(
            app_mouse_report_position_at(&host, layout_snapshot(&host.render), 16.0, text_y)
                .is_some()
        );
        handle_cursor_moved(&mut host, 16.0, text_y, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 56.0, text_y, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            terminal
                .lock()
                .pane()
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
        let tab = ViewId(1);
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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
                .pane()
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
        let tab = ViewId(1);
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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
        assert!(!status_line_at_pointer(
            &host,
            layout_snapshot(&host.render),
            status_top - 0.01
        ));
        assert!(status_line_at_pointer(
            &host,
            layout_snapshot(&host.render),
            status_top
        ));
        assert!(!status_line_at_pointer(
            &host,
            layout_snapshot(&host.render),
            status_top + 16.75
        ));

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
        assert!(captured_selection_cell(&host, layout_snapshot(&host.render), &snapshot).is_none());
        host.mouse.left_drag_active = false;
        assert!(
            app_mouse_report_position_at(&host, layout_snapshot(&host.render), 20.0, status_y)
                .is_none()
        );
        click(&mut host);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        assert_eq!(terminal.lock().viewport_offset(), 0);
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
        assert!(status_line_at_pointer(
            &host,
            layout_snapshot(&host.render),
            status_y
        ));
    }

    #[cfg(unix)]
    #[test]
    fn status_row_motion_uses_the_default_cursor_and_resets_reporting() {
        use winit::window::CursorIcon;

        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b[1$~one\r\ntwo\r\nthree\x1b[?1003;1006h\x1b]22;text\x07");
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        install_active_tab(&mut host, tab, endpoint, 12);
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (172, tab_bar + 64);

        let text_y = f64::from(tab_bar + 40);
        handle_cursor_moved(&mut host, 20.0, text_y, false);
        assert_eq!(host.mouse.last_cursor, Some(CursorIcon::Text));
        assert_eq!(host.mouse.last_motion_position, Some((tab, (1, 2))));
        handle_cursor_moved(&mut host, 20.0, f64::from(tab_bar + 56), false);
        assert_eq!(host.mouse.last_cursor, Some(CursorIcon::Default));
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
        let first_tab = TabId(10);
        let second_tab = TabId(20);
        let first = ViewId(1);
        let second = ViewId(2);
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
            state.splits.add_single_tab(first_tab, first, None);
            state.splits.add_single_tab(second_tab, second, None);
            state.tab_order = state.splits.tab_ids();
            state.tab_count = 2;
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (80, tab_bar + 48);

        handle_cursor_moved(&mut host, 10.0, f64::from(tab_bar + 8), false);
        handle_cursor_moved(&mut host, 11.0, f64::from(tab_bar + 8), false);
        select_input_tab(&mut host, second_tab);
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
        let tab = ViewId(1);
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"\x1b[?1049h");
        let (_, captured) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let (endpoint, _pty, _reader) = ready_echo_pty(tab, term.inner);
        install_active_tab(&mut host, tab, endpoint, 12);
        host.metrics.window_size = (76, 72);
        host.mouse.pos = (0.0, 30.0);
        assert!(matches!(
            pointer_hit_at(&host, capture_pointer_chrome(&host)).0,
            PointerHit::Other
        ));
        for (x, col, pixel) in [(0, 0, 0), (8, 0, 7), (9, 1, 8), (75, 7, 63)] {
            let hit = app_mouse_report_position_at(
                &host,
                layout_snapshot(&host.render),
                f64::from(x),
                30.0,
            )
            .unwrap();
            assert_eq!((hit.col, hit.pixel_x), (col, pixel));
        }
        assert!(
            app_mouse_report_position_at(&host, layout_snapshot(&host.render), 76.0, 30.0)
                .is_none()
        );
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b[?1049l",
        );
        assert!(matches!(
            pointer_hit_at(&host, capture_pointer_chrome(&host)).0,
            PointerHit::Gutter
        ));
        assert!(
            app_mouse_report_position_at(&host, layout_snapshot(&host.render), 0.0, 30.0).is_none()
        );
        // A selection can still refer to the frame from before the switch.
        host.mouse.pos = (9.0, 30.0);
        assert_eq!(
            captured_selection_cell(
                &host,
                layout_snapshot(&host.render),
                captured.output_buffer()
            ),
            Some((1, 0, 0))
        );
    }

    #[cfg(unix)]
    #[test]
    fn pty_alternate_scroll_respects_screen_tracking_and_local_overrides() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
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
        assert_eq!(terminal.lock().viewport_offset(), 1);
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
        host.begin_history_deletion_opening();
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);
        host.dismiss_history_deletion();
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
        let tab = ViewId(1);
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
        update_pointer(&mut host);
        assert_eq!(host.mouse.last_cursor, Some(CursorIcon::Crosshair));
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert_eq!(host.mouse.last_cursor, Some(CursorIcon::Text));
    }

    #[cfg(unix)]
    #[test]
    fn pty_locator_forwards_release_only_events() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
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
        let tab = ViewId(1);
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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
        assert!(
            app_mouse_report_position_at(
                &host,
                layout_snapshot(&host.render),
                12.0,
                f64::from(tab_bar + 8)
            )
            .is_none()
        );
        handle_mouse_wheel(&mut host, 1.0, 0.0, false);
        handle_mouse_wheel(&mut host, -8.0, 0.0, true);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, 12.0, f64::from(tab_bar + 40), false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        let offset =
            |host: &WindowHost| host.input.endpoints[&tab].terminal.lock().viewport_offset();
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
                .pane()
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
    #[cfg(test)]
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
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "clipboard");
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
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        if resumes_editor {
            term.set_shell_prompt_token(Some("test"));
            term.process(b"\x1b[?1049h");
        }
        term.process(b"\x1b[?1003;1006hvisible");
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "clipboard");
        term.pane()
            .clipboard
            .set_primary_selection("primary".into());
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
            std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
                .enabled = true;
            crate::window_host::command_runtime::refresh_command_editor_view(&mut host);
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
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1003;1006hvisible");
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "clipboard");
        term.pane()
            .clipboard
            .set_primary_selection("primary".into());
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
        let first = ViewId(1);
        let tab = ViewId(2);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1049;1003;1006h");
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "clipboard");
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
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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
            let chrome = capture_pointer_chrome(&host);
            start_terminal_selection(
                &mut host,
                chrome.layout,
                chrome.active_pane_rect,
                chrome.active_pane_presented,
            );
            assert!(host.mouse.left_drag_active);
            handle_mouse_input(&mut host, false, MouseButton::Left, false);
        }
        let endpoint = &host.input.endpoints[&tab];
        assert_eq!(
            endpoint
                .terminal
                .lock()
                .pane()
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
        let chrome = capture_pointer_chrome(&host);
        start_terminal_selection(
            &mut host,
            chrome.layout,
            chrome.active_pane_rect,
            chrome.active_pane_presented,
        );
        host.mouse.pos.0 = 9.0 * 8.0;
        let layout = layout_snapshot(&host.render);
        assert!(extend_selection_to_mouse(&mut host, layout));
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        let endpoint = &host.input.endpoints[&tab];
        assert_eq!(
            endpoint
                .terminal
                .lock()
                .pane()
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
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "do not paste");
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
                .pane()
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
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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
                    endpoint
                        .terminal
                        .lock()
                        .pane()
                        .clipboard
                        .get(kind)
                        .as_deref(),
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
                        .pane()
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
        let tab = ViewId(1);
        let mut term = TestTerm::new_80x24();
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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
        assert_eq!(endpoint.terminal.lock().viewport_offset(), 0);
        assert!(host.mouse.selection_autoscroll_next.is_some());
        endpoint.route.commit_presentation(current_scene);

        host.mouse.selection_autoscroll_next = Some(Instant::now());
        host.tick();
        let endpoint = &host.input.endpoints[&tab];
        assert_eq!(endpoint.terminal.lock().viewport_offset(), 1);
        assert!(endpoint.route.captured_selection().is_none());
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .pane()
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
        let tab = ViewId(1);
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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
            assert_eq!(terminal.viewport_offset(), 4);
            let (_, snapshots) = terminal41::terminal_snapshot_buffer(&mut terminal);
            snapshots.output_buffer().clone()
        };
        endpoint
            .route
            .commit_presentation(crate::session::PresentedTerminalScene { snapshot, ..scene });
        host.mouse.selection_autoscroll_next = Some(Instant::now());
        host.tick();
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().viewport_offset(),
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
                .pane()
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
            let tab = ViewId(1);
            let mut term = TestTerm::new_80x24();
            term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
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
                    .pane()
                    .clipboard
                    .get(ClipboardKind::Primary)
                    .as_deref(),
                Some("visible text\nsecond")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn split_pane_mouse_focus_divider_drag_and_unfocused_wheel() {
        use term41::split::SplitAxis;
        use terminal41::test_support::TestTerm;

        let (mut host, _) = super::super::test_support::headless_host();
        let (tx, events) = std::sync::mpsc::channel();
        host.render.event_tx = tx;
        let [left, right] = [ViewId(1), ViewId(2)];
        let tab_id = TabId(10);

        let mut left_term = TestTerm::new(40, 20, 100, 16, 8);
        for i in 0..30 {
            left_term.process(format!("left line {i}\r\n").as_bytes());
        }
        let mut right_term = TestTerm::new(40, 20, 100, 16, 8);
        for i in 0..30 {
            right_term.process(format!("right line {i}\r\n").as_bytes());
        }
        right_term.process(b"\x1b[?1000h\x1b[?1006h");

        let (left_ep, _left_pty, _left_worker) =
            super::super::test_support::test_running_pty(left, left_term.inner, "exec cat");
        let (right_ep, _right_pty, mut right_reader) =
            super::super::test_support::ready_echo_pty(right, right_term.inner);
        host.input.endpoints.insert(left, left_ep);
        host.input.endpoints.insert(right, right_ep);
        host.input.active_tab = Some(left);
        host.metrics.window_size = (800, 400);

        let bar_h = renderer41::layout::tab_bar_height(16);
        let content_rect = view41::ViewRect::new(0, bar_h, 800, 400 - bar_h);
        let constraints = crate::split_state::layout_constraints(8, 16, 0, 2);
        let (divider_x, right_rect) = {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.gutter_width = 0;
            state.tab_count = 1;
            state.pane_divider_width = 2;
            state.splits.add_single_tab(tab_id, left, None);
            assert!(state.splits.split_pane(left, SplitAxis::Horizontal, right));
            state.splits.focus_pane(left);
            state.tab_order = vec![tab_id];
            state.active_tab_bar_id = Some(tab_id);
            state.visible_panes = vec![left, right];
            state.last_presented_tab = Some(left);
            state.active_split_layout =
                state
                    .splits
                    .layout_for_pane(left, content_rect, constraints);
            state.presented_split_layout = state.active_split_layout.clone();
            let div = state.active_split_layout.dividers[0];
            let right_rect = state.active_split_layout.pane_rect(right).unwrap();
            (f64::from(div.rect.x), right_rect)
        };

        // Hovering the vertical divider sets the column-resize cursor.
        handle_cursor_moved(&mut host, divider_x, f64::from(bar_h + 40), false);
        assert_eq!(
            host.mouse.last_cursor,
            Some(winit::window::CursorIcon::ColResize)
        );

        // Dragging the divider emits SetDividerRatio and ends cleanly on
        // release.
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.mouse.divider_drag.is_some());
        handle_cursor_moved(&mut host, divider_x + 120.0, f64::from(bar_h + 40), false);
        let dragged_ratio = events
            .try_iter()
            .find_map(|event| match event {
                RenderEvent::SetDividerRatio { ratio, .. } => Some(ratio),
                _ => None,
            })
            .expect("divider drag emits SetDividerRatio");
        assert!(dragged_ratio > 0.6);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert!(host.mouse.divider_drag.is_none());

        // Wheel over the unfocused `left` pane after focusing `right` scrolls
        // `left` without stealing keyboard focus from `right`.
        let click_x = f64::from(right_rect.x + 12);
        let click_y = f64::from(right_rect.y + 8);
        handle_cursor_moved(&mut host, click_x, click_y, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(host.input.active_tab, Some(right));
        assert!(events.try_iter().any(|event| matches!(
            event,
            RenderEvent::FocusPane(id, _) if id == right
        )));

        // The click on `right` reported local pane coordinates (col 2, row 1),
        // not window-global coordinates offset by `right_rect.x`.
        let timeout = Duration::from_secs(5);
        let right_writer = &mut host.input.endpoints.get_mut(&right).unwrap().writer;
        right_writer.write(b"|").unwrap();
        let reported = super::super::test_support::read_pty_until(&mut right_reader, b"|", timeout);
        assert_eq!(reported, b"\x1b[<0;2;1M\x1b[<0;2;1m|");

        // Scrolling over unfocused `left` scrolls `left` while `right` stays
        // focused, and wakes `left`'s terminal worker so its published snapshot
        // updates without needing another event.
        assert_eq!(
            host.input.endpoints[&left]
                .snapshot_output
                .lock()
                .read()
                .viewport_offset,
            0
        );
        handle_cursor_moved(&mut host, 40.0, f64::from(bar_h + 40), false);
        super::handle_mouse_wheel(&mut host, 0.0, 2.0, false);
        assert_eq!(host.input.active_tab, Some(right));
        assert!(
            host.input.endpoints[&left]
                .terminal
                .lock()
                .viewport_offset()
                > 0
        );
        let deadline = Instant::now() + timeout;
        while host.input.endpoints[&left]
            .snapshot_output
            .lock()
            .read()
            .viewport_offset
            == 0
        {
            assert!(
                Instant::now() < deadline,
                "scrolling an unfocused pane must wake its terminal worker to publish the new \
                 viewport"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn split_mouse_guards_unpresented_unzoom_divider_buttons_and_sibling_motion() {
        use term41::split::SplitAxis;
        use terminal41::test_support::TestTerm;

        let (mut host, _) = super::super::test_support::headless_host();
        let [left, right] = [ViewId(1), ViewId(2)];
        let tab_id = TabId(10);

        let mut left_term = TestTerm::new(40, 20, 100, 16, 8);
        left_term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        left_term
            .pane()
            .clipboard
            .set(ClipboardKind::Clipboard, "CLIP");
        left_term
            .pane()
            .clipboard
            .set(ClipboardKind::Primary, "PRIM");
        left_term.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
        let mut right_term = TestTerm::new(40, 20, 100, 16, 8);
        right_term.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");

        let (left_ep, _left_pty, mut left_reader) =
            super::super::test_support::ready_echo_pty(left, left_term.inner);
        let (right_ep, _right_pty, mut right_reader) =
            super::super::test_support::ready_echo_pty(right, right_term.inner);
        host.input.endpoints.insert(left, left_ep);
        host.input.endpoints.insert(right, right_ep);
        host.metrics.window_size = (800, 400);

        let bar_h = renderer41::layout::tab_bar_height(16);
        let content_rect = view41::ViewRect::new(0, bar_h, 800, 400 - bar_h);
        let constraints = crate::split_state::layout_constraints(8, 16, 0, 2);
        let (split_layout, divider_x, left_rect, right_rect) = {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.gutter_width = 0;
            state.tab_count = 1;
            state.pane_divider_width = 2;
            state.splits.add_single_tab(tab_id, left, None);
            assert!(state.splits.split_pane(left, SplitAxis::Horizontal, right));
            state.splits.focus_pane(right);
            state.tab_order = vec![tab_id];
            state.active_tab_bar_id = Some(tab_id);
            state.visible_panes = vec![left, right];
            // Last presented frame was zoomed `left` (empty
            // presented_split_layout), while `active_split_layout` already
            // published unzoomed `[left, right]`.
            state.last_presented_tab = Some(left);
            state.active_split_layout =
                state
                    .splits
                    .layout_for_pane(right, content_rect, constraints);
            let layout = state.active_split_layout.clone();
            let div = layout.dividers[0];
            (
                layout.clone(),
                f64::from(div.rect.x),
                layout.pane_rect(left).unwrap(),
                layout.pane_rect(right).unwrap(),
            )
        };
        host.input.active_tab = Some(right);
        let timeout = Duration::from_secs(5);

        // 1. Before the unzoomed split frame presents, mouse events must not
        // reach `right`.
        handle_cursor_moved(
            &mut host,
            f64::from(right_rect.x + 12),
            f64::from(right_rect.y + 8),
            false,
        );
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        host.input
            .endpoints
            .get_mut(&right)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            super::super::test_support::read_pty_until(&mut right_reader, b"|", timeout),
            b"|"
        );

        // Now present the unzoomed split layout.
        host.render.input_state.lock().presented_split_layout = split_layout;

        // 2. Moving directly from local cell (2, 1) in `left` to local cell
        // (2, 1) in `right` must deliver motion to both panes.
        handle_cursor_moved(
            &mut host,
            f64::from(left_rect.x + 12),
            f64::from(left_rect.y + 8),
            false,
        );
        handle_cursor_moved(
            &mut host,
            f64::from(right_rect.x + 12),
            f64::from(right_rect.y + 8),
            false,
        );
        host.input
            .endpoints
            .get_mut(&left)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        host.input
            .endpoints
            .get_mut(&right)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        assert_eq!(
            super::super::test_support::read_pty_until(&mut left_reader, b"|", timeout),
            b"\x1b[<35;2;1M|"
        );
        assert_eq!(
            super::super::test_support::read_pty_until(&mut right_reader, b"|", timeout),
            b"\x1b[<35;2;1M|"
        );

        // 3. Right- or middle-clicking a split divider must not paste into the
        // active pane.
        host.input.active_tab = Some(left);
        host.input.endpoints[&left]
            .terminal
            .lock()
            .with_pane_mut(|pane| {
                pane.modes.mouse_tracking = terminal41::MouseTracking::Off;
            });
        handle_cursor_moved(&mut host, divider_x, f64::from(bar_h + 40), false);
        for button in [MouseButton::Right, MouseButton::Middle] {
            handle_mouse_input(&mut host, true, button, false);
            handle_mouse_input(&mut host, false, button, false);
            assert!(host.input.endpoints[&left].pending_local_paste.is_none());
        }
        host.input
            .endpoints
            .get_mut(&left)
            .unwrap()
            .writer
            .write(b"|")
            .unwrap();
        // 4. Switching to another split tab before it presents must not allow
        // dragging the previous tab's presented divider.
        let other_pane = ViewId(3);
        let other_tab = TabId(20);
        let (other_ep, _other_pty, _other_reader) =
            super::super::test_support::ready_echo_pty(other_pane, TestTerm::new_80x24().inner);
        host.input.endpoints.insert(other_pane, other_ep);
        {
            let mut state = host.render.input_state.lock();
            state.splits.add_single_tab(other_tab, other_pane, None);
            state.tab_order.push(other_tab);
            state.tab_count = 2;
        }
        host.input.active_tab = Some(other_pane);
        handle_cursor_moved(&mut host, divider_x, f64::from(bar_h + 40), false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.mouse.divider_drag.is_none());
        handle_mouse_input(&mut host, false, MouseButton::Left, false);

        // 5. Leaving the window from a hovered unfocused pane delivers
        // PointerLeft so its DEC locator forgets the stale position.
        host.input.active_tab = Some(left);
        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&right].terminal.lock(),
            b"\x1b[1;2'z",
        );
        handle_cursor_moved(
            &mut host,
            f64::from(right_rect.x + 12),
            f64::from(right_rect.y + 8),
            false,
        );
        let before = terminal41::TerminalProcessor::new()
            .process_bytes(
                &mut host.input.endpoints[&right].terminal.lock(),
                b"\x1b['|",
            )
            .host_bytes;
        assert_eq!(before, b"\x1b[1;0;1;2;1&w");
        host.handle_window_event(
            winit::event::WindowEvent::CursorLeft {
                device_id: winit::event::DeviceId::dummy(),
            },
            false,
        );
        let after = terminal41::TerminalProcessor::new()
            .process_bytes(
                &mut host.input.endpoints[&right].terminal.lock(),
                b"\x1b['|",
            )
            .host_bytes;
        assert_eq!(after, b"\x1b[0&w");

        // 6. Switching to another tab while hovering an unfocused pane also
        // delivers PointerLeft so the hidden pane forgets its locator position.
        handle_cursor_moved(
            &mut host,
            f64::from(right_rect.x + 12),
            f64::from(right_rect.y + 8),
            false,
        );
        let hovered_before_switch = terminal41::TerminalProcessor::new()
            .process_bytes(
                &mut host.input.endpoints[&right].terminal.lock(),
                b"\x1b['|",
            )
            .host_bytes;
        assert_eq!(hovered_before_switch, b"\x1b[1;0;1;2;1&w");
        super::super::events::select_input_tab(&mut host, other_tab);
        assert!(
            host.input.endpoints[&right]
                .terminal
                .lock()
                .is_view_hidden()
        );
        let hidden_after_switch = terminal41::TerminalProcessor::new()
            .process_bytes(
                &mut host.input.endpoints[&right].terminal.lock(),
                b"\x1b['|",
            )
            .host_bytes;
        assert_eq!(hidden_after_switch, b"\x1b[0&w");

        // 7. While a split launch is pending (`active_tab == None`,
        // `new_tab_input.is_some()`), clicking a visible presented pane
        // refocuses it and cancels the pending launch input queue.
        super::super::events::select_input_tab(&mut host, tab_id);
        super::super::events::select_input_pane(&mut host, left);
        assert_eq!(host.input.active_tab, Some(left));
        super::super::events::request_split_pane(&mut host, left, SplitAxis::Horizontal);
        assert_eq!(host.input.active_tab, None);
        assert!(host.input.new_tab_input.is_some());
        handle_cursor_moved(
            &mut host,
            f64::from(right_rect.x + 12),
            f64::from(right_rect.y + 8),
            false,
        );
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(host.input.active_tab, Some(right));
        assert!(host.input.new_tab_input.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn scrolling_sibling_pane_dismisses_gutter_popup_and_wakes_popup_owner() {
        use term41::split::SplitAxis;

        let (mut host, _) = headless_host();
        let [left, right] = [ViewId(1), ViewId(2)];
        let tab_id = TabId(10);

        let mut left_term = TestTerm::new(40, 3, 100, 16, 8);
        left_term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi\x1b]133;C\x07hi\x1b]133;D;0\x07");
        left_term.process(b"\x1b]133;A\x07$ next");

        let mut right_term = TestTerm::new(40, 10, 100, 16, 8);
        for i in 0..25 {
            right_term.process(format!("right line {i}\r\n").as_bytes());
        }

        let (left_ep, _left_pty, _left_worker) =
            super::super::test_support::test_running_pty(left, left_term.inner, "exec cat");
        let (right_ep, _right_pty, _right_worker) =
            super::super::test_support::test_running_pty(right, right_term.inner, "exec cat");
        host.input.endpoints.insert(left, left_ep);
        host.input.endpoints.insert(right, right_ep);
        host.input.active_tab = Some(left);
        host.metrics.window_size = (800, 400);

        let bar_h = renderer41::layout::tab_bar_height(16);
        let content_rect = view41::ViewRect::new(0, bar_h, 800, 400 - bar_h);
        let constraints = crate::split_state::layout_constraints(8, 16, 12, 2);
        let (left_rect, right_rect) = {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.gutter_width = 12;
            state.tab_count = 1;
            state.pane_divider_width = 2;
            state.splits.add_single_tab(tab_id, left, None);
            assert!(state.splits.split_pane(left, SplitAxis::Horizontal, right));
            state.splits.focus_pane(left);
            state.tab_order = vec![tab_id];
            state.active_tab_bar_id = Some(tab_id);
            state.visible_panes = vec![left, right];
            state.last_presented_tab = Some(left);
            state.active_split_layout =
                state
                    .splits
                    .layout_for_pane(left, content_rect, constraints);
            state.presented_split_layout = state.active_split_layout.clone();
            (
                state.active_split_layout.pane_rect(left).unwrap(),
                state.active_split_layout.pane_rect(right).unwrap(),
            )
        };

        // Open a gutter popup on `left`, which selects the command block and
        // publishes a snapshot with highlighted rows.
        host.mouse.pos = (f64::from(left_rect.x + 4), f64::from(left_rect.y + 8));
        let chrome = capture_pointer_chrome(&host);
        assert!(open_gutter_popup(&mut host, chrome));
        assert!(
            host.input.endpoints[&left].terminal.lock().has_selection(),
            "open_gutter_popup did not select command on left"
        );
        host.input.endpoints[&left].terminal_thread.notify();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !host.input.endpoints[&left]
            .snapshot_output
            .lock()
            .read()
            .rows
            .iter()
            .any(|row| row.selected.contains(&true))
        {
            assert!(
                Instant::now() < deadline,
                "popup owner did not publish highlighted selection"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Scroll over unfocused sibling `right`. That dismisses `left`'s popup
        // and must wake `left`'s worker so the highlight clears from `left`'s
        // published snapshot too.
        handle_cursor_moved(
            &mut host,
            f64::from(right_rect.x + 24),
            f64::from(right_rect.y + 24),
            false,
        );
        super::handle_mouse_wheel(&mut host, 0.0, 2.0, false);
        assert!(host.render.input_state.lock().gutter_popup.is_none());

        let clear_deadline = Instant::now() + Duration::from_secs(2);
        while host.input.endpoints[&left]
            .snapshot_output
            .lock()
            .read()
            .rows
            .iter()
            .any(|row| row.selected.contains(&true))
        {
            assert!(
                Instant::now() < clear_deadline,
                "popup owner worker did not publish cleared selection after sibling scroll"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Re-open the gutter popup on `left` and move focus to sibling `right`
        // via `select_input_pane`. Dismissing the popup during pane focus
        // change must also wake `left`'s worker to clear its published
        // highlight.
        host.mouse.pos = (f64::from(left_rect.x + 4), f64::from(left_rect.y + 8));
        let chrome = capture_pointer_chrome(&host);
        assert!(open_gutter_popup(&mut host, chrome));
        host.input.endpoints[&left].terminal_thread.notify();
        let highlight_deadline = Instant::now() + Duration::from_secs(2);
        while !host.input.endpoints[&left]
            .snapshot_output
            .lock()
            .read()
            .rows
            .iter()
            .any(|row| row.selected.contains(&true))
        {
            assert!(
                Instant::now() < highlight_deadline,
                "popup owner did not publish highlighted selection before focus switch"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        super::super::events::select_input_pane(&mut host, right);
        assert!(host.render.input_state.lock().gutter_popup.is_none());
        let focus_clear_deadline = Instant::now() + Duration::from_secs(2);
        while host.input.endpoints[&left]
            .snapshot_output
            .lock()
            .read()
            .rows
            .iter()
            .any(|row| row.selected.contains(&true))
        {
            assert!(
                Instant::now() < focus_clear_deadline,
                "popup owner worker did not publish cleared selection after pane focus switch"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn alt_and_ctrl_alt_drags_select_rectangles_and_shift_extends_them() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        // Put an OSC 8 hyperlink on row 0 so we also verify Ctrl+Alt+drag
        // starts rectangular selection instead of opening the link.
        term.process(
            b"\x1b[?1049h\x1b]8;;https://example.com\x07abcdef\x1b]8;;\x07\r\n123456\r\nABCDEF",
        );
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        install_active_tab(&mut host, tab, endpoint, 0);
        let tab_bar_h = layout_snapshot(&host.render).tab_bar_height();
        host.metrics.window_size = (12 * 8, tab_bar_h + 4 * 16);
        let cell_pos =
            |col: u32, row: u32| (f64::from(col * 8 + 4), f64::from(tab_bar_h + row * 16 + 8));

        // 1. Alt+drag from (col 4, row 0) to (col 2, row 1), releasing Alt
        // mid-drag: mode stays locked as rectangular.
        host.keyboard.modifiers = ModifiersState::ALT;
        handle_cursor_moved(&mut host, cell_pos(4, 0).0, cell_pos(4, 0).1, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        host.keyboard.modifiers = ModifiersState::empty();
        handle_cursor_moved(&mut host, cell_pos(2, 1).0, cell_pos(2, 1).1, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .pane()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("cde\n345")
        );

        // 2. Shift+click without Alt extends the rectangular selection as
        // rectangular from its top-left corner (col 2, row 0).
        host.keyboard.modifiers = ModifiersState::SHIFT;
        handle_cursor_moved(&mut host, cell_pos(3, 2).0, cell_pos(3, 2).1, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .pane()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("cd\n34\nCD")
        );

        // 3. Ctrl+Alt+drag over the OSC 8 hyperlink starts rectangular
        // selection instead of queuing a link-open permission request.
        host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::ALT;
        handle_cursor_moved(&mut host, cell_pos(1, 0).0, cell_pos(1, 0).1, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        assert!(host.modals.active_modal().is_none());
        handle_cursor_moved(&mut host, cell_pos(2, 2).0, cell_pos(2, 2).1, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .pane()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("bc\n23\nBC")
        );

        // 4. Normal Char selection converted to rectangular via
        //    Shift+Alt+click.
        host.keyboard.modifiers = ModifiersState::empty();
        handle_cursor_moved(&mut host, cell_pos(1, 0).0, cell_pos(1, 0).1, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, cell_pos(4, 0).0, cell_pos(4, 0).1, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .pane()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("bcde")
        );
        host.keyboard.modifiers = ModifiersState::SHIFT | ModifiersState::ALT;
        handle_cursor_moved(&mut host, cell_pos(2, 2).0, cell_pos(2, 2).1, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .pane()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("bc\n23\nBC")
        );
    }

    #[cfg(unix)]
    #[test]
    fn shift_alt_drag_bypasses_mouse_tracking_and_alt_clicks_do_not_escalate() {
        let (mut host, _) = headless_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new(12, 4, 100, 16, 8);
        term.with_pane_mut(|pane| *pane.clipboard = clip41::Clipboard::in_memory());
        term.process(b"\x1b[?1049h\x1b[?1000h\x1b[?1006habcdef\r\n123456\r\nABCDEF");
        let (endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
        install_active_tab(&mut host, tab, endpoint, 0);
        let tab_bar_h = layout_snapshot(&host.render).tab_bar_height();
        host.metrics.window_size = (12 * 8, tab_bar_h + 4 * 16);
        let cell_pos =
            |col: u32, row: u32| (f64::from(col * 8 + 4), f64::from(tab_bar_h + row * 16 + 8));

        // Repeated Alt+Shift clicks on the same cell stay in Block mode rather
        // than escalating to Word or Line mode, and bypass app mouse tracking.
        host.keyboard.modifiers = ModifiersState::SHIFT | ModifiersState::ALT;
        for _ in 0..2 {
            handle_cursor_moved(&mut host, cell_pos(1, 0).0, cell_pos(1, 0).1, false);
            handle_mouse_input(&mut host, true, MouseButton::Left, false);
            handle_mouse_input(&mut host, false, MouseButton::Left, false);
        }
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .selection()
                .is_none()
        );

        handle_cursor_moved(&mut host, cell_pos(1, 0).0, cell_pos(1, 0).1, false);
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_cursor_moved(&mut host, cell_pos(2, 1).0, cell_pos(2, 1).1, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        assert_eq!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .pane()
                .clipboard
                .get(ClipboardKind::Primary)
                .as_deref(),
            Some("bc\n23")
        );
    }
}

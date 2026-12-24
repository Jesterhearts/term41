use std::time::Duration;
use std::time::Instant;

use renderer41::TabBarHover;
use renderer41::TabContextMenu;
use renderer41::build_tab_bar_layout;
use winit::event::MouseButton;
#[cfg(not(target_os = "macos"))]
use winit::window::ResizeDirection;

use super::PointerHit;
use super::gutter_popup::PopupHit;
use super::gutter_popup::close_gutter_popup;
use super::gutter_popup::popup_hit_at;
use super::pointer_hit_at;
use crate::renderer;
use crate::renderer::RenderEvent;
use crate::renderer::TabReorderDestination;
use crate::window_host::InputState;
use crate::window_host::LayoutMetrics;
use crate::window_host::ModalInput;
use crate::window_host::TabDrag;
use crate::window_host::TabId;
use crate::window_host::WindowButton;
use crate::window_host::WindowHost;
use crate::window_host::WindowMetrics;
use crate::window_host::active_modal;
use crate::window_host::command_editor_view_open_for_input_tab;
use crate::window_host::layout_snapshot;
use crate::window_host::send;
use crate::window_host::update_tab_context_menu;
use crate::window_host::window_is_expanded;

const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

#[cfg(not(target_os = "macos"))]
pub(super) fn handle_window_resize(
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
            |direction| !window_is_expanded(window) && window.drag_resize_window(direction).is_ok(),
        )
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn try_window_resize(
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

pub(super) fn update_tab_drag(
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
        &host.render,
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
    in_drop_bar(
        layout_snapshot(&host.render),
        host.metrics.window_size,
        (x, y),
    )
}

pub(super) fn in_drop_bar(
    layout: LayoutMetrics,
    window_size: (u32, u32),
    (x, y): (f64, f64),
) -> bool {
    (0.0..f64::from(window_size.0)).contains(&x)
        && (0.0..f64::from(renderer41::layout::tab_bar_height(layout.cell_height))).contains(&y)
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

pub(in crate::window_host) fn update_pointer(host: &WindowHost) {
    let chrome = capture_pointer_chrome(host);
    let hit = chrome.modal.is_none().then(|| pointer_hit_at(host, chrome));
    update_pointer_for_hit(host, hit, chrome.in_tab_bar);
}

pub(super) fn update_pointer_for_hit(
    host: &WindowHost,
    hit: Option<PointerHit>,
    in_tab_bar: bool,
) {
    #[cfg(target_os = "macos")]
    let direction: Option<winit::window::ResizeDirection> = None;
    #[cfg(not(target_os = "macos"))]
    let direction = host
        .window
        .as_ref()
        .filter(|window| !window_is_expanded(window))
        .and_then(|_| resize_direction_at(host.mouse.pos, host.metrics.window_size));
    let icon = if let Some(direction) = direction {
        direction.into()
    } else if matches!(hit, Some(PointerHit::Other))
        && !in_tab_bar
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

fn permission_button_at(
    state: &InputState,
    geometry: renderer41::card::ConsentGeometry,
    x: f64,
    y: f64,
) -> Option<(
    renderer41::PermissionChoice,
    renderer41::card::ConsentGeometry,
)> {
    state
        .permission_modal
        .as_ref()?
        .button_at(geometry, (x as f32, y as f32), Instant::now())
        .map(|choice| (choice, geometry))
}

#[derive(Clone, Copy)]
enum TabBarHit {
    WindowButton(WindowButton),
    NewTab,
    Tab { id: TabId, left: f32 },
    DragRegion,
}

#[derive(Clone, Copy)]
pub(super) struct PointerChromeSnapshot {
    pub(super) modal: Option<ModalInput>,
    pub(super) tab_drag: Option<TabDrag>,
    pub(super) last_presented_tab: Option<TabId>,
    pub(super) layout: LayoutMetrics,
    pub(super) in_tab_bar: bool,
    tab_bar_hit: Option<TabBarHit>,
    hover_at_pointer: Option<TabBarHover>,
    pub(super) popup_hit: Option<PopupHit>,
    pub(super) tab_menu_open: bool,
    pub(super) gutter_popup_tab: Option<TabId>,
    pub(super) editor_open: bool,
    pub(super) history_deletion_open: bool,
    pub(super) permission_button: Option<(
        renderer41::PermissionChoice,
        renderer41::card::ConsentGeometry,
    )>,
}

pub(super) fn capture_pointer_chrome(host: &WindowHost) -> PointerChromeSnapshot {
    snapshot(host, &host.render.input_state.lock(), PointerEvent::Routing)
}

#[derive(Clone, Copy)]
enum PointerEvent {
    Routing,
    Move,
    Button,
}

pub(super) fn capture_pointer_button(
    host: &WindowHost,
    pressed: bool,
) -> (PointerChromeSnapshot, bool) {
    let mut state = host.render.input_state.lock();
    let chrome = snapshot(host, &state, PointerEvent::Button);
    let hover_cleared =
        pressed && chrome.modal.is_none() && state.hovered_tab_bar_button.take().is_some();
    (chrome, hover_cleared)
}

fn snapshot(
    host: &WindowHost,
    state: &InputState,
    event: PointerEvent,
) -> PointerChromeSnapshot {
    let layout = LayoutMetrics::from(state);
    let modal = active_modal(state, &host.modals);
    let pos = host.mouse.pos;
    let tab_bar_cell_height = state
        .presented_tab_bar
        .as_ref()
        .map_or(layout.cell_height, |bar| bar.cell_height);
    let in_tab_bar =
        (pos.1.max(0.0) as u32) < renderer41::layout::tab_bar_height(tab_bar_cell_height);
    let popup_hit = modal
        .is_none()
        .then(|| popup_hit_at(state, &host.metrics, pos))
        .flatten();
    let test_tab_bar = match event {
        PointerEvent::Routing => false,
        PointerEvent::Move => state.tab_drag.is_none(),
        PointerEvent::Button => true,
    };
    let (hover_at_pointer, tab_bar_hit) =
        if test_tab_bar && modal.is_none() && in_tab_bar && popup_hit.is_none() {
            classify_tab_bar_hit(state, &host.metrics, pos)
        } else {
            (None, None)
        };
    PointerChromeSnapshot {
        modal,
        tab_drag: state.tab_drag,
        last_presented_tab: state.last_presented_tab,
        layout,
        in_tab_bar,
        tab_bar_hit,
        hover_at_pointer,
        popup_hit,
        tab_menu_open: state.tab_context_menu.is_some(),
        gutter_popup_tab: state.gutter_popup.as_ref().map(|popup| popup.tab_id),
        editor_open: command_editor_view_open_for_input_tab(state, host.input.active_tab),
        history_deletion_open: state.history_deletion.is_some(),
        permission_button: if modal == Some(ModalInput::Permission)
            && !matches!(event, PointerEvent::Routing)
        {
            permission_button_at(
                state,
                layout.consent_geometry(host.metrics.window_size),
                pos.0,
                pos.1,
            )
        } else {
            None
        },
    }
}

fn classify_tab_bar_hit(
    state: &InputState,
    metrics: &WindowMetrics,
    pos: (f64, f64),
) -> (Option<TabBarHover>, Option<TabBarHit>) {
    let bar = state.presented_tab_bar.as_ref();
    let dragging = bar.is_some_and(|bar| bar.has_dragged_tab);
    let layout = tab_bar_input_layout(state, metrics);
    let hover = layout.hover_at(pos.0 as f32);
    let hit = match hover {
        Some(TabBarHover::Minimize) if pos.1 >= 0.0 => {
            Some(TabBarHit::WindowButton(WindowButton::Minimize))
        }
        Some(TabBarHover::Maximize) if pos.1 >= 0.0 => {
            Some(TabBarHit::WindowButton(WindowButton::Maximize))
        }
        Some(TabBarHover::Close) if pos.1 >= 0.0 => {
            Some(TabBarHit::WindowButton(WindowButton::Close))
        }
        Some(TabBarHover::NewTab) if pos.1 >= 0.0 => Some(TabBarHit::NewTab),
        Some(TabBarHover::Tab(index)) if !dragging => {
            let id = match bar {
                Some(bar) => bar.slots[index],
                None => state.tab_order.get(index).copied(),
            };
            id.filter(|id| state.tab_order.contains(id))
                .map(|id| TabBarHit::Tab {
                    id,
                    left: layout.tabs[index].x,
                })
        }
        None if !dragging => Some(TabBarHit::DragRegion),
        _ => None,
    };
    (hover.filter(|_| pos.1 >= 0.0), hit)
}

pub(super) fn capture_pointer_move(host: &WindowHost) -> (PointerChromeSnapshot, bool) {
    let mut state = host.render.input_state.lock();
    let chrome = snapshot(host, &state, PointerEvent::Move);
    if let Some(owner) = chrome.modal {
        let changed = if owner == ModalInput::Permission
            && let Some(modal) = state.permission_modal.as_mut()
        {
            let hovered = chrome.permission_button.map(|(choice, _)| choice);
            let changed = modal.hovered != hovered;
            modal.hovered = hovered;
            changed
        } else {
            false
        };
        return (chrome, changed);
    }
    let old_tooltip = state.tooltip_pointer();
    let (x, y) = host.mouse.pos;
    state.image_hover_pointer = Some((x as f32, y as f32));
    let mut changed = state.image_tooltips_possible && old_tooltip != state.tooltip_pointer();
    let hovered = chrome
        .hover_at_pointer
        .filter(|_| chrome.tab_drag.is_none() && chrome.popup_hit.is_none());
    changed |= state.hovered_tab_bar_button != hovered;
    state.hovered_tab_bar_button = hovered;
    if let Some(menu) = state.tab_context_menu.as_mut() {
        let item = match chrome.popup_hit {
            Some(PopupHit::Tab(_, _, row)) => Some(row),
            _ => None,
        };
        changed |= menu.hovered_item != item;
        menu.hovered_item = item;
    }
    if let Some(popup) = state.gutter_popup.as_mut() {
        let item = match chrome.popup_hit {
            Some(PopupHit::Gutter(_, row)) => Some(row),
            _ => None,
        };
        changed |= popup.hovered_item != item;
        popup.hovered_item = item;
    }
    (chrome, changed)
}

pub(super) fn handle_tab_bar_mouse_input(
    host: &mut WindowHost,
    chrome: PointerChromeSnapshot,
    button: MouseButton,
) -> bool {
    if !chrome.in_tab_bar {
        return false;
    }
    let hit = chrome.tab_bar_hit;
    match button {
        MouseButton::Left => {
            match hit {
                Some(TabBarHit::WindowButton(button)) => {
                    handle_window_button(host, button);
                    return true;
                }
                Some(TabBarHit::DragRegion) => start_window_drag(host),
                _ => {}
            }
            close_gutter_popup(&host.render, &host.input);
            update_tab_context_menu(&host.render, None);
            match hit {
                Some(TabBarHit::NewTab) => {
                    crate::window_host::actions::open_tab_in_current_directory(host)
                }
                Some(TabBarHit::Tab { id, left }) => {
                    host.render.input_state.lock().tab_drag = Some(TabDrag {
                        tab_id: id,
                        grab_offset: host.mouse.pos.0 as f32 - left,
                        left,
                        in_bar: true,
                    });
                    crate::window_host::events::select_input_tab(host, id);
                }
                _ => {}
            }
        }
        MouseButton::Middle => {
            close_gutter_popup(&host.render, &host.input);
            update_tab_context_menu(&host.render, None);
            if let Some(TabBarHit::Tab { id, .. }) = hit {
                crate::window_host::events::request_close_tab(host, id);
            }
        }
        MouseButton::Right => {
            if chrome.tab_menu_open {
                update_tab_context_menu(&host.render, None);
                if let Some(window) = &host.window {
                    let pos = winit::dpi::PhysicalPosition::new(
                        host.mouse.pos.0 as i32,
                        host.mouse.pos.1 as i32,
                    );
                    window.show_window_menu(pos);
                }
            } else if let Some(TabBarHit::Tab { id, .. }) = hit {
                close_gutter_popup(&host.render, &host.input);
                update_tab_context_menu(
                    &host.render,
                    Some(TabContextMenu {
                        tab_id: id,
                        x: host.mouse.pos.0 as f32,
                        hovered_item: None,
                    }),
                );
            }
        }
        _ => return false,
    }
    host.notify_interaction_changed();
    true
}

fn handle_window_button(
    host: &WindowHost,
    button: WindowButton,
) {
    match button {
        WindowButton::Close => send(
            &host.render,
            RenderEvent::Action(crate::window_host::RenderAction::CloseWindow),
        ),
        WindowButton::Maximize => toggle_maximize(host),
        WindowButton::Minimize => {
            if let Some(window) = &host.window {
                window.set_minimized(true);
            }
        }
    }
}

fn start_window_drag(host: &mut WindowHost) {
    let now = Instant::now();
    let (current_x, current_y) = host.mouse.pos;
    let double_click = host
        .mouse
        .last_titlebar_click
        .is_some_and(|(time, (x, y))| {
            now.duration_since(time) <= MULTI_CLICK_WINDOW
                && (x - current_x).hypot(y - current_y) <= 4.0
        });
    if double_click {
        toggle_maximize(host);
    } else if let Some(window) = &host.window
        && window.fullscreen().is_none()
    {
        let _ = window.drag_window();
    }
    host.mouse.last_titlebar_click = (!double_click).then_some((now, host.mouse.pos));
}

use std::borrow::Cow;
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
use crate::renderer::TabReorderDestination;
use crate::window_host::ModalInput;
use crate::window_host::SharedPresentation;
use crate::window_host::TabDrag;
use crate::window_host::TabId;
use crate::window_host::ViewId;
use crate::window_host::WindowButton;
use crate::window_host::WindowHost;
use crate::window_host::command_editor_view_open_for_input_tab;
use crate::window_host::geometry::LayoutMetrics;
use crate::window_host::interaction::update_tab_context_menu;
use crate::window_host::window_is_expanded;

const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

pub(super) fn divider_cursor_icon(axis: term41::split::SplitAxis) -> winit::window::CursorIcon {
    match axis {
        term41::split::SplitAxis::Horizontal => winit::window::CursorIcon::ColResize,
        term41::split::SplitAxis::Vertical => winit::window::CursorIcon::RowResize,
    }
}

fn input_split_layout<'a>(
    host: &WindowHost,
    state: &'a SharedPresentation,
) -> Cow<'a, term41::split::SplitLayout> {
    if !state.presented_split_layout.panes.is_empty() {
        Cow::Borrowed(&state.presented_split_layout)
    } else if state.last_presented_tab.is_none() {
        Cow::Owned(host.active_split_layout())
    } else {
        // The last presented frame was a single pane; keep hit-testing against
        // that single-pane presentation until a split frame actually presents.
        Cow::Borrowed(&state.presented_split_layout)
    }
}

pub(in crate::window_host) fn active_pane_rect(
    host: &WindowHost,
    state: &SharedPresentation,
    pane_id: Option<ViewId>,
    layout: LayoutMetrics,
) -> view41::ViewRect {
    pane_id
        .and_then(|id| input_split_layout(host, state).pane_rect(id))
        .unwrap_or_else(|| layout.fallback_pane_rect(host.metrics.window_size))
}

#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResizeBorderAction {
    /// Start a native drag-resize if supported; fall through only if starting
    /// the resize fails.
    Start(ResizeDirection),
    /// Absorb non-left presses while the pointer is on an active resize border
    /// so tabs, window buttons, and terminal actions do not fire under the
    /// resize cursor.
    Absorb,
    /// Let the event continue to normal UI and terminal handling.
    PassThrough,
}

#[cfg(not(target_os = "macos"))]
pub(super) fn resize_border_action(
    pressed: bool,
    button: MouseButton,
    direction: Option<ResizeDirection>,
) -> ResizeBorderAction {
    match (pressed, button, direction) {
        (true, MouseButton::Left, Some(direction)) => ResizeBorderAction::Start(direction),
        (true, _, Some(_)) => ResizeBorderAction::Absorb,
        _ => ResizeBorderAction::PassThrough,
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn handle_window_resize(
    host: &WindowHost,
    pressed: bool,
    button: MouseButton,
) -> bool {
    if !pressed {
        return false;
    }
    let Some(direction) = window_resize_direction(host) else {
        return false;
    };
    let Some(window) = &host.window else {
        return false;
    };
    handle_resize_border_press(pressed, button, Some(direction), |direction| {
        window.drag_resize_window(direction).is_ok()
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn handle_resize_border_press(
    pressed: bool,
    button: MouseButton,
    direction: Option<ResizeDirection>,
    start: impl FnOnce(ResizeDirection) -> bool,
) -> bool {
    match resize_border_action(pressed, button, direction) {
        ResizeBorderAction::Start(direction) => start(direction),
        ResizeBorderAction::Absorb => true,
        ResizeBorderAction::PassThrough => false,
    }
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
        let tabs = host.session.splits.tabs();
        let Some(from_idx) = tabs.iter().position(|tab| tab.tab_id == drag.tab_id) else {
            state.tab_drag = None;
            return;
        };
        let Some(to_idx) = tab_drag_target_at_x(
            from_idx,
            drag.left,
            tabs.len(),
            host.metrics.window_size.0 as f32,
            host.layout_metrics().cell_width as f32,
        ) else {
            return;
        };
        let anchor = tabs[to_idx].tab_id;
        let destination = match to_idx.cmp(&from_idx) {
            std::cmp::Ordering::Less => TabReorderDestination::Before(anchor),
            std::cmp::Ordering::Greater => TabReorderDestination::After(anchor),
            std::cmp::Ordering::Equal => return,
        };
        (drag.tab_id, destination)
    };
    host.reorder_tab_sync(tab_id, destination);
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
    in_drop_bar(host.layout_metrics(), host.metrics.window_size, (x, y))
}

pub(super) fn in_drop_bar(
    layout: LayoutMetrics,
    window_size: (u32, u32),
    (x, y): (f64, f64),
) -> bool {
    (0.0..f64::from(window_size.0)).contains(&x)
        && (0.0..f64::from(layout.tab_bar_height())).contains(&y)
}

pub(crate) fn tab_drop_before(
    host: &WindowHost,
    dragged: TabId,
    x: f64,
) -> Option<TabId> {
    let mut other_tabs = host
        .session
        .splits
        .tabs()
        .iter()
        .map(|tab| tab.tab_id)
        .filter(|id| *id != dragged);
    let index = renderer41::paint::tab_drop_slot_index(
        other_tabs.clone().count(),
        host.metrics.window_size.0 as f32,
        host.layout_metrics().cell_width as f32,
        x as f32,
    );
    other_tabs.nth(index)
}

fn tab_bar_input_layout(
    state: &SharedPresentation,
    layout: LayoutMetrics,
    window_width: u32,
) -> renderer41::TabBarLayout {
    let (count, width, cell_width) = state
        .presented_tab_bar
        .as_ref()
        .map_or((layout.tab_count, window_width, layout.cell_width), |bar| {
            (bar.slots.len(), bar.surface_width, bar.cell_width)
        });
    build_tab_bar_layout(count, width as f32, cell_width as f32)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn resize_direction_at(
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

pub(super) fn window_resize_direction(host: &WindowHost) -> Option<winit::window::ResizeDirection> {
    #[cfg(target_os = "macos")]
    {
        let _ = host;
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        if !host.mouse.position_known {
            return None;
        }
        // Check cheap pointer coordinates before querying `window_is_expanded`,
        // which can issue a synchronous X11 `_NET_WM_STATE` round trip.
        let direction = resize_direction_at(host.mouse.pos, host.metrics.window_size)?;
        let window = host.window.as_ref()?;
        (!window_is_expanded(window)).then_some(direction)
    }
}

pub(in crate::window_host) fn pointer_on_window_resize_border(host: &WindowHost) -> bool {
    window_resize_direction(host).is_some()
}

pub(in crate::window_host) fn update_pointer(host: &mut WindowHost) {
    let resize_direction = window_resize_direction(host);
    let chrome = capture_pointer_chrome(host);
    let (hit, icon) = if chrome.modal.is_none() {
        let (hit, icon) = pointer_hit_at(host, chrome);
        (Some(hit), icon)
    } else {
        (None, Default::default())
    };
    update_pointer_for_hit(host, hit, chrome.in_tab_bar, icon, resize_direction);
}

/// Synchronize hover state and cursor icon from the saved pointer position
/// without sending a mouse motion report to the PTY.
pub(in crate::window_host) fn refresh_pointer_hover(host: &mut WindowHost) {
    let resize_direction = window_resize_direction(host);
    let (chrome, hover_changed) = capture_pointer_move(host, resize_direction.is_some());
    let (hit, icon) = if chrome.modal.is_none() {
        let (hit, icon) = pointer_hit_at(host, chrome);
        (Some(hit), icon)
    } else {
        (None, Default::default())
    };
    update_pointer_for_hit(host, hit, chrome.in_tab_bar, icon, resize_direction);
    if hover_changed {
        host.redraw_pointer();
    }
}

pub(super) fn update_pointer_for_hit(
    host: &mut WindowHost,
    hit: Option<PointerHit>,
    in_tab_bar: bool,
    terminal_icon: winit::window::CursorIcon,
    resize_direction: Option<winit::window::ResizeDirection>,
) {
    let icon = if let Some(direction) = resize_direction {
        direction.into()
    } else if let Some((_, divider)) = host.mouse.divider_drag {
        divider_cursor_icon(divider.axis)
    } else if let Some(PointerHit::Divider(axis)) = hit {
        divider_cursor_icon(axis)
    } else if matches!(hit, Some(PointerHit::Other)) && !in_tab_bar {
        terminal_icon
    } else {
        winit::window::CursorIcon::Default
    };
    host.set_cursor_icon(icon);
}

fn permission_button_at(
    state: &SharedPresentation,
    geometry: renderer41::card::ConsentGeometry,
    x: f64,
    y: f64,
) -> Option<(
    renderer41::PermissionChoice,
    renderer41::card::ConsentGeometry,
)> {
    state
        .modals
        .permission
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
    pub(super) last_presented_tab: Option<ViewId>,
    pub(super) layout: LayoutMetrics,
    pub(super) in_tab_bar: bool,
    tab_bar_hit: Option<TabBarHit>,
    hover_at_pointer: Option<TabBarHover>,
    pub(super) popup_hit: Option<PopupHit>,
    pub(super) tab_menu_open: bool,
    pub(super) gutter_popup_tab: Option<ViewId>,
    pub(super) editor_open: bool,
    pub(super) history_deletion_open: bool,
    pub(super) split_hit: term41::split::SplitHit,
    pub(super) split_tab_id: Option<TabId>,
    pub(super) active_pane_rect: view41::ViewRect,
    pub(super) pane_divider_width: u32,
    pub(super) active_pane_presented: bool,
    pub(super) hit_pane_presented: bool,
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
    Move { in_resize_border: bool },
    Button,
}

pub(super) fn capture_pointer_button(
    host: &WindowHost,
    pressed: bool,
) -> (PointerChromeSnapshot, bool) {
    let mut state = host.render.input_state.lock();
    let chrome = snapshot(host, &state, PointerEvent::Button);
    let had_visible_hover = state.tab_bar_hover().is_some();
    let hover_cleared = pressed
        && chrome.modal.is_none()
        && state.hovered_tab_bar_button.take().is_some()
        && had_visible_hover;
    (chrome, hover_cleared)
}

fn split_layout_matches_window(
    host: &WindowHost,
    state: &SharedPresentation,
    split_layout: &term41::split::SplitLayout,
) -> bool {
    match host.input.active_tab {
        Some(active) => split_layout.pane_rect(active).is_some(),
        None if host.input.pending_tab_focus.is_some() => state
            .last_presented_tab
            .is_some_and(|presented| split_layout.pane_rect(presented).is_some()),
        None => false,
    }
}

fn hit_test_split_layout(
    split_layout: &term41::split::SplitLayout,
    layout_matches_window: bool,
    pos: (f64, f64),
) -> Option<term41::split::SplitHit> {
    if !layout_matches_window || split_layout.panes.len() <= 1 {
        return None;
    }
    Some(term41::split::hit_test_layout(
        split_layout,
        pos.0,
        pos.1,
        term41::split::DIVIDER_HIT_SLOP,
    ))
}

fn snapshot(
    host: &WindowHost,
    state: &SharedPresentation,
    event: PointerEvent,
) -> PointerChromeSnapshot {
    let layout = host.layout_metrics();
    let modal = host.modals.active_modal();
    let pos = host.mouse.pos;
    let chrome_layout = state
        .presented_tab_bar
        .as_ref()
        .map_or(layout, |bar| LayoutMetrics {
            cell_height: bar.cell_height,
            tab_count: bar.slots.len(),
            ..layout
        });
    let in_tab_bar = (0.0..f64::from(chrome_layout.tab_bar_height())).contains(&pos.1);
    let popup_hit = modal
        .is_none()
        .then(|| popup_hit_at(state, layout, host.metrics.window_size, pos))
        .flatten();
    let test_tab_bar = match event {
        PointerEvent::Routing => false,
        PointerEvent::Move { in_resize_border } => !in_resize_border && state.tab_drag.is_none(),
        PointerEvent::Button => true,
    };
    let (hover_at_pointer, tab_bar_hit) =
        if test_tab_bar && modal.is_none() && in_tab_bar && popup_hit.is_none() {
            classify_tab_bar_hit(host, state, layout, pos)
        } else {
            (None, None)
        };
    let split_layout = input_split_layout(host, state);
    let layout_matches_window = split_layout_matches_window(host, state, &split_layout);
    let split_tab_id = layout_matches_window
        .then(|| {
            host.input
                .active_tab
                .or(state.last_presented_tab)
                .and_then(|pane| host.session.splits.tab_id_for_pane(pane))
        })
        .flatten();
    let split_hit = if modal.is_none() && !in_tab_bar && popup_hit.is_none() {
        hit_test_split_layout(&split_layout, layout_matches_window, pos)
            .unwrap_or(term41::split::SplitHit::None)
    } else {
        term41::split::SplitHit::None
    };
    let active_pane_rect = host
        .input
        .active_tab
        .and_then(|id| split_layout.pane_rect(id))
        .unwrap_or_else(|| layout.fallback_pane_rect(host.metrics.window_size));
    let pane_presented = |pane: ViewId| {
        if !state.presented_split_layout.panes.is_empty() {
            state.presented_split_layout.pane_rect(pane).is_some()
        } else {
            state.last_presented_tab == Some(pane)
        }
    };
    let active_pane_presented = host.input.active_tab.is_some_and(pane_presented);
    let hit_pane_presented = match split_hit {
        term41::split::SplitHit::Pane { view_id, .. } => pane_presented(view_id),
        _ => active_pane_presented,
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
        gutter_popup_tab: state.gutter_popup.as_ref().map(|popup| popup.view_id),
        editor_open: command_editor_view_open_for_input_tab(state, host.input.active_tab),
        history_deletion_open: state.modals.history_deletion.is_some(),
        split_hit,
        split_tab_id,
        active_pane_rect,
        pane_divider_width: host.session.config.panes.divider_width,
        active_pane_presented,
        hit_pane_presented,
        permission_button: if modal == Some(ModalInput::Permission)
            && !matches!(
                event,
                PointerEvent::Routing
                    | PointerEvent::Move {
                        in_resize_border: true
                    }
            ) {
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
    host: &WindowHost,
    state: &SharedPresentation,
    metrics: LayoutMetrics,
    pos: (f64, f64),
) -> (Option<TabBarHover>, Option<TabBarHit>) {
    let bar = state.presented_tab_bar.as_ref();
    let dragging = bar.is_some_and(|bar| bar.has_dragged_tab);
    let layout = tab_bar_input_layout(state, metrics, host.metrics.window_size.0);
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
                None => host.session.splits.tabs().get(index).map(|tab| tab.tab_id),
            };
            id.filter(|id| host.session.splits.tab(*id).is_some())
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

fn url_hover_cell_at(
    host: &WindowHost,
    state: &SharedPresentation,
    pointer: Option<(f32, f32)>,
) -> Option<(ViewId, u32, u32)> {
    let (px, py) = pointer?;
    let layout = host.layout_metrics();
    if layout.cell_width == 0 || layout.cell_height == 0 {
        return None;
    }
    let pos = (f64::from(px), f64::from(py));
    if (0.0..f64::from(layout.tab_bar_height())).contains(&pos.1) {
        return None;
    }
    let split_layout = input_split_layout(host, state);
    let layout_matches_window = split_layout_matches_window(host, state, &split_layout);
    let (pane, rect) = match hit_test_split_layout(&split_layout, layout_matches_window, pos) {
        Some(term41::split::SplitHit::Pane { view_id, rect }) => (view_id, rect),
        Some(_) => return None,
        None => {
            let active = host.input.active_tab?;
            let rect = split_layout
                .pane_rect(active)
                .unwrap_or_else(|| layout.fallback_pane_rect(host.metrics.window_size));
            (active, rect)
        }
    };
    if let Some(endpoint) = host.input.endpoints.get(&pane)
        && let Some(scene) = endpoint.route.presented_scene()
    {
        let snapshot = &scene.snapshot;
        let geometry = view41::ViewViewport::presented(layout.view_metrics(), rect, snapshot);
        if !geometry.contains(pos)
            || geometry.status_contains(snapshot.status_line_row, pos.1)
            || pos.1 >= geometry.bottom()
        {
            return None;
        }
        let hit = geometry.mouse_position_with_offset(pos, 0);
        return Some((pane, hit.col, hit.row));
    }
    if !rect.contains_point(pos.0, pos.1) {
        return None;
    }
    let (local_x, local_y) = rect.local_point(pos.0, pos.1);
    let col = (local_x / f64::from(layout.cell_width)) as u32;
    let row = (local_y / f64::from(layout.cell_height)) as u32;
    Some((pane, col, row))
}

pub(super) fn capture_pointer_move(
    host: &WindowHost,
    pointer_in_resize_border: bool,
) -> (PointerChromeSnapshot, bool) {
    let mut state = host.render.input_state.lock();
    let chrome = snapshot(
        host,
        &state,
        PointerEvent::Move {
            in_resize_border: pointer_in_resize_border,
        },
    );
    let old_tooltip = state.tooltip_pointer();
    let old_url_pointer = state.url_hover_pointer();
    let old_tab_bar_hover = state.tab_bar_hover();
    let (x, y) = host.mouse.pos;
    state.image_hover_pointer = Some((x as f32, y as f32));
    state.pointer_in_resize_border = pointer_in_resize_border;
    if let Some(owner) = chrome.modal {
        if pointer_in_resize_border {
            state.hovered_tab_bar_button = None;
        }
        let mut changed = old_tab_bar_hover != state.tab_bar_hover();
        if owner == ModalInput::Permission
            && let Some(modal) = state.modals.permission.as_mut()
        {
            let hovered = chrome.permission_button.map(|(choice, _)| choice);
            changed |= modal.hovered != hovered;
            modal.hovered = hovered;
        }
        return (chrome, changed);
    }
    let new_url_pointer = state.url_hover_pointer();
    let url_hover_changed = (old_url_pointer.is_some() || new_url_pointer.is_some())
        && url_hover_cell_at(host, &state, old_url_pointer)
            != url_hover_cell_at(host, &state, new_url_pointer);
    let mut changed = (state.image_tooltips_possible && old_tooltip != state.tooltip_pointer())
        || url_hover_changed;
    let hovered = chrome.hover_at_pointer.filter(|_| {
        !pointer_in_resize_border && chrome.tab_drag.is_none() && chrome.popup_hit.is_none()
    });
    state.hovered_tab_bar_button = hovered;
    changed |= old_tab_bar_hover != state.tab_bar_hover();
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
                Some(TabBarHit::NewTab) => crate::window_host::events::open_input_tab(host),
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
    host: &mut WindowHost,
    button: WindowButton,
) {
    match button {
        WindowButton::Close => host.request_close_window_sync(None),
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

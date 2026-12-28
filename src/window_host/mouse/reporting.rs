use terminal41::HostInput;
use terminal41::HostMouse;
use terminal41::MouseButton as TermMouseButton;
use terminal41::MouseEventKind;
use terminal41::MouseModifiers;
use terminal41::apply_host_input;
use terminal41::host;
use winit::event::MouseButton;

use super::MouseHandling;
use crate::session::PresentedTerminalScene;
use crate::window_host::InputEndpoint;
use crate::window_host::KeyboardRuntime;
use crate::window_host::MouseDelivery;
use crate::window_host::MouseReportPosition;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::geometry::LayoutMetrics;
use crate::window_host::geometry::TerminalViewportGeometry;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::mouse::update_pointer;
use crate::window_host::selection::pointer_over_status;
use crate::window_host::selection::sticky_prompt_at_pointer;
use crate::window_host::selection::terminal_output_is_synchronized;

pub(super) fn terminal_mouse_button(button: MouseButton) -> Option<TermMouseButton> {
    match button {
        MouseButton::Left => Some(TermMouseButton::Left),
        MouseButton::Middle => Some(TermMouseButton::Middle),
        MouseButton::Right => Some(TermMouseButton::Right),
        _ => None,
    }
}

pub(crate) fn release_tab_mouse_buttons(
    host: &mut WindowHost,
    tab: ViewId,
) {
    for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
        if let std::collections::hash_map::Entry::Occupied(entry) =
            host.mouse.reported_presses.entry(button)
            && entry.get().tab == tab
        {
            let press = entry.remove();
            host.mouse.mouse_buttons.set(button, false);
            if let Some(button) = terminal_mouse_button(button) {
                release_reported_mouse_button(
                    host,
                    tab,
                    button,
                    press.last_position,
                    &press.delivery,
                    press.release,
                );
            }
        }
    }
    host.mouse.last_motion_position = None;
}

pub(super) fn report_mouse_press_to_app(
    host: &mut WindowHost,
    layout: LayoutMetrics,
    pane_rect: view41::ViewRect,
    button: MouseButton,
    term_button: TermMouseButton,
) -> MouseHandling {
    let Some(tab) = host.input.active_tab else {
        return MouseHandling::Unhandled;
    };
    let Some(target) = host.input.endpoints.get_mut(&tab) else {
        return MouseHandling::Unhandled;
    };
    let shared_terminal = std::sync::Arc::clone(&target.terminal);
    let mut terminal = shared_terminal.lock();
    let mirror = terminal.input_mirror();
    if host.keyboard.effective_modifiers().shift_key() && !mirror.reports_shift_mouse {
        return MouseHandling::Unhandled;
    }
    let tracking = host::mouse_tracking_enabled(mirror.mouse_tracking);
    let presented = target.route.presented_scene();
    if mouse_report_scene_at(target, &terminal, &mirror, presented.as_ref())
        .blocks_local_input(tracking)
    {
        // A click intended for the application must not turn into a local
        // paste.
        return MouseHandling::Handled;
    }
    if !tracking {
        return MouseHandling::Unhandled;
    }
    let Some(pos) = mouse_report_position_on_live_scene(
        target,
        &terminal,
        presented.as_ref(),
        layout,
        pane_rect,
        host.mouse.pos,
    ) else {
        return MouseHandling::Unhandled;
    };
    // A release can also cross a DEC locator filter. Reserve space for
    // both reports, including ten-digit pixel coordinates and page numbers.
    const MAX_MOUSE_REPORT_BYTES: usize = 88;
    let release = match target.writer.reserve_write(MAX_MOUSE_REPORT_BYTES) {
        Ok(release) => release,
        Err(error) => {
            drop(terminal);
            host.show_pty_write_error(error, PtyWriteKind::Input);
            return MouseHandling::Handled;
        }
    };
    let report = send_reported_mouse_button(
        target,
        &mut terminal,
        mouse_report(
            MouseEventKind::Press,
            term_button,
            pos,
            mouse_modifiers(&host.keyboard),
        ),
        None,
        None,
    );
    drop(terminal);
    if let Some(delivery) = finish_mouse_report(host, tab, report) {
        host.mouse.reported_presses.insert(
            button,
            crate::window_host::ReportedMousePress {
                tab,
                last_position: pos,
                delivery,
                release,
            },
        );
    }
    MouseHandling::Handled
}

pub(super) fn release_reported_mouse_button(
    host: &mut WindowHost,
    tab: ViewId,
    button: TermMouseButton,
    pos: MouseReportPosition,
    delivery: &MouseDelivery,
    reservation: pty_pipe41::WriteReservation,
) {
    let mods = mouse_modifiers(&host.keyboard);
    let Some(target) = host.input.endpoints.get_mut(&tab) else {
        return;
    };
    let shared_terminal = std::sync::Arc::clone(&target.terminal);
    let mut terminal = shared_terminal.lock();
    let report = send_reported_mouse_button(
        target,
        &mut terminal,
        mouse_report(MouseEventKind::Release, button, pos, mods),
        Some(delivery),
        Some(reservation),
    );
    drop(terminal);
    finish_mouse_report(host, tab, report);
}

pub(super) fn mouse_report(
    kind: MouseEventKind,
    button: TermMouseButton,
    pos: MouseReportPosition,
    mods: MouseModifiers,
) -> HostMouse {
    HostMouse {
        kind,
        button,
        col: pos.col,
        row: pos.row,
        pixel_x: pos.pixel_x,
        pixel_y: pos.pixel_y,
        mods,
    }
}

pub(super) struct MouseReportOutcome {
    pub(super) delivery: std::io::Result<Option<MouseDelivery>>,
    pub(super) pointer_changed: bool,
    pub(super) wrote_bytes: bool,
}

pub(super) fn send_reported_mouse_button(
    target: &mut InputEndpoint,
    terminal: &mut terminal41::Terminal,
    input: HostMouse,
    delivery: Option<&MouseDelivery>,
    reservation: Option<pty_pipe41::WriteReservation>,
) -> MouseReportOutcome {
    let locator = matches!(
        terminal.pane().modes.mouse_tracking,
        terminal41::MouseTracking::Locator { .. }
    );
    // A silent locator press cannot turn into an xterm drag or release.
    if delivery.is_some_and(|press| press.locator != locator) {
        return MouseReportOutcome {
            delivery: Ok(None),
            pointer_changed: false,
            wrote_bytes: false,
        };
    }
    let kind = input.kind;
    let before = terminal.pane().modes.pointer;
    let bytes = apply_host_input(terminal, HostInput::Mouse(input)).host_bytes;
    let pointer_changed = before != terminal.pane().modes.pointer;
    if bytes.is_empty() {
        // DECSLE can select releases without presses.
        let delivery = (locator && kind == MouseEventKind::Press).then_some(MouseDelivery {
            locator,
            input: Default::default(),
        });
        return MouseReportOutcome {
            delivery: Ok(delivery),
            pointer_changed,
            wrote_bytes: false,
        };
    }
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
        let sent = target.writer.write_tracked(&bytes);
        if sent.is_ok() {
            crate::window_host::shell_editing::accept_shell_handoff(
                &mut target.shell_editor.editing,
                terminal,
            );
        }
        sent
    };
    let wrote_bytes = sent.is_ok();
    if wrote_bytes {
        target.terminal_thread.notify();
    }
    MouseReportOutcome {
        delivery: sent.map(|input| Some(MouseDelivery { locator, input })),
        pointer_changed,
        wrote_bytes,
    }
}

pub(super) fn finish_mouse_report(
    host: &mut WindowHost,
    tab: ViewId,
    report: MouseReportOutcome,
) -> Option<MouseDelivery> {
    if report.pointer_changed && host.input.active_tab == Some(tab) {
        update_pointer(host);
    }
    match report.delivery {
        Ok(delivery) => {
            host.notify_interaction_changed();
            delivery
        }
        Err(error) => {
            host.show_pty_write_error(error, PtyWriteKind::Input);
            None
        }
    }
}

pub(crate) fn mouse_modifiers(keyboard: &KeyboardRuntime) -> MouseModifiers {
    let modifiers = keyboard.effective_modifiers();
    MouseModifiers {
        shift: modifiers.shift_key(),
        alt: modifiers.alt_key(),
        ctrl: modifiers.control_key(),
    }
}

#[cfg(test)]
pub(crate) fn app_mouse_report_position_at(
    host: &WindowHost,
    layout: LayoutMetrics,
    x: f64,
    y: f64,
) -> Option<MouseReportPosition> {
    let rect = {
        let state = host.render.input_state.lock();
        super::active_pane_rect(
            &state,
            host.input.active_tab,
            layout,
            host.metrics.window_size,
        )
    };
    app_mouse_report_position_in_rect(host, layout, rect, x, y)
}

pub(super) fn app_mouse_report_position_in_rect(
    host: &WindowHost,
    layout: LayoutMetrics,
    pane_rect: view41::ViewRect,
    x: f64,
    y: f64,
) -> Option<MouseReportPosition> {
    let target = host.input.active_endpoint()?;
    let terminal = target.terminal.lock();
    let mirror = terminal.input_mirror();
    let scene = target.route.presented_scene();
    if pointer_over_status(&terminal, scene.as_ref(), layout, pane_rect, y)
        || matches!(
            mouse_report_scene_at(target, &terminal, &mirror, scene.as_ref()),
            MouseReportScene::Stale { .. }
        )
    {
        return None;
    }
    mouse_report_position_on_live_scene(
        target,
        &terminal,
        scene.as_ref(),
        layout,
        pane_rect,
        (x, y),
    )
}

pub(super) fn mouse_report_position_on_live_scene(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    scene: Option<&PresentedTerminalScene>,
    layout: LayoutMetrics,
    pane_rect: view41::ViewRect,
    position: (f64, f64),
) -> Option<MouseReportPosition> {
    let geometry = TerminalViewportGeometry::live_in_rect(layout, pane_rect, terminal);
    if !geometry.contains(position) {
        return None;
    }
    let pos = geometry.mouse_position(position);
    match scene {
        Some(scene) => {
            app_mouse_report_position_for_snapshot(&scene.snapshot, pos, layout.cell_height)
        }
        None => {
            let report_pos =
                app_mouse_report_position_for_terminal(terminal, pos, layout.cell_height)?;
            if sticky_prompt_at_pointer(target, terminal, pos.row).is_some() {
                return None;
            }
            Some(report_pos)
        }
    }
}

pub(super) enum MouseReportScene {
    Current,
    Stale { displayed_tracking: bool },
}

impl MouseReportScene {
    pub(super) fn blocks_local_input(
        &self,
        live_tracking: bool,
    ) -> bool {
        matches!(self, Self::Stale { displayed_tracking } if live_tracking || *displayed_tracking)
    }
}

pub(super) fn mouse_report_scene_at(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    mirror: &terminal41::InputMirror,
    scene: Option<&PresentedTerminalScene>,
) -> MouseReportScene {
    let Some(scene) = scene else {
        return if terminal_output_is_synchronized(target, terminal) {
            MouseReportScene::Stale {
                displayed_tracking: false,
            }
        } else {
            MouseReportScene::Current
        };
    };
    let snapshot = &scene.snapshot;
    if snapshot.on_alt_screen == mirror.on_alt_screen
        && snapshot.mouse_tracking == mirror.mouse_tracking
        && snapshot.viewport_cols == mirror.viewport_cols
        && snapshot.viewport_rows == mirror.viewport_rows
        && snapshot.viewport_offset == mirror.viewport_offset
        && snapshot.total_rows == mirror.total_rows
        && snapshot.search_active == mirror.search_active
    {
        MouseReportScene::Current
    } else {
        MouseReportScene::Stale {
            displayed_tracking: host::mouse_tracking_enabled(snapshot.mouse_tracking),
        }
    }
}

pub(crate) fn app_mouse_report_position_for_snapshot(
    snapshot: &terminal41::TermSnapshot,
    pos: MouseReportPosition,
    cell_h: u32,
) -> Option<MouseReportPosition> {
    if renderer41::frame_state::sticky_prompt_covers_row(snapshot, pos.row) {
        return None;
    }
    let row = snapshot.host_mouse_row_at_viewport_row(pos.row)?;
    let cell_h = cell_h.max(1);
    let pixel_y = row
        .saturating_mul(cell_h)
        .saturating_add(pos.pixel_y % cell_h)
        .min(
            snapshot
                .viewport_rows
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

pub(super) fn app_mouse_motion_at(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    scene: Option<&PresentedTerminalScene>,
    pointer: crate::window_host::selection::SelectionPointer<'_>,
    is_shift: bool,
) -> Option<(MouseReportPosition, (u32, u32))> {
    let mirror = terminal.input_mirror();
    let reports_mouse = if is_shift {
        mirror.reports_shift_mouse
    } else {
        host::mouse_tracking_enabled(mirror.mouse_tracking)
    };
    if !reports_mouse {
        return None;
    }
    if matches!(
        mouse_report_scene_at(target, terminal, &mirror, scene),
        MouseReportScene::Stale { .. }
    ) {
        return None;
    }
    let pos = mouse_report_position_on_live_scene(
        target,
        terminal,
        scene,
        pointer.layout,
        pointer.rect,
        pointer.mouse.pos,
    )?;
    let pixel_reporting = match mirror.mouse_tracking {
        terminal41::MouseTracking::Locator { pixels, .. } => pixels,
        _ => mirror.mouse_encoding == terminal41::MouseEncoding::SgrPixels,
    };
    let key = if pixel_reporting {
        (pos.pixel_x, pos.pixel_y)
    } else {
        (pos.col, pos.row)
    };
    Some((pos, key))
}

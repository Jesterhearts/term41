use terminal41::HostInput;
use terminal41::HostMouse;
use terminal41::MouseButton as TermMouseButton;
use terminal41::MouseEventKind;
use terminal41::MouseModifiers;
use terminal41::apply_host_input;
use terminal41::host;
use terminal41::view;
use winit::event::MouseButton;

use super::MouseHandling;
use super::update_pointer;
use crate::window_host::InputEndpoint;
use crate::window_host::KeyboardRuntime;
use crate::window_host::LayoutMetrics;
use crate::window_host::MouseReportPosition;
use crate::window_host::TabId;
use crate::window_host::WindowHost;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::interaction::show_pty_write_error;
use crate::window_host::selection::mouse_report_position_from_pixels;
use crate::window_host::selection::status_line_at_pointer;
use crate::window_host::selection::sticky_prompt_at_pointer;
use crate::window_host::selection::terminal_cell_pitch;
use crate::window_host::selection::terminal_scene_is_frozen;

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

pub(super) fn report_mouse_press_to_app(
    host: &mut WindowHost,
    layout: LayoutMetrics,
    button: MouseButton,
    term_button: TermMouseButton,
) -> MouseHandling {
    let Some(tab) = host.input.active_tab else {
        return MouseHandling::Unhandled;
    };
    let Some(target) = host.input.endpoints.get_mut(&tab) else {
        return MouseHandling::Unhandled;
    };
    let pos = {
        let terminal = target.terminal.lock();
        if host.keyboard.effective_modifiers().shift_key() && !terminal.modes.reports_shift_mouse()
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
            show_pty_write_error(host, error, PtyWriteKind::Input);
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

pub(super) fn send_reported_mouse_button(
    host: &mut WindowHost,
    tab: TabId,
    button: TermMouseButton,
    kind: MouseEventKind,
    pos: MouseReportPosition,
    delivery: Option<&crate::window_host::MouseDelivery>,
    reservation: Option<pty_pipe41::WriteReservation>,
) -> Option<crate::window_host::MouseDelivery> {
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
        return (locator && kind == MouseEventKind::Press).then_some(
            crate::window_host::MouseDelivery {
                locator,
                input: Default::default(),
            },
        );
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
        crate::window_host::shell_editing::write_shell_handoff(target, |writer| {
            writer.write_tracked(&bytes)
        })
    };
    let sent = match sent {
        Ok(delivery) => delivery,
        Err(error) => {
            show_pty_write_error(host, error, PtyWriteKind::Input);
            return None;
        }
    };
    target.terminal_thread.notify();
    host.notify_interaction_changed();
    Some(crate::window_host::MouseDelivery {
        locator,
        input: sent,
    })
}

pub(crate) fn mouse_modifiers(keyboard: &KeyboardRuntime) -> MouseModifiers {
    let modifiers = keyboard.effective_modifiers();
    MouseModifiers {
        shift: modifiers.shift_key(),
        alt: modifiers.alt_key(),
        ctrl: modifiers.control_key(),
    }
}

pub(crate) fn app_mouse_report_position_at(
    host: &WindowHost,
    layout: LayoutMetrics,
    x: f64,
    y: f64,
) -> Option<MouseReportPosition> {
    if status_line_at_pointer(host, layout, y) {
        return None;
    }
    let window_height = host.metrics.window_size.1;
    let target = host.input.active_endpoint()?;
    let terminal = target.terminal.lock();
    app_mouse_report_position_for_target(target, &terminal, layout, window_height, (x, y))
}

fn app_mouse_report_position_for_target(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    layout: LayoutMetrics,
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

pub(super) fn mouse_report_position_on_live_scene(
    target: &InputEndpoint,
    terminal: &terminal41::Terminal,
    LayoutMetrics {
        cell_width: cell_w,
        cell_height: cell_h,
        gutter_width: gutter_w,
        ..
    }: LayoutMetrics,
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

pub(super) fn mouse_report_scene(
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

pub(super) fn app_mouse_motion_at(
    host: &WindowHost,
    layout: LayoutMetrics,
    position: (f64, f64),
) -> Option<(MouseReportPosition, (u32, u32))> {
    let window_height = host.metrics.window_size.1;
    let is_shift = host.keyboard.effective_modifiers().shift_key();
    let target = host.input.active_endpoint()?;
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

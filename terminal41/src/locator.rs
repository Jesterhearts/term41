//! DEC locator commands and reports. Coordinates on the wire start at one.

use crate::HostMouse;
use crate::MouseButton;
use crate::MouseEventKind;
use crate::MouseTracking;
use crate::TerminalModes;
use crate::conformance::write_csi;
use crate::parser::BorrowedParams;

#[derive(Debug, Default)]
pub(crate) struct Locator {
    down: bool,
    up: bool,
    buttons: u8,
    position: Option<(u32, u32)>,
    filter: Option<Filter>,
    /// Incremented whenever a known locator position is cleared (geometry
    /// change, pointer leave, disable, or unit switch), so frontends can
    /// invalidate cached silent-motion deduplication without waking on every
    /// pointer move.
    reset_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    OnEntry,
    Bounds {
        top: u32,
        left: u32,
        bottom: u32,
        right: u32,
    },
}

impl Locator {
    pub(crate) fn clear_position(&mut self) {
        if self.position.take().is_some() {
            self.reset_epoch = self.reset_epoch.wrapping_add(1);
        }
    }

    pub(crate) fn reset_epoch(&self) -> u64 {
        self.reset_epoch
    }

    pub(crate) fn set_reset_epoch(
        &mut self,
        epoch: u64,
    ) {
        self.reset_epoch = epoch;
    }

    pub(crate) fn mirror(&self) -> crate::LocatorMirror {
        crate::LocatorMirror {
            report_press: self.down,
            report_release: self.up,
            filter: self.filter.map(|filter| match filter {
                Filter::OnEntry => crate::LocatorFilterMirror::OnEntry,
                Filter::Bounds {
                    top,
                    left,
                    bottom,
                    right,
                } => crate::LocatorFilterMirror::Bounds {
                    top,
                    left,
                    bottom,
                    right,
                },
            }),
            reset_epoch: self.reset_epoch,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Command<'a> {
    Disable,
    Enable { pixels: bool, one_shot: bool },
    Events(BorrowedParams<'a>),
    Filter([u32; 4]),
    Request,
}

pub(crate) fn parse(
    action: char,
    params: BorrowedParams<'_>,
) -> Option<Command<'_>> {
    if params.iter().any(|group| group.len() != 1) {
        return None;
    }
    let value = |i| params.get(i).map_or(0, |group| group[0]);
    match action {
        'z' if params.len() <= 2 && value(1) <= 2 => match value(0) {
            0 => Some(Command::Disable),
            1 | 2 => Some(Command::Enable {
                pixels: value(1) == 1,
                one_shot: value(0) == 2,
            }),
            _ => None,
        },
        '{' => Some(Command::Events(params)),
        'w' if params.len() <= 4 => Some(Command::Filter(std::array::from_fn(|i| {
            u32::from(value(i))
        }))),
        '|' if params.len() <= 1 && value(0) <= 1 => Some(Command::Request),
        _ => None,
    }
}

impl TerminalModes {
    /// Stop reporting stale coordinates when the pointer leaves the grid.
    pub(crate) fn clear_locator_position(&mut self) {
        self.locator.clear_position();
    }
}

pub(crate) fn reset(modes: &mut TerminalModes) {
    disable(modes);
    let reset_epoch = modes.locator.reset_epoch;
    modes.locator = Locator {
        reset_epoch,
        ..Locator::default()
    };
}

pub(crate) fn disable(modes: &mut TerminalModes) {
    if matches!(modes.mouse_tracking, MouseTracking::Locator { .. }) {
        modes.mouse_tracking = MouseTracking::Off;
    }
    // DECSLE subscriptions survive DECELR and one-shot completion.
    modes.locator.clear_position();
    modes.locator.buttons = 0;
    modes.locator.filter = None;
}

pub(crate) fn apply(
    modes: &mut TerminalModes,
    command: Command<'_>,
    page: u32,
    output: &mut Vec<u8>,
) {
    let active = matches!(modes.mouse_tracking, MouseTracking::Locator { .. });
    let locator = &mut modes.locator;
    match command {
        Command::Disable => disable(modes),
        Command::Enable { pixels, one_shot } => {
            if !active {
                locator.buttons = 0;
            }
            if !matches!(modes.mouse_tracking, MouseTracking::Locator { pixels: old, .. } if old == pixels)
            {
                locator.clear_position();
            }
            locator.filter = None;
            modes.mouse_tracking = MouseTracking::Locator { pixels, one_shot };
        }
        Command::Events(params) => {
            let default = params.is_empty().then_some(0);
            for event in params.iter().map(|group| group[0]).chain(default) {
                match event {
                    0 => {
                        locator.down = false;
                        locator.up = false;
                        locator.filter = None;
                    }
                    1 | 2 => locator.down = event == 1,
                    3 | 4 => locator.up = event == 3,
                    _ => {}
                }
            }
        }
        Command::Filter(mut bounds) if active => {
            let Some((row, col)) = locator.position else {
                if bounds == [0; 4] {
                    locator.filter = Some(Filter::OnEntry);
                } else {
                    locator.filter = None;
                    unavailable(modes, output);
                }
                return;
            };
            for (edge, default) in bounds.iter_mut().zip([row, col, row, col]) {
                if *edge == 0 {
                    *edge = default;
                }
            }
            let [top, left, bottom, right] = bounds;
            locator.filter = Some(Filter::Bounds {
                top: top.min(bottom),
                left: left.min(right),
                bottom: top.max(bottom),
                right: left.max(right),
            });
            if outside_filter(locator) {
                report(modes, 10, page, output);
            }
        }
        Command::Request => report(modes, 1, page, output),
        Command::Filter(_) => {}
    }
}

fn outside_filter(locator: &mut Locator) -> bool {
    let (Some(filter), Some((row, col))) = (&locator.filter, locator.position) else {
        return false;
    };
    if let Filter::Bounds {
        top,
        left,
        bottom,
        right,
    } = *filter
        && (top..=bottom).contains(&row)
        && (left..=right).contains(&col)
    {
        return false;
    }
    locator.filter = None;
    true
}

pub(crate) fn mouse(
    modes: &mut TerminalModes,
    mouse: HostMouse,
    page: u32,
    output: &mut Vec<u8>,
) {
    let MouseTracking::Locator { pixels, .. } = modes.mouse_tracking else {
        return;
    };
    let locator = &mut modes.locator;
    let (row, col) = if pixels {
        (mouse.pixel_y, mouse.pixel_x)
    } else {
        (mouse.row, mouse.col)
    };
    locator.position = Some((row.saturating_add(1), col.saturating_add(1)));
    let button = match mouse.button {
        MouseButton::Left => Some((4, 2)),
        MouseButton::Middle => Some((2, 4)),
        MouseButton::Right => Some((1, 6)),
        _ => None,
    };
    let event = match (mouse.kind, button) {
        (MouseEventKind::Press, Some((mask, code))) => {
            locator.buttons |= mask;
            locator.down.then_some(code)
        }
        (MouseEventKind::Release, Some((mask, code))) => {
            locator.buttons &= !mask;
            locator.up.then_some(code + 1)
        }
        _ => None,
    };
    if let Some(event) = event {
        report(modes, event, page, output);
    }
    if outside_filter(&mut modes.locator) {
        report(modes, 10, page, output);
    }
}

/// Apply a button release whose pointer coordinates were computed before a
/// geometry change: clear the button bit and emit a release report (using any
/// current post-resize position, or unavailable if geometry cleared it)
/// without installing stale coordinates or evaluating filter bounds against
/// them.
#[cfg(feature = "native-session")]
pub(crate) fn release_stale(
    modes: &mut TerminalModes,
    button: MouseButton,
    page: u32,
    output: &mut Vec<u8>,
) {
    if !matches!(modes.mouse_tracking, MouseTracking::Locator { .. }) {
        return;
    }
    let button = match button {
        MouseButton::Left => Some((4, 2)),
        MouseButton::Middle => Some((2, 4)),
        MouseButton::Right => Some((1, 6)),
        _ => None,
    };
    if let Some((mask, code)) = button {
        modes.locator.buttons &= !mask;
        if modes.locator.up {
            report(modes, code + 1, page, output);
        }
    }
}

pub(crate) fn leave(
    modes: &mut TerminalModes,
    output: &mut Vec<u8>,
) {
    modes.clear_locator_position();
    if modes.locator.filter.take().is_some() {
        unavailable(modes, output);
    }
}

fn unavailable(
    modes: &mut TerminalModes,
    output: &mut Vec<u8>,
) {
    write_csi(output, modes.c1_mode, format_args!("0&w"));
    finish_report(modes);
}

fn report(
    modes: &mut TerminalModes,
    event: u8,
    page: u32,
    output: &mut Vec<u8>,
) {
    if let Some((row, col)) = modes.locator.position {
        let buttons = modes.locator.buttons;
        write_csi(
            output,
            modes.c1_mode,
            format_args!("{event};{buttons};{row};{col};{page}&w"),
        );
    } else {
        return unavailable(modes, output);
    }
    finish_report(modes);
}

fn finish_report(modes: &mut TerminalModes) {
    if matches!(
        modes.mouse_tracking,
        MouseTracking::Locator { one_shot: true, .. }
    ) {
        disable(modes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostInput;
    use crate::apply_host_input;
    use crate::test_support::TestTerm;

    #[test]
    fn locator_reports_position_and_selected_button_transitions() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?55n\x1b[1'z\x1b['|");
        assert_eq!(term.take_pending_output(), b"\x1b[?50n\x1b[0&w");
        term.mouse_report(
            MouseEventKind::Motion,
            MouseButton::None,
            8,
            2,
            Default::default(),
        );
        term.process(b"\x1b[1'|\x1b[1;3'{");
        for (kind, button) in [
            (MouseEventKind::Press, MouseButton::Left),
            (MouseEventKind::Press, MouseButton::Right),
            (MouseEventKind::Release, MouseButton::Left),
            (MouseEventKind::Release, MouseButton::Right),
        ] {
            term.mouse_report(kind, button, 4, 5, Default::default());
        }
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[1;0;3;9;1&w\x1b[2;4;6;5;1&w\x1b[6;5;6;5;1&w\x1b[3;1;6;5;1&w\x1b[7;0;6;5;1&w"
        );
    }

    #[test]
    fn locator_forgets_positions_after_focus_and_geometry_changes() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1'z");
        for change in 0..3 {
            term.mouse_report(
                MouseEventKind::Motion,
                MouseButton::None,
                8,
                2,
                Default::default(),
            );
            term.process(b"\x1b['|");
            match change {
                0 => {
                    apply_host_input(&mut term.inner, HostInput::FocusChanged { focused: false });
                }
                1 => term.resize(40, 12),
                _ => term.inner.set_cell_dimensions(12, 20),
            }
            term.process(b"\x1b['|");
            assert_eq!(term.take_pending_output(), b"\x1b[1;0;3;9;1&w\x1b[0&w");
        }
    }

    #[test]
    fn locator_pixel_reports_use_the_negotiated_control_width_once() {
        let mut term = TestTerm::new_80x24();
        term.pane.modes.grabbed_pointer = cursor_icon::CursorIcon::Crosshair;
        term.process(b"\x1b G\x9b?55n\x9b2;1'z\x9b1'{");
        assert_eq!(term.pane.modes.pointer, cursor_icon::CursorIcon::Crosshair);
        assert_eq!(term.take_pending_output(), b"\x9b?50n");
        let input = HostInput::Mouse(HostMouse {
            kind: MouseEventKind::Press,
            button: MouseButton::Middle,
            col: 2,
            row: 1,
            pixel_x: 18,
            pixel_y: 25,
            mods: Default::default(),
        });
        assert_eq!(
            apply_host_input(&mut term.inner, input).host_bytes,
            b"\x9b4;2;26;19;1&w"
        );
        assert!(apply_host_input(&mut term.inner, input).is_empty());
        assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::Off);
        assert_eq!(term.pane.modes.pointer, cursor_icon::CursorIcon::Default);
    }

    #[test]
    fn locator_filters_fire_once_and_reset_on_event_clear_or_reenable() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1'z");
        term.mouse_report(
            MouseEventKind::Motion,
            MouseButton::None,
            1,
            1,
            Default::default(),
        );
        term.process(b"\x1b[3;4;1;2'w");
        for col in [1, 3, 4, 5] {
            term.mouse_report(
                MouseEventKind::Motion,
                MouseButton::None,
                col,
                2,
                Default::default(),
            );
        }
        assert_eq!(term.take_pending_output(), b"\x1b[10;0;3;5;1&w");
        term.process(b"\x1b['w");
        term.mouse_report(
            MouseEventKind::Motion,
            MouseButton::None,
            6,
            2,
            Default::default(),
        );
        assert_eq!(term.take_pending_output(), b"\x1b[10;0;3;7;1&w");
        for clear in [b"\x1b[0'{".as_slice(), b"\x1b[1'z"] {
            term.process(b"\x1b['w");
            term.process(clear);
            term.mouse_report(
                MouseEventKind::Motion,
                MouseButton::None,
                8,
                2,
                Default::default(),
            );
            assert!(term.take_pending_output().is_empty());
        }
    }

    #[test]
    fn locator_selection_survives_disable_until_explicitly_cleared() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1'z\x1b[1;3'{\x1b[?1000h\x1b[?1000l\x1b[1'z");
        term.mouse_report(
            MouseEventKind::Press,
            MouseButton::Left,
            0,
            0,
            Default::default(),
        );
        term.process(b"\x1b['|");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[2;4;1;1;1&w\x1b[1;4;1;1;1&w"
        );
        term.process(b"\x1b['{");
        term.mouse_report(
            MouseEventKind::Release,
            MouseButton::Left,
            0,
            0,
            Default::default(),
        );
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn locator_handles_unavailable_positions_and_prioritizes_buttons() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[1'z\x1b[1;1;2;2'w\x1b['w");
        term.mouse_report(
            MouseEventKind::Motion,
            MouseButton::None,
            0,
            0,
            Default::default(),
        );
        assert_eq!(term.take_pending_output(), b"\x1b[0&w\x1b[10;0;1;1;1&w");
        term.process(b"\x1b['w");
        let leave = apply_host_input(&mut term.inner, HostInput::PointerLeft);
        assert_eq!(leave.host_bytes, b"\x1b[0&w");
        assert!(apply_host_input(&mut term.inner, HostInput::PointerLeft).is_empty());
        term.process(b"\x1b[1'{\x1b[2'z\x1b['w");
        term.mouse_report(
            MouseEventKind::Press,
            MouseButton::Right,
            4,
            5,
            Default::default(),
        );
        assert_eq!(term.take_pending_output(), b"\x1b[6;1;6;5;1&w");
        assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::Off);
    }

    #[test]
    fn locator_rejects_malformed_commands_and_resets_without_enabling_xterm_tracking() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?55;1n\x1b[1;3'z\x1b[1;2;3'z\x1b[1:1'z\x1b['|");
        assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::Off);
        assert_eq!(term.take_pending_output(), b"\x1b[0&w");
        for reset in [b"\x1b['z".as_slice(), b"\x1b[!p", b"\x1bc"] {
            term.process(b"\x1b[?1000h\x1b[1'z\x1b[?1000$p");
            term.process(reset);
            term.process(b"\x1b['|");
            assert_eq!(term.take_pending_output(), b"\x1b[?1000;2$y\x1b[0&w");
            assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::Off);
        }
    }
}

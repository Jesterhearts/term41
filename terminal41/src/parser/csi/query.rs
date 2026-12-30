use super::modes as mode_reports;
use super::rect;
use super::resize;
use crate::Screen;
use crate::Viewport;
use crate::charset;
use crate::conformance;
use crate::control::ControlState;
use crate::parser::BorrowedParams;
use crate::report::write_color_scheme_report;
use crate::report::write_visibility_report;
use crate::screen::visible_cursor_column;
use crate::screen::{
    self,
};

pub(super) fn report_primary_device_attrs(
    state: ControlState<'_>,
    output: &mut Vec<u8>,
) {
    crate::report::write_primary_device_attributes(output, state.modes, state.protocol);
}

pub(super) fn device_status_report(
    state: ControlState<'_>,
    selector: u16,
    output: &mut Vec<u8>,
) {
    let screen = state.screens.active;
    let viewport = screen::screen_viewport(screen, state.screens.viewport);
    match selector {
        5 => conformance::write_csi(output, state.modes.c1_mode, format_args!("0n")),
        6 => {
            let (row, col) = cursor_report_position(screen, &viewport);
            conformance::write_csi(output, state.modes.c1_mode, format_args!("{row};{col}R"));
        }
        _ => {}
    }
}

pub(super) fn report_window_metric(
    state: ControlState<'_>,
    ps: u16,
    output: &mut Vec<u8>,
) {
    let screen = state.screens.active;
    let viewport = screen::screen_viewport(screen, state.screens.viewport);
    let cell_width = state.screens.cell_width;
    let cell_height = state.screens.cell_height;
    let mode = state.modes.c1_mode;
    match ps {
        14 => {
            let h = viewport.rows * cell_height;
            let w = viewport.cols * cell_width;
            conformance::write_csi(output, mode, format_args!("4;{h};{w}t"));
        }
        16 => conformance::write_csi(output, mode, format_args!("6;{cell_height};{cell_width}t")),
        18 => conformance::write_csi(
            output,
            mode,
            format_args!("8;{};{}t", viewport.rows, viewport.cols),
        ),
        19 => {
            if let Some((cols, rows)) =
                resize::monitor_cells(state.protocol.monitor_pixels, cell_width, cell_height)
            {
                conformance::write_csi(output, mode, format_args!("9;{rows};{cols}t"));
            }
        }
        _ => {}
    }
}

pub(super) fn report_terminal_state(
    state: ControlState<'_>,
    output: &mut Vec<u8>,
) {
    crate::report::write_terminal_state_report(state.screens.active, output, state.modes.c1_mode);
}

pub(super) fn report_color_table(
    state: ControlState<'_>,
    space: crate::DecColorSpace,
    output: &mut Vec<u8>,
) {
    crate::report::write_color_table_report(state.colors.dec, output, state.modes.c1_mode, space);
}

pub(super) fn private_device_status_report(
    state: ControlState<'_>,
    selector: u16,
    request_id: u16,
    output: &mut Vec<u8>,
) {
    let screen = state.screens.active;
    let viewport = state.screens.viewport;
    let mode = state.modes.c1_mode;
    match selector {
        6 => {
            let (row, col) = cursor_report_position(screen, viewport);
            let page = screen
                .page_memory
                .as_ref()
                .map(|page| page.active_page + 1)
                .unwrap_or(1);
            conformance::write_csi(output, mode, format_args!("?{row};{col};{page}R"));
        }
        996 => write_color_scheme_report(output, mode, state.colors.base.bg),
        998 => write_visibility_report(output, mode, state.view_hidden),
        _ => crate::report::write_device_status(output, mode, state.protocol, selector, request_id),
    }
}

pub(super) fn report_private_mode(
    state: ControlState<'_>,
    mode: u16,
    output: &mut Vec<u8>,
) {
    mode_reports::report_private(state, mode, output);
}

pub(super) fn report_ansi_mode(
    state: ControlState<'_>,
    mode: u16,
    output: &mut Vec<u8>,
) {
    mode_reports::report_ansi(state.modes, mode, output);
}

pub(super) fn report_status(
    state: ControlState<'_>,
    selector: u16,
    output: &mut Vec<u8>,
) {
    let screen = state.screens.active;
    let viewport = state.screens.viewport;
    let mode = state.modes.c1_mode;
    match selector {
        1 => {
            if let Some(report) = crate::deccir_report(screen, viewport, &state.protocol.drcs) {
                conformance::write_dcs(output, mode, format_args!("1$u{report}"));
            }
        }
        2 => {
            let stops = crate::dectabsr_report(screen);
            conformance::write_dcs(output, mode, format_args!("2$u{stops}"));
        }
        _ => {}
    }
}

pub(super) fn rectangle_checksum(
    state: ControlState<'_>,
    params: BorrowedParams<'_>,
    output: &mut Vec<u8>,
) {
    if state.protocol.feature_permissions.screen_checksums {
        let id = params.group_first(0).unwrap_or(0);
        let sum = rect::checksum(
            state.screens.active,
            state.screens.viewport,
            params,
            state.modes.checksum_flags,
        );
        conformance::write_dcs(output, state.modes.c1_mode, format_args!("{id}!~{sum:04X}"));
    }
}

pub(super) fn report_upss(
    state: ControlState<'_>,
    output: &mut Vec<u8>,
) {
    conformance::write_dcs(
        output,
        state.modes.c1_mode,
        format_args!("{}", charset::decaupss_report(state.screens.active.upss)),
    );
}

pub(super) fn report_xtversion(
    state: ControlState<'_>,
    output: &mut Vec<u8>,
) {
    conformance::write_dcs(output, state.modes.c1_mode, format_args!(">|term41"));
}

pub(super) fn report_secondary_device_attrs(
    state: ControlState<'_>,
    output: &mut Vec<u8>,
) {
    conformance::write_csi(output, state.modes.c1_mode, format_args!(">41;0;0c"));
}

pub(super) fn report_tertiary_device_attrs(
    state: ControlState<'_>,
    output: &mut Vec<u8>,
) {
    if state.modes.vt52_mode || !state.modes.conformance_level.supports_c1_negotiation() {
        return;
    }
    conformance::write_dcs(output, state.modes.c1_mode, format_args!("!|00000000"));
}

fn cursor_report_position(
    screen: &Screen,
    viewport: &Viewport,
) -> (u32, u32) {
    let col = visible_cursor_column(screen, viewport);
    if screen.origin_mode {
        return (
            screen.cursor.row.saturating_sub(screen.scroll_top) + 1,
            col.min(screen.right_margin)
                .saturating_sub(screen.left_margin)
                + 1,
        );
    }
    let row = screen::cursor_report_row(screen, viewport);
    (row + 1, col + 1)
}

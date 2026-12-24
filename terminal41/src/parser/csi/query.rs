use super::modes as mode_reports;
use super::rect;
use super::resize;
use crate::Screen;
use crate::TerminalEffects;
use crate::Viewport;
use crate::charset;
use crate::conformance;
use crate::control::ControlState;
use crate::parser::DsrParameters;
use crate::parser::QueryReport;
use crate::report::write_color_scheme_report;
use crate::report::write_visibility_report;
use crate::screen::visible_cursor_column;
use crate::screen::{
    self,
};

pub(super) fn apply(
    state: ControlState<'_>,
    action: QueryReport<'_>,
    effects: &mut TerminalEffects,
) {
    let screen = &mut *state.screens.active;
    let viewport = &mut *state.screens.viewport;
    let cell_width = state.screens.cell_width;
    let cell_height = state.screens.cell_height;
    let modes = &mut *state.modes;
    let protocol = &*state.protocol;
    let drcs = &protocol.drcs;
    let feature_permissions = &protocol.feature_permissions;
    let base_palette = state.colors.base;
    let dec_color = &*state.colors.dec;
    let pending_output = &mut effects.host_bytes;
    match action {
        QueryReport::ReportPrimaryDeviceAttrs => {
            crate::report::write_primary_device_attributes(pending_output, modes, protocol);
        }
        QueryReport::DeviceStatusReport { selector } => {
            let viewport = screen::screen_viewport(screen, viewport);
            let Ok(selector) = DsrParameters::try_from(selector) else {
                return;
            };

            match selector {
                DsrParameters::Ok => {
                    conformance::write_csi(pending_output, modes.c1_mode, format_args!("0n"));
                }
                DsrParameters::Cpr => {
                    let (row, col) = cursor_report_position(screen, &viewport);
                    conformance::write_csi(
                        pending_output,
                        modes.c1_mode,
                        format_args!("{row};{col}R"),
                    );
                }
            }
        }
        QueryReport::ReportPixelSize => {
            let viewport = screen::screen_viewport(screen, viewport);
            let h = viewport.rows * cell_height;
            let w = viewport.cols * cell_width;
            conformance::write_csi(pending_output, modes.c1_mode, format_args!("4;{h};{w}t"));
        }
        QueryReport::ReportCellSize => {
            conformance::write_csi(
                pending_output,
                modes.c1_mode,
                format_args!("6;{};{}t", cell_height, cell_width),
            );
        }
        QueryReport::ReportScreenSize => {
            if let Some((cols, rows)) =
                resize::monitor_cells(protocol.monitor_pixels, cell_width, cell_height)
            {
                conformance::write_csi(
                    pending_output,
                    modes.c1_mode,
                    format_args!("9;{rows};{cols}t"),
                );
            }
        }
        QueryReport::ReportTextSize => {
            let viewport = screen::screen_viewport(screen, viewport);
            conformance::write_csi(
                pending_output,
                modes.c1_mode,
                format_args!("8;{};{}t", viewport.rows, viewport.cols),
            );
        }
        QueryReport::ReportTerminalState => {
            crate::report::write_terminal_state_report(screen, pending_output, modes.c1_mode);
        }
        QueryReport::ReportColorTable(space) => {
            crate::report::write_color_table_report(
                dec_color,
                pending_output,
                modes.c1_mode,
                space,
            );
        }
        QueryReport::PrivateDeviceStatusReport {
            selector,
            request_id,
        } => match selector {
            6 => {
                let (row, col) = cursor_report_position(screen, viewport);
                let page = screen
                    .page_memory
                    .as_ref()
                    .map(|page| page.active_page + 1)
                    .unwrap_or(1);
                conformance::write_csi(
                    pending_output,
                    modes.c1_mode,
                    format_args!("?{row};{col};{page}R"),
                );
            }
            996 => write_color_scheme_report(pending_output, modes.c1_mode, base_palette.bg),
            998 => write_visibility_report(pending_output, modes.c1_mode, state.view_hidden),
            _ => crate::report::write_device_status(
                pending_output,
                modes.c1_mode,
                state.protocol,
                selector,
                request_id,
            ),
        },
        QueryReport::QueryPrivateMode { mode } => {
            mode_reports::report_private(state, mode, pending_output)
        }
        QueryReport::ReportStatus { selector } => match selector {
            1 => {
                if let Some(report) = crate::deccir_report(screen, viewport, drcs) {
                    conformance::write_dcs(
                        pending_output,
                        modes.c1_mode,
                        format_args!("1$u{report}"),
                    );
                }
            }
            2 => {
                let stops = crate::dectabsr_report(screen);
                conformance::write_dcs(pending_output, modes.c1_mode, format_args!("2$u{stops}"));
            }
            _ => {}
        },
        QueryReport::QueryAnsiMode { mode } => {
            mode_reports::report_ansi(modes, mode, pending_output)
        }
        QueryReport::RectangleChecksum(params) => {
            if feature_permissions.screen_checksums {
                let id = params.group_first(0).unwrap_or(0);
                let sum = rect::checksum(screen, viewport, params, modes.checksum_flags);
                conformance::write_dcs(
                    pending_output,
                    modes.c1_mode,
                    format_args!("{id}!~{sum:04X}"),
                );
            }
        }
        QueryReport::ReportUserPreferredSupplementalSet => {
            conformance::write_dcs(
                pending_output,
                modes.c1_mode,
                format_args!("{}", charset::decaupss_report(screen.upss)),
            );
        }
        QueryReport::ReportXtVersion => {
            conformance::write_dcs(pending_output, modes.c1_mode, format_args!(">|term41"));
        }
        QueryReport::ReportSecondaryDeviceAttrs => {
            conformance::write_csi(pending_output, modes.c1_mode, format_args!(">41;0;0c"));
        }
        QueryReport::ReportTertiaryDeviceAttrs => {
            if modes.vt52_mode || !modes.conformance_level.supports_c1_negotiation() {
                return;
            }
            conformance::write_dcs(pending_output, modes.c1_mode, format_args!("!|00000000"));
        }
    }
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

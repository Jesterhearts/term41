use font41::attrs::CellAttrs;
use smol_str::SmolStr;
use vte_mode41::C1Mode;
use vte_mode41::ConformanceLevel;
use vtepp::Params;

use crate::Screen;
use crate::StatusDisplayKind;
use crate::TerminalModes;
use crate::Viewport;
use crate::charset;
use crate::color::apply_sgr_groups;
use crate::conformance;
use crate::cursor::DecCusr;
use crate::io::keyboard::handle_kitty_keyboard_groups;
use crate::mode;
use crate::parser::BorrowedParams;
use crate::parser::DsrParameters;
use crate::parser::MainCsiAction;
use crate::parser::ParsedCsiAction;
use crate::parser::StatusLineCsiAction;
use crate::parser::TabClearMode;
use crate::parser::WinManipulationAction;
use crate::parser::apply_status_line_csi;
use crate::parser::clamp_cursor_to_row_width;
use crate::parser::current_row_display_cols;
use crate::parser::next_tab_stop;
use crate::parser::prev_tab_stop;
use crate::parser::row_display_cols;
use crate::parser::sync_screen_erase_defaults;
use crate::parser::valid_page_lines;
use crate::parser::valid_screen_lines;
use crate::parser::write::repeat_main_cell;
use crate::report::write_color_scheme_report;
use crate::report::write_visibility_report;
use crate::screen;
use crate::screen::ActiveDisplay;
use crate::screen::grid;

mod private_modes;

use private_modes::apply_private_mode;
use private_modes::query_ansi_mode_by_id;
use private_modes::query_private_mode;
use private_modes::query_private_mode_by_id;

fn cursor_report_position(
    screen: &Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
) -> (u32, u32) {
    let col = super::visible_cursor_column(screen, viewport);
    if screen.origin_mode {
        return (
            screen.cursor.row.saturating_sub(screen.scroll_top) + 1,
            col.min(screen.right_margin)
                .saturating_sub(screen.left_margin)
                + 1,
        );
    }
    let row = screen::cursor_report_row(screen, viewport, on_alt_screen);
    (row + 1, col + 1)
}

fn horizontal_absolute(
    screen: &Screen,
    col: u32,
    cols: u32,
) -> u32 {
    let col = if screen.origin_mode {
        (screen.left_margin + col).min(screen.right_margin)
    } else {
        col
    };
    col.min(cols - 1)
}

fn vertical_bounds(
    screen: &Screen,
    viewport: &Viewport,
) -> (u32, u32) {
    if screen.origin_mode {
        (screen.scroll_top, screen.scroll_bottom)
    } else {
        (0, viewport.rows - 1)
    }
}

fn first_group_param(
    params: &BorrowedParams<'_>,
    default: u16,
) -> u16 {
    params
        .get(0)
        .and_then(|group| group.first().copied())
        .unwrap_or(default)
}

fn nth_group_param(
    params: &BorrowedParams<'_>,
    idx: usize,
    default: u16,
) -> u16 {
    params
        .get(idx)
        .and_then(|group| group.first().copied())
        .unwrap_or(default)
}

fn parse_status_line_plain_csi<'a>(
    params: BorrowedParams<'a>,
    action: char,
) -> ParsedCsiAction<'a> {
    let count = first_group_param(&params, 1).max(1);
    match action {
        'm' => ParsedCsiAction::StatusLine(StatusLineCsiAction::SetGraphicsRendition { params }),
        '@' => ParsedCsiAction::StatusLine(StatusLineCsiAction::InsertChars { count }),
        'A' | 'B' | 'd' => ParsedCsiAction::StatusLine(StatusLineCsiAction::HomeRow),
        'C' => ParsedCsiAction::StatusLine(StatusLineCsiAction::CursorForward { count }),
        'D' => ParsedCsiAction::StatusLine(StatusLineCsiAction::CursorBackward { count }),
        'G' | '`' => ParsedCsiAction::StatusLine(StatusLineCsiAction::CursorHorizontalAbsolute {
            col: first_group_param(&params, 1),
        }),
        'H' | 'f' => ParsedCsiAction::StatusLine(StatusLineCsiAction::CursorPosition {
            col: nth_group_param(&params, 1, 1),
        }),
        'J' | 'K' => ParsedCsiAction::StatusLine(StatusLineCsiAction::EraseInLine {
            mode: first_group_param(&params, 0),
        }),
        'P' => ParsedCsiAction::StatusLine(StatusLineCsiAction::DeleteChars { count }),
        'X' => ParsedCsiAction::StatusLine(StatusLineCsiAction::EraseChars { count }),
        'b' => ParsedCsiAction::StatusLine(StatusLineCsiAction::RepeatLastChar { count }),
        _ => ParsedCsiAction::Unsupported,
    }
}

fn parse_main_plain_csi<'a>(
    modes: &TerminalModes,
    params: BorrowedParams<'a>,
    action: char,
) -> ParsedCsiAction<'a> {
    match action {
        'y' => {
            let mut groups = params.iter();
            let selector = groups.next().and_then(|g| g.first().copied()).unwrap_or(0);
            if selector != 4 {
                return ParsedCsiAction::Unsupported;
            }
            ParsedCsiAction::Main(MainCsiAction::SelfTest {
                requested_tests: groups.flat_map(|g| g.iter().copied()).collect(),
            })
        }
        'c' => ParsedCsiAction::Main(MainCsiAction::ReportPrimaryDeviceAttrs),
        'n' => ParsedCsiAction::Main(MainCsiAction::DeviceStatusReport {
            selector: first_group_param(&params, 0),
        }),
        't' => {
            let ps = first_group_param(&params, 0);
            if params.iter().count() <= 1 && valid_page_lines(ps).is_some() {
                ParsedCsiAction::SetWindowLines { lines: ps }
            } else {
                let Ok(ps) = WinManipulationAction::try_from(ps) else {
                    return ParsedCsiAction::Unsupported;
                };

                match ps {
                    WinManipulationAction::TitlePush => {
                        ParsedCsiAction::Main(MainCsiAction::PushTitle)
                    }
                    WinManipulationAction::TitlePop => {
                        ParsedCsiAction::Main(MainCsiAction::PopTitle)
                    }
                    WinManipulationAction::ReportPixels => {
                        ParsedCsiAction::Main(MainCsiAction::ReportPixelSize)
                    }
                    WinManipulationAction::ReportCellSize => {
                        ParsedCsiAction::Main(MainCsiAction::ReportCellSize)
                    }
                    WinManipulationAction::ReportTextSize => {
                        ParsedCsiAction::Main(MainCsiAction::ReportTextSize)
                    }
                }
            }
        }
        'b' => ParsedCsiAction::Main(MainCsiAction::RepeatLastChar {
            count: first_group_param(&params, 1),
        }),
        'A' => ParsedCsiAction::Main(MainCsiAction::CursorUp {
            count: first_group_param(&params, 1),
        }),
        'B' => ParsedCsiAction::Main(MainCsiAction::CursorDown {
            count: first_group_param(&params, 1),
        }),
        'C' => ParsedCsiAction::Main(MainCsiAction::CursorForward {
            count: first_group_param(&params, 1),
        }),
        'D' => ParsedCsiAction::Main(MainCsiAction::CursorBackward {
            count: first_group_param(&params, 1),
        }),
        'E' => ParsedCsiAction::Main(MainCsiAction::CursorNextLine {
            count: first_group_param(&params, 1),
        }),
        'F' => ParsedCsiAction::Main(MainCsiAction::CursorPreviousLine {
            count: first_group_param(&params, 1),
        }),
        'H' | 'f' => ParsedCsiAction::Main(MainCsiAction::CursorPosition {
            row: first_group_param(&params, 1),
            col: nth_group_param(&params, 1, 1),
        }),
        'J' => ParsedCsiAction::Main(MainCsiAction::EraseInDisplay {
            mode: first_group_param(&params, 0),
        }),
        'K' => ParsedCsiAction::Main(MainCsiAction::EraseInLine {
            mode: first_group_param(&params, 0),
        }),
        'm' => ParsedCsiAction::Main(MainCsiAction::SetGraphicsRendition { params }),
        'd' => ParsedCsiAction::Main(MainCsiAction::LinePositionAbsolute {
            row: first_group_param(&params, 1),
        }),
        'G' | '`' => ParsedCsiAction::Main(MainCsiAction::CursorHorizontalAbsolute {
            col: first_group_param(&params, 1),
        }),
        'a' => ParsedCsiAction::Main(MainCsiAction::CursorForwardRelative {
            count: first_group_param(&params, 1),
        }),
        'e' => ParsedCsiAction::Main(MainCsiAction::CursorVerticalRelative {
            count: first_group_param(&params, 1),
        }),
        'L' => ParsedCsiAction::Main(MainCsiAction::InsertLines {
            count: first_group_param(&params, 1),
        }),
        'M' => ParsedCsiAction::Main(MainCsiAction::DeleteLines {
            count: first_group_param(&params, 1),
        }),
        'P' => ParsedCsiAction::Main(MainCsiAction::DeleteChars {
            count: first_group_param(&params, 1),
        }),
        '@' => ParsedCsiAction::Main(MainCsiAction::InsertChars {
            count: first_group_param(&params, 1),
        }),
        'X' => ParsedCsiAction::Main(MainCsiAction::EraseChars {
            count: first_group_param(&params, 1),
        }),
        'S' => ParsedCsiAction::Main(MainCsiAction::ScrollUp {
            count: first_group_param(&params, 1),
        }),
        'T' => ParsedCsiAction::Main(MainCsiAction::ScrollDown {
            count: first_group_param(&params, 1),
        }),
        'r' => ParsedCsiAction::Main(MainCsiAction::SetScrollRegion {
            top: first_group_param(&params, 1),
            bottom: params.get(1).and_then(|group| group.first().copied()),
        }),
        's' if modes.declrmm => ParsedCsiAction::Main(MainCsiAction::SetLeftRightMargins {
            left: first_group_param(&params, 1),
            right: params.get(1).and_then(|group| group.first().copied()),
        }),
        's' => ParsedCsiAction::Main(MainCsiAction::SaveCursor),
        'u' => ParsedCsiAction::Main(MainCsiAction::RestoreCursor),
        'U' => ParsedCsiAction::Main(MainCsiAction::NextPage {
            count: first_group_param(&params, 1),
        }),
        'V' => ParsedCsiAction::Main(MainCsiAction::PrevPage {
            count: first_group_param(&params, 1),
        }),
        'I' => ParsedCsiAction::Main(MainCsiAction::CursorForwardTabulation {
            count: first_group_param(&params, 1),
        }),
        'Z' => ParsedCsiAction::Main(MainCsiAction::CursorBackwardTabulation {
            count: first_group_param(&params, 1),
        }),
        'g' => ParsedCsiAction::Main(MainCsiAction::TabClear {
            mode: first_group_param(&params, 0),
        }),
        'h' => ParsedCsiAction::Main(MainCsiAction::SetAnsiModes {
            enable: true,
            modes: params
                .iter()
                .filter_map(|group| group.first().copied())
                .filter_map(|mode| mode::AnsiMode::try_from(mode).ok())
                .collect(),
        }),
        'l' => ParsedCsiAction::Main(MainCsiAction::SetAnsiModes {
            enable: false,
            modes: params
                .iter()
                .filter_map(|group| group.first().copied())
                .filter_map(|mode| mode::AnsiMode::try_from(mode).ok())
                .collect(),
        }),
        _ => ParsedCsiAction::Unsupported,
    }
}

pub(crate) fn csi_parse<'a>(
    screen: &Screen,
    modes: &TerminalModes,
    params: &'a Params,
    intermediates: &[u8],
    action: char,
) -> ParsedCsiAction<'a> {
    let params = BorrowedParams::from_vte(params);
    match intermediates {
        b"?" => match action {
            'h' => ParsedCsiAction::SetPrivateModes {
                enable: true,
                modes: params,
            },
            'l' => ParsedCsiAction::SetPrivateModes {
                enable: false,
                modes: params,
            },
            's' => ParsedCsiAction::SavePrivateModes { modes: params },
            'r' => ParsedCsiAction::RestorePrivateModes { modes: params },
            'J' => ParsedCsiAction::SelectiveEraseDisplay {
                mode: first_group_param(&params, 0),
            },
            'K' => ParsedCsiAction::SelectiveEraseLine {
                mode: first_group_param(&params, 0),
            },
            'u' => ParsedCsiAction::KittyKeyboard {
                intermediate: b'?',
                params,
            },
            'n' => ParsedCsiAction::PrivateDeviceStatusReport {
                selector: first_group_param(&params, 0),
            },
            _ => ParsedCsiAction::Unsupported,
        },
        b"?$" if action == 'p' => ParsedCsiAction::QueryPrivateMode {
            mode: first_group_param(&params, 0),
        },
        b"$" => match action {
            '}' => ParsedCsiAction::SelectActiveDisplay {
                mode: first_group_param(&params, 0),
            },
            '~' => ParsedCsiAction::SetStatusDisplay {
                mode: first_group_param(&params, 0),
            },
            'w' => ParsedCsiAction::ReportStatus {
                selector: first_group_param(&params, 0),
            },
            'p' => ParsedCsiAction::QueryAnsiMode {
                mode: first_group_param(&params, 0),
            },
            '|' => ParsedCsiAction::ResizeColumns {
                cols: first_group_param(&params, 80),
            },
            'z' => ParsedCsiAction::EraseRect { params },
            '{' => ParsedCsiAction::SelectiveEraseRect { params },
            'x' => ParsedCsiAction::FillRect { params },
            'v' => ParsedCsiAction::CopyRect { params },
            'r' => ParsedCsiAction::ChangeRectAttrs { params },
            't' => ParsedCsiAction::ReverseRectAttrs { params },
            _ => ParsedCsiAction::Unsupported,
        },
        b"*" => match action {
            '|' => ParsedCsiAction::SetScreenLines {
                lines: first_group_param(&params, 24),
            },
            '}' => ParsedCsiAction::SetLocalFunctionKeys { params },
            'x' => match first_group_param(&params, 0) {
                2 => ParsedCsiAction::SetAttrChangeExtent {
                    extent: grid::AttrChangeExtent::Rectangle,
                },
                0 | 1 => ParsedCsiAction::SetAttrChangeExtent {
                    extent: grid::AttrChangeExtent::Stream,
                },
                _ => ParsedCsiAction::Unsupported,
            },
            _ => ParsedCsiAction::Unsupported,
        },
        b" " => match action {
            'q' => ParsedCsiAction::SetCursorStyle {
                style: first_group_param(&params, 0),
            },
            '@' => ParsedCsiAction::ScrollLeft {
                count: first_group_param(&params, 1),
            },
            'A' => ParsedCsiAction::ScrollRight {
                count: first_group_param(&params, 1),
            },
            'P' => ParsedCsiAction::SelectPage {
                page: first_group_param(&params, 1),
            },
            'Q' => ParsedCsiAction::NextPage {
                count: first_group_param(&params, 1),
            },
            'R' => ParsedCsiAction::PrevPage {
                count: first_group_param(&params, 1),
            },
            _ => ParsedCsiAction::Unsupported,
        },
        b"\"" => match action {
            'p' => {
                let ps1 = first_group_param(&params, 0);
                let Some(level) = ConformanceLevel::from_decscl(ps1) else {
                    return ParsedCsiAction::Unsupported;
                };
                let ps2 = nth_group_param(&params, 1, 0);
                let c1_mode = if level.supports_c1_negotiation() {
                    C1Mode::from_decscl(Some(ps2))
                } else {
                    C1Mode::SevenBit
                };
                ParsedCsiAction::SetConformanceLevel { level, c1_mode }
            }
            'q' => ParsedCsiAction::SetCharacterProtection {
                mode: first_group_param(&params, 0),
            },
            _ => ParsedCsiAction::Unsupported,
        },
        b"'" => match action {
            '}' => ParsedCsiAction::InsertColumns {
                count: first_group_param(&params, 1),
            },
            '~' => ParsedCsiAction::DeleteColumns {
                count: first_group_param(&params, 1),
            },
            _ => ParsedCsiAction::Unsupported,
        },
        b"!" if action == 'p' => ParsedCsiAction::SoftReset,
        b"&" if action == 'u' => ParsedCsiAction::ReportUserPreferredSupplementalSet,
        b"+" if action == 'p' => ParsedCsiAction::ResetWithConfirmation {
            confirmation_param: params.get(0).and_then(|group| group.first().copied()),
        },
        b"+" if action == 'q' => ParsedCsiAction::SetLocalFunctions { params },
        b"+" if action == 'r' => ParsedCsiAction::SetModifierKeyReporting { params },
        [b'>' | b'<' | b'='] => match (intermediates[0], action) {
            (b'>' | b'<' | b'=', 'u') => ParsedCsiAction::KittyKeyboard {
                intermediate: intermediates[0],
                params,
            },
            (b'>', 'q') => ParsedCsiAction::ReportXtVersion,
            (b'>', 'c') => ParsedCsiAction::ReportSecondaryDeviceAttrs,
            (b'=', 'c') => ParsedCsiAction::ReportTertiaryDeviceAttrs,
            _ => ParsedCsiAction::Unsupported,
        },
        b"" if screen.active_display == ActiveDisplay::Status
            && screen::status_line_writable(screen) =>
        {
            parse_status_line_plain_csi(params, action)
        }
        b"" => parse_main_plain_csi(modes, params, action),
        _ => ParsedCsiAction::Unsupported,
    }
}

fn apply_main_csi(
    state: crate::control::ControlState<'_>,
    action: MainCsiAction<'_>,
    effects: &mut crate::TerminalEffects,
) {
    let crate::control::ControlState {
        screens,
        colors,
        modes,
        metadata,
        protocol,
        ..
    } = state;
    let crate::control::ScreenBuffers {
        active: screen,
        viewport,
        on_alt_screen,
        cell_width,
        cell_height,
        ..
    } = screens;
    let crate::control::TerminalColors {
        palette,
        dec: dec_color,
        ..
    } = colors;
    let crate::metadata::TerminalMetadata {
        title_stack,
        current_title,
        ..
    } = metadata;
    let crate::TerminalProtocolState {
        feature_permissions,
        ..
    } = protocol;
    let crate::TerminalEffects {
        host_bytes: pending_output,
        ..
    } = effects;
    let pending_output = &mut *pending_output;
    let screen = &mut *screen;
    let viewport = screen::screen_viewport(screen, viewport);
    let preserve_top_origin_scrollback = !*on_alt_screen && !screen::page_memory_active(screen);

    trace!("Applying main CSI action: {action:?}");

    match action {
        MainCsiAction::SelfTest { .. } => unreachable!("self-test handled by control state"),
        MainCsiAction::ReportPrimaryDeviceAttrs => {
            let macro_allowed = feature_permissions.macros.allow();
            let udk_allowed = feature_permissions.udks.allow();
            let level = if macro_allowed || udk_allowed {
                modes.conformance_level.da1_code()
            } else {
                modes.conformance_level.da1_code().min(63)
            };
            let udk_feature = if udk_allowed { ";8" } else { "" };
            let macro_feature = if macro_allowed { ";32" } else { "" };
            conformance::write_csi(
                pending_output,
                modes.c1_mode,
                format_args!("?{level};4;7{udk_feature};21;22;28;29{macro_feature}c"),
            );
        }
        MainCsiAction::DeviceStatusReport { selector } => {
            let Ok(selector) = DsrParameters::try_from(selector) else {
                return;
            };

            match selector {
                DsrParameters::Ok => {
                    conformance::write_csi(pending_output, modes.c1_mode, format_args!("0n"));
                }
                DsrParameters::Cpr => {
                    let (row, col) = cursor_report_position(screen, &viewport, *on_alt_screen);
                    conformance::write_csi(
                        pending_output,
                        modes.c1_mode,
                        format_args!("{row};{col}R"),
                    );
                }
            }
        }
        MainCsiAction::PushTitle if title_stack.len() < 16 => {
            title_stack.push(current_title.clone());
        }
        MainCsiAction::PushTitle => {}
        MainCsiAction::PopTitle => {
            if let Some(title) = title_stack.pop() {
                *current_title = title;
            }
        }
        MainCsiAction::ReportPixelSize => {
            let h = viewport.rows * cell_height;
            let w = viewport.cols * cell_width;
            conformance::write_csi(pending_output, modes.c1_mode, format_args!("4;{h};{w}t"));
        }
        MainCsiAction::ReportCellSize => {
            conformance::write_csi(
                pending_output,
                modes.c1_mode,
                format_args!("6;{};{}t", cell_height, cell_width),
            );
        }
        MainCsiAction::ReportTextSize => {
            conformance::write_csi(
                pending_output,
                modes.c1_mode,
                format_args!("8;{};{}t", viewport.rows, viewport.cols),
            );
        }
        MainCsiAction::RepeatLastChar { count } => {
            if let Some(ch) = screen.last_char.clone() {
                let insert = modes.insert_mode;
                let view = screen::screen_viewport(screen, &viewport);
                for _ in 0..count.max(1) {
                    repeat_main_cell(
                        screen,
                        &view,
                        ch.clone(),
                        insert,
                        preserve_top_origin_scrollback,
                        modes.grapheme_mode,
                    );
                }
            }
        }
        MainCsiAction::CursorUp { count } => {
            let n = count.max(1) as u32;
            let top = if screen.origin_mode || screen.cursor.row >= screen.scroll_top {
                screen.scroll_top
            } else {
                0
            };
            screen.cursor.row = screen.cursor.row.saturating_sub(n).max(top);
            clamp_cursor_to_row_width(screen, &viewport);
        }
        MainCsiAction::CursorDown { count } => {
            let n = count.max(1) as u32;
            let bottom = if screen.origin_mode || screen.cursor.row <= screen.scroll_bottom {
                screen.scroll_bottom
            } else {
                viewport.rows - 1
            };
            screen.cursor.row = (screen.cursor.row + n).min(bottom);
            clamp_cursor_to_row_width(screen, &viewport);
        }
        MainCsiAction::CursorForward { count } => {
            let cols = row_display_cols(screen, &viewport, screen.cursor.row);
            let limit = if screen.cursor.col <= screen.right_margin {
                screen.right_margin.min(cols - 1)
            } else {
                cols - 1
            };
            screen.cursor.col = (screen.cursor.col + count.max(1) as u32).min(limit);
        }
        MainCsiAction::CursorBackward { count } => {
            let limit = if screen.cursor.col >= screen.left_margin {
                screen.left_margin
            } else {
                0
            };
            screen.cursor.col = screen
                .cursor
                .col
                .saturating_sub(count.max(1) as u32)
                .max(limit);
        }
        MainCsiAction::CursorNextLine { count } => {
            let n = count.max(1) as u32;
            let (_, bottom) = vertical_bounds(screen, &viewport);
            screen.cursor.row = (screen.cursor.row + n).min(bottom);
            screen::ensure_cursor_row_exists(screen, &viewport);
            screen.cursor.col =
                horizontal_absolute(screen, 0, current_row_display_cols(screen, &viewport));
        }
        MainCsiAction::CursorPreviousLine { count } => {
            let n = count.max(1) as u32;
            let (top, _) = vertical_bounds(screen, &viewport);
            screen.cursor.row = screen.cursor.row.saturating_sub(n).max(top);
            screen::ensure_cursor_row_exists(screen, &viewport);
            screen.cursor.col =
                horizontal_absolute(screen, 0, current_row_display_cols(screen, &viewport));
        }
        MainCsiAction::CursorPosition { row, col } => {
            let row = row.max(1) as u32 - 1;
            let col = col.max(1) as u32 - 1;
            let (top, bottom) = vertical_bounds(screen, &viewport);
            let target_row = (top + row).min(bottom);
            let cols = row_display_cols(screen, &viewport, target_row);
            screen.cursor.row = target_row;
            screen::ensure_cursor_row_exists(screen, &viewport);
            screen.cursor.col = horizontal_absolute(screen, col, cols);
        }
        MainCsiAction::EraseInDisplay { mode } => {
            if mode == 3 && screen::page_memory_active(screen) {
                return;
            }
            screen::ensure_cursor_row_exists(screen, &viewport);
            if mode == 22 && preserve_top_origin_scrollback {
                screen::scroll_full_viewport_up(screen, &viewport, viewport.rows);
            } else {
                grid::erase_in_display(
                    &mut screen.grid,
                    &screen.cursor,
                    &viewport,
                    &mut screen.images,
                    if mode == 22 { 2 } else { mode },
                );
            }
        }
        MainCsiAction::EraseInLine { mode } => {
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::erase_in_line(
                &mut screen.grid,
                &screen.cursor,
                &viewport,
                &mut screen.images,
                mode,
            );
        }
        MainCsiAction::SetGraphicsRendition { params } => {
            apply_sgr_groups(
                &mut screen.fg,
                &mut screen.fg_index,
                &mut screen.bg,
                &mut screen.bg_index,
                &mut screen.attrs,
                &mut screen.underline_color,
                &mut screen.underline_index,
                params,
                palette,
            );
            sync_screen_erase_defaults(screen, dec_color);
        }
        MainCsiAction::LinePositionAbsolute { row } => {
            let row = row.max(1) as u32 - 1;
            if screen.origin_mode {
                screen.cursor.row = (screen.scroll_top + row).min(screen.scroll_bottom);
            } else {
                screen.cursor.row = row.min(viewport.rows - 1);
            }
            clamp_cursor_to_row_width(screen, &viewport);
        }
        MainCsiAction::CursorHorizontalAbsolute { col } => {
            screen::ensure_cursor_row_exists(screen, &viewport);
            let col = col.max(1) as u32 - 1;
            let cols = current_row_display_cols(screen, &viewport);
            screen.cursor.col = horizontal_absolute(screen, col, cols);
        }
        MainCsiAction::CursorForwardRelative { count } => {
            screen::ensure_cursor_row_exists(screen, &viewport);
            let cols = row_display_cols(screen, &viewport, screen.cursor.row);
            let right = if screen.origin_mode {
                screen.right_margin.min(cols - 1)
            } else {
                cols - 1
            };
            screen.cursor.col = (screen.cursor.col + count.max(1) as u32).min(right);
        }
        MainCsiAction::CursorVerticalRelative { count } => {
            let n = count.max(1) as u32;
            let bottom = if screen.origin_mode {
                screen.scroll_bottom
            } else {
                viewport.rows - 1
            };
            screen.cursor.row = (screen.cursor.row + n).min(bottom);
            clamp_cursor_to_row_width(screen, &viewport);
        }
        MainCsiAction::InsertLines { count } => {
            let n = count.max(1) as u32;
            if cursor_inside_line_edit_region(screen, modes.declrmm) {
                let top = screen.cursor.row;
                if modes.declrmm {
                    grid::scroll_down_in_rect(
                        &mut screen.grid,
                        &viewport,
                        &mut screen.images,
                        top,
                        screen.scroll_bottom,
                        screen.left_margin,
                        screen.right_margin,
                        n,
                    );
                } else {
                    grid::scroll_down_in_region(
                        &mut screen.grid,
                        &viewport,
                        &mut screen.images,
                        top,
                        screen.scroll_bottom,
                        n,
                    );
                }
            }
        }
        MainCsiAction::DeleteLines { count } => {
            let n = count.max(1) as u32;
            if cursor_inside_line_edit_region(screen, modes.declrmm) {
                let top = screen.cursor.row;
                if modes.declrmm {
                    grid::scroll_up_in_rect(
                        &mut screen.grid,
                        &viewport,
                        &mut screen.images,
                        top,
                        screen.scroll_bottom,
                        screen.left_margin,
                        screen.right_margin,
                        n,
                    );
                } else {
                    if top == 0 && preserve_top_origin_scrollback {
                        let first = screen.grid.ensure_viewport_rows(&viewport);
                        let end = first + n.min(screen.scroll_bottom + 1) as usize;
                        for row in first..end {
                            grid::sized::erase_intersecting(
                                &mut screen.grid,
                                row,
                                0..usize::MAX,
                                false,
                            );
                        }
                    }
                    grid::scroll_up_in_region_with_scrollback_policy(
                        &mut screen.grid,
                        &viewport,
                        &mut screen.images,
                        top,
                        screen.scroll_bottom,
                        n,
                        preserve_top_origin_scrollback,
                    );
                }
            }
        }
        MainCsiAction::DeleteChars { count } => {
            if !(screen.left_margin..=screen.right_margin).contains(&screen.cursor.col) {
                return;
            }
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::delete_chars(
                &mut screen.grid,
                &mut screen.cursor,
                &viewport,
                &mut screen.images,
                count.max(1),
                screen.right_margin + 1,
            );
        }
        MainCsiAction::InsertChars { count } => {
            if !(screen.left_margin..=screen.right_margin).contains(&screen.cursor.col) {
                return;
            }
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::shift_chars(
                &mut screen.grid,
                &mut screen.cursor,
                &viewport,
                &mut screen.images,
                count.max(1),
                screen.right_margin + 1,
            );
        }
        MainCsiAction::EraseChars { count } => {
            screen::ensure_cursor_row_exists(screen, &viewport);
            grid::erase_chars(
                &mut screen.grid,
                &mut screen.cursor,
                &viewport,
                &mut screen.images,
                count.max(1),
            );
        }
        MainCsiAction::ScrollUp { count } => {
            let n = u32::from(count.max(1)).min(screen.scroll_bottom - screen.scroll_top + 1);
            if screen.left_margin != 0 || screen.right_margin < viewport.cols - 1 {
                grid::scroll_up_in_rect(
                    &mut screen.grid,
                    &viewport,
                    &mut screen.images,
                    screen.scroll_top,
                    screen.scroll_bottom,
                    screen.left_margin,
                    screen.right_margin,
                    n,
                );
            } else if screen.scroll_top == 0 && screen.scroll_bottom == viewport.rows - 1 {
                screen::scroll_full_viewport_up(screen, &viewport, n);
            } else {
                let preserve_top_origin_scrollback =
                    preserve_top_origin_scrollback && !screen::page_memory_active(screen);
                grid::scroll_up_in_region_with_scrollback_policy(
                    &mut screen.grid,
                    &viewport,
                    &mut screen.images,
                    screen.scroll_top,
                    screen.scroll_bottom,
                    n,
                    preserve_top_origin_scrollback,
                );
            }
        }
        MainCsiAction::ScrollDown { count } => {
            let n = u32::from(count.max(1));
            if screen.left_margin != 0 || screen.right_margin < viewport.cols - 1 {
                grid::scroll_down_in_rect(
                    &mut screen.grid,
                    &viewport,
                    &mut screen.images,
                    screen.scroll_top,
                    screen.scroll_bottom,
                    screen.left_margin,
                    screen.right_margin,
                    n,
                );
            } else {
                grid::scroll_down_in_region(
                    &mut screen.grid,
                    &viewport,
                    &mut screen.images,
                    screen.scroll_top,
                    screen.scroll_bottom,
                    n,
                );
            }
        }
        MainCsiAction::SetScrollRegion { top, bottom } => {
            let top = top.max(1) as u32 - 1;
            let bottom = bottom
                .filter(|&bottom| bottom != 0)
                .map_or(viewport.rows, u32::from)
                - 1;
            let bottom = bottom.min(viewport.rows - 1);
            if top >= bottom {
                return;
            }
            screen.scroll_top = top;
            screen.scroll_bottom = bottom;
            screen.last_char = None;
            screen.cursor.row = if screen.origin_mode {
                screen.scroll_top
            } else {
                0
            };
            screen.cursor.col =
                horizontal_absolute(screen, 0, current_row_display_cols(screen, &viewport));
        }
        MainCsiAction::SetLeftRightMargins { left, right } => {
            let left = left.max(1) as u32 - 1;
            let right = right
                .filter(|&right| right != 0)
                .map_or(viewport.cols, u32::from)
                - 1;
            if left >= right || right >= viewport.cols {
                return;
            }
            screen.left_margin = left;
            screen.right_margin = right;
            (screen.cursor.row, _) = vertical_bounds(screen, &viewport);
            screen::ensure_cursor_row_exists(screen, &viewport);
            screen.cursor.col =
                horizontal_absolute(screen, 0, current_row_display_cols(screen, &viewport));
        }
        MainCsiAction::SaveCursor => {
            screen::save_cursor_slot(screen);
        }
        MainCsiAction::RestoreCursor => {
            screen::restore_cursor_slot(screen, &viewport, palette);
            sync_screen_erase_defaults(screen, dec_color);
        }
        MainCsiAction::NextPage { count } => {
            let n = count.max(1) as u32;
            screen::ensure_page_memory(screen, &viewport);
            if let Some(page) = screen.page_memory.as_mut() {
                page.active_page = (page.active_page + n).min(page.page_count().saturating_sub(1));
                page.display_top = 0;
            }
            screen.cursor.row = 0;
            screen.cursor.col = 0;
        }
        MainCsiAction::PrevPage { count } => {
            let n = count.max(1) as u32;
            screen::ensure_page_memory(screen, &viewport);
            if let Some(page) = screen.page_memory.as_mut() {
                page.active_page = page.active_page.saturating_sub(n);
                page.display_top = 0;
            }
            screen.cursor.row = 0;
            screen.cursor.col = 0;
        }
        MainCsiAction::CursorForwardTabulation { count } => {
            let (_, cols) = super::cursor_tab_columns(screen, &viewport);
            for _ in 0..count.max(1) {
                screen.cursor.col = next_tab_stop(&screen.tab_stops, screen.cursor.col, cols);
            }
        }
        MainCsiAction::CursorBackwardTabulation { count } => {
            let (left, _) = super::cursor_tab_columns(screen, &viewport);
            for _ in 0..count.max(1) {
                screen.cursor.col = prev_tab_stop(&screen.tab_stops, screen.cursor.col, left);
            }
        }
        MainCsiAction::TabClear { mode } => {
            let Ok(mode) = TabClearMode::try_from(mode) else {
                return;
            };

            match mode {
                TabClearMode::Current => {
                    let col = screen.cursor.col as usize;
                    if col < screen.tab_stops.len() {
                        screen.tab_stops[col] = false;
                    }
                }
                TabClearMode::All => screen.tab_stops.fill(false),
            }
        }
        MainCsiAction::SetAnsiModes {
            enable,
            modes: mode_ids,
        } => {
            for m in mode_ids {
                match m {
                    mode::AnsiMode::Irm => modes.insert_mode = enable,
                    mode::AnsiMode::Lnm => modes.newline_mode = enable,
                }
            }
        }
    }
}

fn cursor_inside_line_edit_region(
    screen: &Screen,
    horizontal_margins: bool,
) -> bool {
    (screen.scroll_top..=screen.scroll_bottom).contains(&screen.cursor.row)
        && (!horizontal_margins
            || (screen.left_margin..=screen.right_margin).contains(&screen.cursor.col))
}

fn cancels_pending_wrap(action: &ParsedCsiAction<'_>) -> bool {
    match action {
        ParsedCsiAction::Main(action) => matches!(
            action,
            MainCsiAction::CursorUp { .. }
                | MainCsiAction::CursorDown { .. }
                | MainCsiAction::CursorForward { .. }
                | MainCsiAction::CursorBackward { .. }
                | MainCsiAction::CursorNextLine { .. }
                | MainCsiAction::CursorPreviousLine { .. }
                | MainCsiAction::CursorPosition { .. }
                | MainCsiAction::EraseInDisplay { .. }
                | MainCsiAction::EraseInLine { .. }
                | MainCsiAction::LinePositionAbsolute { .. }
                | MainCsiAction::CursorHorizontalAbsolute { .. }
                | MainCsiAction::CursorForwardRelative { .. }
                | MainCsiAction::CursorVerticalRelative { .. }
                | MainCsiAction::InsertLines { .. }
                | MainCsiAction::DeleteLines { .. }
                | MainCsiAction::DeleteChars { .. }
                | MainCsiAction::InsertChars { .. }
                | MainCsiAction::EraseChars { .. }
                | MainCsiAction::SetLeftRightMargins { .. }
                | MainCsiAction::CursorForwardTabulation { .. }
                | MainCsiAction::CursorBackwardTabulation { .. }
        ),
        _ => matches!(
            action,
            ParsedCsiAction::SelectiveEraseDisplay { .. }
                | ParsedCsiAction::SelectiveEraseLine { .. }
                | ParsedCsiAction::InsertColumns { .. }
                | ParsedCsiAction::DeleteColumns { .. }
        ),
    }
}

pub(crate) fn csi_apply(
    state: crate::control::ControlState<'_>,
    action: ParsedCsiAction<'_>,
    effects: &mut crate::TerminalEffects,
) {
    if cancels_pending_wrap(&action) {
        state.screens.active.cursor.col =
            super::visible_cursor_column(state.screens.active, state.screens.viewport);
        state.screens.active.last_char = None;
    }
    if let ParsedCsiAction::Main(action) = action {
        apply_main_csi(state, action, effects);
        return;
    }
    let crate::control::ControlState {
        screens,
        cursor,
        colors,
        modes,
        keyboard: kitty_keyboard,
        protocol,
        saved_modes,
        view_hidden,
        metadata,
        ..
    } = state;
    let crate::control::ScreenBuffers {
        active: screen,
        stash,
        viewport,
        on_alt_screen,
        default_status_display: _,
        cell_width,
        cell_height,
    } = screens;
    let crate::control::CursorStyles {
        default: default_cursor_style,
        current: cursor_style,
        saved_alt: saved_alt_cursor_style,
    } = cursor;
    let crate::control::TerminalColors {
        palette,
        base: base_palette,
        dec: dec_color,
        overrides: _,
    } = colors;
    let crate::TerminalProtocolState {
        udks,
        feature_permissions,
        drcs,
        ..
    } = protocol;
    let crate::TerminalEffects {
        host_bytes: pending_output,
        resize_request: pending_resize,
        ..
    } = effects;

    match action {
        ParsedCsiAction::Unsupported => (),
        ParsedCsiAction::StatusLine(action) => {
            apply_status_line_csi(
                screen,
                viewport,
                palette,
                modes.insert_mode,
                modes.grapheme_mode,
                action,
            );
        }
        ParsedCsiAction::Main(_) => {
            unreachable!("main CSI actions are applied before state is split")
        }
        ParsedCsiAction::SetPrivateModes { modes: params, .. }
        | ParsedCsiAction::RestorePrivateModes { modes: params } => {
            for p in params.iter() {
                let Some(mode) = p
                    .first()
                    .and_then(|&value| mode::PrivateMode::try_from(value).ok())
                else {
                    continue;
                };
                let enable = match action {
                    ParsedCsiAction::SetPrivateModes { enable, .. } => enable,
                    _ => {
                        let Some(&saved) = saved_modes.get(&mode) else {
                            continue;
                        };
                        if (matches!(
                            mode,
                            mode::PrivateMode::AltScreen
                                | mode::PrivateMode::AltScreenClear
                                | mode::PrivateMode::AltScreenSave
                        ) && saved == *on_alt_screen)
                            || (mode == mode::PrivateMode::VisibilityReporting
                                && saved == modes.visibility_reporting)
                            || (!saved
                                && matches!(
                                    mode,
                                    mode::PrivateMode::X10Mouse
                                        | mode::PrivateMode::NormalMouse
                                        | mode::PrivateMode::ButtonEventMouse
                                        | mode::PrivateMode::AnyEventMouse
                                        | mode::PrivateMode::Utf8Mouse
                                        | mode::PrivateMode::SgrMouse
                                        | mode::PrivateMode::UrxvtMouse
                                        | mode::PrivateMode::SgrPixelsMouse
                                )
                                && query_private_mode(
                                    modes,
                                    screen,
                                    *on_alt_screen,
                                    dec_color,
                                    cursor_style,
                                    mode,
                                ) == 2)
                        {
                            continue;
                        }
                        saved
                    }
                };
                match mode {
                    mode::PrivateMode::Deccolm => {
                        if !modes.allow_deccolm || !feature_permissions.host_resize {
                            continue;
                        }
                        if enable == modes.deccolm_saved_cols.is_some() {
                            continue;
                        }
                        let new_cols = if enable {
                            modes.deccolm_saved_cols = Some(viewport.cols);
                            132
                        } else {
                            modes.deccolm_saved_cols.take().unwrap_or(viewport.cols)
                        };
                        let old_cols = viewport.cols;
                        let rows = viewport.rows;
                        let host_rows = rows + screen::status_line_rows(screen);
                        for (s, primary) in [
                            (&mut *screen, !*on_alt_screen),
                            (&mut *stash, *on_alt_screen),
                        ] {
                            let screen_rows = host_rows.saturating_sub(screen::status_line_rows(s));
                            screen::resize_screen(
                                s,
                                old_cols,
                                screen_rows,
                                new_cols,
                                screen_rows,
                                primary.then_some(&mut *metadata),
                            );
                        }
                        viewport.cols = new_cols;
                        *pending_resize = Some((new_cols, host_rows));
                        if !modes.decncsm {
                            screen::clear_visible(screen, viewport);
                        }
                        screen.scroll_top = 0;
                        screen.scroll_bottom = rows.saturating_sub(1);
                        screen.left_margin = 0;
                        screen.right_margin = viewport.cols.saturating_sub(1);
                        screen.cursor = grid::Cursor::default();
                    }
                    mode => apply_private_mode(
                        modes,
                        screen,
                        stash,
                        viewport,
                        on_alt_screen,
                        saved_alt_cursor_style,
                        cursor_style,
                        dec_color,
                        palette,
                        mode,
                        enable,
                        view_hidden,
                        (cell_width, cell_height),
                        pending_output,
                    ),
                }
            }
        }
        ParsedCsiAction::SavePrivateModes { modes: params } => {
            for p in params.iter() {
                let Some(mode) = p
                    .first()
                    .and_then(|&value| mode::PrivateMode::try_from(value).ok())
                else {
                    continue;
                };
                let state = query_private_mode(
                    modes,
                    screen,
                    *on_alt_screen,
                    dec_color,
                    cursor_style,
                    mode,
                );
                saved_modes.insert(mode, state == 1);
            }
        }
        ParsedCsiAction::SelectiveEraseDisplay { mode } => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let view = screen::screen_viewport(screen, viewport);
            grid::erase_in_display_selective(
                &mut screen.grid,
                &screen.cursor,
                &view,
                &mut screen.images,
                mode,
            );
        }
        ParsedCsiAction::SelectiveEraseLine { mode } => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let view = screen::screen_viewport(screen, viewport);
            grid::erase_in_line_selective(
                &mut screen.grid,
                &screen.cursor,
                &view,
                &mut screen.images,
                mode,
            );
        }
        ParsedCsiAction::KittyKeyboard {
            intermediate,
            params,
        } => {
            let groups: Vec<&[u16]> = params.iter().collect();
            handle_kitty_keyboard_groups(
                intermediate,
                &groups,
                kitty_keyboard,
                modes.c1_mode,
                pending_output,
            );
        }
        ParsedCsiAction::PrivateDeviceStatusReport { selector } => {
            if selector == DsrParameters::Cpr as u16 {
                let (row, col) = cursor_report_position(screen, viewport, *on_alt_screen);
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
            } else if selector == 25 && feature_permissions.udks.allow() {
                let status = if udks.locked() { 20 } else { 21 };
                conformance::write_csi(pending_output, modes.c1_mode, format_args!("?{status}n"));
            } else if selector == 996 {
                write_color_scheme_report(pending_output, modes.c1_mode, base_palette.bg);
            } else if selector == 998 {
                write_visibility_report(pending_output, modes.c1_mode, view_hidden);
            }
        }
        ParsedCsiAction::QueryPrivateMode { mode: ps } => {
            let pm = query_private_mode_by_id(
                modes,
                screen,
                *on_alt_screen,
                dec_color,
                cursor_style,
                ps,
            );
            conformance::write_csi(pending_output, modes.c1_mode, format_args!("?{ps};{pm}$y"));
        }
        ParsedCsiAction::SelectActiveDisplay { mode } => {
            screen.active_display = match mode {
                1 if screen::status_line_writable(screen) => ActiveDisplay::Status,
                _ => ActiveDisplay::Main,
            };
        }
        ParsedCsiAction::SetStatusDisplay { mode } => {
            let total_rows = viewport.rows + screen::status_line_rows(screen);
            let status_display = match mode {
                1 => StatusDisplayKind::Indicator,
                2 => StatusDisplayKind::HostWritable,
                _ => StatusDisplayKind::None,
            };
            viewport.rows = crate::apply_status_display_mode(
                screen,
                total_rows,
                viewport.cols,
                status_display,
                palette,
            );
        }
        ParsedCsiAction::ReportStatus { selector } => match selector {
            1 => {
                if let Some(report) =
                    crate::deccir_report(screen, viewport, *on_alt_screen, modes, drcs)
                {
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
        ParsedCsiAction::QueryAnsiMode { mode: ps } => {
            let pm = query_ansi_mode_by_id(modes, ps);
            conformance::write_csi(pending_output, modes.c1_mode, format_args!("{ps};{pm}$y"));
        }
        ParsedCsiAction::ResizeColumns { cols } => {
            let Some(cols) = (feature_permissions.host_resize && matches!(cols, 80 | 132))
                .then_some(u32::from(cols))
                .filter(|&cols| cols != viewport.cols)
            else {
                return;
            };
            let old_cols = viewport.cols;
            let total_rows = viewport.rows + screen::status_line_rows(screen);
            for (screen, primary) in [
                (&mut *screen, !*on_alt_screen),
                (&mut *stash, *on_alt_screen),
            ] {
                let rows = total_rows.saturating_sub(screen::status_line_rows(screen));
                screen::resize_screen(
                    screen,
                    old_cols,
                    rows,
                    cols,
                    rows,
                    primary.then_some(&mut *metadata),
                );
                if screen::page_memory_active(screen) {
                    let page_rows = screen::page_rows(screen).unwrap_or(rows);
                    screen::resize_page_memory(screen, &Viewport { rows, cols, top: 0 }, page_rows);
                }
            }
            viewport.cols = cols;
            *pending_resize = Some((cols, viewport.rows + screen::status_line_rows(screen)));
            screen.right_margin = cols.saturating_sub(1);
            screen.cursor.col = screen.cursor.col.min(cols.saturating_sub(1));
        }
        ParsedCsiAction::EraseRect { ref params }
        | ParsedCsiAction::SelectiveEraseRect { ref params }
        | ParsedCsiAction::FillRect { ref params }
        | ParsedCsiAction::CopyRect { ref params }
        | ParsedCsiAction::ChangeRectAttrs { ref params }
        | ParsedCsiAction::ReverseRectAttrs { ref params } => {
            let p: Vec<u16> = params
                .iter()
                .map(|group| group.first().copied().unwrap_or(0))
                .collect();
            let copy_destination = if matches!(action, ParsedCsiAction::CopyRect { .. }) {
                let source_page = p.get(4).copied().unwrap_or(1);
                let destination_page = p.get(7).copied().unwrap_or(1);
                if source_page > 1 || destination_page > 1 {
                    screen::ensure_page_memory(screen, viewport);
                }
                Some((source_page, destination_page))
            } else {
                None
            };
            let active_page = screen
                .page_memory
                .as_ref()
                .map_or(1, |page| page.active_page as u16 + 1);
            let source_page = copy_destination.map_or(active_page, |(source, _)| source);
            let Some(view) = screen::page_viewport(screen, viewport, source_page) else {
                return;
            };
            let rows = view.rows;
            let cols = view.cols;
            let (row_origin, col_origin) = if screen.origin_mode {
                (screen.scroll_top, screen.left_margin)
            } else {
                (0, 0)
            };
            let coordinate = |value: Option<&u16>, default: u32, origin: u32, limit: u32| {
                let value = value.copied().filter(|&value| value != 0).map(u32::from);
                (value.unwrap_or(default) - 1 + origin).min(limit - 1)
            };
            let first_row = |value| coordinate(value, 1, row_origin, rows);
            let first_col = |value| coordinate(value, 1, col_origin, cols);
            let last_row = |value| coordinate(value, rows, row_origin, rows);
            let last_col = |value| coordinate(value, cols, col_origin, cols);

            if matches!(
                action,
                ParsedCsiAction::ChangeRectAttrs { .. } | ParsedCsiAction::ReverseRectAttrs { .. }
            ) && screen.attr_change_extent == grid::AttrChangeExtent::Stream
            {
                let start_row = first_row(p.first());
                let start_col = first_col(p.get(1));
                let end_row = last_row(p.get(2));
                let end_col = last_col(p.get(3));
                if start_row > end_row || (start_row == end_row && start_col > end_col) {
                    return;
                }
                let sgr: Vec<u16> = p.get(4..).unwrap_or(&[]).to_vec();
                match action {
                    ParsedCsiAction::ChangeRectAttrs { .. } => grid::change_attrs_rect(
                        &mut screen.grid,
                        &view,
                        start_row,
                        start_col,
                        end_row,
                        end_col,
                        &sgr,
                        screen.attr_change_extent,
                    ),
                    ParsedCsiAction::ReverseRectAttrs { .. } => grid::reverse_attrs_rect(
                        &mut screen.grid,
                        &view,
                        start_row,
                        start_col,
                        end_row,
                        end_col,
                        &sgr,
                        screen.attr_change_extent,
                    ),
                    _ => {}
                }
                return;
            }

            let (fill, coords) = if matches!(action, ParsedCsiAction::FillRect { .. }) {
                (
                    p.first().copied().unwrap_or(0x20),
                    p.get(1..).unwrap_or_default(),
                )
            } else {
                (0, p.as_slice())
            };
            let rect_top = first_row(coords.first());
            let rect_left = first_col(coords.get(1));
            let rect_bottom = last_row(coords.get(2));
            let rect_right = last_col(coords.get(3));

            if rect_top > rect_bottom || rect_left > rect_right {
                return;
            }

            match action {
                ParsedCsiAction::EraseRect { .. } => {
                    grid::erase_rect(
                        &mut screen.grid,
                        &view,
                        &mut screen.images,
                        rect_top,
                        rect_left,
                        rect_bottom,
                        rect_right,
                    );
                }
                ParsedCsiAction::SelectiveEraseRect { .. } => {
                    grid::erase_rect_selective(
                        &mut screen.grid,
                        &view,
                        &mut screen.images,
                        rect_top,
                        rect_left,
                        rect_bottom,
                        rect_right,
                    );
                }
                ParsedCsiAction::FillRect { .. } => {
                    let ch_code = u32::from(fill);
                    let valid = (32..=126).contains(&ch_code) || (160..=255).contains(&ch_code);
                    if valid && let Some(ch) = char::from_u32(ch_code) {
                        let mut buf = [0u8; 4];
                        let s = super::write::translated_fill_codepoint(screen, ch)
                            .unwrap_or_else(|| SmolStr::new(ch.encode_utf8(&mut buf) as &str));
                        grid::fill_rect(
                            &mut screen.grid,
                            &view,
                            rect_top,
                            rect_left,
                            rect_bottom,
                            rect_right,
                            s,
                            screen.fg,
                            screen.fg_index,
                            screen.bg,
                            screen.bg_index,
                            screen.attrs,
                            screen.underline_color,
                            screen.underline_index,
                        );
                    }
                }
                ParsedCsiAction::CopyRect { .. } => {
                    let (_, dst_page) = copy_destination.expect("copy specifies page operands");
                    let Some(dst_view) = screen::page_viewport(screen, viewport, dst_page) else {
                        return;
                    };
                    let dst_top = coordinate(p.get(5), 1, row_origin, dst_view.rows);
                    let dst_left = coordinate(p.get(6), 1, col_origin, dst_view.cols);
                    grid::copy_rect(
                        &mut screen.grid,
                        &view,
                        rect_top,
                        rect_left,
                        rect_bottom,
                        rect_right,
                        dst_top,
                        dst_left,
                        &dst_view,
                    );
                }
                ParsedCsiAction::ChangeRectAttrs { .. } => {
                    let sgr: Vec<u16> = p.get(4..).unwrap_or(&[]).to_vec();
                    grid::change_attrs_rect(
                        &mut screen.grid,
                        &view,
                        rect_top,
                        rect_left,
                        rect_bottom,
                        rect_right,
                        &sgr,
                        screen.attr_change_extent,
                    );
                }
                ParsedCsiAction::ReverseRectAttrs { .. } => {
                    let sgr: Vec<u16> = p.get(4..).unwrap_or(&[]).to_vec();
                    grid::reverse_attrs_rect(
                        &mut screen.grid,
                        &view,
                        rect_top,
                        rect_left,
                        rect_bottom,
                        rect_right,
                        &sgr,
                        screen.attr_change_extent,
                    );
                }
                _ => {}
            }
        }
        ParsedCsiAction::SetScreenLines { lines } => {
            if feature_permissions.host_resize
                && let Some(rows) = valid_screen_lines(lines)
                && rows != viewport.rows
            {
                let page_rows = screen::page_rows(screen).unwrap_or(rows.max(viewport.rows));
                for screen in [&mut *screen, &mut *stash] {
                    screen::activate_page_memory(
                        screen,
                        &Viewport {
                            rows,
                            cols: viewport.cols,
                            top: 0,
                        },
                        page_rows,
                    );
                }
                let old_cols = viewport.cols;
                let old_total_rows = viewport.rows + screen::status_line_rows(screen);
                // DECSNLS requests main rows. Add space for the status line
                // so it can reappear if it was hidden.
                let new_total_rows = rows + screen::configured_status_line_rows(screen);
                for screen in [&mut *screen, &mut *stash] {
                    let old_rows = old_total_rows.saturating_sub(screen::status_line_rows(screen));
                    let new_rows = screen::fit_status_line(screen, new_total_rows);
                    screen::resize_screen(screen, old_cols, old_rows, old_cols, new_rows, None);
                }
                viewport.rows = rows;
                *pending_resize = Some((viewport.cols, rows + screen::status_line_rows(screen)));
                screen.scroll_top = 0;
                screen.scroll_bottom = rows.saturating_sub(1);
                screen.cursor.row = screen.cursor.row.min(rows.saturating_sub(1));
            }
        }
        ParsedCsiAction::SetWindowLines { lines } => {
            if feature_permissions.host_resize
                && let Some(rows) = valid_page_lines(lines)
            {
                if screen::page_memory_active(screen) && rows >= viewport.rows {
                    for buffer in [&mut *screen, &mut *stash] {
                        screen::resize_page_memory(buffer, viewport, rows);
                    }
                } else if rows != viewport.rows {
                    let cols = viewport.cols;
                    let total_rows = rows + screen::configured_status_line_rows(screen);
                    crate::lifecycle_ops::resize(
                        screen,
                        stash,
                        viewport,
                        cols,
                        total_rows,
                        metadata,
                        *on_alt_screen,
                    );
                    *pending_resize = Some((cols, total_rows));
                }
            }
        }
        ParsedCsiAction::SetAttrChangeExtent { extent } => {
            screen.attr_change_extent = extent;
        }
        ParsedCsiAction::SetCursorStyle { style } => {
            if style == 0 {
                *cursor_style = default_cursor_style;
            } else {
                DecCusr::apply(style, cursor_style);
            }
        }
        ParsedCsiAction::ScrollLeft { count } => {
            let view = screen::screen_viewport(screen, viewport);
            let n = count.max(1) as u32;
            grid::scroll_left(
                &mut screen.grid,
                &view,
                &mut screen.images,
                screen.scroll_top,
                screen.scroll_bottom,
                n,
            );
        }
        ParsedCsiAction::ScrollRight { count } => {
            let view = screen::screen_viewport(screen, viewport);
            let n = count.max(1) as u32;
            grid::scroll_right(
                &mut screen.grid,
                &view,
                &mut screen.images,
                screen.scroll_top,
                screen.scroll_bottom,
                n,
            );
        }
        ParsedCsiAction::SelectPage { page } => {
            screen::ensure_page_memory(screen, viewport);
            if let Some(page_memory) = screen.page_memory.as_mut() {
                page_memory.active_page = u32::from(page.saturating_sub(1))
                    .min(page_memory.page_count().saturating_sub(1));
            }
        }
        ParsedCsiAction::NextPage { count } => {
            let n = count.max(1) as u32;
            screen::ensure_page_memory(screen, viewport);
            if let Some(page_memory) = screen.page_memory.as_mut() {
                page_memory.active_page =
                    (page_memory.active_page + n).min(page_memory.page_count().saturating_sub(1));
            }
        }
        ParsedCsiAction::PrevPage { count } => {
            let n = count.max(1) as u32;
            screen::ensure_page_memory(screen, viewport);
            if let Some(page_memory) = screen.page_memory.as_mut() {
                page_memory.active_page = page_memory.active_page.saturating_sub(n);
            }
        }
        ParsedCsiAction::SetCharacterProtection { mode } => match mode {
            1 => screen.attrs.insert(CellAttrs::PROTECTED),
            0 | 2 => screen.attrs.remove(CellAttrs::PROTECTED),
            _ => {}
        },
        ParsedCsiAction::InsertColumns { count } | ParsedCsiAction::DeleteColumns { count } => {
            let (left, right) = if modes.declrmm {
                (screen.left_margin, screen.right_margin)
            } else {
                (0, viewport.cols.saturating_sub(1))
            };
            if !(left..=right).contains(&screen.cursor.col)
                || !(screen.scroll_top..=screen.scroll_bottom).contains(&screen.cursor.row)
            {
                return;
            }
            let view = screen::screen_viewport(screen, viewport);
            let edit = if matches!(action, ParsedCsiAction::InsertColumns { .. }) {
                grid::insert_cols
            } else {
                grid::delete_cols
            };
            edit(
                &mut screen.grid,
                &view,
                &mut screen.images,
                screen.cursor.col..right.saturating_add(1).min(view.cols),
                screen.scroll_top,
                screen.scroll_bottom,
                count.max(1) as u32,
            );
        }
        reset @ (ParsedCsiAction::SoftReset | ParsedCsiAction::SetConformanceLevel { .. }) => {
            if matches!(reset, ParsedCsiAction::SoftReset)
                && (modes.vt52_mode || !modes.conformance_level.supports_c1_negotiation())
            {
                return;
            }
            screen::deactivate_page_memory(screen, viewport);
            screen.fg = palette.fg;
            screen.fg_index = crate::color::ColorSource::Default;
            screen.bg = palette.bg;
            screen.bg_index = crate::color::ColorSource::Default;
            screen.attrs = CellAttrs::default();
            screen.underline_color = None;
            screen.underline_index = crate::color::ColorSource::Direct;
            sync_screen_erase_defaults(screen, dec_color);
            screen.scroll_top = 0;
            screen.scroll_bottom = viewport.rows.saturating_sub(1);
            private_modes::set_left_right_margin_mode(modes, [screen, stash], viewport, false);
            private_modes::set_national_replacement_mode(modes, [screen, stash], false);
            screen.saved_cursor = None;
            screen.current_hyperlink = None;
            screen.cursor_visible = true;
            screen.last_char = None;
            screen.tab_stops = screen::init_tab_stops(viewport.cols);
            screen.origin_mode = false;
            screen.upss = charset::UserPreferredSupplementalSet::DecSupplemental;
            screen.autowrap = true;
            screen.app_cursor_keys = false;
            screen.attr_change_extent = grid::AttrChangeExtent::Stream;
            screen.app_keypad = false;
            modes.insert_mode = false;
            *cursor_style = default_cursor_style;
            if let ParsedCsiAction::SetConformanceLevel { level, c1_mode } = reset {
                modes.conformance_level = level;
                modes.c1_mode = c1_mode;
                modes.vt52_mode = false;
            }
        }
        ParsedCsiAction::ReportUserPreferredSupplementalSet => {
            conformance::write_dcs(
                pending_output,
                modes.c1_mode,
                format_args!("{}", charset::decaupss_report(screen.upss)),
            );
        }
        ParsedCsiAction::ResetWithConfirmation { .. } => {
            unreachable!("reset handled by control state")
        }
        ParsedCsiAction::SetLocalFunctions { params } => {
            if feature_permissions.udks.allow() {
                let groups: Vec<&[u16]> = params.iter().collect();
                udks.set_local_functions(&groups);
            }
        }
        ParsedCsiAction::SetLocalFunctionKeys { params } => {
            if feature_permissions.udks.allow() {
                let groups: Vec<&[u16]> = params.iter().collect();
                udks.set_local_function_keys(&groups);
            }
        }
        ParsedCsiAction::SetModifierKeyReporting { params } => {
            if feature_permissions.udks.allow() {
                let groups: Vec<&[u16]> = params.iter().collect();
                udks.set_modifier_keys(&groups);
            }
        }
        ParsedCsiAction::ReportXtVersion => {
            conformance::write_dcs(pending_output, modes.c1_mode, format_args!(">|term41"));
        }
        ParsedCsiAction::ReportSecondaryDeviceAttrs => {
            conformance::write_csi(pending_output, modes.c1_mode, format_args!(">41;0;0c"));
        }
        ParsedCsiAction::ReportTertiaryDeviceAttrs => {
            if modes.vt52_mode || !modes.conformance_level.supports_c1_negotiation() {
                return;
            }
            conformance::write_dcs(pending_output, modes.c1_mode, format_args!("!|00000000"));
        }
    }
}
#[cfg(test)]
mod tests;

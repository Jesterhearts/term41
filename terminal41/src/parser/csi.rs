use font41::attrs::CellAttrs;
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
use crate::dispatch::PendingApplication;
use crate::io::keyboard::handle_kitty_keyboard_groups;
use crate::metadata::TerminalMetadata;
use crate::mode;
use crate::parser::BorrowedParams;
use crate::parser::CursorMove;
use crate::parser::DsrParameters;
use crate::parser::MainCsiAction;
use crate::parser::ParsedCsiAction;
use crate::parser::ResizeCsiAction;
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
use crate::screen::scroll;
use crate::screen::scroll::ScrollRegion;

mod private_modes;
pub(super) mod rect;

use private_modes::PrivateModeOperation;
use private_modes::apply_private_modes;
use private_modes::query_ansi_mode_by_id;
use private_modes::query_private_mode_by_id;

enum PageMemoryResize {
    Fit,
    Keep,
}

fn resize_host_columns(
    [active, stash]: [&mut Screen; 2],
    viewport: &mut Viewport,
    primary_is_active: bool,
    metadata: &mut TerminalMetadata,
    cols: u32,
    page_memory: PageMemoryResize,
) -> (u32, u32) {
    let old_cols = viewport.cols;
    let host_rows = viewport.rows + screen::status_line_rows(active);
    for (screen, primary) in [(active, primary_is_active), (stash, !primary_is_active)] {
        let rows = host_rows.saturating_sub(screen::status_line_rows(screen));
        screen::resize_screen(
            screen,
            old_cols,
            rows,
            cols,
            rows,
            primary.then_some(&mut *metadata),
        );
        if matches!(page_memory, PageMemoryResize::Fit) && screen::page_memory_active(screen) {
            let page_rows = screen::page_rows(screen).unwrap_or(rows);
            screen::resize_page_memory(screen, &Viewport { rows, cols, top: 0 }, page_rows);
        }
    }
    viewport.cols = cols;
    (cols, host_rows)
}

fn cursor_report_position(
    screen: &Screen,
    viewport: &Viewport,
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
    let row = screen::cursor_report_row(screen, viewport);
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
    let position_or_count = || first_group_param(&params, 1);
    let move_cursor = |movement| ParsedCsiAction::Main(MainCsiAction::MoveCursor(movement));
    match action {
        'y' => {
            let mut groups = params.iter();
            let selector = groups.next().and_then(|g| g.first().copied()).unwrap_or(0);
            if selector != 4 {
                return ParsedCsiAction::Unsupported;
            }
            ParsedCsiAction::SelfTest {
                requested_tests: groups.flat_map(|g| g.iter().copied()).collect(),
            }
        }
        'c' => ParsedCsiAction::Main(MainCsiAction::ReportPrimaryDeviceAttrs),
        'n' => ParsedCsiAction::Main(MainCsiAction::DeviceStatusReport {
            selector: first_group_param(&params, 0),
        }),
        't' => {
            let ps = first_group_param(&params, 0);
            if params.iter().count() <= 1 && valid_page_lines(ps).is_some() {
                ParsedCsiAction::Resize(ResizeCsiAction::WindowLines(ps))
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
        'A' => move_cursor(CursorMove::Up(position_or_count())),
        'B' => move_cursor(CursorMove::Down(position_or_count())),
        'C' => move_cursor(CursorMove::Forward(position_or_count())),
        'D' => move_cursor(CursorMove::Backward(position_or_count())),
        'E' => move_cursor(CursorMove::NextLine(position_or_count())),
        'F' => move_cursor(CursorMove::PreviousLine(position_or_count())),
        'H' | 'f' => move_cursor(CursorMove::Position {
            row: position_or_count(),
            col: nth_group_param(&params, 1, 1),
        }),
        'J' => ParsedCsiAction::Main(MainCsiAction::EraseInDisplay {
            mode: first_group_param(&params, 0),
        }),
        'K' => ParsedCsiAction::Main(MainCsiAction::EraseInLine {
            mode: first_group_param(&params, 0),
        }),
        'm' => ParsedCsiAction::Main(MainCsiAction::SetGraphicsRendition { params }),
        'd' => move_cursor(CursorMove::LineAbsolute(position_or_count())),
        'G' | '`' => move_cursor(CursorMove::HorizontalAbsolute(position_or_count())),
        'a' => move_cursor(CursorMove::ForwardRelative(position_or_count())),
        'e' => move_cursor(CursorMove::VerticalRelative(position_or_count())),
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
        'I' => move_cursor(CursorMove::ForwardTab(position_or_count())),
        'Z' => move_cursor(CursorMove::BackwardTab(position_or_count())),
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
            '~' => ParsedCsiAction::Resize(ResizeCsiAction::StatusDisplay(first_group_param(
                &params, 0,
            ))),
            'w' => ParsedCsiAction::ReportStatus {
                selector: first_group_param(&params, 0),
            },
            'p' => ParsedCsiAction::QueryAnsiMode {
                mode: first_group_param(&params, 0),
            },
            '|' => {
                ParsedCsiAction::Resize(ResizeCsiAction::Columns(first_group_param(&params, 80)))
            }
            _ => rect::parse(action, params)
                .map_or(ParsedCsiAction::Unsupported, ParsedCsiAction::Rectangle),
        },
        b"*" => match action {
            '|' => ParsedCsiAction::Resize(ResizeCsiAction::ScreenLines(first_group_param(
                &params, 24,
            ))),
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

enum PageNavigation {
    Select(u16),
    Next(u16),
    Previous(u16),
}

fn navigate_page<'a>(
    screen: &'a mut Screen,
    viewport: &Viewport,
    navigation: PageNavigation,
) -> Option<&'a mut screen::PageMemory> {
    screen::ensure_page_memory(screen, viewport);
    let page = screen.page_memory.as_mut()?;
    let target = match navigation {
        PageNavigation::Select(number) => u32::from(number.saturating_sub(1)),
        PageNavigation::Next(count) => page.active_page.saturating_add(u32::from(count.max(1))),
        PageNavigation::Previous(count) => page.active_page.saturating_sub(u32::from(count.max(1))),
    };
    page.active_page = target.min(page.page_count().saturating_sub(1));
    Some(page)
}

fn navigate_page_and_home(
    screen: &mut Screen,
    viewport: &Viewport,
    navigation: PageNavigation,
) {
    if let Some(page) = navigate_page(screen, viewport, navigation) {
        page.display_top = 0;
    }
    screen.cursor.row = 0;
    screen.cursor.col = 0;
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
    let preserve_top_origin_scrollback = !*on_alt_screen;

    trace!("Applying main CSI action: {action:?}");

    match action {
        MainCsiAction::MoveCursor(movement) => move_main_cursor(screen, &viewport, movement),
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
                format_args!("?{level};4;7{udk_feature};21;22;28{macro_feature}c"),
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
                    let (row, col) = cursor_report_position(screen, &viewport);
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
        MainCsiAction::EraseInDisplay { mode } => {
            if mode == 3 && screen::page_memory_active(screen) {
                return;
            }
            screen::ensure_cursor_row_exists(screen, &viewport);
            if mode == 22
                && scroll::preserves_top_origin_scrollback(screen, preserve_top_origin_scrollback)
            {
                scroll::scroll_up(
                    screen,
                    &viewport,
                    ScrollRegion::Viewport,
                    viewport.rows,
                    true,
                );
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
        MainCsiAction::InsertLines { count } => edit_lines(
            screen,
            &viewport,
            LineEdit::Insert,
            count,
            modes.declrmm,
            preserve_top_origin_scrollback,
        ),
        MainCsiAction::DeleteLines { count } => edit_lines(
            screen,
            &viewport,
            LineEdit::Delete,
            count,
            modes.declrmm,
            preserve_top_origin_scrollback,
        ),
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
            let region = scroll::margin_scroll_region(screen, &viewport);
            if let ScrollRegion::Rows { bottom, .. } = region {
                screen.grid.clear_scroll_bottom_wrap(&viewport, bottom);
            }
            scroll::scroll_up(screen, &viewport, region, n, preserve_top_origin_scrollback);
        }
        MainCsiAction::ScrollDown { count } => {
            let n = u32::from(count.max(1));
            let region = scroll::margin_scroll_region(screen, &viewport);
            scroll::scroll_down(screen, &viewport, region, n);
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
            navigate_page_and_home(screen, &viewport, PageNavigation::Next(count));
        }
        MainCsiAction::PrevPage { count } => {
            navigate_page_and_home(screen, &viewport, PageNavigation::Previous(count));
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

fn move_main_cursor(
    screen: &mut Screen,
    viewport: &Viewport,
    movement: CursorMove,
) {
    match movement {
        CursorMove::Up(count) | CursorMove::PreviousLine(count) => {
            let n = u32::from(count.max(1));
            let top = if screen.origin_mode || screen.cursor.row >= screen.scroll_top {
                screen.scroll_top
            } else {
                0
            };
            screen.cursor.row = screen.cursor.row.saturating_sub(n).max(top);
            finish_vertical_move(
                screen,
                viewport,
                matches!(movement, CursorMove::PreviousLine(_)),
            );
        }
        CursorMove::Down(count) | CursorMove::NextLine(count) => {
            let n = u32::from(count.max(1));
            let bottom = if screen.origin_mode || screen.cursor.row <= screen.scroll_bottom {
                screen.scroll_bottom
            } else {
                viewport.rows - 1
            };
            screen.cursor.row = (screen.cursor.row + n).min(bottom);
            finish_vertical_move(
                screen,
                viewport,
                matches!(movement, CursorMove::NextLine(_)),
            );
        }
        CursorMove::Forward(count) => {
            let cols = row_display_cols(screen, viewport, screen.cursor.row);
            let limit = if screen.cursor.col <= screen.right_margin {
                screen.right_margin.min(cols - 1)
            } else {
                cols - 1
            };
            screen.cursor.col = (screen.cursor.col + u32::from(count.max(1))).min(limit);
        }
        CursorMove::Backward(count) => {
            let limit = if screen.cursor.col >= screen.left_margin {
                screen.left_margin
            } else {
                0
            };
            screen.cursor.col = screen
                .cursor
                .col
                .saturating_sub(u32::from(count.max(1)))
                .max(limit);
        }
        CursorMove::Position { row, col } => {
            let row = u32::from(row.max(1)) - 1;
            let col = u32::from(col.max(1)) - 1;
            let (top, bottom) = vertical_bounds(screen, viewport);
            let target_row = (top + row).min(bottom);
            let cols = row_display_cols(screen, viewport, target_row);
            screen.cursor.row = target_row;
            screen::ensure_cursor_row_exists(screen, viewport);
            screen.cursor.col = horizontal_absolute(screen, col, cols);
        }
        CursorMove::LineAbsolute(row) => {
            let row = u32::from(row.max(1)) - 1;
            let (top, bottom) = vertical_bounds(screen, viewport);
            screen.cursor.row = (top + row).min(bottom);
            clamp_cursor_to_row_width(screen, viewport);
        }
        CursorMove::HorizontalAbsolute(col) => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let col = u32::from(col.max(1)) - 1;
            let cols = current_row_display_cols(screen, viewport);
            screen.cursor.col = horizontal_absolute(screen, col, cols);
        }
        CursorMove::ForwardRelative(count) => {
            screen::ensure_cursor_row_exists(screen, viewport);
            let cols = row_display_cols(screen, viewport, screen.cursor.row);
            let right = if screen.origin_mode {
                screen.right_margin.min(cols - 1)
            } else {
                cols - 1
            };
            screen.cursor.col = (screen.cursor.col + u32::from(count.max(1))).min(right);
        }
        CursorMove::VerticalRelative(count) => {
            let (_, bottom) = vertical_bounds(screen, viewport);
            screen.cursor.row = (screen.cursor.row + u32::from(count.max(1))).min(bottom);
            clamp_cursor_to_row_width(screen, viewport);
        }
        CursorMove::ForwardTab(count) => {
            let (_, cols) = super::cursor_tab_columns(screen, viewport);
            for _ in 0..count.max(1) {
                screen.cursor.col = next_tab_stop(&screen.tab_stops, screen.cursor.col, cols);
            }
        }
        CursorMove::BackwardTab(count) => {
            let (left, _) = super::cursor_tab_columns(screen, viewport);
            for _ in 0..count.max(1) {
                screen.cursor.col = prev_tab_stop(&screen.tab_stops, screen.cursor.col, left);
            }
        }
    }
}

fn finish_vertical_move(
    screen: &mut Screen,
    viewport: &Viewport,
    home_column: bool,
) {
    if home_column {
        screen.cursor.col = if screen.origin_mode {
            screen.left_margin
        } else {
            0
        };
    }
    clamp_cursor_to_row_width(screen, viewport);
}

enum LineEdit {
    Insert,
    Delete,
}

fn edit_lines(
    screen: &mut Screen,
    viewport: &Viewport,
    edit: LineEdit,
    count: u16,
    horizontal_margins: bool,
    preserve_top_origin_scrollback: bool,
) {
    let top = screen.cursor.row;
    let bottom = screen.scroll_bottom;
    let left = screen.left_margin;
    let right = screen.right_margin;
    let col = super::visible_cursor_column(screen, viewport);
    if !(screen.scroll_top..=bottom).contains(&top)
        || (horizontal_margins && !(left..=right).contains(&col))
    {
        return;
    }

    // Homing the column cancels pending wrap only when the edit is eligible.
    screen.cursor.col = if horizontal_margins { left } else { 0 };
    screen.last_char = None;

    let count = u32::from(count.max(1));
    let region = if horizontal_margins {
        ScrollRegion::Rectangle { top, bottom }
    } else {
        ScrollRegion::Rows { top, bottom }
    };

    match edit {
        LineEdit::Insert => scroll::scroll_down(screen, viewport, region, count),
        LineEdit::Delete => {
            if !horizontal_margins {
                screen.grid.clear_scroll_bottom_wrap(viewport, bottom);
                if top == 0
                    && scroll::preserves_top_origin_scrollback(
                        screen,
                        preserve_top_origin_scrollback,
                    )
                {
                    let first = screen.grid.ensure_viewport_rows(viewport);
                    let end = first + count.min(bottom + 1) as usize;
                    for row in first..end {
                        grid::sized::erase_intersecting(
                            &mut screen.grid,
                            row,
                            0..usize::MAX,
                            false,
                        );
                    }
                }
            }
            scroll::scroll_up(
                screen,
                viewport,
                region,
                count,
                preserve_top_origin_scrollback,
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CsiPreparation {
    None,
    CancelWrap,
    Resize,
}

pub(crate) fn csi_preparation(action: &ParsedCsiAction<'_>) -> CsiPreparation {
    use CsiPreparation::CancelWrap;
    use CsiPreparation::None;
    use CsiPreparation::Resize;
    match action {
        ParsedCsiAction::Main(action) => match action {
            MainCsiAction::MoveCursor(_)
            | MainCsiAction::EraseInDisplay { .. }
            | MainCsiAction::EraseInLine { .. }
            | MainCsiAction::DeleteChars { .. }
            | MainCsiAction::InsertChars { .. }
            | MainCsiAction::EraseChars { .. }
            | MainCsiAction::SetLeftRightMargins { .. } => CancelWrap,
            MainCsiAction::ReportPrimaryDeviceAttrs
            | MainCsiAction::DeviceStatusReport { .. }
            | MainCsiAction::PushTitle
            | MainCsiAction::PopTitle
            | MainCsiAction::ReportPixelSize
            | MainCsiAction::ReportCellSize
            | MainCsiAction::ReportTextSize
            | MainCsiAction::RepeatLastChar { .. }
            | MainCsiAction::SetGraphicsRendition { .. }
            | MainCsiAction::InsertLines { .. }
            | MainCsiAction::DeleteLines { .. }
            | MainCsiAction::ScrollUp { .. }
            | MainCsiAction::ScrollDown { .. }
            | MainCsiAction::SetScrollRegion { .. }
            | MainCsiAction::SaveCursor
            | MainCsiAction::RestoreCursor
            | MainCsiAction::NextPage { .. }
            | MainCsiAction::PrevPage { .. }
            | MainCsiAction::TabClear { .. }
            | MainCsiAction::SetAnsiModes { .. } => None,
        },
        ParsedCsiAction::SelectiveEraseDisplay { .. }
        | ParsedCsiAction::SelectiveEraseLine { .. }
        | ParsedCsiAction::InsertColumns { .. }
        | ParsedCsiAction::DeleteColumns { .. } => CancelWrap,
        ParsedCsiAction::Resize(_) => Resize,
        ParsedCsiAction::SetPrivateModes { modes, .. }
        | ParsedCsiAction::RestorePrivateModes { modes } => {
            if modes
                .iter()
                .any(|param| param.first() == Some(&(mode::PrivateMode::Deccolm as u16)))
            {
                Resize
            } else {
                None
            }
        }
        ParsedCsiAction::Unsupported
        | ParsedCsiAction::SavePrivateModes { .. }
        | ParsedCsiAction::KittyKeyboard { .. }
        | ParsedCsiAction::PrivateDeviceStatusReport { .. }
        | ParsedCsiAction::QueryPrivateMode { .. }
        | ParsedCsiAction::SelectActiveDisplay { .. }
        | ParsedCsiAction::ReportStatus { .. }
        | ParsedCsiAction::QueryAnsiMode { .. }
        | ParsedCsiAction::Rectangle(_)
        | ParsedCsiAction::SetAttrChangeExtent { .. }
        | ParsedCsiAction::SetCursorStyle { .. }
        | ParsedCsiAction::ScrollLeft { .. }
        | ParsedCsiAction::ScrollRight { .. }
        | ParsedCsiAction::SelectPage { .. }
        | ParsedCsiAction::NextPage { .. }
        | ParsedCsiAction::PrevPage { .. }
        | ParsedCsiAction::SetConformanceLevel { .. }
        | ParsedCsiAction::SetCharacterProtection { .. }
        | ParsedCsiAction::SoftReset
        | ParsedCsiAction::ReportUserPreferredSupplementalSet
        | ParsedCsiAction::ResetWithConfirmation { .. }
        | ParsedCsiAction::SelfTest { .. }
        | ParsedCsiAction::SetLocalFunctions { .. }
        | ParsedCsiAction::SetLocalFunctionKeys { .. }
        | ParsedCsiAction::SetModifierKeyReporting { .. }
        | ParsedCsiAction::ReportXtVersion
        | ParsedCsiAction::ReportSecondaryDeviceAttrs
        | ParsedCsiAction::ReportTertiaryDeviceAttrs
        | ParsedCsiAction::StatusLine(_) => None,
    }
}

pub(crate) fn csi_apply(
    state: crate::control::ControlState<'_>,
    action: ParsedCsiAction<'_>,
    preparation: CsiPreparation,
    effects: &mut crate::TerminalEffects,
) -> PendingApplication {
    if preparation == CsiPreparation::CancelWrap {
        let screen = &mut *state.screens.active;
        screen.cursor.col = super::visible_cursor_column(screen, state.screens.viewport);
        screen.last_char = None;
    }
    let screen = &mut *state.screens.active;
    let stash = &mut *state.screens.stash;
    let viewport = &mut *state.screens.viewport;
    let on_alt_screen = *state.screens.on_alt_screen;
    let default_cursor_style = state.cursor.default;
    let cursor_style = &mut *state.cursor.current;
    let palette = &mut *state.colors.palette;
    let base_palette = state.colors.base;
    let dec_color = &mut *state.colors.dec;
    let modes = &mut *state.modes;
    let crate::TerminalProtocolState {
        udks,
        feature_permissions,
        drcs,
        ..
    } = &mut *state.protocol;
    let crate::TerminalEffects {
        host_bytes: pending_output,
        resize_request: pending_resize,
        ..
    } = effects;

    match action {
        ParsedCsiAction::Unsupported => (),
        ParsedCsiAction::Main(action) => apply_main_csi(state, action, effects),
        ParsedCsiAction::SetPrivateModes { enable, modes } => {
            apply_private_modes(state, modes, PrivateModeOperation::Set(enable), effects);
        }
        ParsedCsiAction::SavePrivateModes { modes } => {
            apply_private_modes(state, modes, PrivateModeOperation::Save, effects);
        }
        ParsedCsiAction::RestorePrivateModes { modes } => {
            apply_private_modes(state, modes, PrivateModeOperation::Restore, effects);
        }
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
                state.keyboard,
                modes.c1_mode,
                pending_output,
            );
        }
        ParsedCsiAction::PrivateDeviceStatusReport { selector } => {
            if selector == DsrParameters::Cpr as u16 {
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
            } else if selector == 25 && feature_permissions.udks.allow() {
                let status = if udks.locked() { 20 } else { 21 };
                conformance::write_csi(pending_output, modes.c1_mode, format_args!("?{status}n"));
            } else if selector == 996 {
                write_color_scheme_report(pending_output, modes.c1_mode, base_palette.bg);
            } else if selector == 998 {
                write_visibility_report(pending_output, modes.c1_mode, state.view_hidden);
            }
        }
        ParsedCsiAction::QueryPrivateMode { mode: ps } => {
            let pm =
                query_private_mode_by_id(modes, screen, on_alt_screen, dec_color, cursor_style, ps);
            conformance::write_csi(pending_output, modes.c1_mode, format_args!("?{ps};{pm}$y"));
        }
        ParsedCsiAction::SelectActiveDisplay { mode } => {
            screen.active_display = match mode {
                1 if screen::status_line_writable(screen) => ActiveDisplay::Status,
                _ => ActiveDisplay::Main,
            };
        }
        ParsedCsiAction::ReportStatus { selector } => match selector {
            1 => {
                if let Some(report) = crate::deccir_report(screen, viewport, modes, drcs) {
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
        ParsedCsiAction::Rectangle(action) => rect::apply(screen, viewport, action),
        ParsedCsiAction::Resize(resize) => match resize {
            ResizeCsiAction::StatusDisplay(mode) => {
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
            ResizeCsiAction::Columns(cols) => {
                let Some(cols) = (feature_permissions.host_resize && matches!(cols, 80 | 132))
                    .then_some(u32::from(cols))
                    .filter(|&cols| cols != viewport.cols)
                else {
                    return PendingApplication::None;
                };
                *pending_resize = Some(resize_host_columns(
                    [screen, stash],
                    viewport,
                    !on_alt_screen,
                    state.metadata,
                    cols,
                    PageMemoryResize::Fit,
                ));
                screen.right_margin = cols.saturating_sub(1);
                screen.cursor.col = screen.cursor.col.min(cols.saturating_sub(1));
            }
            ResizeCsiAction::ScreenLines(lines) => {
                if feature_permissions.host_resize
                    && let Some(rows) = valid_screen_lines(lines)
                    && rows != viewport.rows
                {
                    let page_rows = screen::page_rows(screen).unwrap_or(rows.max(viewport.rows));
                    for screen in [&mut *screen, &mut *stash] {
                        screen::resize_page_memory(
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
                        let old_rows =
                            old_total_rows.saturating_sub(screen::status_line_rows(screen));
                        let new_rows = screen::fit_status_line(screen, new_total_rows);
                        screen::resize_screen(screen, old_cols, old_rows, old_cols, new_rows, None);
                    }
                    viewport.rows = rows;
                    *pending_resize =
                        Some((viewport.cols, rows + screen::status_line_rows(screen)));
                    screen.scroll_top = 0;
                    screen.scroll_bottom = rows.saturating_sub(1);
                    screen.cursor.row = screen.cursor.row.min(rows.saturating_sub(1));
                }
            }
            ResizeCsiAction::WindowLines(lines) => {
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
                            state.metadata,
                            on_alt_screen,
                        );
                        *pending_resize = Some((cols, total_rows));
                    }
                }
            }
        },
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
            navigate_page(screen, viewport, PageNavigation::Select(page));
        }
        ParsedCsiAction::NextPage { count } => {
            navigate_page(screen, viewport, PageNavigation::Next(count));
        }
        ParsedCsiAction::PrevPage { count } => {
            navigate_page(screen, viewport, PageNavigation::Previous(count));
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
                return PendingApplication::None;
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
                return PendingApplication::None;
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
            return PendingApplication::ResetTextEncoding;
        }
        ParsedCsiAction::ReportUserPreferredSupplementalSet => {
            conformance::write_dcs(
                pending_output,
                modes.c1_mode,
                format_args!("{}", charset::decaupss_report(screen.upss)),
            );
        }
        ParsedCsiAction::ResetWithConfirmation { confirmation_param } => {
            state.hard_reset();
            if let Some(value) = confirmation_param {
                conformance::write_csi(pending_output, C1Mode::SevenBit, format_args!("{value}*q"));
            }
            return PendingApplication::ResetTextEncoding;
        }
        ParsedCsiAction::SelfTest { requested_tests } => {
            if requested_tests.is_empty()
                || requested_tests.iter().any(|test| matches!(test, 0 | 1))
            {
                state.hard_reset();
                return PendingApplication::ResetTextEncoding;
            }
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
                return PendingApplication::None;
            }
            conformance::write_dcs(pending_output, modes.c1_mode, format_args!("!|00000000"));
        }
    }
    PendingApplication::None
}
#[cfg(test)]
mod tests;

#[cfg(test)]
mod preparation_tests {
    use crate::screen::rendered_scrollback_len;
    use crate::test_support::TestTerm;

    #[test]
    fn cursor_movement_cancels_pending_wrap_before_moving() {
        for (sequence, row, col) in [
            (b"\x1b[A".as_slice(), 0, 9),
            (b"\x1b[B", 2, 9),
            (b"\x1b[C", 1, 9),
            (b"\x1b[D", 1, 8),
            (b"\x1b[E", 2, 0),
            (b"\x1b[F", 0, 0),
            (b"\x1b[3;4H", 2, 3),
            (b"\x1b[3d", 2, 9),
            (b"\x1b[4G", 1, 3),
            (b"\x1b[a", 1, 9),
            (b"\x1b[e", 2, 9),
            (b"\x1b[I", 1, 9),
            (b"\x1b[Z", 1, 8),
        ] {
            let mut term = TestTerm::new(10, 4, 100, 16, 8);
            term.process(b"\x1b[2;1Habcdefghij");
            assert_eq!(term.cursor(), (1, 10));

            term.process(sequence);
            term.process(b"\x1b[b");
            assert_eq!(term.cursor(), (row, col), "{sequence:?}");
            term.process(b"X");
            assert_eq!(term.cell_char(row, col), 'X', "{sequence:?}");
        }
    }

    #[test]
    fn host_column_resize_keeps_the_top_line_in_scrollback() {
        let top_line = |term: &mut TestTerm| {
            crate::snapshot::snapshot_terminal(&mut term.inner).rows[0]
                .cells
                .concat()
        };
        let mut term = TestTerm::new(132, 3, 100, 16, 8);
        term.allow_host_resize();
        for line in 0..8 {
            term.process(format!("{line:02}{}\r\n", "x".repeat(98)).as_bytes());
        }
        let scrollback = rendered_scrollback_len(&term.active, &term.viewport);
        term.set_viewport_offset(scrollback - 2);
        assert_eq!(
            top_line(&mut term),
            format!("02{}{}", "x".repeat(98), " ".repeat(32))
        );

        term.process(b"\x1b[80$|");

        assert_eq!(term.effects.resize_request, Some((80, 3)));
        assert_eq!(top_line(&mut term), format!("02{}", "x".repeat(78)));
    }
}

#[cfg(test)]
mod page_tests {
    use crate::test_support::TestTerm;

    #[test]
    fn page_navigation_bounds_and_position_policies() {
        for (sequence, expected_page, home) in [
            (b"\x1b[0U".as_slice(), 3, true),
            (b"\x1b[65535V", 0, true),
            (b"\x1b[65535 Q", 3, false),
            (b"\x1b[0 R", 1, false),
            (b"\x1b[0 P", 0, false),
            (b"\x1b[65535 P", 3, false),
        ] {
            let mut term = TestTerm::new(10, 6, 100, 16, 8);
            term.allow_host_resize();
            term.process(b"\x1b[1 P\x1b[36t\x1b[3 P\x1b[6;4H\n");
            let page = term.active.page_memory.as_ref().unwrap();
            assert_eq!((page.active_page, page.display_top), (2, 1));
            assert_eq!(term.cursor(), (5, 3));

            term.process(sequence);

            let page = term.active.page_memory.as_ref().unwrap();
            assert_eq!(page.active_page, expected_page, "{sequence:?}");
            assert_eq!(page.display_top, u32::from(!home), "{sequence:?}");
            assert_eq!(
                term.cursor(),
                if home { (0, 0) } else { (5, 3) },
                "{sequence:?}"
            );
        }
    }
}

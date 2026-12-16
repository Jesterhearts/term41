use config41::ColorPalette;
use smol_str::SmolStr;
use vte_mode41::C1Mode;

use crate::DecColorState;
use crate::LineAttr;
use crate::Screen;
use crate::TerminalModes;
use crate::Viewport;
use crate::charset;
use crate::charset::CharacterSet;
use crate::charset::GraphicSetSlot;
use crate::drcs::DrcsStore;
use crate::parser::ParsedEscAction;
use crate::parser::Vt52EscAction;
use crate::parser::can_negotiate_c1;
use crate::parser::clamp_cursor_to_row_width;
use crate::parser::row_display_cols;
use crate::parser::status::erase_status_line;
use crate::parser::visible_cursor_column;
use crate::screen;
use crate::screen::grid;
use crate::screen::palette_sync::sync_screen_erase_defaults;
use crate::screen::scroll;
use crate::screen::scroll::ScrollRegion;

fn parse_vt52_esc(byte: u8) -> Option<ParsedEscAction> {
    let action = match byte {
        b'A' => Vt52EscAction::CursorUp,
        b'B' => Vt52EscAction::CursorDown,
        b'C' => Vt52EscAction::CursorRight,
        b'D' => Vt52EscAction::CursorLeft,
        b'F' => Vt52EscAction::EnterDecSpecialGraphics,
        b'G' => Vt52EscAction::ExitDecSpecialGraphics,
        b'H' => Vt52EscAction::CursorHome,
        b'I' => Vt52EscAction::ReverseIndex,
        b'J' => Vt52EscAction::EraseToEndOfScreen,
        b'K' => Vt52EscAction::EraseToEndOfLine,
        b'Y' => Vt52EscAction::DirectCursorAddressStart,
        b'Z' => Vt52EscAction::Identify,
        b'<' => Vt52EscAction::ExitVt52Mode,
        _ => return None,
    };
    Some(ParsedEscAction::Vt52(action))
}

fn parse_space_esc(
    modes: &TerminalModes,
    byte: u8,
) -> ParsedEscAction {
    match byte {
        b'F' if can_negotiate_c1(modes) => ParsedEscAction::UseSevenBitC1Controls,
        b'G' if can_negotiate_c1(modes) => ParsedEscAction::UseEightBitC1Controls,
        _ => ParsedEscAction::Unsupported,
    }
}

fn parse_hash_esc(byte: u8) -> ParsedEscAction {
    match byte {
        b'8' => ParsedEscAction::ScreenAlignmentTest,
        b'3' => ParsedEscAction::SetDoubleHeightTopLine,
        b'4' => ParsedEscAction::SetDoubleHeightBottomLine,
        b'5' => ParsedEscAction::SetSingleWidthLine,
        b'6' => ParsedEscAction::SetDoubleWidthLine,
        _ => ParsedEscAction::Unsupported,
    }
}

fn parse_plain_esc(byte: u8) -> ParsedEscAction {
    match byte {
        b'c' => ParsedEscAction::HardReset,
        b'7' => ParsedEscAction::SaveCursor,
        b'8' => ParsedEscAction::RestoreCursor,
        b'D' => ParsedEscAction::Index,
        b'E' => ParsedEscAction::NextLine,
        b'H' => ParsedEscAction::SetTabStop,
        b'M' => ParsedEscAction::ReverseIndex,
        b'=' => ParsedEscAction::EnableApplicationKeypad,
        b'>' => ParsedEscAction::DisableApplicationKeypad,
        b'N' => ParsedEscAction::SingleShiftG2,
        b'O' => ParsedEscAction::SingleShiftG3,
        b'n' => ParsedEscAction::LockingShiftG2ToGl,
        b'o' => ParsedEscAction::LockingShiftG3ToGl,
        b'~' => ParsedEscAction::LockingShiftG1ToGr,
        b'}' => ParsedEscAction::LockingShiftG2ToGr,
        b'|' => ParsedEscAction::LockingShiftG3ToGr,
        b'6' => ParsedEscAction::BackIndex,
        b'9' => ParsedEscAction::ForwardIndex,
        _ => ParsedEscAction::Unsupported,
    }
}

fn parse_charset_esc(
    drcs: &DrcsStore,
    intermediates: &[u8],
    byte: u8,
) -> ParsedEscAction {
    charset::parse_designation(drcs, intermediates, byte)
        .map_or(ParsedEscAction::Unsupported, |(slot, charset)| {
            ParsedEscAction::DesignateCharset { slot, charset }
        })
}

pub(crate) fn esc_parse(
    modes: &TerminalModes,
    drcs: &DrcsStore,
    intermediates: &[u8],
    byte: u8,
) -> ParsedEscAction {
    if intermediates.is_empty()
        && modes.vt52_mode
        && let Some(action) = parse_vt52_esc(byte)
    {
        return action;
    }

    match intermediates {
        b" " => parse_space_esc(modes, byte),
        b"#" => parse_hash_esc(byte),
        b"" => parse_plain_esc(byte),
        _ => parse_charset_esc(drcs, intermediates, byte),
    }
}

fn apply_vt52_esc(
    action: Vt52EscAction,
    screen: &mut Screen,
    viewport: &Viewport,
    modes: &mut TerminalModes,
    pending_output: &mut Vec<u8>,
    vt52_cursor_addr: &mut crate::Vt52CursorAddr,
) {
    let view = screen::screen_viewport(screen, viewport);
    let viewport = &view;
    match action {
        Vt52EscAction::CursorRight | Vt52EscAction::CursorLeft => {
            cancel_cursor_wrap(screen, viewport);
        }
        _ => clamp_cursor_to_row_width(screen, viewport),
    }
    match action {
        Vt52EscAction::CursorUp => {
            screen.cursor.row = screen.cursor.row.saturating_sub(1);
            clamp_cursor_to_row_width(screen, viewport);
        }
        Vt52EscAction::CursorDown if screen.cursor.row + 1 < viewport.rows => {
            screen.cursor.row += 1;
            clamp_cursor_to_row_width(screen, viewport);
        }
        Vt52EscAction::CursorDown => {}
        Vt52EscAction::CursorRight | Vt52EscAction::CursorLeft => {
            let col = screen.cursor.col;
            screen.cursor.col = if matches!(action, Vt52EscAction::CursorLeft) {
                col.saturating_sub(1)
            } else {
                (col + 1).min(row_display_cols(screen, viewport, screen.cursor.row) - 1)
            };
            if screen.cursor.col == screen.right_margin + 1 {
                // This is a real column outside the margin.
                screen.last_char = None;
            }
        }
        Vt52EscAction::EnterDecSpecialGraphics => {
            screen
                .charset
                .designate(GraphicSetSlot::G0, CharacterSet::DecSpecialGraphics);
        }
        Vt52EscAction::ExitDecSpecialGraphics => {
            screen
                .charset
                .designate(GraphicSetSlot::G0, CharacterSet::Ascii);
        }
        Vt52EscAction::CursorHome => {
            screen.cursor.row = 0;
            screen.cursor.col = 0;
        }
        Vt52EscAction::ReverseIndex => {
            if screen.cursor.row == screen.scroll_top {
                let region = ScrollRegion::Rows {
                    top: screen.scroll_top,
                    bottom: screen.scroll_bottom,
                };
                scroll::scroll_down(screen, viewport, region, 1);
            } else if screen.cursor.row > 0 {
                screen.cursor.row -= 1;
                clamp_cursor_to_row_width(screen, viewport);
            }
        }
        Vt52EscAction::EraseToEndOfScreen => {
            grid::erase_in_display(
                &mut screen.grid,
                &screen.cursor,
                viewport,
                &mut screen.images,
                0,
            );
        }
        Vt52EscAction::EraseToEndOfLine => {
            grid::erase_in_line(
                &mut screen.grid,
                &screen.cursor,
                viewport,
                &mut screen.images,
                0,
            );
        }
        Vt52EscAction::DirectCursorAddressStart => {
            *vt52_cursor_addr = crate::Vt52CursorAddr::AwaitingRow;
        }
        Vt52EscAction::Identify => {
            pending_output.extend_from_slice(b"\x1b/Z");
        }
        Vt52EscAction::ExitVt52Mode => {
            modes.vt52_mode = false;
        }
    }
}

fn apply_screen_alignment_test(
    screen: &mut Screen,
    viewport: &Viewport,
    palette: &ColorPalette,
) {
    let viewport = screen::screen_viewport(screen, viewport);
    let first_visible = screen.grid.ensure_viewport_rows(&viewport);
    let end = first_visible + viewport.rows as usize;
    let e_cell = SmolStr::new_inline("E");
    let fg = palette.fg;
    let bg = palette.bg;
    grid::sized::erase_split_at(&mut screen.grid, first_visible);
    grid::sized::erase_split_at(&mut screen.grid, end);
    screen.grid.clear_predecessor_wrap(first_visible);
    for local in first_visible..end {
        screen.grid.track_selection_row(local);
        let row = &mut screen.grid.rows[local];
        row.clear(fg, bg);
        row.wrapped = false;
        row.wrap_end = None;
        row.line_attr = LineAttr::Normal;
        for cell in row.cells.iter_mut() {
            *cell = e_cell.clone();
        }
        row.fg.fill(fg);
        row.bg.fill(bg);
    }
    screen.scroll_top = 0;
    screen.scroll_bottom = viewport.rows.saturating_sub(1);
    screen.left_margin = 0;
    screen.right_margin = viewport.cols.saturating_sub(1);
    screen.origin_mode = false;
    screen.cursor.row = 0;
    screen.cursor.col = 0;
}

fn apply_esc_line_attr(
    screen: &mut Screen,
    viewport: &Viewport,
    line_attr: LineAttr,
) {
    screen::ensure_cursor_row_exists(screen, viewport);
    let abs_row = screen::active_row_index(screen, viewport);
    if line_attr != LineAttr::Normal && abs_row < screen.grid.rows.len() {
        grid::sized::erase_intersecting(&mut screen.grid, abs_row, 0..usize::MAX, false);
    }
    screen.grid.track_selection_row(abs_row);
    if let Some(row) = screen.grid.rows.get_mut(abs_row) {
        if row.line_attr == LineAttr::Normal && line_attr != LineAttr::Normal {
            let end = line_attr.display_cols(viewport.cols) as usize;
            row.clear_range_styled(
                end..row.len() as usize,
                screen.grid.default_fg,
                screen.grid.default_fg_source,
                screen.grid.default_bg,
                screen.grid.default_bg_source,
            );
            row.wrap_end = row.wrapped.then_some(row.wrap_end.unwrap_or(end).min(end));
        }
        row.line_attr = line_attr;
        clamp_cursor_to_row_width(screen, viewport);
    }
}

fn apply_esc_index(
    screen: &mut Screen,
    screen_view: &Viewport,
    preserve_top_origin_scrollback: bool,
) {
    super::text::advance_line(screen, screen_view, preserve_top_origin_scrollback);
}

fn cancel_cursor_wrap(
    screen: &mut Screen,
    viewport: &Viewport,
) {
    screen::ensure_cursor_row_exists(screen, viewport);
    screen.cursor.col = visible_cursor_column(screen, viewport);
}

fn apply_esc_next_line(
    screen: &mut Screen,
    screen_view: &Viewport,
    preserve_top_origin_scrollback: bool,
) {
    super::text::execute_with_scrollback_policy(
        screen,
        screen_view,
        b'\n',
        &mut false,
        true,
        preserve_top_origin_scrollback,
    );
    clamp_cursor_to_row_width(screen, screen_view);
}

fn apply_esc_reverse_index(
    screen: &mut Screen,
    screen_view: &Viewport,
) {
    if screen.cursor.row == screen.scroll_top {
        if !screen::cursor_within_horizontal_margins(screen) {
            return;
        }
        let region = scroll::margin_scroll_region(screen, screen_view);
        scroll::scroll_down(screen, screen_view, region, 1);
    } else if screen.cursor.row > 0 {
        screen.cursor.row -= 1;
        clamp_cursor_to_row_width(screen, screen_view);
    }
}

fn apply_esc_back_index(
    screen: &mut Screen,
    screen_view: &Viewport,
) {
    if screen.cursor.col == screen.left_margin
        && (screen.scroll_top..=screen.scroll_bottom).contains(&screen.cursor.row)
    {
        grid::scroll_right(
            &mut screen.grid,
            screen_view,
            &mut screen.images,
            screen.scroll_top,
            screen.scroll_bottom,
            screen.left_margin..screen.right_margin + 1,
            1,
        );
    } else {
        screen.cursor.col = screen.cursor.col.saturating_sub(1);
        if screen.cursor.col == screen.right_margin + 1 {
            // The cursor moved to a real column outside the margin.
            screen.last_char = None;
        }
    }
}

fn apply_esc_forward_index(
    screen: &mut Screen,
    screen_view: &Viewport,
) {
    let line_right = row_display_cols(screen, screen_view, screen.cursor.row) - 1;
    let right = screen.right_margin.min(line_right);
    if screen.cursor.col == right
        && right >= screen.left_margin
        && (screen.scroll_top..=screen.scroll_bottom).contains(&screen.cursor.row)
    {
        grid::scroll_left(
            &mut screen.grid,
            screen_view,
            &mut screen.images,
            screen.scroll_top,
            screen.scroll_bottom,
            screen.left_margin..screen.right_margin + 1,
            1,
        );
    } else if screen.cursor.col < line_right {
        if screen.cursor.col == screen.right_margin {
            // The next column is a real position outside the margin.
            screen.last_char = None;
        }
        screen.cursor.col += 1;
    }
}

pub(crate) fn esc_apply(
    action: ParsedEscAction,
    screen: &mut Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
    modes: &mut TerminalModes,
    palette: &ColorPalette,
    dec_color: &DecColorState,
    pending_output: &mut Vec<u8>,
    vt52_cursor_addr: &mut crate::Vt52CursorAddr,
) {
    if screen::status_line_selected(screen) && apply_status_esc(screen, &action) {
        return;
    }
    match action {
        ParsedEscAction::Unsupported => {}
        ParsedEscAction::Vt52(action) => {
            apply_vt52_esc(
                action,
                screen,
                viewport,
                modes,
                pending_output,
                vt52_cursor_addr,
            );
        }
        ParsedEscAction::UseSevenBitC1Controls => {
            modes.c1_mode = C1Mode::SevenBit;
        }
        ParsedEscAction::UseEightBitC1Controls => {
            modes.c1_mode = C1Mode::EightBit;
        }
        ParsedEscAction::DesignateCharset { slot, charset } => {
            screen.charset.designate(slot, charset);
        }
        ParsedEscAction::ScreenAlignmentTest => {
            apply_screen_alignment_test(screen, viewport, palette);
        }
        ParsedEscAction::SetDoubleHeightTopLine => {
            apply_esc_line_attr(screen, viewport, LineAttr::DoubleHeightTop);
        }
        ParsedEscAction::SetDoubleHeightBottomLine => {
            apply_esc_line_attr(screen, viewport, LineAttr::DoubleHeightBottom);
        }
        ParsedEscAction::SetSingleWidthLine => {
            apply_esc_line_attr(screen, viewport, LineAttr::Normal);
        }
        ParsedEscAction::SetDoubleWidthLine => {
            apply_esc_line_attr(screen, viewport, LineAttr::DoubleWidth);
        }
        ParsedEscAction::HardReset => unreachable!("reset handled by control state"),
        ParsedEscAction::SaveCursor => {
            screen::save_cursor_slot(screen);
        }
        ParsedEscAction::RestoreCursor => {
            let screen_view = screen::screen_viewport(screen, viewport);
            screen::restore_cursor_slot(screen, &screen_view, palette);
            sync_screen_erase_defaults(screen, dec_color);
        }
        ParsedEscAction::Index => {
            cancel_cursor_wrap(screen, viewport);
            let screen_view = screen::screen_viewport(screen, viewport);
            apply_esc_index(screen, &screen_view, !on_alt_screen);
        }
        ParsedEscAction::NextLine => {
            let screen_view = screen::screen_viewport(screen, viewport);
            apply_esc_next_line(screen, &screen_view, !on_alt_screen);
        }
        ParsedEscAction::SetTabStop => {
            let col = visible_cursor_column(screen, viewport) as usize;
            if col < screen.tab_stops.len() {
                screen.tab_stops[col] = true;
            }
        }
        ParsedEscAction::ReverseIndex => {
            cancel_cursor_wrap(screen, viewport);
            let screen_view = screen::screen_viewport(screen, viewport);
            apply_esc_reverse_index(screen, &screen_view);
        }
        ParsedEscAction::EnableApplicationKeypad => {
            screen.app_keypad = true;
        }
        ParsedEscAction::DisableApplicationKeypad => {
            screen.app_keypad = false;
        }
        ParsedEscAction::SingleShiftG2 => {
            screen.charset.single_shift = Some(GraphicSetSlot::G2);
        }
        ParsedEscAction::SingleShiftG3 => {
            screen.charset.single_shift = Some(GraphicSetSlot::G3);
        }
        ParsedEscAction::LockingShiftG2ToGl => {
            screen.charset.set_gl(GraphicSetSlot::G2);
        }
        ParsedEscAction::LockingShiftG3ToGl => {
            screen.charset.set_gl(GraphicSetSlot::G3);
        }
        ParsedEscAction::LockingShiftG1ToGr => {
            screen.charset.set_gr(GraphicSetSlot::G1);
        }
        ParsedEscAction::LockingShiftG2ToGr => {
            screen.charset.set_gr(GraphicSetSlot::G2);
        }
        ParsedEscAction::LockingShiftG3ToGr => {
            screen.charset.set_gr(GraphicSetSlot::G3);
        }
        ParsedEscAction::BackIndex => {
            cancel_cursor_wrap(screen, viewport);
            let screen_view = screen::screen_viewport(screen, viewport);
            apply_esc_back_index(screen, &screen_view);
        }
        ParsedEscAction::ForwardIndex => {
            cancel_cursor_wrap(screen, viewport);
            let screen_view = screen::screen_viewport(screen, viewport);
            apply_esc_forward_index(screen, &screen_view);
        }
    }
}

fn apply_status_esc(
    screen: &mut Screen,
    action: &ParsedEscAction,
) -> bool {
    match action {
        ParsedEscAction::SetTabStop => {
            let Some(status) = screen.status_line.as_ref() else {
                return true;
            };
            let col = status.cursor.col.min(status.row.len().saturating_sub(1));
            if let Some(stop) = screen.tab_stops.get_mut(col as usize) {
                *stop = true;
            }
            true
        }
        ParsedEscAction::SaveCursor
        | ParsedEscAction::RestoreCursor
        | ParsedEscAction::Index
        | ParsedEscAction::NextLine
        | ParsedEscAction::ReverseIndex
        | ParsedEscAction::BackIndex
        | ParsedEscAction::ForwardIndex
        | ParsedEscAction::ScreenAlignmentTest
        | ParsedEscAction::SetDoubleHeightTopLine
        | ParsedEscAction::SetDoubleHeightBottomLine
        | ParsedEscAction::SetDoubleWidthLine
        | ParsedEscAction::SetSingleWidthLine
        | ParsedEscAction::Vt52(
            Vt52EscAction::CursorUp
            | Vt52EscAction::CursorDown
            | Vt52EscAction::CursorRight
            | Vt52EscAction::CursorLeft
            | Vt52EscAction::CursorHome
            | Vt52EscAction::ReverseIndex
            | Vt52EscAction::EraseToEndOfScreen
            | Vt52EscAction::EraseToEndOfLine,
        ) => {
            if let Some(status) = screen.status_line.as_mut() {
                let last_col = status.row.len().saturating_sub(1);
                match action {
                    ParsedEscAction::SaveCursor => status.saved_cursor = Some(status.cursor),
                    ParsedEscAction::RestoreCursor => {
                        if let Some(cursor) = status.saved_cursor {
                            status.cursor = cursor;
                            status.cursor.col = cursor.col.min(last_col);
                        }
                    }
                    ParsedEscAction::NextLine
                    | ParsedEscAction::Vt52(Vt52EscAction::CursorHome) => {
                        status.cursor.col = 0;
                    }
                    ParsedEscAction::BackIndex
                    | ParsedEscAction::Vt52(Vt52EscAction::CursorLeft) => {
                        status.cursor.col = status.cursor.col.min(last_col).saturating_sub(1);
                    }
                    ParsedEscAction::ForwardIndex
                    | ParsedEscAction::Vt52(Vt52EscAction::CursorRight) => {
                        status.cursor.col = (status.cursor.col + 1).min(last_col);
                    }
                    ParsedEscAction::Vt52(
                        Vt52EscAction::EraseToEndOfScreen | Vt52EscAction::EraseToEndOfLine,
                    ) => {
                        erase_status_line(status, 0, false);
                    }
                    _ => {}
                }
                status.last_char = None;
            }
            true
        }
        _ => false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::test_support::*;

    #[test]
    fn esc_parse_maps_hard_reset_semantically() {
        let modes = TerminalModes::new();
        assert!(matches!(
            parse_esc_action(b"\x1bc", &modes),
            ParsedEscAction::HardReset
        ));
    }

    #[test]
    fn esc_parse_maps_hash_intermediate_semantically() {
        let modes = TerminalModes::new();
        assert!(matches!(
            parse_esc_action(b"\x1b#8", &modes),
            ParsedEscAction::ScreenAlignmentTest
        ));
    }

    #[test]
    fn esc_parse_maps_charset_designation_semantically() {
        let modes = TerminalModes::new();
        assert!(matches!(
            parse_esc_action(b"\x1b(0", &modes),
            ParsedEscAction::DesignateCharset {
                slot: GraphicSetSlot::G0,
                charset: CharacterSet::DecSpecialGraphics
            }
        ));
    }

    #[test]
    fn esc_parse_resolves_soft_charset_designations_semantically() {
        let modes = TerminalModes::new();
        let mut drcs = DrcsStore::default();
        drcs.define(
            &[0, 0, 0, 0, 0, 0, 0, 0],
            b"@?",
            crate::TerminalLimits::default(),
        );
        assert!(matches!(
            parse_esc_action_with(b"\x1b(@", &modes, &drcs),
            ParsedEscAction::DesignateCharset {
                slot: GraphicSetSlot::G0,
                charset: CharacterSet::Drcs(0, crate::drcs::CharsetSize::Cs94)
            }
        ));
    }

    #[test]
    fn scs_prefers_downloaded_charsets_with_the_requested_size() {
        let mut term = setup_term();
        term.process(b"\x1bP1;3;1;6;0;2;16;0{A~\x1b\\");
        term.process(b"\x1b(A#"); // 94-character A replaces British.
        term.process(b"\x1b.A\x1bn#"); // 96-character A is still Latin-1.
        term.process(b"\x1bP2;3;1;6;0;2;16;1{A~\x1b\\");
        term.process(b"\x1b.A#\x1b(A\x0f#"); // Each size now uses its own download.
        let actual = &term.visible_row(0).cells()[..4];
        let soft94 = font41::encode_drcs_cell(2).unwrap();
        let soft96 = font41::encode_drcs_cell(font41::DRCS_GLYPHS_PER_SET + 3).unwrap();
        assert_eq!(actual, [soft94.clone(), "\u{00a3}".into(), soft96, soft94]);
    }

    #[test]
    fn esc_parse_maps_vt52_sequences_using_mode_state() {
        let mut modes = TerminalModes::new();
        modes.vt52_mode = true;
        assert!(matches!(
            parse_esc_action(b"\x1bH", &modes),
            ParsedEscAction::Vt52(Vt52EscAction::CursorHome)
        ));
    }

    // -- esc_dispatch ------------------------------------------------------

    #[test]
    fn hts_preserves_pending_wrap() {
        let mut term = crate::test_support::TestTerm::new(5, 3, 100, 16, 8);
        term.process(b"\x1b[3gABCDE\x1bHX");

        assert!(term.active.tab_stops[4]);
        assert_eq!(term.row_text(0), "ABCDE");
        assert_eq!(term.cell_char(1, 0), 'X');
    }

    #[test]
    fn decaln_keeps_replaced_rows_separate_from_scrollback() {
        let mut term = crate::test_support::TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"abcde\r\n\x1b#8");
        assert_eq!(term.row_text(0), "EEEE");
        assert_eq!(term.row_text(1), "EEEE");

        term.resize(8, 2);
        assert_eq!(term.grid_row(0).cells().concat().trim_end(), "abcd");
        assert_eq!(term.grid_row(1).cells().concat().trim_end(), "EEEE");
    }

    #[test]
    fn index_scroll_does_not_join_new_text_to_a_fixed_footer() {
        use crate::selection::SelectionMode;
        use crate::selection::extend_selection;
        use crate::selection::selection_text;
        use crate::selection::start_selection;

        let mut term = crate::test_support::TestTerm::new(4, 4, 100, 16, 8);
        term.process(b"\x1b[3;1HABCDE\x1b[2;3r\x1b[3;1H\x1bDXYZ");

        for width in [4, 8] {
            term.resize(width, 4);
            let start =
                start_selection(&term.active, &term.viewport, 0, 1, SelectionMode::Char).unwrap();
            let selection = extend_selection(&start, &term.active, &term.viewport, 0, 3);
            assert_eq!(
                selection_text(selection.as_ref(), &term.active).as_deref(),
                Some("ABCD\nXYZ\nE"),
            );
        }
    }

    #[test]
    fn set_tab_stop_at_pending_status_line_wrap_uses_last_visible_column() {
        let mut term = crate::test_support::TestTerm::new(5, 3, 100, 16, 8);
        term.process(b"\x1b[3g\x1b[2$~\x1b[1$}ABCDE\x1bH\x1b[2$w");
        assert_eq!(term.take_pending_output(), b"\x1bP2$u5\x1b\\");
    }

    #[test]
    fn esc_m_at_scroll_top_scrolls_down() {
        let mut term = setup_term();
        term.process(b"top\nmid\nbot");
        // Cursor is at scroll_top (row 0) after moving back there.
        term.process(b"\x1b[H");
        term.process(b"\x1bM");
        // After scroll-down, the old top row shifts down one and row 0 blanks.
        assert_eq!(term.row_text(0).trim(), "");
        assert_eq!(term.row_text(1).trim_end(), "top");
    }

    #[test]
    fn esc_m_above_scroll_top_moves_cursor_up() {
        let mut term = setup_term();
        term.active.cursor.row = 2;
        term.process(b"\x1bM");
        assert_eq!(term.cursor_row(), 1);
    }

    #[test]
    fn esc_m_at_row_zero_outside_region_is_noop() {
        // scroll_top defaults to 0, so row 0 triggers scroll_down_in_region
        // above. Force a non-zero scroll_top to exercise the cursor.row > 0
        // branch at exactly row 0 of the viewport.
        let mut term = setup_term();
        term.process(b"\x1b[2;4r"); // scroll_top = 1
        term.active.cursor.row = 0;
        term.process(b"\x1bM");
        assert_eq!(term.cursor_row(), 0);
    }

    #[test]
    fn esc_scs_designator_is_ignored() {
        let mut term = setup_term();
        term.active.cursor.row = 2;
        term.active.cursor.col = 3;
        // ESC ( B designates US-ASCII as G0. Parser should no-op without
        // dropping state or panicking on the `B` byte (which would otherwise
        // land in the unknown-byte arm).
        term.process(b"\x1b(B");
        assert_eq!(term.cursor_row(), 2);
        assert_eq!(term.cursor_col(), 3);
    }

    #[test]
    fn esc_keypad_modes_set_app_keypad() {
        let mut term = setup_term();
        assert!(!term.active.app_keypad);
        term.process(b"\x1b=");
        assert!(term.active.app_keypad);
        term.process(b"\x1b>");
        assert!(!term.active.app_keypad);
        // Cursor must not be affected.
        assert_eq!(term.cursor_row(), 0);
        assert_eq!(term.cursor_col(), 0);
    }

    #[test]
    fn reverse_index_clamps_to_the_destination_line_width() {
        for line_size in *b"346" {
            for reverse_index in [b"\x1bM".as_slice(), b"\x1b G\x8d", b"\x1b[?2l\x1bI"] {
                let mut term = setup_term();
                let mut input = b"\x1b[2;3r\x1b[2;1H\x1b#".to_vec();
                input.push(line_size);
                input.extend_from_slice(b"\x1b[3;9H");
                input.extend_from_slice(reverse_index);
                term.process(&input);
                assert_eq!(term.cursor(), (1, 4));
            }
        }
    }

    #[test]
    fn reverse_index_scrolls_double_width_lines_only_inside_the_region() {
        let mut term = setup_term();
        term.process(b"A\r\n\x1b#6B\r\nC\r\nD\x1b[2;3r\x1b[2;5H\x1bM");
        assert_eq!(term.cursor(), (1, 4));
        assert_eq!(term.row_text(0).trim_end(), "A");
        assert!(term.row_text(1).trim_end().is_empty());
        assert_eq!(term.row_text(2).trim_end(), "B");
        assert_eq!(term.row_text(3).trim_end(), "D");
        assert_eq!(row_display_cols(&term.active, &term.viewport, 1), TEST_COLS);
        assert_eq!(
            row_display_cols(&term.active, &term.viewport, 2),
            TEST_COLS / 2
        );
    }

    #[test]
    fn reverse_index_cancels_pending_wrap_on_normal_width_lines() {
        let mut term = setup_term();
        term.process(b"\x1b[2;1H0123456789");
        assert_eq!(term.cursor_col(), TEST_COLS);
        term.process(b"\x1bM");
        assert_eq!(term.cursor(), (0, TEST_COLS - 1));
        term.process(b"X");
        assert_eq!(term.row_text(0), "         X");
        assert_eq!(term.row_text(1), "0123456789");
    }

    #[test]
    fn index_and_reverse_index_cancel_pending_wrap_at_the_side_margin() {
        for (control, dest_row) in [(b"\x1bD", 2), (b"\x1bM", 0)] {
            for (start, col) in [(b"\x1b[2;6HX".as_slice(), 5), (b"\x1b[2;7H", 6)] {
                let mut term = setup_term();
                term.process(b"\x1b[?69h\x1b[3;6s");
                term.process(start);
                term.process(control);
                assert_eq!(term.cursor(), (dest_row, col), "{control:?}");

                term.process(b"Y");
                assert_eq!(term.cell_char(dest_row, col), 'Y');
            }
        }
    }

    #[test]
    fn back_index_from_outside_the_margin_does_not_start_pending_wrap() {
        let mut term = setup_term();
        term.process(b"\x1b[?69h\x1b[3;6s\x1b[1;7HX\x1b6Y");
        assert_eq!(term.row_text(0), "      Y   ");
        assert_eq!(term.cursor(), (0, 7));
    }

    #[test]
    fn hts_uses_the_visible_column_when_wrap_is_pending_at_a_side_margin() {
        let mut term = setup_term();
        term.process(b"\x1b[3g\x1b[?69h\x1b[3;6s\x1b[1;6HX\x1bH");
        term.process(b"\x1b[?69l\x1b[H\tY");
        assert_eq!(term.cell_char(0, 5), 'Y');
    }

    #[test]
    fn horizontal_index_scrolls_only_at_an_edge_of_the_margin_rectangle() {
        use crate::test_support::TestTerm;

        for (index, outside_row, outside_col, inside, margin, shifted_row, shifted_next) in [
            (
                b"\x1b6",
                b"\x1b[1;2H",
                0,
                b"\x1b[2;3H",
                b"\x1b[2;2H".as_slice(),
                "a bcdf",
                "0 1235",
            ),
            (
                b"\x1b9",
                b"\x1b[1;5H",
                5,
                b"\x1b[2;4H",
                b"\x1b[2;5He",
                "acde f",
                "0234 5",
            ),
        ] {
            let mut term = TestTerm::new(6, 4, 0, 16, 8);
            term.process(b"ABCDEF\r\nabcdef\r\n012345\r\nUVWXYZ");
            term.process(b"\x1b[2;3r\x1b[?69h\x1b[2;5s");
            term.process(outside_row);
            term.process(index);
            assert_eq!(term.cursor(), (0, outside_col));
            let border_columns = if index == b"\x1b6" { [0, 4] } else { [1, 5] };
            for (border, col) in [b"\x1b[2;1H", b"\x1b[2;6H"].into_iter().zip(border_columns) {
                term.process(border);
                term.process(index);
                assert_eq!(term.cursor(), (1, col));
                assert_eq!(term.row_text(1), "abcdef");
            }
            term.process(inside);
            term.process(index);
            let margin_col = if index == b"\x1b6" { 1 } else { 4 };
            assert_eq!(term.cursor(), (1, margin_col));
            assert_eq!(term.row_text(1), "abcdef");
            term.process(margin);
            term.process(index);
            assert_eq!(term.cursor(), (1, margin_col));
            assert_eq!(term.row_text(0), "ABCDEF");
            assert_eq!(term.row_text(1), shifted_row);
            assert_eq!(term.row_text(2), shifted_next);
            assert_eq!(term.row_text(3), "UVWXYZ");
        }
    }

    // -- DEC Special Graphics (SCS) ------------------------------------------

    #[test]
    fn scs_g0_drawing_translates_box_chars() {
        let mut term = setup_term();
        // ESC ( 0 designates DEC drawing into G0, then print box-drawing bytes.
        // 0x6C = ┌, 0x71 = ─, 0x6B = ┐
        term.process(b"\x1b(0\x6c\x71\x6b");
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{250C}"); // ┌
        assert_eq!(row.cells[1].as_str(), "\u{2500}"); // ─
        assert_eq!(row.cells[2].as_str(), "\u{2510}"); // ┐
    }

    #[test]
    fn scs_g0_ascii_restores_normal() {
        let mut term = setup_term();
        // Enable drawing, write a box char, then switch back to ASCII.
        term.process(b"\x1b(0\x6c\x1b(B\x6c");
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{250C}"); // ┌
        assert_eq!(row.cells[1].as_str(), "l"); // plain ASCII
    }

    #[test]
    fn scs_drawing_does_not_translate_below_0x60() {
        let mut term = setup_term();
        // In drawing mode, bytes below 0x60 should pass through as ASCII.
        term.process(b"\x1b(0ABC");
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "A");
        assert_eq!(row.cells[1].as_str(), "B");
        assert_eq!(row.cells[2].as_str(), "C");
    }

    #[test]
    fn scs_so_si_switch_between_g0_g1() {
        let mut term = setup_term();
        // G0 = ASCII (default), G1 = drawing.
        // SO (0x0E) invokes G1, SI (0x0F) invokes G0.
        term.process(b"\x1b)0"); // G1 = drawing
        term.process(b"\x0E"); // SO → GL = G1
        term.process(b"\x6c"); // should translate
        term.process(b"\x0F"); // SI → GL = G0
        term.process(b"\x6c"); // should be plain ASCII
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{250C}"); // ┌
        assert_eq!(row.cells[1].as_str(), "l"); // plain
    }

    #[test]
    fn scs_decstr_resets_charset_state() {
        let mut term = setup_term();
        term.process(b"\x1b(0");
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G0),
            CharacterSet::DecSpecialGraphics
        );
        // DECSTR should reset charset state.
        term.process(b"\x1b[!p");
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G0),
            CharacterSet::Ascii
        );
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G1),
            CharacterSet::Ascii
        );
        assert_eq!(term.active.charset.gl_slot(), GraphicSetSlot::G0);
    }

    #[test]
    fn scs_ris_resets_charset_state() {
        let mut term = setup_term();
        term.process(b"\x1b(0\x1b)0\x0E");
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G0),
            CharacterSet::DecSpecialGraphics
        );
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G1),
            CharacterSet::DecSpecialGraphics
        );
        assert_eq!(term.active.charset.gl_slot(), GraphicSetSlot::G1);
        // RIS should reset everything.
        term.process(b"\x1bc");
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G0),
            CharacterSet::Ascii
        );
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G1),
            CharacterSet::Ascii
        );
        assert_eq!(term.active.charset.gl_slot(), GraphicSetSlot::G0);
    }

    #[test]
    fn scs_save_restore_cursor_preserves_charset() {
        let mut term = setup_term();
        // Enable drawing in G0, save cursor.
        term.process(b"\x1b(0\x1b7");
        // Switch back to ASCII.
        term.process(b"\x1b(B");
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G0),
            CharacterSet::Ascii
        );
        // Restore cursor - should bring back DEC drawing.
        term.process(b"\x1b8");
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G0),
            CharacterSet::DecSpecialGraphics
        );
    }

    #[test]
    fn scs_technical_charset_translates_math_symbols() {
        let mut term = setup_term();
        term.process(b"\x1b)>"); // G1 = DEC Technical
        term.process(b"\x0Eabc"); // SO -> GL = G1
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{03B1}");
        assert_eq!(row.cells[1].as_str(), "\u{03B2}");
        assert_eq!(row.cells[2].as_str(), "\u{03C7}");
    }

    #[test]
    fn scs_ls2_maps_g2_into_gl() {
        let mut term = setup_term();
        term.process(b"\x1b.A"); // G2 = ISO Latin-1 supplemental
        term.process(b"\x1bn!!"); // LS2 -> GL = G2
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{00A1}");
        assert_eq!(row.cells[1].as_str(), "\u{00A1}");
        assert_eq!(term.active.charset.gl_slot(), GraphicSetSlot::G2);
    }

    #[test]
    fn scs_single_shift_uses_g2_for_one_character() {
        let mut term = setup_term();
        term.process(b"\x1b.A\x1bN!!"); // G2 = ISO Latin-1 supplemental
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{00A1}");
        assert_eq!(row.cells[1].as_str(), "!");
    }

    #[test]
    fn scs_ls1r_leaves_utf8_text_unchanged() {
        let mut term = setup_term();
        term.process(b"\x1b)>\x1b~"); // G1 = DEC Technical, GR = G1
        term.process("á".as_bytes());
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{00E1}");
        assert_eq!(term.active.charset.gr_slot(), GraphicSetSlot::G1);
    }

    #[test]
    fn scs_ls2r_maps_g2_into_gr_for_raw_text() {
        let mut term = setup_term();
        term.process(b"\x1b%@\x1b.A\x1b-A\x1b~"); // G2 and GR (G1) use Latin-1.
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G2),
            CharacterSet::IsoLatin1Supplemental
        );
        assert_eq!(term.active.charset.gr_slot(), GraphicSetSlot::G1);
        term.process(b"\xa8\x1b*%5\xa8\x1b}\xa8");
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{00A8}");
        assert_eq!(row.cells[1].as_str(), "\u{00A8}");
        assert_eq!(row.cells[2].as_str(), "\u{00A4}");
        assert_eq!(term.active.charset.gr_slot(), GraphicSetSlot::G2);
    }

    #[test]
    fn docs_8bit_mode_routes_raw_high_bytes_through_gr() {
        let mut term = setup_term();
        term.process(b"\x1b%@\x1b)>\x1b~\xe1A"); // raw 0xE1 -> 0x61 in GR
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{03B1}");
        assert_eq!(row.cells[1].as_str(), "A");
    }

    #[test]
    fn scs_gr_translation_leaves_split_utf8_codepoint_unchanged() {
        let mut term = setup_term();

        // Two chunks so the UTF-8 codepoint is split across a PTY read
        // boundary, which is what this is actually testing.
        term.process(b"\x1b)>\x1b~\xc3");
        term.process(b"\xa1");

        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{00E1}");
    }

    #[test]
    fn scs_decnrcm_gates_nrc_translation() {
        let mut term = setup_term();
        term.process(b"\x1b(A#");
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "#");

        let mut term = setup_term();
        term.process(b"\x1b[?42h\x1b(A#");
        let row = term.visible_row(term.cursor_row());
        assert_eq!(row.cells[0].as_str(), "\u{00A3}");
    }

    #[test]
    fn decrqupss_reports_default_upss() {
        let mut term = setup_term();
        term.process(b"\x1b[&u");
        let out = term.take_pending_output();
        assert_eq!(out, b"\x1bP0!u%5\x1b\\");
    }

    #[test]
    fn scs_full_box_top_bottom() {
        // Simulate a typical box-drawing sequence: ┌──┐ on top, └──┘ on bottom.
        let mut term = setup_term();
        term.process(b"\x1b(0");
        term.process(b"\x6c\x71\x71\x6b"); // ┌──┐
        term.process(b"\r\n");
        term.process(b"\x6d\x71\x71\x6a"); // └──┘
        let top = term.row_text(0);
        assert!(top.starts_with("\u{250C}\u{2500}\u{2500}\u{2510}"));
        let bot = term.row_text(1);
        assert!(bot.starts_with("\u{2514}\u{2500}\u{2500}\u{2518}"));
    }

    // -- DECALN (ESC # 8) ---------------------------------------------------

    #[test]
    fn decaln_fills_screen_with_e() {
        let mut term = setup_term();
        term.process(b"hello");
        term.process(b"\x1b#8");
        let text = term.row_text(0);
        assert!(text.chars().all(|c| c == 'E'));
        let text2 = term.row_text(TEST_ROWS - 1);
        assert!(text2.chars().all(|c| c == 'E'));
    }

    // -- IND (ESC D) and NEL (ESC E) ----------------------------------------

    #[test]
    fn ind_moves_cursor_down() {
        let mut term = setup_term();
        term.active.cursor.col = 5;
        term.process(b"\x1bD");
        assert_eq!(term.cursor_row(), 1);
        assert_eq!(term.cursor_col(), 5); // col preserved
    }

    #[test]
    fn ind_at_scroll_bottom_scrolls_up() {
        let mut term = setup_term();
        term.active.cursor.row = term.active.scroll_bottom;
        let rows_before = term.active.grid.rows.len();
        term.process(b"\x1bD");
        assert_eq!(term.cursor_row(), term.active.scroll_bottom);
        assert!(term.active.grid.rows.len() > rows_before);
    }

    #[test]
    fn nel_moves_to_col_0_of_next_line() {
        let mut term = setup_term();
        term.active.cursor.col = 5;
        term.process(b"\x1bE");
        assert_eq!(term.cursor_row(), 1);
        assert_eq!(term.cursor_col(), 0);
    }

    #[test]
    fn nel_breaks_a_previous_soft_wrap_when_copying_rows() {
        use crate::selection::Selection;
        use crate::selection::SelectionMode;
        use crate::selection::SelectionPoint;
        use crate::selection::selection_text;
        use crate::test_support::TestTerm;

        for nel in [b"\x1bE".as_slice(), b"\x1b G\x85"] {
            let mut term = TestTerm::new(4, 3, 100, 16, 8);
            term.process(b"ABCDE\x1b[H1234");
            term.process(nel);
            term.process(b"XYZ");
            let anchor = SelectionPoint { row: 0, col: 0 };
            let selection = Selection {
                anchor,
                head: SelectionPoint { row: 1, col: 2 },
                mode: SelectionMode::Char,
                rendered: false,
                origin: anchor,
            };
            assert_eq!(
                selection_text(Some(&selection), term.active()).as_deref(),
                Some("1234\nXYZ")
            );
        }
    }

    /// Enter VT52 then exit via `ESC <`; DECRQM should see ANSI mode restored.
    #[test]
    fn vt52_enter_and_exit_via_esc_lt() {
        let mut term = setup_term();
        term.process(b"\x1b[?2l\x1b[?2h\x1bZ\x1b<\x1b[?2$p");
        let out = term.take_pending_output();
        assert_eq!(out, b"\x1b/Z\x1b[?2;1$y");
    }

    /// VT52 ESC A/B/C/D cursor movement.
    #[test]
    fn vt52_cursor_up() {
        let mut term = setup_term();
        // CUP to row 2, col 3 (1-based: 3;4), then VT52 ESC A.
        term.process(b"\x1b[3;4H\x1b[?2l\x1bA");
        assert_eq!(term.cursor(), (1, 3));
    }

    #[test]
    fn vt52_cursor_down() {
        let mut term = setup_term();
        // CUP to row 1, col 0, then VT52 ESC B.
        term.process(b"\x1b[2;1H\x1b[?2l\x1bB");
        assert_eq!(term.cursor(), (2, 0));
    }

    #[test]
    fn vt52_cursor_right() {
        let mut term = setup_term();
        term.process(b"\x1b[1;3H\x1b[?2l\x1bC");
        assert_eq!(term.cursor(), (0, 3));
    }

    #[test]
    fn vt52_cursor_left() {
        let mut term = setup_term();
        term.process(b"\x1b[1;5H\x1b[?2l\x1bD");
        assert_eq!(term.cursor(), (0, 3));
    }

    #[test]
    fn vt52_horizontal_movement_starts_at_the_visible_column() {
        for (start, movement, expected) in [
            (b"\x1b[1;6HX".as_slice(), b"\x1bD", "    yX    "),
            (b"\x1b[1;6HX", b"\x1bC", "     Xy   "),
            (b"\x1b[1;7H", b"\x1bD", "     y    "),
            (b"\x1b[1;7HX", b"\x1bD", "      y   "),
        ] {
            let mut term = setup_term();
            term.process(b"\x1b[?69h\x1b[3;6s");
            term.process(start);
            term.process(b"\x1b[?2l");
            term.process(movement);
            term.process(b"y");
            assert_eq!(term.row_text(0), expected);
        }
    }

    #[test]
    fn vt52_cursor_left_uses_the_full_width_wrap_position_outside_margins() {
        let mut term = crate::test_support::TestTerm::new(8, 4, 0, 16, 8);
        term.process(b"\x1b[?69h\x1b[3;7s\x1b[1;8HX\x1b[?2l\x1bDy");
        assert_eq!(term.row_text(0), "      yX");
    }

    /// VT52 cursor up at row 0 does not underflow.
    #[test]
    fn vt52_cursor_up_clamps_at_top() {
        let mut term = setup_term();
        // Already at row 0 (home). VT52 mode, ESC A.
        term.process(b"\x1b[?2l\x1bA");
        assert_eq!(term.cursor_row(), 0);
    }

    /// VT52 ESC H homes the cursor.
    #[test]
    fn vt52_cursor_home() {
        let mut term = setup_term();
        // CUP to row 3, col 6 (1-based), then VT52 ESC H.
        term.process(b"\x1b[3;6H\x1b[?2l\x1bH");
        assert_eq!(term.cursor(), (0, 0));
    }

    #[test]
    fn vt52_cursor_home_targets_the_selected_status_line() {
        use crate::test_support::TestTerm;

        let mut term = TestTerm::new(8, 4, 0, 16, 8);
        term.process(b"MAIN\x1b[2$~\x1b[1$}STATUS\x1b[?2l\x1bHx\x1b<\x1b[0$}");
        assert_eq!(term.cursor(), (0, 4));
        assert_eq!(term.row_text(0), "MAIN    ");
        let status = term.active.status_line.as_ref().unwrap();
        assert_eq!(status.row.cells().concat(), "xTATUS  ");
    }

    #[test]
    fn vt52_relative_cursor_motion_stays_in_the_selected_status_line() {
        use crate::test_support::TestTerm;

        let mut term = TestTerm::new(4, 4, 0, 16, 8);
        term.process(b"\x1b[2$~MAIN\x1b[3G\x1b[1$}ABCD\x1b[?2l\x1bD");
        term.process(b"x\x1bA\x1bB\x1bI\x1bCy\x1b<\x1b[0$}");
        assert_eq!(term.cursor(), (0, 2));
        assert_eq!(term.row_text(0), "MAIN");
        let status = term.active.status_line.as_ref().unwrap();
        assert_eq!(status.row.cells().concat(), "ABxy");
    }

    #[test]
    fn vt52_direct_cursor_address_split_then_text() {
        let mut term = setup_term();
        term.process(b"\x1b[?2l");
        // Split ESC from its command byte and the row byte from the column.
        term.process(b"\x1b");
        term.process(b"Y\"");
        term.process(b"$A");
        assert_eq!(term.cursor(), (2, 5));
        assert_eq!(term.row_text(2).trim_end(), "    A");
    }

    /// VT52 ESC Y where both position bytes arrive in the same PrintAscii run.
    #[test]
    fn vt52_direct_cursor_address_batched() {
        let mut term = setup_term();
        // Row 1 ('!'=0x21), col 3 ('#'=0x23).
        term.process(b"\x1b[?2l\x1bY!#");
        assert_eq!(term.cursor(), (1, 3));
    }

    /// Text after ESC Y position bytes is printed normally.
    #[test]
    fn vt52_direct_cursor_address_then_text() {
        let mut term = setup_term();
        // Row 0, col 0 (both 0x20 = space), then 'A'.
        term.process(b"\x1b[?2l\x1bY  A");
        assert_eq!(term.cursor(), (0, 1));
        assert_eq!(&term.row_text(0)[..1], "A");
    }

    #[test]
    fn vt52_direct_cursor_address_cancels_stale_wrap_at_an_interior_margin() {
        use crate::test_support::TestTerm;

        for position_and_text_in_one_batch in [true, false] {
            let mut term = TestTerm::new(8, 4, 0, 16, 8);
            term.process(b"\x1b[?69h\x1b[3;6s\x1b[1;6HX\x1b[?2l");
            if position_and_text_in_one_batch {
                term.process(b"\x1bY &y");
            } else {
                term.process(b"\x1bY &");
                term.process(b"y");
            }
            assert_eq!(term.cursor(), (0, 7));
            assert_eq!(term.row_text(0), "     Xy ");
        }
    }

    /// VT52 ESC J erases from cursor to end of screen (same as ED 0).
    #[test]
    fn vt52_erase_to_end_of_screen() {
        let mut term = setup_term();
        // Fill row 0 with 'a', row 1 with 'b', then enter VT52 at row 0
        // col 5 (via CUP before VT52 entry) and erase.
        term.process(b"aaaaaaaaaa\r\nbbbbbbbbbb\x1b[1;6H\x1b[?2l\x1bJ");
        let r0 = term.row_text(0);
        let r1 = term.row_text(1);
        assert_eq!(&r0[..5], "aaaaa", "text before cursor preserved");
        assert_eq!(r0[5..].trim(), "", "text from cursor erased");
        assert_eq!(r1.trim(), "", "row 1 cleared");
    }

    /// VT52 ESC K erases from cursor to end of line (same as EL 0).
    #[test]
    fn vt52_erase_to_end_of_line() {
        let mut term = setup_term();
        // Fill row 0, position at col 3, enter VT52, erase to EOL.
        term.process(b"aaaaaaaaaa\x1b[1;4H\x1b[?2l\x1bK");
        let r0 = term.row_text(0);
        assert_eq!(&r0[..3], "aaa");
        assert_eq!(r0[3..].trim(), "");
    }

    #[test]
    fn vt52_erases_from_the_cursor_to_the_end_of_the_selected_status_line() {
        use crate::test_support::TestTerm;

        for erase in [b"\x1bJ", b"\x1bK"] {
            let mut term = TestTerm::new(8, 4, 0, 16, 8);
            term.process(b"MAIN\r\nNEXT\x1b[2$~\x1b[1$}STATUS\x1b[3G\x1b[?2l");
            term.process(erase);
            term.process(b"\x1b<\x1b[0$}");
            assert_eq!(term.cursor(), (1, 4));
            assert_eq!(term.row_text(0), "MAIN    ");
            assert_eq!(term.row_text(1), "NEXT    ");
            let status = term.active.status_line.as_ref().unwrap();
            assert_eq!(status.row.cells().concat(), "ST      ");
        }
    }

    /// VT52 ESC F/G toggle DEC Special Graphics on G0.
    #[test]
    fn vt52_graphics_mode_on() {
        let mut term = setup_term();
        term.process(b"\x1b[?2l\x1bF");
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G0),
            CharacterSet::DecSpecialGraphics
        );
    }

    #[test]
    fn vt52_graphics_mode_off() {
        let mut term = setup_term();
        term.process(b"\x1b[?2l\x1bF");
        term.process(b"\x1bG");
        assert_eq!(
            term.active.charset.designated(GraphicSetSlot::G0),
            CharacterSet::Ascii
        );
    }

    /// VT52 ESC Z identify returns ESC / Z.
    #[test]
    fn vt52_identify() {
        let mut term = setup_term();
        term.process(b"\x1b[?2l\x1bZ");
        let out = term.take_pending_output();
        assert_eq!(out, b"\x1b/Z");
    }

    /// CSI sequences are silently dropped in VT52 mode.
    #[test]
    fn vt52_csi_suppressed() {
        let mut term = setup_term();
        // Position cursor at col 5 (1-based col 6), enter VT52, send CSI CUB.
        term.process(b"\x1b[1;6H\x1b[?2l\x1b[3D");
        // CSI cursor-back should have been dropped.
        assert_eq!(term.cursor_col(), 5, "cursor should not move in VT52 mode");
    }

    /// VT52 reverse index (ESC I) scrolls down at the top of the scroll region.
    #[test]
    fn vt52_reverse_index_scrolls() {
        let mut term = setup_term();
        // Fill row 0 with text, CUP to row 0, enter VT52, reverse index.
        term.process(b"line0\r\nline1\r\nline2\x1b[1;1H\x1b[?2l\x1bI");
        // Row 0 should now be blank (scrolled down).
        let r0 = term.row_text(0);
        assert_eq!(r0.trim(), "");
    }
}

use config41::ColorPalette;

use super::write::repeat_status_cell;
use super::write::status_delete_chars;
use super::write::status_erase_chars;
use super::write::status_line_mut;
use super::write::status_shift_chars;
use crate::Screen;
use crate::Viewport;
use crate::charset;
use crate::color::apply_sgr_groups;
use crate::parser::AsciiControlBytes;
use crate::parser::StatusLineCsiAction;
use crate::parser::next_tab_stop;
use crate::screen::StatusLine;

pub(crate) fn execute_status(
    screen: &mut Screen,
    byte: u8,
    bell_pending: &mut bool,
    newline_mode: bool,
) {
    let Ok(byte) = AsciiControlBytes::try_from(byte) else {
        return;
    };

    match byte {
        AsciiControlBytes::Nul => {}
        AsciiControlBytes::Bell => *bell_pending = true,
        AsciiControlBytes::Backspace => {
            if let Some(status) = status_line_mut(screen) {
                let last_col = status.row.len().saturating_sub(1);
                status.cursor.col = status.cursor.col.min(last_col).saturating_sub(1);
                status.last_char = None;
            }
        }
        AsciiControlBytes::HorizontalTab => {
            let tab_stops = screen.tab_stops.clone();
            if let Some(status) = status_line_mut(screen) {
                let cols = status.row.len().max(1);
                status.cursor.col = next_tab_stop(&tab_stops, status.cursor.col, cols);
                status.last_char = None;
            }
        }
        AsciiControlBytes::LineFeed
        | AsciiControlBytes::VerticalTab
        | AsciiControlBytes::FormFeed => {
            if newline_mode && let Some(status) = status_line_mut(screen) {
                status.cursor.col = 0;
                status.last_char = None;
            }
        }
        AsciiControlBytes::CarriageReturn => {
            if let Some(status) = status_line_mut(screen) {
                status.cursor.col = 0;
                status.last_char = None;
            }
        }
        AsciiControlBytes::ShiftOut => screen.charset.set_gl(charset::GraphicSetSlot::G1),
        AsciiControlBytes::ShiftIn => screen.charset.set_gl(charset::GraphicSetSlot::G0),
    }
}

pub(crate) fn apply_status_line_csi(
    screen: &mut Screen,
    viewport: &Viewport,
    palette: &mut ColorPalette,
    insert_mode: bool,
    grapheme_mode: bool,
    action: StatusLineCsiAction<'_>,
) {
    let Some(status) = status_line_mut(screen) else {
        return;
    };
    let cols = status.row.len().max(1);
    if matches!(
        action,
        StatusLineCsiAction::InsertChars { .. }
            | StatusLineCsiAction::DeleteChars { .. }
            | StatusLineCsiAction::EraseChars { .. }
    ) {
        status.cursor.col = status.cursor.col.min(cols - 1);
    }
    if !matches!(
        action,
        StatusLineCsiAction::SetGraphicsRendition { .. }
            | StatusLineCsiAction::RepeatLastChar { .. }
            | StatusLineCsiAction::EraseInLine { .. }
    ) {
        status.last_char = None;
    }
    let cursor = &mut status.cursor;

    match action {
        StatusLineCsiAction::SetGraphicsRendition { params } => {
            let mut palette = palette.clone();
            palette.fg = palette.status_line_fg();
            palette.bg = palette.status_line_bg();
            apply_sgr_groups(
                &mut status.fg,
                &mut status.fg_index,
                &mut status.bg,
                &mut status.bg_index,
                &mut status.attrs,
                &mut status.underline_color,
                &mut status.underline_index,
                params,
                &palette,
            );
        }
        StatusLineCsiAction::InsertChars { count } => {
            status_shift_chars(status, count as usize);
        }
        StatusLineCsiAction::HomeRow => {
            cursor.row = 0;
        }
        StatusLineCsiAction::CursorForward { count } => {
            cursor.col = (cursor.col + count as u32).min(cols - 1);
        }
        StatusLineCsiAction::CursorBackward { count } => {
            cursor.col = cursor.col.min(cols - 1).saturating_sub(count as u32);
        }
        StatusLineCsiAction::CursorHorizontalAbsolute { col } => {
            cursor.col = (col.max(1) as u32 - 1).min(cols - 1);
        }
        StatusLineCsiAction::CursorPosition { col } => {
            cursor.row = 0;
            cursor.col = (col.max(1) as u32 - 1).min(cols - 1);
        }
        StatusLineCsiAction::EraseInLine { mode } => {
            erase_status_line(status, mode, false);
        }
        StatusLineCsiAction::DeleteChars { count } => {
            status_delete_chars(status, count as usize);
        }
        StatusLineCsiAction::EraseChars { count } => {
            status_erase_chars(status, count as usize);
        }
        StatusLineCsiAction::RepeatLastChar { count } => {
            if let Some(last) = status.last_char.clone() {
                for _ in 0..count {
                    repeat_status_cell(screen, viewport, last.clone(), insert_mode, grapheme_mode);
                }
            }
        }
    }
}

pub(super) fn erase_status_line(
    status: &mut StatusLine,
    mode: u16,
    selective: bool,
) {
    let len = status.row.len().max(1);
    status.cursor.col = status.cursor.col.min(len - 1);
    status.last_char = None;
    let col = status.cursor.col as usize;
    let range = match mode {
        0 => col..len as usize,
        1 => 0..col + 1,
        2 => 0..len as usize,
        _ => return,
    };
    let row = &mut status.row;
    let (fg, fg_index, bg, bg_index) = (status.fg, status.fg_index, status.bg, status.bg_index);
    if selective {
        row.clear_range_selective_styled(range, fg, fg_index, bg, bg_index);
    } else if mode == 2 {
        row.clear_styled(fg, fg_index, bg, bg_index);
    } else {
        row.clear_range_styled(range, fg, fg_index, bg, bg_index);
    }
}

#[cfg(test)]
mod tests {
    use config41::default_bg;
    use config41::default_fg;

    use super::*;
    use crate::StatusDisplayKind;
    use crate::TerminalModes;
    use crate::parser::ParsedCsiAction;
    use crate::parser::test_support::*;
    use crate::screen;
    use crate::screen::ActiveDisplay;

    #[test]
    fn selective_erase_uses_status_protection_without_touching_main() {
        use crate::test_support::TestTerm;

        for (mode, expected) in [(0, "a\u{754c}  "), (1, " \u{754c} c"), (2, " \u{754c}  ")] {
            for command in ['J', 'K'] {
                let mut term = TestTerm::new(5, 4, 0, 16, 8);
                term.process(b"\x1b[2$~MAIN!\x1b[1$}");
                term.process(
                    format!(
                        "a\x1b[1\"q\u{754c}\x1bP$q\"q\x1b\\\x1b[2\"qbc\x1b[4G\x1b[?{mode}{command}"
                    )
                    .as_bytes(),
                );
                assert_eq!(term.take_pending_output(), b"\x1bP1$r1\"q\x1b\\");
                let status = term.active.status_line.as_ref().unwrap();
                assert_eq!(status.row.cells().concat(), expected);
                assert_eq!(term.row_text(0), "MAIN!");

                term.process(b"\x1b[0$}\x1bP$q\"q\x1b\\X");
                assert_eq!(term.take_pending_output(), b"\x1bP1$r0\"q\x1b\\");
                assert_eq!(term.row_text(1), "X    ");
            }
        }
    }

    #[test]
    fn status_line_edits_keep_the_same_wide_cell_boundaries_as_main_rows() {
        use crate::test_support::TestTerm;

        for operation in ['@', 'P'] {
            for (line, col) in [("A\u{754c}BC", 2), ("A\u{754c}BC", 3), ("ABC\u{754c}", 2)] {
                let mut main = TestTerm::new(5, 4, 0, 16, 8);
                let mut status = TestTerm::new(5, 4, 0, 16, 8);
                status.process(b"\x1b[2$~\x1b[1$}");
                let bytes = format!("{line}\x1b[{col}G\x1b[{operation}");
                main.process(bytes.as_bytes());
                status.process(bytes.as_bytes());
                assert_eq!(
                    crate::view::status_line_row(status.active())
                        .unwrap()
                        .cells(),
                    main.visible_row(0).cells(),
                );
            }
        }
    }

    #[test]
    fn status_line_counts_match_the_main_screen() {
        use crate::test_support::TestTerm;

        for command in ['@', 'C', 'D', 'G', '`', 'J', 'K', 'P', 'X', 'b'] {
            for count in ["", "0", "1", "2"] {
                let mut main = TestTerm::new_80x24();
                let mut status = TestTerm::new_80x24();
                status.process(b"\x1b[2$~\x1b[1$}");
                let setup = if command == 'b' { "ab" } else { "abcd\x1b[2G" };
                let data = format!("{setup}\x1b[{count}{command}");
                main.process(data.as_bytes());
                status.process(data.as_bytes());
                let line = status.active.status_line.as_ref().unwrap();
                assert_eq!(line.cursor.col, main.cursor_col(), "{data:?}");
                assert_eq!(line.row.cells(), main.visible_row(0).cells(), "{data:?}");
            }
        }
    }

    #[test]
    fn status_line_cursor_motion_cancels_repeat() {
        use crate::test_support::TestTerm;

        for movement in [
            "\x1b[A", "\x1b[B", "\x1b[C", "\x1b[D", "\x1b[1G", "\x1b[H", "\x1b[d", "\x08", "\t",
            "\r", "\n",
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(format!("\x1b[20h\x1b[2$~\x1b[1$}}AB{movement}\x1b[b").as_bytes());
            let line = term.active.status_line.as_ref().unwrap();
            assert_eq!(&line.row.cells()[..3], ["A", "B", " "], "{movement:?}");
            assert!(
                line.row.cells()[3..].iter().all(|cell| cell == " "),
                "{movement:?}"
            );
        }
    }

    #[test]
    fn status_line_erase_from_pending_wrap_matches_the_main_screen() {
        use crate::test_support::TestTerm;

        let mut main = TestTerm::new(4, 4, 0, 16, 8);
        let mut status = TestTerm::new(4, 4, 0, 16, 8);
        status.process(b"\x1b[2$~\x1b[1$}");
        for term in [&mut main, &mut status] {
            term.process(b"ABCD\x1b[0K");
        }
        assert_eq!(main.row_text(0), "ABC ");
        let line = status.active.status_line.as_ref().unwrap();
        assert_eq!(line.row.cells(), main.visible_row(0).cells());
        assert_eq!(line.cursor.col, main.cursor_col());
    }

    #[test]
    fn status_line_backward_movements_start_at_the_last_visible_column() {
        use crate::test_support::TestTerm;

        for (movement, col, expected) in [
            (b"\x08".as_slice(), 2, "ABxD"),
            (b"\x1b6", 2, "ABxD"),
            (b"\x1b[D", 2, "ABxD"),
            (b"\x1b[2D", 1, "AxCD"),
        ] {
            let mut term = TestTerm::new(4, 4, 0, 16, 8);
            term.process(b"\x1b[2$~\x1b[1$}ABCD");
            assert_eq!(term.active.status_line.as_ref().unwrap().cursor.col, 4);

            term.process(movement);
            assert_eq!(term.active.status_line.as_ref().unwrap().cursor.col, col);
            term.process(b"x");
            let line = term.active.status_line.as_ref().unwrap();
            assert_eq!(line.row.cells().concat(), expected);
        }
    }

    #[test]
    fn csi_parse_uses_status_line_context_for_plain_actions() {
        let (mut screen, viewport) = setup();
        screen::set_status_display(
            &mut screen,
            viewport.rows,
            TEST_COLS,
            StatusDisplayKind::HostWritable,
            default_fg(),
            default_bg(),
        );
        screen.active_display = ActiveDisplay::Status;
        let modes = TerminalModes::new();
        assert!(with_csi_action_and(
            b"\x1b[31m",
            &screen,
            &modes,
            |action| matches!(
                action,
                ParsedCsiAction::StatusLine(StatusLineCsiAction::SetGraphicsRendition { .. })
            )
        ));
    }
}

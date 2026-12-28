use crate::Screen;
use crate::charset;
use crate::color::apply_sgr_groups_with_defaults;
use crate::control::ControlState;
use crate::parser::AsciiControlBytes;
use crate::parser::CursorAction;
use crate::parser::CursorMove;
use crate::parser::DecExtension;
use crate::parser::ModeAction;
use crate::parser::ParsedCsiAction;
use crate::parser::ParsedEscAction;
use crate::parser::QueryReport;
use crate::parser::ResetAction;
use crate::parser::ResizeAction;
use crate::parser::ScreenEdit;
use crate::parser::Vt52EscAction;
use crate::parser::next_tab_stop;
use crate::screen::StatusLine;

pub(super) fn status_shift_chars(
    status: &mut StatusLine,
    count: usize,
) {
    let cols = status.row.cells.len();
    let col = status.cursor.col as usize;
    let count = count.min(cols.saturating_sub(col));
    if count == 0 {
        return;
    }
    status.row.shift_cells(
        col..cols,
        col..cols - count,
        col + count,
        (status.pen.fg, status.pen.fg_index),
        (status.pen.bg, status.pen.bg_index),
    );
}

pub(super) fn status_delete_chars(
    status: &mut StatusLine,
    count: usize,
) {
    let cols = status.row.cells.len();
    let col = status.cursor.col as usize;
    let count = count.min(cols.saturating_sub(col));
    if count == 0 {
        return;
    }
    status.row.shift_cells(
        col..cols,
        col + count..cols,
        col,
        (status.pen.fg, status.pen.fg_index),
        (status.pen.bg, status.pen.bg_index),
    );
}

pub(super) fn status_erase_chars(
    status: &mut StatusLine,
    count: usize,
) {
    let cols = status.row.cells.len();
    let col = status.cursor.col as usize;
    let end = (col + count).min(cols);
    status.row.clear_range_styled(
        col..end,
        status.pen.fg,
        status.pen.fg_index,
        status.pen.bg,
        status.pen.bg_index,
    );
}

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
            if crate::screen::status_line_selected(screen)
                && let Some(status) = screen.status_line.as_mut()
            {
                let cols = status.row.len().max(1);
                status.cursor.col = next_tab_stop(&screen.tab_stops, status.cursor.col, cols);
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

pub(crate) fn targets_status(action: &ParsedCsiAction<'_>) -> bool {
    use ParsedCsiAction::*;
    matches!(
        action,
        Screen(edit) if !matches!(
            edit,
            ScreenEdit::ScrollLeft { .. } | ScreenEdit::ScrollRight { .. }
            | ScreenEdit::InsertColumns { .. } | ScreenEdit::DeleteColumns { .. }
        )
    ) || matches!(
        action,
        Cursor(
            CursorAction::MoveCursor(_)
                | CursorAction::SaveCursor
                | CursorAction::RestoreCursor
                | CursorAction::NextPageHome { .. }
                | CursorAction::PrevPageHome { .. }
                | CursorAction::TabClear { .. }
        ) | Mode(ModeAction::SetAnsiModes { .. })
            | Query(
                QueryReport::ReportPrimaryDeviceAttrs
                    | QueryReport::DeviceStatusReport { .. }
                    | QueryReport::ReportPixelSize
                    | QueryReport::ReportCellSize
                    | QueryReport::ReportTextSize
                    | QueryReport::ReportScreenSize
            )
            | Extension(DecExtension::PushTitle(_) | DecExtension::PopTitle(_))
            | Resize(ResizeAction::RequestGrid { .. } | ResizeAction::WindowLines(_))
            | Reset(ResetAction::SelfTest { .. })
    )
}

pub(super) fn route_csi(
    state: &mut ControlState<'_>,
    action: &ParsedCsiAction<'_>,
) -> bool {
    let screen = &mut *state.screens.active;
    if !crate::screen::status_line_selected(screen) || !targets_status(action) {
        return false;
    }
    let Some(status) = status_line_mut(screen) else {
        return true;
    };
    let cols = status.row.len().max(1);
    use ParsedCsiAction::Cursor;
    use ParsedCsiAction::Screen;
    match action {
        Screen(ScreenEdit::SetGraphicsRendition { params }) => {
            let palette = &*state.colors.palette;
            let defaults = (palette.status_line_fg(), palette.status_line_bg());
            apply_sgr_groups_with_defaults(&mut status.pen, *params, palette, defaults);
        }
        Screen(
            ScreenEdit::InsertChars { count }
            | ScreenEdit::DeleteChars { count }
            | ScreenEdit::EraseChars { count },
        ) => {
            status.cursor.col = status.cursor.col.min(cols - 1);
            status.last_char = None;
            let edit = match action {
                Screen(ScreenEdit::InsertChars { .. }) => status_shift_chars,
                Screen(ScreenEdit::DeleteChars { .. }) => status_delete_chars,
                _ => status_erase_chars,
            };
            edit(status, usize::from((*count).max(1)));
        }
        Cursor(CursorAction::MoveCursor(movement)) => move_status_cursor(status, *movement, cols),
        Screen(ScreenEdit::EraseInLine { mode } | ScreenEdit::EraseInDisplay { mode }) => {
            erase_status_line(status, *mode, false);
        }
        Screen(
            ScreenEdit::SelectiveEraseLine { mode } | ScreenEdit::SelectiveEraseDisplay { mode },
        ) => {
            erase_status_line(status, *mode, true);
        }
        _ => {}
    }
    true
}

pub(super) fn select_display(
    screen: &mut Screen,
    mode: u16,
) {
    use crate::screen::ActiveDisplay;
    screen.active_display = match mode {
        1 if crate::screen::status_line_writable(screen) => ActiveDisplay::Status,
        _ => ActiveDisplay::Main,
    };
}

pub(super) fn set_character_protection(
    screen: &mut Screen,
    mode: u16,
) {
    use font41::attrs::CellAttrs;
    let attrs = &mut screen.active_pen_mut().attrs;
    match mode {
        1 => attrs.insert(CellAttrs::PROTECTED),
        0 | 2 => attrs.remove(CellAttrs::PROTECTED),
        _ => {}
    }
}

pub(in crate::parser) fn status_line_mut(screen: &mut Screen) -> Option<&mut StatusLine> {
    if crate::screen::status_line_writable(screen) {
        screen.status_line.as_mut()
    } else {
        None
    }
}

pub(in crate::parser) fn status_line_ref(screen: &Screen) -> Option<&StatusLine> {
    if crate::screen::status_line_writable(screen) {
        screen.status_line.as_ref()
    } else {
        None
    }
}

fn move_status_cursor(
    status: &mut StatusLine,
    movement: CursorMove,
    cols: u32,
) {
    let cursor = &mut status.cursor;
    match movement {
        CursorMove::Up(_) | CursorMove::Down(_) | CursorMove::LineAbsolute(_) => cursor.row = 0,
        CursorMove::Forward(count) => {
            cursor.col = (cursor.col + u32::from(count.max(1))).min(cols - 1)
        }
        CursorMove::Backward(count) => {
            cursor.col = cursor
                .col
                .min(cols - 1)
                .saturating_sub(u32::from(count.max(1)));
        }
        CursorMove::Position { col, .. } => {
            cursor.row = 0;
            cursor.col = u32::from(col.saturating_sub(1)).min(cols - 1);
        }
        CursorMove::HorizontalAbsolute(col) => {
            cursor.col = u32::from(col.saturating_sub(1)).min(cols - 1);
        }
        _ => return,
    }
    status.last_char = None;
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
    let (fg, fg_index, bg, bg_index) = (
        status.pen.fg,
        status.pen.fg_index,
        status.pen.bg,
        status.pen.bg_index,
    );
    if selective {
        row.clear_range_selective_styled(range, fg, fg_index, bg, bg_index);
    } else if mode == 2 {
        row.clear_styled(fg, fg_index, bg, bg_index);
    } else {
        row.clear_range_styled(range, fg, fg_index, bg, bg_index);
    }
}

pub(super) fn route_esc(
    screen: &mut Screen,
    action: &ParsedEscAction,
) -> bool {
    if !crate::screen::status_line_selected(screen) {
        return false;
    }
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
    use crate::TerminalModes;
    use crate::parser::test_support::*;
    use crate::test_support::TestTerm;

    #[test]
    fn selective_erase_uses_status_protection_without_touching_main() {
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
                let status = term.pane.active.status_line.as_ref().unwrap();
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
        for command in ['@', 'C', 'D', 'G', '`', 'J', 'K', 'P', 'X', 'b'] {
            for count in ["", "0", "1", "2"] {
                let mut main = TestTerm::new_80x24();
                let mut status = TestTerm::new_80x24();
                status.process(b"\x1b[2$~\x1b[1$}");
                let setup = if command == 'b' { "ab" } else { "abcd\x1b[2G" };
                let data = format!("{setup}\x1b[{count}{command}");
                main.process(data.as_bytes());
                status.process(data.as_bytes());
                let line = status.pane.active.status_line.as_ref().unwrap();
                assert_eq!(line.cursor.col, main.cursor_col(), "{data:?}");
                assert_eq!(line.row.cells(), main.visible_row(0).cells(), "{data:?}");
            }
        }
    }

    #[test]
    fn status_line_cursor_motion_cancels_repeat() {
        for movement in [
            "\x1b[A", "\x1b[B", "\x1b[C", "\x1b[D", "\x1b[1G", "\x1b[H", "\x1b[d", "\x08", "\t",
            "\r", "\n",
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(format!("\x1b[20h\x1b[2$~\x1b[1$}}AB{movement}\x1b[b").as_bytes());
            let line = term.pane.active.status_line.as_ref().unwrap();
            assert_eq!(&line.row.cells()[..3], ["A", "B", " "], "{movement:?}");
            assert!(
                line.row.cells()[3..].iter().all(|cell| cell == " "),
                "{movement:?}"
            );
        }
    }

    #[test]
    fn status_line_erase_from_pending_wrap_matches_the_main_screen() {
        let mut main = TestTerm::new(4, 4, 0, 16, 8);
        let mut status = TestTerm::new(4, 4, 0, 16, 8);
        status.process(b"\x1b[2$~\x1b[1$}");
        for term in [&mut main, &mut status] {
            term.process(b"ABCD\x1b[0K");
        }
        assert_eq!(main.row_text(0), "ABC ");
        let line = status.pane.active.status_line.as_ref().unwrap();
        assert_eq!(line.row.cells(), main.visible_row(0).cells());
        assert_eq!(line.cursor.col, main.cursor_col());
    }

    #[test]
    fn status_display_erase_leaves_main_text_and_history_intact() {
        let mut term = TestTerm::new(20, 8, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07echo archived\r\n\x1b]133;C\x07archived\r\n\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07MAIN\x1b[2$~\x1b[1$}status\x1b[2J\x1b[3J");
        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert!(term.row_text(0).starts_with("MAIN"));
        assert_eq!(
            term.pane
                .active
                .status_line
                .as_ref()
                .unwrap()
                .row
                .content_len(),
            0
        );
    }

    #[test]
    fn status_line_backward_movements_start_at_the_last_visible_column() {
        for (movement, col, expected) in [
            (b"\x08".as_slice(), 2, "ABxD"),
            (b"\x1b6", 2, "ABxD"),
            (b"\x1b[D", 2, "ABxD"),
            (b"\x1b[2D", 1, "AxCD"),
        ] {
            let mut term = TestTerm::new(4, 4, 0, 16, 8);
            term.process(b"\x1b[2$~\x1b[1$}ABCD");
            assert_eq!(term.pane.active.status_line.as_ref().unwrap().cursor.col, 4);

            term.process(movement);
            assert_eq!(
                term.pane.active.status_line.as_ref().unwrap().cursor.col,
                col
            );
            term.process(b"x");
            let line = term.pane.active.status_line.as_ref().unwrap();
            assert_eq!(line.row.cells().concat(), expected);
        }
    }

    #[test]
    fn status_sgr_uses_the_same_parsed_action_as_main() {
        let modes = TerminalModes::new();
        assert!(with_csi_action_and(b"\x1b[31m", &modes, |action| matches!(
            action,
            ParsedCsiAction::Screen(ScreenEdit::SetGraphicsRendition { .. })
        )));
    }
}

use crate::Screen;
use crate::TerminalEffects;
use crate::apply::ActionPlan;
use crate::apply::run_pane_action;
use crate::charset;
use crate::dispatch::PendingApplication;
use crate::parser::BorrowedParams;
use crate::parser::next_tab_stop;
use crate::processing::TerminalAccess;
use crate::screen::StatusLine;
use crate::snapshot_dirty::SearchDirtyScope;
use crate::snapshot_dirty::SnapshotDirtyScope;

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
    match byte {
        0x07 => *bell_pending = true,
        0x08 => {
            if let Some(status) = status_line_mut(screen) {
                let last_col = status.row.len().saturating_sub(1);
                status.cursor.col = status.cursor.col.min(last_col).saturating_sub(1);
                status.last_char = None;
            }
        }
        b'\t' => {
            if crate::screen::status_line_selected(screen)
                && let Some(status) = screen.status_line.as_mut()
            {
                let cols = status.row.len().max(1);
                status.cursor.col = next_tab_stop(&screen.tab_stops, status.cursor.col, cols);
                status.last_char = None;
            }
        }
        b'\n' | 0x0B | 0x0C => {
            if newline_mode && let Some(status) = status_line_mut(screen) {
                status.cursor.col = 0;
                status.last_char = None;
            }
        }
        b'\r' => {
            if let Some(status) = status_line_mut(screen) {
                status.cursor.col = 0;
                status.last_char = None;
            }
        }
        0x0E => screen.charset.set_gl(charset::GraphicSetSlot::G1),
        0x0F => screen.charset.set_gl(charset::GraphicSetSlot::G0),
        _ => {}
    }
}

pub(super) fn apply_csi(
    access: &mut TerminalAccess<'_, '_>,
    params: BorrowedParams<'_>,
    intermediates: &[u8],
    action: char,
    effects: &mut TerminalEffects,
    trusted_prompt_before: bool,
) -> PendingApplication {
    if intermediates.is_empty() && action == 'b' {
        let count = params.group_first(0).unwrap_or(1).max(1);
        return run_pane_action(
            access,
            ActionPlan::csi(SnapshotDirtyScope::CursorRows, SearchDirtyScope::None),
            effects,
            trusted_prompt_before,
            |_pane, _views, _dirty_scope, _effects| PendingApplication::Repeat {
                status_line: true,
                remaining: count,
            },
        );
    }
    let edits_status = matches!(
        (intermediates, action),
        (
            b"",
            '@' | 'P' | 'X' | 'A' | 'B' | 'C' | 'D' | 'H' | 'f' | 'd' | 'G' | '`' | 'J' | 'K',
        ) | (b"?", 'J' | 'K')
    );
    if !edits_status {
        access.pane().active.grapheme_continuation = false;
        return PendingApplication::None;
    }
    run_pane_action(
        access,
        ActionPlan::csi(SnapshotDirtyScope::CursorRows, SearchDirtyScope::None),
        effects,
        trusted_prompt_before,
        |pane, _views, _dirty_scope, _effects| {
            let Some(status) = status_line_mut(&mut pane.active) else {
                return PendingApplication::None;
            };
            let cols = status.row.len().max(1);
            let first = |default| params.group_first(0).unwrap_or(default);
            match (intermediates, action) {
                (b"", '@' | 'P' | 'X') => {
                    status.cursor.col = status.cursor.col.min(cols - 1);
                    status.last_char = None;
                    let edit = match action {
                        '@' => status_shift_chars,
                        'P' => status_delete_chars,
                        _ => status_erase_chars,
                    };
                    edit(status, usize::from(first(1).max(1)));
                }
                (b"", 'A' | 'B' | 'd') => {
                    status.cursor.row = 0;
                    status.last_char = None;
                }
                (b"", 'C') => {
                    status.cursor.col =
                        (status.cursor.col + u32::from(first(1).max(1))).min(cols - 1);
                    status.last_char = None;
                }
                (b"", 'D') => {
                    status.cursor.col = status
                        .cursor
                        .col
                        .min(cols - 1)
                        .saturating_sub(u32::from(first(1).max(1)));
                    status.last_char = None;
                }
                (b"", 'H' | 'f') => {
                    let col = params.group_first(1).unwrap_or(1);
                    status.cursor.row = 0;
                    status.cursor.col = u32::from(col.saturating_sub(1)).min(cols - 1);
                    status.last_char = None;
                }
                (b"", 'G' | '`') => {
                    status.cursor.col = u32::from(first(1).saturating_sub(1)).min(cols - 1);
                    status.last_char = None;
                }
                (b"", 'J' | 'K') => erase_status_line(status, first(0), false),
                (b"?", 'J' | 'K') => erase_status_line(status, first(0), true),
                _ => unreachable!("checked above"),
            }
            PendingApplication::None
        },
    )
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

pub(super) fn apply_esc(
    screen: &mut Screen,
    vt52_dispatch: bool,
    intermediates: &[u8],
    byte: u8,
) -> bool {
    if !crate::screen::status_line_selected(screen) {
        return false;
    }
    if vt52_dispatch {
        if !matches!(byte, b'A' | b'B' | b'C' | b'D' | b'H' | b'I' | b'J' | b'K') {
            return false;
        }
        if let Some(status) = screen.status_line.as_mut() {
            let last_col = status.row.len().saturating_sub(1);
            match byte {
                b'H' => status.cursor.col = 0,
                b'D' => status.cursor.col = status.cursor.col.min(last_col).saturating_sub(1),
                b'C' => status.cursor.col = (status.cursor.col + 1).min(last_col),
                b'J' | b'K' => erase_status_line(status, 0, false),
                _ => {}
            }
            status.last_char = None;
        }
        return true;
    }
    match (intermediates, byte) {
        (b"", b'H') => {
            let Some(status) = screen.status_line.as_ref() else {
                return true;
            };
            let col = status.cursor.col.min(status.row.len().saturating_sub(1));
            if let Some(stop) = screen.tab_stops.get_mut(col as usize) {
                *stop = true;
            }
            true
        }
        (b"", b'7' | b'8' | b'D' | b'E' | b'M' | b'6' | b'9')
        | (b"#", b'8' | b'3' | b'4' | b'5' | b'6') => {
            if let Some(status) = screen.status_line.as_mut() {
                let last_col = status.row.len().saturating_sub(1);
                match (intermediates, byte) {
                    (b"", b'7') => status.saved_cursor = Some(status.cursor),
                    (b"", b'8') => {
                        if let Some(cursor) = status.saved_cursor {
                            status.cursor = cursor;
                            status.cursor.col = cursor.col.min(last_col);
                        }
                    }
                    (b"", b'E') => status.cursor.col = 0,
                    (b"", b'6') => {
                        status.cursor.col = status.cursor.col.min(last_col).saturating_sub(1);
                    }
                    (b"", b'9') => status.cursor.col = (status.cursor.col + 1).min(last_col),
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
    fn status_sgr_applies_to_status_pen_without_changing_main_pen() {
        let mut term = TestTerm::new_80x24();
        let main_fg = term.pane.active.pen.fg;
        term.process(b"\x1b[2$~\x1b[1$}\x1b[31mA");
        let status = term.pane.active.status_line.as_ref().unwrap();
        assert_eq!(status.row.cells[0], "A");
        assert_eq!(status.row.meta[0].fg, term.pane.colors.palette.ansi[1]);
        assert_eq!(term.pane.active.pen.fg, main_fg);
    }

    #[test]
    fn status_line_routes_ansi_fallback_escapes_in_vt52_mode() {
        let mut term = TestTerm::new_80x24();
        term.process(b"MAIN\x1b[2$~\x1b[1$}ABC\x1b[?2l\x1bEx");
        let status = term.pane.active.status_line.as_ref().unwrap();
        assert_eq!(&status.row.cells()[..3], ["x", "B", "C"]);
        assert_eq!(status.cursor.col, 1);
        assert_eq!(term.cursor(), (0, 4));
        assert!(term.row_text(0).starts_with("MAIN"));
    }
}

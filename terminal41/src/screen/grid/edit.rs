use std::collections::BTreeMap;
use std::ops::Range;

use font41::attrs::CellAttrs;

use super::sized;
use crate::Viewport;
use crate::screen::grid::Cursor;
use crate::screen::grid::Grid;
use crate::screen::placement::PlacedImage;
use crate::screen::placement::clear_anchored_cells;
use crate::screen::placement::clip_inline_images_above_viewport;
use crate::screen::placement::shift_anchored_columns;

fn clear_row_cells(
    grid: &mut Grid,
    row: usize,
) {
    grid.track_command_cell_edit(row, 0..usize::MAX);
    sized::erase_intersecting(grid, row, 0..usize::MAX, false);
    grid.track_row_damage(row);
    grid.rows[row].clear_cells_styled(
        grid.default_fg,
        grid.default_fg_source,
        grid.default_bg,
        grid.default_bg_source,
    );
}

fn clear_display_rows(
    grid: &mut Grid,
    rows: std::ops::Range<usize>,
) {
    for row in rows {
        clear_row_cells(grid, row);
        grid.rows[row].clear_shell_marks();
        grid.rows[row].marks.bookmark = false;
        grid.rows[row].reset_line_layout();
    }
}

fn clear_row_range(
    grid: &mut Grid,
    row: usize,
    range: std::ops::Range<usize>,
) {
    if !range.is_empty() {
        grid.track_command_cell_edit(row, range.clone());
    }
    sized::erase_intersecting(grid, row, range.clone(), false);
    grid.track_cell_damage(row, range.clone());
    grid.rows[row].clear_range_styled(
        range,
        grid.default_fg,
        grid.default_fg_source,
        grid.default_bg,
        grid.default_bg_source,
    );
}

fn clear_row_selective(
    grid: &mut Grid,
    row: usize,
) {
    grid.track_command_cell_edit(row, 0..usize::MAX);
    sized::erase_intersecting(grid, row, 0..usize::MAX, true);
    grid.track_row_damage(row);
    grid.rows[row].clear_selective_styled(
        grid.default_fg,
        grid.default_fg_source,
        grid.default_bg,
        grid.default_bg_source,
    );
    clear_unprotected_wrap(grid, row);
}

fn clear_unprotected_wrap(
    grid: &mut Grid,
    row: usize,
) {
    if grid.rows[row].wrapped
        && !grid.rows[row]
            .meta
            .iter()
            .any(|cell| cell.attrs.contains(CellAttrs::PROTECTED))
    {
        grid.clear_predecessor_wrap(row + 1);
    }
}

fn clear_row_range_selective(
    grid: &mut Grid,
    row: usize,
    range: std::ops::Range<usize>,
) {
    if !range.is_empty() {
        grid.track_command_cell_edit(row, range.clone());
    }
    sized::erase_intersecting(grid, row, range.clone(), true);
    grid.track_cell_damage(row, range.clone());
    grid.rows[row].clear_range_selective_styled(
        range,
        grid.default_fg,
        grid.default_fg_source,
        grid.default_bg,
        grid.default_bg_source,
    );
}

fn clear_row_prefix_selective(
    grid: &mut Grid,
    row: usize,
    end: usize,
) {
    clear_row_range_selective(grid, row, 0..end);
    let active_row = &grid.rows[row];
    if end >= active_row.line_attr.display_cols(active_row.len()) as usize {
        clear_unprotected_wrap(grid, row);
    }
}

pub(crate) fn erase_in_display(
    grid: &mut Grid,
    cursor: &Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    mode: u16,
) {
    if matches!(mode, 0 | 2) {
        grid.ensure_viewport_rows(viewport);
    }
    let active = grid.active_row_index(cursor, viewport);
    let first_visible = viewport.top_index(grid.rows.len());
    let visible_end = (first_visible + viewport.rows as usize).min(grid.rows.len());
    let col = cursor.col as usize;
    let cols = viewport.cols as usize;

    match mode {
        0 => {
            if active == first_visible && col == 0 {
                grid.clear_predecessor_wrap(first_visible);
                clip_inline_images_above_viewport(images, first_visible, cols);
            }
            let cols = grid.rows[active].cells.len();
            clear_row_range(grid, active, col..cols);
            if grid.rows[active].wrapped {
                grid.track_row_damage(active);
            }
            grid.rows[active].wrapped = false;
            grid.rows[active].wrap_end = None;
            clear_display_rows(grid, (active + 1)..visible_end);
            clear_anchored_cells(images, active, active + 1, col, cols);
            clear_anchored_cells(images, active + 1, visible_end, 0, cols);
        }
        1 => {
            let active_row = &grid.rows[active];
            let clears_active_row =
                col + 1 >= active_row.line_attr.display_cols(active_row.len()) as usize;
            if active > first_visible || clears_active_row {
                grid.clear_predecessor_wrap(first_visible);
            }
            if clears_active_row {
                grid.clear_predecessor_wrap(active + 1);
            }
            clear_display_rows(grid, first_visible..active);
            clear_row_range(grid, active, 0..col + 1);
            clear_anchored_cells(images, first_visible, active, 0, cols);
            clear_anchored_cells(images, active, active + 1, 0, col + 1);
        }
        2 => {
            grid.clear_predecessor_wrap(first_visible);
            clear_display_rows(grid, first_visible..visible_end);
            clear_anchored_cells(images, first_visible, visible_end, 0, cols);
            clip_inline_images_above_viewport(images, first_visible, cols);
        }
        3 => {
            sized::erase_split_at(grid, first_visible);
            if first_visible > 0 {
                grid.last_popped_wrapped = grid.rows[first_visible - 1].wrapped;
            }
            grid.total_popped += first_visible;
            for _ in 0..first_visible {
                grid.rows.pop_front();
            }
            crate::screen::placement::rebase_images_after_front_trim(images, first_visible);
        }
        _ => {}
    }
}

pub(crate) fn erase_in_display_selective(
    grid: &mut Grid,
    cursor: &Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    mode: u16,
) {
    let active = grid.active_row_index(cursor, viewport);
    let first_visible = viewport.top_index(grid.rows.len());
    let visible_end = (first_visible + viewport.rows as usize).min(grid.rows.len());
    let col = cursor.col as usize;
    let cols = viewport.cols as usize;

    match mode {
        0 => {
            let cols = grid.rows[active].cells.len();
            clear_row_range_selective(grid, active, col..cols);
            let row = &grid.rows[active];
            if row.wrapped && col < row.content_len() as usize {
                clear_unprotected_wrap(grid, active);
            }
            for r in (active + 1)..visible_end {
                clear_row_selective(grid, r);
            }
            clear_anchored_cells(images, active, active + 1, col, cols);
            clear_anchored_cells(images, active + 1, visible_end, 0, cols);
        }
        1 => {
            for r in first_visible..active {
                clear_row_selective(grid, r);
            }
            clear_row_prefix_selective(grid, active, col + 1);
            clear_anchored_cells(images, first_visible, active, 0, cols);
            clear_anchored_cells(images, active, active + 1, 0, col + 1);
        }
        2 => {
            for r in first_visible..visible_end {
                clear_row_selective(grid, r);
            }
            clear_anchored_cells(images, first_visible, visible_end, 0, cols);
        }
        _ => {}
    }
}

pub(crate) fn erase_in_line_selective(
    grid: &mut Grid,
    cursor: &Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    mode: u16,
) {
    let active = grid.active_row_index(cursor, viewport);
    let cols = grid.rows[active].cells.len();
    let col = cursor.col as usize;

    match mode {
        0 => {
            clear_row_range_selective(grid, active, col..cols);
            if col == 0 {
                clear_unprotected_wrap(grid, active);
            }
            clear_anchored_cells(images, active, active + 1, col, cols);
        }
        1 => {
            clear_row_prefix_selective(grid, active, col + 1);
            clear_anchored_cells(images, active, active + 1, 0, col + 1);
        }
        2 => {
            clear_row_selective(grid, active);
            clear_anchored_cells(images, active, active + 1, 0, cols);
        }
        _ => {}
    }
}

pub(crate) fn erase_in_line(
    grid: &mut Grid,
    cursor: &Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    mode: u16,
) {
    let active = grid.active_row_index(cursor, viewport);
    let cols = grid.rows[active].cells.len();
    let col = cursor.col as usize;

    match mode {
        0 => {
            clear_row_range(grid, active, col..cols);
            clear_anchored_cells(images, active, active + 1, col, cols);
            if grid.rows[active].wrapped {
                grid.track_row_damage(active);
                grid.rows[active].wrapped = false;
                grid.rows[active].wrap_end = None;
            }
        }
        1 => {
            let end = col.saturating_add(1).min(cols);
            clear_row_range(grid, active, 0..end);
            clear_anchored_cells(images, active, active + 1, 0, end);
            if end >= grid.rows[active].line_attr.display_cols(viewport.cols) as usize {
                grid.clear_predecessor_wrap(active + 1);
            }
        }
        2 => {
            // A line repaint changes cells, not the shell's command boundaries.
            clear_row_cells(grid, active);
            grid.rows[active].wrapped = false;
            clear_anchored_cells(images, active, active + 1, 0, cols);
        }
        _ => {}
    }
}

pub(crate) fn delete_chars(
    grid: &mut Grid,
    cursor: &mut Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    n: u16,
    end_col: u32,
) {
    shift_row_chars(
        grid,
        cursor,
        viewport,
        images,
        n,
        end_col,
        HorizontalDirection::Left,
    );
}

pub(crate) fn shift_chars(
    grid: &mut Grid,
    cursor: &mut Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    n: u16,
    end_col: u32,
) {
    shift_row_chars(
        grid,
        cursor,
        viewport,
        images,
        n,
        end_col,
        HorizontalDirection::Right,
    );
}

fn shift_row_chars(
    grid: &mut Grid,
    cursor: &Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    n: u16,
    end_col: u32,
    direction: HorizontalDirection,
) {
    let active = grid.active_row_index(cursor, viewport);
    let row = &grid.rows[active];
    let cols = end_col
        .min(row.line_attr.display_cols(viewport.cols))
        .min(row.len()) as usize;
    let col = cursor.col as usize;
    let count = (n as usize).min(cols.saturating_sub(col));
    if count == 0 {
        return;
    }

    shift_rows_horizontally(
        grid,
        images,
        active..active + 1,
        col..cols,
        count,
        direction,
    );
}

pub(super) enum HorizontalDirection {
    Left,
    Right,
}

/// Shift the caller's column range by a count already clamped to its width.
pub(super) fn shift_rows_horizontally(
    grid: &mut Grid,
    images: &mut BTreeMap<u64, PlacedImage>,
    rows: Range<usize>,
    columns: Range<usize>,
    count: usize,
    direction: HorizontalDirection,
) {
    let Range { start, end } = columns;
    let (source, dest) = match direction {
        HorizontalDirection::Left => (start + count..end, start),
        HorizontalDirection::Right => (start..end - count, start + count),
    };
    for row in rows.clone() {
        grid.track_command_cell_edit(row, columns.clone());
        grid.track_cell_damage(row, columns.clone());
        sized::prepare_column_shift(grid, row, columns.clone(), source.clone(), dest);
        grid.rows[row].shift_cells(
            columns.clone(),
            source.clone(),
            dest,
            (grid.default_fg, grid.default_fg_source),
            (grid.default_bg, grid.default_bg_source),
        );
    }
    shift_anchored_columns(images, rows, columns, source, dest);
}

pub(crate) fn erase_chars(
    grid: &mut Grid,
    cursor: &mut Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    n: u16,
) {
    let active = grid.active_row_index(cursor, viewport);
    let cols = grid.rows[active].cells.len();
    let col = cursor.col as usize;
    cursor.col = col as u32;
    let end = (col + n as usize).min(cols);

    clear_row_range(grid, active, col..end);
    clear_anchored_cells(images, active, active + 1, col, end);
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestTerm;

    #[test]
    fn full_selective_display_erase_breaks_wrap_on_rows_without_protected_cells() {
        let mut term = TestTerm::new(4, 3, 100, 16, 8);
        term.process(b"ABCDE\x1b[H\x1b[?2JNEW\x1b[2;1HX");

        term.resize(8, 3);
        assert_eq!(term.row_text(0).trim_end(), "NEW");
        assert_eq!(term.row_text(1).trim_end(), "X");
    }

    #[test]
    fn full_selective_display_erase_preserves_wrap_on_rows_with_protected_cells() {
        let mut term = TestTerm::new(4, 3, 100, 16, 8);
        term.process(b"\x1b[1\"qABCDE\x1b[H\x1b[?2J");

        term.resize(8, 3);
        assert_eq!(term.row_text(0).trim_end(), "ABCDE");
    }

    #[test]
    fn selective_display_erase_to_end_breaks_wrap_on_erased_row() {
        let mut term = TestTerm::new(4, 3, 100, 16, 8);
        term.process(b"ABCDE\x1b[H\x1b[?0JNEW\x1b[2;1HX");

        term.resize(8, 3);
        assert_eq!(term.row_text(0).trim_end(), "NEW");
        assert_eq!(term.row_text(1).trim_end(), "X");
    }

    #[test]
    fn selective_display_erase_to_cursor_preserves_protected_wrap() {
        let mut term = TestTerm::new(4, 3, 100, 16, 8);
        term.process(b"\x1b[1\"qABCDE\x1b[?1J");

        term.resize(8, 3);
        assert_eq!(term.row_text(0).trim_end(), "ABCDE");
    }

    #[test]
    fn selective_erases_covering_a_full_line_break_its_unprotected_wrap() {
        for erase in [
            b"\x1b[1;1H\x1b[?0K",
            b"\x1b[1;4H\x1b[?1K",
            b"\x1b[1;4H\x1b[?1J",
        ] {
            let mut term = TestTerm::new(4, 3, 100, 16, 8);
            term.process(b"ABCDE");
            assert!(term.visible_row(0).wrapped);
            term.process(erase);
            term.process(b"\x1b[HNEW");

            term.resize(8, 3);
            assert_eq!(term.row_text(0).trim_end(), "NEW", "{erase:?}");
            assert_eq!(term.row_text(1).trim_end(), "E", "{erase:?}");
        }
    }

    #[test]
    fn selective_erases_covering_a_full_line_keep_protected_cells_and_their_wrap() {
        for erase in [
            b"\x1b[1;1H\x1b[?0K",
            b"\x1b[1;4H\x1b[?1K",
            b"\x1b[1;4H\x1b[?1J",
        ] {
            let mut term = TestTerm::new(4, 3, 100, 16, 8);
            term.process(b"\x1b[1\"qA\x1b[0\"qBCDE");
            term.process(erase);
            assert!(term.visible_row(0).wrapped, "{erase:?}");
            assert_eq!(term.row_text(0).trim_end(), "A", "{erase:?}");

            term.resize(8, 3);
            assert_eq!(term.cell_char(0, 0), 'A', "{erase:?}");
            assert_eq!(term.cell_char(0, 4), 'E', "{erase:?}");
        }
    }

    #[test]
    fn erase_to_cursor_breaks_wrap_at_the_end_of_a_double_width_line() {
        let mut term = TestTerm::new(8, 3, 100, 16, 8);
        term.process(b"\x1b#6ABCDE\x1b[1;4H\x1b[1K");

        assert!(!term.visible_row(0).wrapped);
        assert_eq!(term.cell_char(1, 0), 'E');
    }

    #[test]
    fn selective_erase_to_cursor_breaks_wrap_at_the_end_of_a_double_width_line() {
        for erase in [b"\x1b[?1K", b"\x1b[?1J"] {
            let mut term = TestTerm::new(8, 3, 100, 16, 8);
            term.process(b"\x1b#6ABCDE\x1b[1;4H");
            assert!(term.visible_row(0).wrapped);
            term.process(erase);

            assert!(!term.visible_row(0).wrapped, "{erase:?}");
            assert_eq!(term.cell_char(1, 0), 'E', "{erase:?}");
        }
    }
}

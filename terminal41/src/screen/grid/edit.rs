use std::collections::BTreeMap;

use super::sized;
use crate::Row;
use crate::Viewport;
use crate::image::PlacedImage;
use crate::image::clear_anchored_cells;
use crate::image::clip_inline_images_above_viewport;
use crate::image::shift_anchored_cells_left;
use crate::image::shift_anchored_cells_right;
use crate::screen::grid::Cursor;
use crate::screen::grid::Grid;
use crate::screen::row::LineAttr;

fn reset_row_after_full_clear(row: &mut Row) {
    row.wrapped = false;
    row.wrap_end = None;
    row.line_attr = LineAttr::Normal;
}

fn clear_row(
    grid: &mut Grid,
    row: usize,
) {
    sized::erase_intersecting(grid, row, 0..usize::MAX, false);
    grid.track_selection_row(row);
    grid.rows[row].clear_styled(
        grid.default_fg,
        grid.default_fg_source,
        grid.default_bg,
        grid.default_bg_source,
    );
}

fn clear_row_range(
    grid: &mut Grid,
    row: usize,
    range: std::ops::Range<usize>,
) {
    sized::erase_intersecting(grid, row, range.clone(), false);
    grid.track_selection_row(row);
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
    sized::erase_intersecting(grid, row, 0..usize::MAX, true);
    grid.track_selection_row(row);
    grid.rows[row].clear_selective_styled(
        grid.default_fg,
        grid.default_fg_source,
        grid.default_bg,
        grid.default_bg_source,
    );
}

fn clear_row_range_selective(
    grid: &mut Grid,
    row: usize,
    range: std::ops::Range<usize>,
) {
    sized::erase_intersecting(grid, row, range.clone(), true);
    grid.track_selection_row(row);
    grid.rows[row].clear_range_selective_styled(
        range,
        grid.default_fg,
        grid.default_fg_source,
        grid.default_bg,
        grid.default_bg_source,
    );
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
            grid.rows[active].wrapped = false;
            grid.rows[active].wrap_end = None;
            for r in (active + 1)..visible_end {
                clear_row(grid, r);
                reset_row_after_full_clear(&mut grid.rows[r]);
            }
            clear_anchored_cells(images, active, active + 1, col, cols);
            clear_anchored_cells(images, active + 1, visible_end, 0, cols);
        }
        1 => {
            for r in first_visible..active {
                clear_row(grid, r);
                grid.rows[r].wrapped = false;
                grid.rows[r].wrap_end = None;
            }
            clear_row_range(grid, active, 0..col + 1);
            clear_anchored_cells(images, first_visible, active, 0, cols);
            clear_anchored_cells(images, active, active + 1, 0, col + 1);
        }
        2 => {
            grid.clear_predecessor_wrap(first_visible);
            for r in first_visible..visible_end {
                clear_row(grid, r);
                reset_row_after_full_clear(&mut grid.rows[r]);
            }
            clear_anchored_cells(images, first_visible, visible_end, 0, cols);
            clip_inline_images_above_viewport(images, first_visible, cols);
        }
        3 => {
            sized::erase_split_at(grid, first_visible);
            if first_visible > 0 {
                grid.last_popped_wrapped = grid.rows[first_visible - 1].wrapped;
            }
            grid.total_popped += first_visible;
            grid.rows.drain(0..first_visible);
            crate::image::rebase_images_after_front_trim(images, first_visible);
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
            for r in (active + 1)..visible_end {
                clear_row_selective(grid, r);
            }
            clear_anchored_cells(images, active, active + 1, col, cols);
            clear_anchored_cells(images, active + 1, visible_end, 0, cols);
        }
        1 => {
            for r in first_visible..active {
                clear_row_selective(grid, r);
                grid.rows[r].wrapped = false;
                grid.rows[r].wrap_end = None;
            }
            clear_row_range_selective(grid, active, 0..col + 1);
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
            clear_anchored_cells(images, active, active + 1, col, cols);
        }
        1 => {
            clear_row_range_selective(grid, active, 0..col + 1);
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
                grid.rows[active].wrapped = false;
                grid.rows[active].wrap_end = None;
            }
        }
        1 => {
            let end = col.saturating_add(1).min(cols);
            clear_row_range(grid, active, 0..end);
            clear_anchored_cells(images, active, active + 1, 0, end);
            if end == cols && grid.rows[active].wrapped {
                grid.rows[active].wrapped = false;
                grid.rows[active].wrap_end = None;
            }
        }
        2 => {
            clear_row(grid, active);
            grid.rows[active].wrapped = false;
            grid.rows[active].wrap_end = None;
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

    shift_row_cells(grid, active, col..cols, col + count..cols, col);
    shift_anchored_cells_left(images, active, active + 1, col, cols, count);
}

pub(crate) fn shift_chars(
    grid: &mut Grid,
    cursor: &mut Cursor,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    n: u16,
    end_col: u32,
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

    shift_row_cells(grid, active, col..cols, col..cols - count, col + count);
    shift_anchored_cells_right(images, active, active + 1, col, cols, count);
}

pub(super) fn shift_row_cells(
    grid: &mut Grid,
    row: usize,
    affected: std::ops::Range<usize>,
    source: std::ops::Range<usize>,
    dest: usize,
) {
    grid.track_selection_row(row);
    sized::prepare_column_shift(grid, row, affected.clone(), source.clone(), dest);
    grid.rows[row].shift_cells(
        affected,
        source,
        dest,
        (grid.default_fg, grid.default_fg_source),
        (grid.default_bg, grid.default_bg_source),
    );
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

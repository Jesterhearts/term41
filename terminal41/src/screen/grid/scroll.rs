#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;

use super::sized;
use crate::Row;
use crate::Viewport;
use crate::image::PlacedImage;
use crate::image::rebase_images_after_front_trim;
use crate::image::shift_anchored_cells_down;
use crate::image::shift_anchored_cells_left;
use crate::image::shift_anchored_cells_right;
use crate::image::shift_anchored_cells_up;
use crate::image::shift_in_region;
use crate::screen::grid::Grid;

fn clear_range(
    grid: &mut Grid,
    row: usize,
    range: std::ops::Range<usize>,
) {
    grid.rows[row].clear_range_styled(
        range,
        grid.default_fg,
        grid.default_fg_source,
        grid.default_bg,
        grid.default_bg_source,
    );
}

pub(crate) fn scroll_up_in_region(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    n: u32,
) {
    if n == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    let abs_top = first_visible + top as usize;
    let abs_bottom = first_visible + bottom as usize;
    let n = (n as usize).min(abs_bottom - abs_top + 1);
    grid.record_scrolled_rows(abs_top..abs_bottom + 1);
    sized::erase_split_at(grid, abs_top);
    sized::erase_split_at(grid, abs_top + n);
    sized::erase_split_at(grid, abs_bottom + 1);
    grid.clear_predecessor_wrap(abs_top);
    for _ in 0..n {
        grid.rows.remove(abs_top);
        grid.rows.insert(
            abs_bottom,
            Row::new_styled(
                viewport.cols,
                grid.default_fg,
                grid.default_fg_source,
                grid.default_bg,
                grid.default_bg_source,
            ),
        );
    }
    shift_in_region(images, abs_top, abs_bottom, -(n as i64));
}

pub(crate) fn scroll_up_in_region_with_scrollback_policy(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    n: u32,
    preserve_top_origin_scrollback: bool,
) {
    if !preserve_top_origin_scrollback || top != 0 {
        scroll_up_in_region(grid, viewport, images, top, bottom, n);
        return;
    }
    if n == 0 {
        return;
    }

    // Materialize the full viewport so inserted rows move ejected rows into
    // scrollback, even when a resize left blank rows unallocated.
    let first_visible = grid.ensure_viewport_rows(viewport);
    let abs_bottom = first_visible + bottom as usize;
    let n = (n as usize).min(bottom as usize + 1);
    let insert_at = abs_bottom + 1;
    grid.record_scrolled_rows(insert_at..grid.rows.len());
    sized::erase_split_at(grid, insert_at);
    for _ in 0..n {
        grid.rows.insert(
            insert_at,
            Row::new_styled(
                viewport.cols,
                grid.default_fg,
                grid.default_fg_source,
                grid.default_bg,
                grid.default_bg_source,
            ),
        );
    }
    shift_images_after_insert(images, insert_at, n);
    let popped_before = grid.total_popped;
    trim_scrollback_to_limit(grid, viewport);
    rebase_images_after_front_trim(images, grid.total_popped - popped_before);
}

pub(crate) fn scroll_down_in_region(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    n: u32,
) {
    if n == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    let abs_top = first_visible + top as usize;
    let abs_bottom = first_visible + bottom as usize;
    let n = (n as usize).min(abs_bottom - abs_top + 1);
    grid.record_scrolled_rows(abs_top..abs_bottom + 1);
    sized::erase_split_at(grid, abs_top);
    sized::erase_split_at(grid, abs_bottom + 1 - n);
    sized::erase_split_at(grid, abs_bottom + 1);
    grid.clear_predecessor_wrap(abs_top);
    grid.clear_predecessor_wrap(abs_bottom + 1 - n);
    for _ in 0..n {
        grid.rows.remove(abs_bottom);
        grid.rows.insert(
            abs_top,
            Row::new_styled(
                viewport.cols,
                grid.default_fg,
                grid.default_fg_source,
                grid.default_bg,
                grid.default_bg_source,
            ),
        );
    }
    shift_in_region(images, abs_top, abs_bottom, n as i64);
}

fn shift_images_after_insert(
    images: &mut BTreeMap<u64, PlacedImage>,
    row: usize,
    count: usize,
) {
    for image in images.values_mut() {
        if image.relative_to.is_none() && image.row >= row {
            image.row += count;
        }
    }
}

fn trim_scrollback_to_limit(
    grid: &mut Grid,
    viewport: &Viewport,
) {
    let max_rows = viewport.rows as usize + grid.scrollback_limit as usize;
    while max_rows > 0 && grid.rows.len() > max_rows {
        grid.pop_front_row();
    }
}

struct ScrollRect {
    top: usize,
    end: usize,
    left: usize,
    right: usize,
    count: usize,
}

fn prepare_scroll_rect(
    grid: &mut Grid,
    viewport: &Viewport,
    top: u32,
    bottom: u32,
    left: u32,
    right: u32,
    n: u32,
) -> Option<ScrollRect> {
    let first_visible = grid.ensure_viewport_rows(viewport);
    let top = first_visible + top as usize;
    let end = first_visible + bottom as usize + 1;
    let left = left as usize;
    let right = (right as usize + 1).min(grid.rows[top].cells.len());
    if left >= right {
        return None;
    }
    let count = (n as usize).min(end - top);
    if count == 0 {
        return None;
    }
    for row in top..end {
        grid.track_selection_row(row);
        sized::erase_intersecting(grid, row, left..right, false);
        super::rect::erase_wide_at_rect_edges(grid, row, left, right);
    }
    Some(ScrollRect {
        top,
        end,
        left,
        right,
        count,
    })
}

pub(crate) fn scroll_up_in_rect(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    left: u32,
    right: u32,
    n: u32,
) {
    let Some(ScrollRect {
        top,
        end,
        left,
        right,
        count,
    }) = prepare_scroll_rect(grid, viewport, top, bottom, left, right, n)
    else {
        return;
    };

    for row in top..end - count {
        let cells = grid.rows[row + count].snap_range(left, right);
        grid.rows[row].paste_range(&cells, left, cells.cells.len());
    }

    for row in end - count..end {
        clear_range(grid, row, left..right);
    }
    shift_anchored_cells_up(images, top, end, left, right, count);
}

pub(crate) fn scroll_down_in_rect(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    left: u32,
    right: u32,
    n: u32,
) {
    let Some(ScrollRect {
        top,
        end,
        left,
        right,
        count,
    }) = prepare_scroll_rect(grid, viewport, top, bottom, left, right, n)
    else {
        return;
    };

    for row in (top + count..end).rev() {
        let cells = grid.rows[row - count].snap_range(left, right);
        grid.rows[row].paste_range(&cells, left, cells.cells.len());
    }

    for row in top..top + count {
        clear_range(grid, row, left..right);
    }
    shift_anchored_cells_down(images, top, end, left, right, count);
}

pub(crate) fn scroll_left(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    n: u32,
) {
    let cols = viewport.cols as usize;
    let n = (n as usize).min(cols);
    if n == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    grid.record_scrolled_rows(first_visible + top as usize..first_visible + bottom as usize + 1);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        super::edit::shift_row_cells(grid, abs, 0..cols, n..cols, 0);
    }
    shift_anchored_cells_left(
        images,
        first_visible + top as usize,
        first_visible + bottom as usize + 1,
        0,
        cols,
        n,
    );
}

pub(crate) fn scroll_right(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    n: u32,
) {
    let cols = viewport.cols as usize;
    let n = (n as usize).min(cols);
    if n == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    grid.record_scrolled_rows(first_visible + top as usize..first_visible + bottom as usize + 1);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        super::edit::shift_row_cells(grid, abs, 0..cols, 0..cols - n, n);
    }
    shift_anchored_cells_right(
        images,
        first_visible + top as usize,
        first_visible + bottom as usize + 1,
        0,
        cols,
        n,
    );
}

pub(crate) fn insert_cols(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    columns: std::ops::Range<u32>,
    top: u32,
    bottom: u32,
    n: u32,
) {
    let cols = columns.end as usize;
    let col = columns.start as usize;
    let n = (n as usize).min(cols.saturating_sub(col));
    if n == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        super::edit::shift_row_cells(grid, abs, col..cols, col..cols - n, col + n);
    }
    shift_anchored_cells_right(
        images,
        first_visible + top as usize,
        first_visible + bottom as usize + 1,
        col,
        cols,
        n,
    );
}

pub(crate) fn delete_cols(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    columns: std::ops::Range<u32>,
    top: u32,
    bottom: u32,
    n: u32,
) {
    let cols = columns.end as usize;
    let col = columns.start as usize;
    let n = (n as usize).min(cols.saturating_sub(col));
    if n == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        super::edit::shift_row_cells(grid, abs, col..cols, col + n..cols, col);
    }
    shift_anchored_cells_left(
        images,
        first_visible + top as usize,
        first_visible + bottom as usize + 1,
        col,
        cols,
        n,
    );
}

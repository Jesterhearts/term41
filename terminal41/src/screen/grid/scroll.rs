#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;

use super::sized;
use crate::Row;
use crate::Viewport;
use crate::image::PlacedImage;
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
    sized::erase_split_at(grid, abs_top);
    sized::erase_split_at(grid, abs_top + n);
    sized::erase_split_at(grid, abs_bottom + 1);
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
    trim_scrollback_to_limit(grid, viewport);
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
    sized::erase_split_at(grid, abs_top);
    sized::erase_split_at(grid, abs_bottom + 1 - n);
    sized::erase_split_at(grid, abs_bottom + 1);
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
        sized::erase_split_at(grid, 1);
        grid.rows.pop_front();
        grid.total_popped += 1;
    }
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
    let first_visible = grid.ensure_viewport_rows(viewport);
    let abs_top = first_visible + top as usize;
    let end = first_visible + bottom as usize + 1;
    let l = left as usize;
    let r = (right as usize + 1).min(grid.rows[abs_top].cells.len());
    if l >= r {
        return;
    }
    let n = (n as usize).min(end - abs_top);
    if n == 0 {
        return;
    }
    for row in abs_top..end {
        sized::erase_intersecting(grid, row, l..r, false);
    }

    for row in abs_top..end - n {
        let src = row + n;
        let has_wide_cells = grid.rows[src].has_wide_cells;
        let may_have_kitty_placeholder = grid.rows[src].may_have_kitty_placeholder;
        let cells = grid.rows[src].cells[l..r].to_vec();
        let fg = grid.rows[src].fg[l..r].to_vec();
        let fg_index = grid.rows[src].fg_index[l..r].to_vec();
        let bg = grid.rows[src].bg[l..r].to_vec();
        let bg_index = grid.rows[src].bg_index[l..r].to_vec();
        let attrs = grid.rows[src].attrs[l..r].to_vec();
        let ul_color = grid.rows[src].underline_color[l..r].to_vec();
        let underline_index = grid.rows[src].underline_index[l..r].to_vec();
        let links = grid.rows[src].links[l..r].to_vec();

        grid.rows[row].invalidate_kitty_placeholders();
        grid.rows[row].cells[l..r].clone_from_slice(&cells);
        grid.rows[row].has_wide_cells |= has_wide_cells;
        grid.rows[row].may_have_kitty_placeholder |= may_have_kitty_placeholder;
        grid.rows[row].fg[l..r].copy_from_slice(&fg);
        grid.rows[row].fg_index[l..r].copy_from_slice(&fg_index);
        grid.rows[row].bg[l..r].copy_from_slice(&bg);
        grid.rows[row].bg_index[l..r].copy_from_slice(&bg_index);
        grid.rows[row].attrs[l..r].copy_from_slice(&attrs);
        grid.rows[row].underline_color[l..r].copy_from_slice(&ul_color);
        grid.rows[row].underline_index[l..r].copy_from_slice(&underline_index);
        grid.rows[row].links[l..r].clone_from_slice(&links);
    }

    for row in end - n..end {
        clear_range(grid, row, l..r);
    }
    shift_anchored_cells_up(images, abs_top, end, l, r, n);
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
    let first_visible = grid.ensure_viewport_rows(viewport);
    let abs_top = first_visible + top as usize;
    let abs_bottom = first_visible + bottom as usize;
    let l = left as usize;
    let r = (right as usize + 1).min(grid.rows[abs_top].cells.len());
    if l >= r {
        return;
    }
    let n = (n as usize).min(abs_bottom - abs_top + 1);
    if n == 0 {
        return;
    }
    for row in abs_top..=abs_bottom {
        sized::erase_intersecting(grid, row, l..r, false);
    }

    for row in ((abs_top + n)..=abs_bottom).rev() {
        let src = row - n;
        let has_wide_cells = grid.rows[src].has_wide_cells;
        let may_have_kitty_placeholder = grid.rows[src].may_have_kitty_placeholder;
        let cells = grid.rows[src].cells[l..r].to_vec();
        let fg = grid.rows[src].fg[l..r].to_vec();
        let fg_index = grid.rows[src].fg_index[l..r].to_vec();
        let bg = grid.rows[src].bg[l..r].to_vec();
        let bg_index = grid.rows[src].bg_index[l..r].to_vec();
        let attrs = grid.rows[src].attrs[l..r].to_vec();
        let ul_color = grid.rows[src].underline_color[l..r].to_vec();
        let underline_index = grid.rows[src].underline_index[l..r].to_vec();
        let links = grid.rows[src].links[l..r].to_vec();

        grid.rows[row].invalidate_kitty_placeholders();
        grid.rows[row].cells[l..r].clone_from_slice(&cells);
        grid.rows[row].has_wide_cells |= has_wide_cells;
        grid.rows[row].may_have_kitty_placeholder |= may_have_kitty_placeholder;
        grid.rows[row].fg[l..r].copy_from_slice(&fg);
        grid.rows[row].fg_index[l..r].copy_from_slice(&fg_index);
        grid.rows[row].bg[l..r].copy_from_slice(&bg);
        grid.rows[row].bg_index[l..r].copy_from_slice(&bg_index);
        grid.rows[row].attrs[l..r].copy_from_slice(&attrs);
        grid.rows[row].underline_color[l..r].copy_from_slice(&ul_color);
        grid.rows[row].underline_index[l..r].copy_from_slice(&underline_index);
        grid.rows[row].links[l..r].clone_from_slice(&links);
    }

    for row in abs_top..(abs_top + n) {
        clear_range(grid, row, l..r);
    }
    shift_anchored_cells_down(images, abs_top, abs_bottom + 1, l, r, n);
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
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        sized::prepare_column_shift(grid, abs, 0..cols, n..cols, 0);
        grid.rows[abs].copy_within(n..cols, 0);
        clear_range(grid, abs, cols - n..cols);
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
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        sized::prepare_column_shift(grid, abs, 0..cols, 0..cols - n, n);
        grid.rows[abs].copy_within(0..cols - n, n);
        clear_range(grid, abs, 0..n);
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
    cursor_col: u32,
    top: u32,
    bottom: u32,
    n: u32,
) {
    let cols = viewport.cols as usize;
    let col = cursor_col as usize;
    let n = (n as usize).min(cols.saturating_sub(col));
    if n == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        sized::prepare_column_shift(grid, abs, col..cols, col..cols - n, col + n);
        grid.rows[abs].copy_within(col..cols - n, col + n);
        clear_range(grid, abs, col..col + n);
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
    cursor_col: u32,
    top: u32,
    bottom: u32,
    n: u32,
) {
    let cols = viewport.cols as usize;
    let col = cursor_col as usize;
    let n = (n as usize).min(cols.saturating_sub(col));
    if n == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        sized::prepare_column_shift(grid, abs, col..cols, col + n..cols, col);
        grid.rows[abs].copy_within(col + n..cols, col);
        clear_range(grid, abs, cols - n..cols);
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

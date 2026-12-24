use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ops::Range;

use super::PlacedImage;
use super::PlacementKind;
use super::layout::MAX_PLACEMENT_CELLS;
use super::retain_image_roots;
use crate::Screen;
use crate::Viewport;
use crate::screen;
use crate::screen::scroll::ScrollRegion;
use crate::screen::scroll::{
    self,
};

pub(crate) fn image_screen_column(
    rows: &VecDeque<crate::Row>,
    row: i64,
    col: i64,
) -> i64 {
    let scale = usize::try_from(row)
        .ok()
        .and_then(|row| rows.get(row))
        .map_or(1, |row| row.line_attr.text_layout().0.columns_per_cell());
    col.saturating_mul(i64::from(scale))
}

/// Advance the cursor after an inline image that occupies terminal rows.
///
/// Active command blocks can be shorter than the viewport. When an image moves
/// the cursor into a not-yet-materialized row, allocate that row immediately so
/// rendered-row accounting sees the same cursor position the image protocol
/// just established.
/// Returns whether the advance scrolled the grid or page viewport.
pub(crate) fn advance_cursor_after_inline_image(
    screen: &mut Screen,
    viewport: &Viewport,
    rows: u32,
) -> bool {
    if viewport.rows == 0 {
        screen.cursor.col = 0;
        return false;
    }

    let rows = rows.min(MAX_PLACEMENT_CELLS);
    let reading_position = screen::reading_position(screen, viewport);
    let bottom = viewport.rows - 1;
    let row_limit = if screen.cursor.row <= screen.scroll_bottom {
        screen.scroll_bottom
    } else {
        bottom
    };
    let move_down = rows.min(row_limit.saturating_sub(screen.cursor.row));
    if move_down != 0 {
        screen.cursor.row += move_down;
        screen::ensure_cursor_row_exists(screen, viewport);
    }
    let count = rows - move_down;
    let region = scroll::margin_scroll_region(screen, viewport);
    let full_viewport = matches!(region, ScrollRegion::Viewport);
    let scrolled = count != 0
        && screen.cursor.row == screen.scroll_bottom
        && (full_viewport || screen::cursor_within_horizontal_margins(screen));
    if scrolled {
        let view = if full_viewport {
            *viewport
        } else {
            screen::screen_viewport(screen, viewport)
        };
        if let ScrollRegion::Rows { bottom, .. } = region {
            screen.grid.clear_scroll_bottom_wrap(&view, bottom);
        }
        scroll::scroll_up(screen, &view, region, count, !screen.is_alternate);
    }
    screen.cursor.col = 0;
    screen::restore_reading_position(screen, viewport, reading_position);
    scrolled
}

/// Translate images whose top row lies within `[abs_top, abs_bottom]` by
/// `delta` rows - the visible effect of a DECSTBM region scroll. Images
/// whose new top falls outside the region are removed, matching xterm's
/// "content scrolled out of the region is gone" behavior.
pub(crate) fn shift_in_region(
    images: &mut BTreeMap<u64, PlacedImage>,
    abs_top: usize,
    abs_bottom: usize,
    delta: i64,
) {
    retain_image_roots(images, |img| {
        if img.row < abs_top || img.row > abs_bottom {
            return true;
        }
        let new_row = img.row as i64 + delta;
        if new_row < abs_top as i64 {
            return img.trim_top((abs_top as i64 - new_row) as usize, abs_top);
        }
        if new_row > abs_bottom as i64 {
            return false;
        }
        img.row = new_row as usize;
        true
    });
}

/// Remove image roots whose anchor row lies within `[start, end)`.
pub(crate) fn clear_in_range(
    images: &mut BTreeMap<u64, PlacedImage>,
    start: usize,
    end: usize,
) {
    retain_image_roots(images, |img| img.row < start || img.row >= end);
}

pub(crate) fn clear_images_for_screen_reset(
    images: &mut BTreeMap<u64, PlacedImage>,
    rows: Range<usize>,
) {
    retain_image_roots(images, |image| {
        if image.row >= rows.end {
            return true;
        }
        if image.row >= rows.start {
            return false;
        }
        let Some(cell_height) = image.kind.cell_height() else {
            return true;
        };
        // Once the reset compacts trailing blank rows, even a fragment
        // clipped to scrollback could become visible again.
        image.rows_from_anchor(cell_height) <= rows.start - image.row
    });
}

/// Remove images whose anchor cell lies inside a cleared cell range.
///
/// Rows are absolute indices in `grid.rows`; columns are half-open terminal
/// cell coordinates. Images are stored as independent placements, but their
/// lifetime follows the cell where the escape sequence placed them. Kitty
/// placements are independent of the text in those cells.
pub(crate) fn clear_anchored_cells(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    bottom_row: usize,
    left_col: usize,
    right_col: usize,
) {
    if top_row >= bottom_row || left_col >= right_col {
        return;
    }

    clear_anchors_where(images, |row, col| {
        (top_row..bottom_row).contains(&row) && (left_col..right_col).contains(&col)
    });
}

pub(crate) fn clip_inline_images_above_viewport(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    cols: usize,
) {
    for image in images.values_mut() {
        if image.row >= top_row || image.col as usize >= cols {
            continue;
        }
        let rows = top_row - image.row;
        let kept = Some(image.kind.clip_rows().map_or(rows, |kept| kept.min(rows)));
        match &mut image.kind {
            PlacementKind::Sixel(_, geometry) => {
                let pixels = rows as u64 * u64::from(geometry.cell_height);
                let height = pixels.saturating_sub(u64::from(image.cell_y_offset));
                image.display_height = u64::from(image.display_height).min(height) as u32;
                // The erased boundary follows the grid even when row pitch
                // changes.
                geometry.clip_rows = kept;
            }
            PlacementKind::Iterm { clip_rows, .. } => {
                *clip_rows = kept;
            }
            _ => {}
        }
    }
}

/// Remove anchors from consecutive destination rows whose written widths can
/// differ.
pub(crate) fn clear_anchored_row_spans(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    left_col: usize,
    widths: &[usize],
) {
    clear_anchors_where(images, |row, col| {
        row.checked_sub(top_row)
            .and_then(|row| widths.get(row))
            .is_some_and(|&width| (left_col..left_col + width).contains(&col))
    });
}

fn clear_anchors_where(
    images: &mut BTreeMap<u64, PlacedImage>,
    mut contains: impl FnMut(usize, usize) -> bool,
) {
    images
        .retain(|_, image| image.is_kitty_placement() || !contains(image.row, image.col as usize));
}

/// Move image roots with the cells copied from `source` to `dest`. Inside
/// the edited rectangle, roots outside the copied range are removed.
pub(crate) fn shift_anchored_columns(
    images: &mut BTreeMap<u64, PlacedImage>,
    rows: Range<usize>,
    columns: Range<usize>,
    source: Range<usize>,
    dest: usize,
) {
    if rows.is_empty() {
        return;
    }

    retain_image_roots(images, |image| {
        let col = image.col as usize;
        if !rows.contains(&image.row) || !columns.contains(&col) {
            return true;
        }
        if !source.contains(&col) {
            return false;
        }
        image.col = (dest + (col - source.start)) as u32;
        true
    });
}

/// Move image anchors up inside a rectangular cell range, matching a
/// rectangular scroll-up operation.
pub(crate) fn shift_anchored_cells_up(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    bottom_row: usize,
    left_col: usize,
    right_col: usize,
    count: usize,
) {
    if top_row >= bottom_row || left_col >= right_col || count == 0 {
        return;
    }

    let count = count.min(bottom_row - top_row);
    let removed_until = top_row + count;
    retain_image_roots(images, |img| {
        if img.row < top_row || img.row >= bottom_row {
            return true;
        }
        let col = img.col as usize;
        if col < left_col || col >= right_col {
            return true;
        }
        if img.row < removed_until {
            return false;
        }
        img.row -= count;
        true
    });
}

/// Move image anchors down inside a rectangular cell range, matching a
/// rectangular scroll-down operation.
pub(crate) fn shift_anchored_cells_down(
    images: &mut BTreeMap<u64, PlacedImage>,
    top_row: usize,
    bottom_row: usize,
    left_col: usize,
    right_col: usize,
    count: usize,
) {
    if top_row >= bottom_row || left_col >= right_col || count == 0 {
        return;
    }

    let count = count.min(bottom_row - top_row);
    let kept_until = bottom_row - count;
    retain_image_roots(images, |img| {
        if img.row < top_row || img.row >= bottom_row {
            return true;
        }
        let col = img.col as usize;
        if col < left_col || col >= right_col {
            return true;
        }
        if img.row >= kept_until {
            return false;
        }
        img.row += count;
        true
    });
}

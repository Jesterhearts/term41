#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;
use std::ops::Range;

use super::edit::HorizontalDirection;
use super::edit::shift_rows_horizontally;
use super::sized;
use crate::Viewport;
use crate::screen::grid::Grid;
use crate::screen::placement::PlacedImage;
use crate::screen::placement::rebase_images_after_front_trim;
use crate::screen::placement::shift_anchored_cells_down;
use crate::screen::placement::shift_anchored_cells_up;
use crate::screen::placement::shift_in_region;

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
    scroll_full_width(
        grid,
        viewport,
        images,
        top,
        bottom,
        n,
        VerticalDirection::Up,
    );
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
    grid.record_row_shift(insert_at..grid.rows.len(), n as i64, false);
    sized::erase_split_at(grid, insert_at);
    let popped_before = grid.total_popped;
    let tail_len = grid.rows.len() - insert_at;
    for _ in 0..n {
        grid.push_visible_row(viewport);
    }
    // Appending can recycle history. Locate the retained tail from the back
    // so front trims do not change which rows move below the new blanks.
    let end = grid.rows.len();
    shift_rows(
        &mut grid.rows,
        end - n - tail_len..end,
        n,
        VerticalDirection::Down,
    );
    shift_images_after_insert(images, insert_at, n);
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
    scroll_full_width(
        grid,
        viewport,
        images,
        top,
        bottom,
        n,
        VerticalDirection::Down,
    );
}

enum VerticalDirection {
    Up,
    Down,
}

fn scroll_full_width(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    n: u32,
    direction: VerticalDirection,
) {
    if n == 0 {
        return;
    }

    let first_visible = grid.ensure_viewport_rows(viewport);
    let top = first_visible + top as usize;
    let bottom = first_visible + bottom as usize;
    let count = (n as usize).min(bottom - top + 1);
    let split = match direction {
        VerticalDirection::Up => top + count,
        VerticalDirection::Down => bottom + 1 - count,
    };
    grid.track_command_rows_removed(match direction {
        VerticalDirection::Up => top..split,
        VerticalDirection::Down => split..bottom + 1,
    });
    grid.record_scrolled_rows(top..bottom + 1);
    sized::erase_split_at(grid, top);
    sized::erase_split_at(grid, split);
    sized::erase_split_at(grid, bottom + 1);
    grid.clear_predecessor_wrap(top);

    let (blanks, delta) = match direction {
        VerticalDirection::Up => (bottom + 1 - count..bottom + 1, -(count as i64)),
        VerticalDirection::Down => {
            // Break a wrap from retained text into the rows being removed.
            grid.clear_predecessor_wrap(split);
            (top..top + count, count as i64)
        }
    };
    grid.record_row_shift(top..bottom + 1, delta, true);
    shift_rows(&mut grid.rows, top..bottom + 1, count, direction);
    for row in grid.rows.range_mut(blanks) {
        row.reset_for_reuse(
            viewport.cols,
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
    }
    shift_in_region(images, top, bottom, delta);
}

/// Keep retained rows in order. The other rows are blank or about to be reset.
fn shift_rows(
    rows: &mut super::GridRows,
    region: Range<usize>,
    count: usize,
    direction: VerticalDirection,
) {
    if count == region.len() {
        return;
    }
    let delta = match direction {
        VerticalDirection::Up => -(count as isize),
        VerticalDirection::Down => count as isize,
    };
    let rows = rows.shift_region(region.clone(), delta);
    let (first, second) = rows.as_mut_slices();
    let boundary = first.len();
    let slice = if region.end <= boundary {
        &mut first[region]
    } else if region.start >= boundary {
        &mut second[region.start - boundary..region.end - boundary]
    } else {
        // The region crosses the ring boundary. Swap in scroll order to
        // avoid moving unrelated history to make the deque contiguous.
        let retained = region.start..region.end - count;
        match direction {
            VerticalDirection::Up => {
                for i in retained {
                    rows.swap(i, i + count);
                }
            }
            VerticalDirection::Down => {
                for i in retained.rev() {
                    rows.swap(i, i + count);
                }
            }
        }
        return;
    };
    match direction {
        VerticalDirection::Up => slice.rotate_left(count),
        VerticalDirection::Down => slice.rotate_right(count),
    }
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
        grid.track_command_cell_edit(row, left..right);
        grid.track_cell_damage(row, left..right);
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

fn copy_scrolled_columns(
    grid: &mut Grid,
    src: usize,
    dst: usize,
    left: usize,
    right: usize,
) {
    let (source, row) = grid.rows.row_pair_mut(src, dst);
    row.copy_cells_from(source, left..right, left);
    if row.wrap_end.is_some_and(|end| end < right) {
        let printed = source.printed_len_in(left..right);
        if printed != 0 {
            row.extend_wrap_end(left + printed);
        }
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
        copy_scrolled_columns(grid, row + count, row, left, right);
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
        copy_scrolled_columns(grid, row - count, row, left, right);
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
    columns: Range<u32>,
    n: u32,
) {
    grid.scroll_horizontally(viewport, images, top, bottom, columns, -i64::from(n));
}

pub(crate) fn scroll_right(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    bottom: u32,
    columns: Range<u32>,
    n: u32,
) {
    grid.scroll_horizontally(viewport, images, top, bottom, columns, i64::from(n));
}

impl Grid {
    /// Shift the selected columns left for a negative delta or right for a
    /// positive delta.
    pub(crate) fn scroll_horizontally(
        &mut self,
        viewport: &Viewport,
        images: &mut BTreeMap<u64, PlacedImage>,
        top: u32,
        bottom: u32,
        columns: Range<u32>,
        delta: i64,
    ) {
        let count = delta
            .unsigned_abs()
            .min(u64::from(columns.end.saturating_sub(columns.start)));
        if count == 0 {
            return;
        }
        let direction = if delta < 0 {
            HorizontalDirection::Left
        } else {
            HorizontalDirection::Right
        };
        let first_visible = self.ensure_viewport_rows(viewport);
        let rows = first_visible + top as usize..first_visible + bottom as usize + 1;
        let cols = columns.start as usize..columns.end as usize;
        self.record_scrolled_rows(rows.clone());
        shift_rows_horizontally(self, images, rows, cols, count as usize, direction);
    }
}

pub(crate) fn insert_cols(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    columns: Range<u32>,
    top: u32,
    bottom: u32,
    n: u32,
) {
    shift_columns(
        grid,
        viewport,
        images,
        columns,
        top,
        bottom,
        n,
        HorizontalDirection::Right,
    );
}

pub(crate) fn delete_cols(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    columns: Range<u32>,
    top: u32,
    bottom: u32,
    n: u32,
) {
    shift_columns(
        grid,
        viewport,
        images,
        columns,
        top,
        bottom,
        n,
        HorizontalDirection::Left,
    );
}

fn shift_columns(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    columns: Range<u32>,
    top: u32,
    bottom: u32,
    n: u32,
    direction: HorizontalDirection,
) {
    let count = n.min(columns.end.saturating_sub(columns.start)) as usize;
    if count == 0 {
        return;
    }
    let first_visible = grid.ensure_viewport_rows(viewport);
    let rows = first_visible + top as usize..first_visible + bottom as usize + 1;
    let cols = columns.start as usize..columns.end as usize;
    shift_rows_horizontally(grid, images, rows, cols, count, direction);
}

#[cfg(test)]
mod tests {
    use crate::selection::Selection;
    use crate::selection::SelectionMode;
    use crate::selection::SelectionPoint;
    use crate::selection::selection_text;
    use crate::test_support::TestTerm;

    #[test]
    fn rectangular_scrolling_keeps_moved_text_in_the_wrapped_row() {
        for (text, scroll, row) in [("abc界XY", b"\x1b[S", 0), ("  XY\r\nabc界", b"\x1b[T", 1)] {
            let mut term = TestTerm::new(4, 3, 0, 16, 8);
            term.process(text.as_bytes());
            term.process(b"\x1b[?69h\x1b[3;4s");
            term.process(scroll);
            assert_eq!(term.row_text(row as u32), "abXY");
            let anchor = SelectionPoint { row, col: 0 };
            let selection = Selection {
                anchor,
                head: SelectionPoint {
                    row: row + 1,
                    col: 0,
                },
                mode: SelectionMode::Exact,
                origin: anchor,
            };
            let copied = selection_text(Some(&selection), &term.pane.active).unwrap();
            assert!(copied.starts_with("abXY"), "{copied:?}");
        }
    }
}

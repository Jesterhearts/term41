use smol_str::SmolStr;

use super::cell::cell_style;
use super::cell::clear_overlapping_cells;
use super::cell::fill_row_style;
use super::grapheme::combine_graphemes;
use super::target::WriteTarget;
use super::target::insert_end_col;
use super::wrap::wrapped_predecessor;
use crate::Screen;
use crate::TextSlice;
use crate::Viewport;
use crate::screen::current_row_display_cols;
use crate::screen::grid;
use crate::screen::row::blank_cell;
use crate::screen::row::continuation_cell;
use crate::screen::{
    self,
};
use crate::text_size::MAX_TEXT_BYTES;

pub(super) fn extend_sized_predecessor(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    suffix: &str,
    insert_mode: bool,
) -> Option<(SmolStr, usize)> {
    if !matches!(target, WriteTarget::Main { .. }) || suffix.is_ascii() {
        return None;
    }
    let active_row = screen::active_row_index(screen, viewport);
    let (row, col) = if let Some(col) = screen.cursor.col.checked_sub(1) {
        (active_row, col as usize)
    } else {
        wrapped_predecessor(screen, active_row)?
    };
    let slice = screen.grid.rows.get(row)?.sized_text_at(col)?;
    if slice.row_offset != 0
        || slice.columns().end != col + 1
        || slice.text.len().saturating_add(suffix.len()) > MAX_TEXT_BYTES
    {
        return None;
    }
    let previous = &slice.text[usize::from(slice.last_grapheme_start)..];
    // A standalone prepend mark belongs with the next base.
    let extended = combine_graphemes(previous, suffix)?;
    let text = if slice.last_grapheme_start == 0 {
        extended.clone()
    } else {
        SmolStr::from_iter([slice.text.as_str(), suffix])
    };
    let width = crate::sized_grapheme_width(&extended);
    let natural_width = width * usize::from(slice.size.columns_per_cell());
    let col = slice.col;
    let occupied_width = if slice.natural_width && natural_width > slice.width && row == active_row
    {
        grow_predecessor(
            screen,
            viewport,
            row,
            &slice.clone(),
            natural_width,
            insert_mode,
        )
    } else {
        slice.width
    };
    grid::sized::replace_text(&mut screen.grid, row, col, occupied_width, text);
    Some((extended, width))
}

/// Grow the block in place if its trailing cells fit. Otherwise keep its
/// occupied width so the suffix can still be rendered on the existing block.
fn grow_predecessor(
    screen: &mut Screen,
    viewport: &Viewport,
    top: usize,
    slice: &TextSlice,
    width: usize,
    insert_mode: bool,
) -> usize {
    let viewport = &screen::screen_viewport(screen, viewport);
    let extra = slice.columns().end..slice.col + width;
    let display_cols = current_row_display_cols(screen, viewport);
    let cols = if slice.col <= screen.right_margin as usize {
        display_cols.min(screen.right_margin + 1)
    } else {
        display_cols
    };
    if extra.end > cols as usize
        || screen.grid.rows[top]
            .sized_text
            .iter()
            .any(|slice| slice.row_offset != 0 && slice.intersects(&extra))
    {
        return slice.width;
    }

    let rows = top..top + usize::from(slice.size.rows());
    if insert_mode {
        let end_col = insert_end_col(screen, viewport, slice.col as u32);
        grid::sized::insert_columns(
            &mut screen.grid,
            &mut screen.images,
            rows.clone(),
            extra.start..end_col as usize,
            extra.len(),
        );
    }
    for (offset, row) in rows.enumerate() {
        screen.grid.track_command_cell_edit(row, extra.clone());
        grid::sized::erase_intersecting(&mut screen.grid, row, extra.clone(), false);
        crate::screen::placement::clear_anchored_cells(
            &mut screen.images,
            row,
            row + 1,
            extra.start,
            extra.end,
        );
        screen.grid.track_row_damage(row);
        let row = &mut screen.grid.rows[row];
        let style = cell_style(row, slice.col);
        if row.has_wide_cells {
            clear_overlapping_cells(row, extra.start, extra.end, style);
        }
        if offset == 0 {
            if row.wrap_end.is_some_and(|end| extra.end > end) {
                row.wrap_end = None;
            }
            row.cells[extra.clone()].fill(continuation_cell());
            row.has_wide_cells = true;
        } else {
            row.cells[extra.clone()].fill_with(blank_cell);
        }
        fill_row_style(row, extra.start, extra.len(), style);
    }
    screen.cursor.col = extra.end as u32;
    width
}

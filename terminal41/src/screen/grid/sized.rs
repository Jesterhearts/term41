use std::ops::Range;

use font41::attrs::CellAttrs;
use smol_str::SmolStr;

use super::Grid;

pub(crate) fn erase_intersecting(
    grid: &mut Grid,
    row: usize,
    columns: Range<usize>,
    selective: bool,
) {
    while let Some(slice) = grid.rows[row].sized_text.iter().find(|slice| {
        slice.intersects(&columns)
            && (!selective || !grid.rows[row].attrs[slice.col].contains(CellAttrs::PROTECTED))
    }) {
        erase_block(grid, row, slice.col, slice.row_offset);
    }
}

fn erase_block(
    grid: &mut Grid,
    row: usize,
    col: usize,
    row_offset: u8,
) -> Option<()> {
    let slice = grid.rows.get(row)?.sized_text_at(col)?;
    let top = row.saturating_sub(usize::from(row_offset));
    let end =
        (row + usize::from(slice.size.rows().saturating_sub(row_offset))).min(grid.rows.len());
    for local in top..end {
        grid.track_selection_row(local);
        let row = &mut grid.rows[local];
        let Some(index) = row.sized_text.iter().position(|slice| slice.col == col) else {
            continue;
        };
        let columns = row.sized_text.remove(index).columns();
        row.clear_expanded_range(
            columns,
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
    }
    grid.sized_text_changed = true;
    Some(())
}

/// Erase blocks that would straddle a row insertion, removal, or history cut.
pub(crate) fn erase_split_at(
    grid: &mut Grid,
    row: usize,
) {
    while let Some(slice) = grid
        .rows
        .get(row)
        .and_then(|row| row.sized_text.iter().find(|slice| slice.row_offset != 0))
    {
        erase_block(grid, row, slice.col, slice.row_offset);
    }
}

pub(crate) fn erase_outside_size(
    grid: &mut Grid,
    cols: usize,
    rows: u32,
) {
    for row in 0..grid.rows.len() {
        while let Some(slice) = grid.rows[row]
            .sized_text
            .iter()
            .find(|slice| slice.columns().end > cols || u32::from(slice.size.rows()) > rows)
        {
            erase_block(grid, row, slice.col, slice.row_offset);
        }
    }
}

pub(super) fn erase_unfit_for_reflow(
    grid: &mut Grid,
    cols: usize,
) {
    for row in 0..grid.rows.len() {
        while let Some(slice) = grid.rows[row]
            .sized_text
            .iter()
            .find(|slice| slice.width > cols)
        {
            erase_block(grid, row, slice.col, slice.row_offset);
        }
    }
}

pub(crate) fn prepare_column_shift(
    grid: &mut Grid,
    row: usize,
    affected: Range<usize>,
    kept: Range<usize>,
    dest: usize,
) {
    while let Some(slice) = grid.rows[row].sized_text.iter().find(|slice| {
        slice.intersects(&affected)
            && (slice.size.rows() > 1 || slice.col < kept.start || slice.columns().end > kept.end)
    }) {
        erase_block(grid, row, slice.col, slice.row_offset);
    }
    for slice in &mut grid.rows[row].sized_text {
        if kept.contains(&slice.col) {
            slice.col = dest + (slice.col - kept.start);
        }
    }
}

/// Update the slices of the block anchored at `top` and `col` after painting
/// any newly occupied cells.
pub(crate) fn replace_text(
    grid: &mut Grid,
    top: usize,
    col: usize,
    width: usize,
    text: SmolStr,
) {
    let slice = grid.rows[top].sized_text_at(col).unwrap();
    let height = usize::from(slice.size.rows());
    grid.track_selection_row(top);
    grid.rows[top].invalidate_kitty_placeholders();
    grid.rows[top].cells[col] = text.clone();
    for row in grid.rows.range_mut(top..top + height) {
        let slice = row
            .sized_text
            .iter_mut()
            .find(|slice| slice.col == col)
            .unwrap();
        slice.text = text.clone();
        slice.width = width;
    }
    grid.sized_text_changed = true;
}

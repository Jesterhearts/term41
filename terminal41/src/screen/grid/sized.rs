use std::collections::BTreeMap;
use std::ops::Range;

use font41::attrs::CellAttrs;
use smol_str::SmolStr;

use super::Grid;
use crate::screen::placement::PlacedImage;
use crate::screen::placement::shift_anchored_columns;

pub(crate) fn erase_intersecting(
    grid: &mut Grid,
    row: usize,
    columns: Range<usize>,
    selective: bool,
) {
    while let Some(slice) = grid.rows[row].sized_text.iter().find(|slice| {
        slice.intersects(&columns)
            && (!selective
                || !grid.rows[row].meta[slice.col]
                    .attrs
                    .contains(CellAttrs::PROTECTED))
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
    erase_block_with(grid, row, col, row_offset, |_, _| {})
}

fn erase_block_with(
    grid: &mut Grid,
    row: usize,
    col: usize,
    row_offset: u8,
    mut on_erased: impl FnMut(usize, Range<usize>),
) -> Option<()> {
    let slice = grid.rows.get(row)?.sized_text_at(col)?;
    let top = row.saturating_sub(usize::from(row_offset));
    let end =
        (row + usize::from(slice.size.rows().saturating_sub(row_offset))).min(grid.rows.len());
    let columns = slice.columns();
    for local in top..end {
        grid.track_command_cell_edit(local, columns.clone());
        grid.track_cell_damage(local, columns.clone());
        let row = &mut grid.rows[local];
        let Some(index) = row.sized_text.iter().position(|slice| slice.col == col) else {
            continue;
        };
        row.sized_text.remove(index);
        on_erased(local, columns.clone());
        row.clear_expanded_range(
            columns.clone(),
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
    }
    grid.edits.sized_text_changed = true;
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
    first_row: usize,
    cols: usize,
    rows: u32,
) {
    erase_outside_size_with(grid, first_row, cols, rows, |_, _| {});
}

pub(crate) fn erase_outside_size_with(
    grid: &mut Grid,
    first_row: usize,
    cols: usize,
    rows: u32,
    mut on_erased: impl FnMut(usize, Range<usize>),
) {
    for row in first_row..grid.rows.len() {
        while let Some(slice) = grid.rows[row]
            .sized_text
            .iter()
            .find(|slice| slice.columns().end > cols || u32::from(slice.size.rows()) > rows)
        {
            erase_block_with(grid, row, slice.col, slice.row_offset, &mut on_erased);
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
    prepare_column_shift_in_rows(grid, row..row + 1, &affected, &kept, dest);
}

/// Insert cells across the normal-width rows occupied by a sized-text write.
/// The caller has already checked that the insertion fits inside `columns`.
pub(crate) fn insert_columns(
    grid: &mut Grid,
    images: &mut BTreeMap<u64, PlacedImage>,
    rows: Range<usize>,
    columns: Range<usize>,
    count: usize,
) {
    let dest = columns.start + count;
    let kept = columns.start..columns.end - count;
    for row in rows.clone() {
        grid.track_command_cell_edit(row, columns.clone());
        grid.track_cell_damage(row, columns.clone());
    }
    prepare_column_shift_in_rows(grid, rows.clone(), &columns, &kept, dest);
    for row in rows.clone() {
        grid.rows[row].shift_cells(
            columns.clone(),
            kept.clone(),
            dest,
            (grid.default_fg, grid.default_fg_source),
            (grid.default_bg, grid.default_bg_source),
        );
    }
    shift_anchored_columns(images, rows, columns, kept, dest);
}

fn prepare_column_shift_in_rows(
    grid: &mut Grid,
    rows: Range<usize>,
    affected: &Range<usize>,
    kept: &Range<usize>,
    dest: usize,
) {
    // Erase split blocks before moving any slice away from its shared column.
    for row in rows.clone() {
        while let Some(slice) = grid.rows[row].sized_text.iter().find(|slice| {
            let offset = usize::from(slice.row_offset);
            let height = usize::from(slice.size.rows());
            slice.intersects(affected)
                && (offset > row - rows.start
                    || height - offset > rows.end - row
                    || slice.col < kept.start
                    || slice.columns().end > kept.end)
        }) {
            erase_block(grid, row, slice.col, slice.row_offset);
        }
    }
    for row in rows {
        for slice in &mut grid.rows[row].sized_text {
            if kept.contains(&slice.col) {
                slice.col = dest + (slice.col - kept.start);
                grid.edits.sized_text_changed = true;
            }
        }
    }
}

/// Update all slices after extending the final grapheme. Its starting byte
/// must stay the same in the new text.
pub(crate) fn replace_text(
    grid: &mut Grid,
    top: usize,
    col: usize,
    width: usize,
    text: SmolStr,
) {
    let slice = grid.rows[top].sized_text_at(col).unwrap();
    let height = usize::from(slice.size.rows());
    grid.track_command_cell_edit(top, col..col + width);
    grid.track_row_damage(top);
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
    grid.edits.sized_text_changed = true;
}

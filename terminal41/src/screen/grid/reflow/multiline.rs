use std::ops::Range;

use super::Grid;
use super::LineAttr;
use super::Position;
use super::Row;
use super::move_markers_in_copied_range;

/// Reflow the text in reading order. A block is copied from its anchor,
/// reserving its lower slices before any later text is laid out.
pub(super) fn reflow(
    grid: &mut Grid,
    width: u32,
    positions: &mut [Position],
) {
    let mut source = std::mem::take(&mut grid.rows);
    let source = source.make_contiguous();
    grid.ensure_row_count(1, width);
    let mut dest = Destination {
        grid,
        width,
        row: 0,
        col: 0,
        text_end: 0,
    };
    let mut continued = true;
    let mut mapped = vec![None; positions.len()];

    for index in 0..source.len() {
        let (row, below) = source[index..].split_first_mut().unwrap();
        if !continued {
            dest.next_row(false);
        }
        if row.line_attr != LineAttr::Normal {
            while !dest.grid.rows[dest.row].sized_text.is_empty() {
                dest.next_row(false);
            }
        }
        continued = row.wrapped;
        reflow_row(row, below, &mut dest, index, positions, &mut mapped);
    }
    for (original, mapped) in positions.iter_mut().zip(mapped) {
        *original = mapped.unwrap_or(*original);
    }
}

fn reflow_row(
    source: &mut Row,
    below: &[Row],
    dest: &mut Destination<'_>,
    source_row: usize,
    positions: &[Position],
    mapped: &mut [Option<Position>],
) {
    let limit = source_text_end(source);
    let mut col = 0;
    let mut first = None;
    while col < limit {
        let slice = source.sized_text_at(col);
        let (end, height) = if let Some(slice) = slice {
            let end = slice.columns().end;
            if slice.row_offset != 0 || slice.width > dest.width as usize {
                col = end;
                continue;
            }
            (end, usize::from(slice.size.rows()))
        } else {
            let end = ordinary_cell_end(source, col, limit);
            (end, 1)
        };

        let width = (end - col).min(dest.width as usize);
        dest.fit(width);
        first.get_or_insert(dest.row);
        for (p, mapped) in positions.iter().zip(mapped.iter_mut()) {
            if (source_row..source_row + height).contains(&p.row)
                && (col..end).contains(&p.col)
                && (mapped.is_none() || p.row != source_row)
            {
                *mapped = Some(Position {
                    row: dest.row + p.row - source_row,
                    col: dest.col + (p.col - col).min(width - 1),
                });
            }
        }
        dest.copy_block(source, &below[..height - 1], col..col + width);
        move_markers_in_copied_range(
            &mut dest.grid.rows[dest.row],
            source,
            col,
            end,
            dest.col - width,
            end == limit,
        );
        col = end;
    }

    // Prompt markers follow the first piece of actual text. The original
    // column can now be in a reserved row, even after a hard line break.
    let target = &mut dest.grid.rows[first.unwrap_or(dest.row)];
    if source.prompt_start {
        target.prompt_start = true;
        target.exit_status = source.exit_status;
    }
    if source.line_attr != LineAttr::Normal {
        target.line_attr = source.line_attr;
    }
    let end = &mut dest.grid.rows[dest.row];
    if source.command_start_col.is_some() {
        end.command_start_col = Some(dest.col as u32);
    }
    if source.output_start {
        end.output_start = true;
        end.output_start_col = Some(dest.col as u32);
    }
    for (p, mapped) in positions.iter().zip(mapped) {
        if p.row == source_row {
            mapped.get_or_insert(Position {
                row: dest.row,
                col: dest.col + p.col.saturating_sub(limit),
            });
        }
    }
}

fn source_text_end(row: &Row) -> usize {
    let text_end = row
        .cells
        .iter()
        .rposition(|cell| cell != " ")
        .map_or(0, |col| col + 1);
    let ordinary_end = if row.wrapped {
        text_end
    } else {
        row.unwrapped_reflow_len(text_end)
    };
    let wrap_end = if row.wrapped {
        row.wrap_end.unwrap_or_else(|| {
            if row.sized_text.iter().all(|slice| slice.row_offset == 0) {
                row.cells.len()
            } else {
                0
            }
        })
    } else {
        0
    };
    row.sized_text
        .iter()
        .filter(|slice| slice.row_offset == 0)
        .map(|slice| slice.columns().end)
        .fold(ordinary_end.max(wrap_end), usize::max)
        .min(row.cells.len())
}

fn ordinary_cell_end(
    row: &Row,
    col: usize,
    limit: usize,
) -> usize {
    if !row.has_wide_cells {
        return col + 1;
    }
    let next = row.sized_text.partition_point(|slice| slice.col <= col);
    let limit = row
        .sized_text
        .get(next)
        .map_or(limit, |slice| limit.min(slice.col));
    col + 1
        + row.cells[col + 1..limit]
            .iter()
            .take_while(|cell| cell.is_empty())
            .count()
}

struct Destination<'a> {
    grid: &'a mut Grid,
    width: u32,
    row: usize,
    col: usize,
    text_end: usize,
}

impl Destination<'_> {
    fn next_row(
        &mut self,
        wrapped: bool,
    ) {
        let row = &mut self.grid.rows[self.row];
        row.wrapped = wrapped;
        row.wrap_end = wrapped.then_some(self.text_end);
        self.row += 1;
        self.col = 0;
        self.text_end = 0;
        self.grid.ensure_row_count(self.row + 1, self.width);
    }

    fn fit(
        &mut self,
        width: usize,
    ) {
        loop {
            if self.col + width > self.width as usize {
                self.next_row(true);
                continue;
            }
            let columns = self.col..self.col + width;
            let slices = &self.grid.rows[self.row].sized_text;
            let next = slices.partition_point(|slice| slice.columns().end <= self.col);
            if let Some(slice) = slices.get(next).filter(|slice| slice.intersects(&columns)) {
                self.col = slice.columns().end;
            } else {
                return;
            }
        }
    }

    fn copy_block(
        &mut self,
        first: &Row,
        below: &[Row],
        columns: Range<usize>,
    ) {
        self.grid
            .ensure_row_count(self.row + 1 + below.len(), self.width);
        for (offset, source) in std::iter::once(first).chain(below).enumerate() {
            self.grid.rows[self.row + offset].copy_cells_from(source, columns.clone(), self.col);
        }
        self.col += columns.len();
        self.text_end = self.col;
    }
}

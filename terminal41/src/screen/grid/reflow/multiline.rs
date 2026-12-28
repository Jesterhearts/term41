use std::ops::Range;

use super::Grid;
use super::LineAttr;
use super::Position;
use super::Row;
use super::trim_reflowed_rows;

/// Reflow the text in reading order. A block is copied from its anchor,
/// reserving its lower slices before any later text is laid out.
/// Positions are sorted by their source row and column.
pub(super) fn reflow(
    grid: &mut Grid,
    width: u32,
    positions: &mut [Position],
    max_rows: usize,
) {
    debug_assert!(positions.is_sorted_by_key(|p| (p.row, p.col)));
    let mut source = std::mem::take(&mut grid.rows).into_deque();
    let source = source.make_contiguous();
    grid.ensure_row_count(1, width);
    let popped_before = grid.total_popped;
    let mut dest = Destination {
        grid,
        width,
        max_rows,
        popped_before,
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
            while !dest.grid.rows[dest.row_index()].sized_text.is_empty() {
                dest.next_row(false);
            }
            if dest.col != 0 {
                // A narrower line could hide text already copied.
                dest.next_row(true);
            }
            let row_index = dest.row_index();
            dest.grid.rows[row_index].line_attr = row.line_attr;
        }
        continued = row.wrapped;
        reflow_row(row, below, &mut dest, index, positions, &mut mapped);
    }
    trim_reflowed_rows(dest.grid, max_rows);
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
        for offset in 0..height {
            let row = source_row + offset;
            let start = position_index(positions, row, col);
            let stop = position_index(positions, row, end);
            for (source, mapped) in positions[start..stop].iter().zip(&mut mapped[start..stop]) {
                if mapped.is_none() || offset != 0 {
                    *mapped = Some(Position {
                        row: dest.row + offset,
                        col: dest.col + (source.col - col).min(width - 1),
                    });
                }
            }
        }
        dest.copy_block(source, &below[..height - 1], col..col + width);
        let row_index = dest.row_index();
        source.marks.move_range(
            &mut dest.grid.rows[row_index].marks,
            col..end,
            dest.col - width,
            false,
        );
        col = end;
    }

    // Prompt markers follow the first piece of actual text. The original
    // column can now be in a reserved row, even after a hard line break.
    if let Some(index) = first.unwrap_or(dest.row).checked_sub(dest.first_row()) {
        let target = &mut dest.grid.rows[index];
        target.marks.bookmark |= source.marks.bookmark;
        if source.marks.prompt_start {
            target.marks.prompt_start = true;
            target.marks.authenticated_prompt = source.marks.authenticated_prompt;
            target.marks.exit_status = source.marks.exit_status;
        }
    }
    let row_index = dest.row_index();
    let end = &mut dest.grid.rows[row_index];
    if source.marks.command_start_col.is_some() {
        end.marks.command_start_col = Some(dest.col as u32);
    }
    if source.marks.output_start {
        end.marks.output_start = true;
        end.marks.output_start_col = Some(dest.col as u32);
    }
    let start = position_index(positions, source_row, 0);
    let stop = position_index(positions, source_row + 1, 0);
    for (source, mapped) in positions[start..stop].iter().zip(&mut mapped[start..stop]) {
        mapped.get_or_insert(Position {
            row: dest.row,
            col: dest.col + source.col.saturating_sub(limit),
        });
    }
}

fn position_index(
    positions: &[Position],
    row: usize,
    col: usize,
) -> usize {
    positions.partition_point(|position| (position.row, position.col) < (row, col))
}

fn source_text_end(row: &Row) -> usize {
    let text_end = row
        .cells
        .iter()
        .rposition(|cell| cell != " ")
        .map_or(0, |col| col + 1);
    let ordinary_end = if row.wrapped {
        // A lower slice can wrap with no explicit wrap end. Keep printed
        // spaces without treating unused cells beside the slice as text.
        row.extend_through_printed_spaces(text_end)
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
    max_rows: usize,
    popped_before: usize,
    row: usize,
    col: usize,
    text_end: usize,
}

impl Destination<'_> {
    fn first_row(&self) -> usize {
        self.grid.total_popped - self.popped_before
    }

    fn row_index(&self) -> usize {
        self.row - self.first_row()
    }

    fn next_row(
        &mut self,
        wrapped: bool,
    ) {
        let index = self.row_index();
        let row = &mut self.grid.rows[index];
        row.wrapped = wrapped;
        row.wrap_end = wrapped.then_some(self.text_end);
        if index == self.max_rows {
            // Only finished rows count toward the budget while laying out
            // text. The current row and the reserved slices below it stay.
            let keep = self.grid.rows.len() - 1;
            trim_reflowed_rows(self.grid, keep);
        }
        self.row += 1;
        self.col = 0;
        self.text_end = 0;
        self.grid.ensure_row_count(self.row_index() + 1, self.width);
    }

    fn fit(
        &mut self,
        width: usize,
    ) {
        loop {
            let row = &self.grid.rows[self.row_index()];
            let capacity = row.line_attr.display_cols(self.width) as usize;
            if self.col + width > capacity {
                self.next_row(true);
                continue;
            }
            let columns = self.col..self.col + width;
            let slices = &row.sized_text;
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
        let row_index = self.row_index();
        self.grid
            .ensure_row_count(row_index + 1 + below.len(), self.width);
        for (offset, source) in std::iter::once(first).chain(below).enumerate() {
            self.grid.rows[row_index + offset].copy_cells_from(source, columns.clone(), self.col);
        }
        self.col += columns.len();
        self.text_end = self.col;
    }
}

#[cfg(test)]
mod tests {
    use super::LineAttr;
    use super::Position;
    use super::reflow;
    use crate::test_support::TestTerm;

    #[test]
    fn resize_wraps_multiline_text_at_the_double_width_row_capacity() {
        let mut term = TestTerm::new(8, 4, 100, 16, 8);
        term.process(b"\x1b#6ABCDEF\x1b]66;s=2;G\x07");

        term.resize(10, 4);

        assert_eq!(term.row_text(0), "ABCDE     ");
        assert_eq!(term.visible_row(0).line_attr, LineAttr::DoubleWidth);
        assert_eq!(term.visible_row(0).wrap_end, Some(5));
        assert_eq!(
            term.visible_row(1).cells(),
            &["F", "G", "", " ", " ", " ", " ", " ", " ", " "]
        );
        assert_eq!(term.visible_row(1).line_attr, LineAttr::Normal);
        assert_eq!(term.visible_row(1).sized_text()[0].columns(), 1..3);
        assert_eq!(term.visible_row(2).sized_text()[0].columns(), 1..3);
        assert_eq!(term.cursor(), (1, 3));
    }

    #[test]
    fn long_multiline_segment_retains_only_its_tail_without_changing_layout() {
        let lay_out = |max_rows| {
            let mut term = TestTerm::new(256, 3, 0, 16, 8);
            term.process("x".repeat(250).as_bytes());
            term.process(b"\x1b]66;s=3;A\x07xyz\r\nabcdefgh\r\nij");
            let grid = &mut term.pane.active.grid;
            assert_eq!(grid.rows[0].sized_text()[0].size.rows(), 3);
            grid.rows[1].marks.prompt_start = true;
            grid.rows[2].marks.command_start_col = Some(1);
            let mut positions = [
                Position { row: 0, col: 250 },
                Position { row: 1, col: 250 },
                Position { row: 2, col: 1 },
            ];
            reflow(grid, 4, &mut positions, max_rows);
            (term, positions.map(|p| (p.row, p.col)))
        };
        let (full, full_positions) = lay_out(usize::MAX);
        let full_rows = &full.pane.active.grid.rows;
        assert!(full_rows.len() > 60);

        for budget in [1, 2, 4] {
            let (bounded, bounded_positions) = lay_out(budget);
            let grid = &bounded.pane.active.grid;
            assert_eq!(grid.rows.len(), budget);
            assert_eq!(grid.total_popped, full_rows.len() - budget);
            assert_eq!(
                grid.last_popped_wrapped,
                full_rows[grid.total_popped - 1].wrapped
            );
            assert!(grid.rows.capacity() <= 2 * (budget + 3));
            assert_eq!(bounded_positions, full_positions);
            for (row, expected) in grid
                .rows
                .iter()
                .zip(full_rows.iter().skip(grid.total_popped))
            {
                assert_eq!(row.cells, expected.cells);
                assert_eq!(row.sized_text, expected.sized_text);
                assert_eq!(row.marks.prompt_start, expected.marks.prompt_start);
                assert_eq!(
                    row.marks.command_start_col,
                    expected.marks.command_start_col
                );
                assert_eq!(row.wrapped, expected.wrapped);
                assert_eq!(row.wrap_end, expected.wrap_end);
            }
        }
    }
}

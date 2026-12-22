use std::iter::Peekable;
use std::ops::Range;
use std::vec::IntoIter;

use crate::screen::grid::Grid;
use crate::screen::row::LineAttr;
use crate::screen::row::Row;

mod multiline;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Position {
    pub row: usize,
    pub col: usize,
}

#[cfg(test)]
pub(crate) fn reflow(
    grid: &mut Grid,
    new_width: u32,
) {
    reflow_rows(grid, new_width, &mut [], usize::MAX);
}

pub(crate) fn reflow_rows(
    grid: &mut Grid,
    new_width: u32,
    positions: &mut [Position],
    max_rows: usize,
) {
    if grid.rows.is_empty() || grid.rows[0].len() == new_width {
        return;
    }

    discard_hidden_cells(grid);
    if grid
        .rows
        .iter()
        .any(|row| row.sized_text.iter().any(|slice| slice.size.rows() > 1))
    {
        let max_rows = if new_width < grid.rows[0].len() {
            max_rows
        } else {
            usize::MAX
        };
        reflow_mixed_rows(grid, new_width, positions, max_rows);
    } else {
        reflow_linear_rows(grid, new_width, positions, max_rows);
    }
    // Trimming blank tail rows before reflow can leave the last retained row
    // marked as wrapped even though there is no continuation to join.
    if let Some(last) = grid.rows.back_mut() {
        last.wrapped = false;
        last.wrap_end = None;
    }
}

fn discard_hidden_cells(grid: &mut Grid) {
    for row in grid.rows.iter_mut() {
        let len = row.len() as usize;
        let visible_end = row.line_attr.display_cols(row.len()) as usize;
        if visible_end >= len {
            continue;
        }
        // Rectangle edits address the backing grid. Hidden cells are not part
        // of the logical line, but a visible wide anchor may need its second
        // cell.
        let content_end = row
            .grapheme_span_at(visible_end)
            .filter(|span| span.start < visible_end)
            .map_or(visible_end, |span| span.end);
        row.clear_expanded_range(
            content_end..len,
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
        if row.wrapped {
            row.wrap_end = Some(row.wrap_end.unwrap_or(content_end).min(content_end));
        }
    }
}

fn reflow_linear_rows(
    grid: &mut Grid,
    new_width: u32,
    positions: &mut [Position],
    max_rows: usize,
) {
    let Some(first) = grid.rows.front() else {
        return;
    };
    let old_width = first.len();
    super::sized::erase_unfit_for_reflow(grid, new_width as usize);
    if new_width > old_width {
        grow(grid, new_width as usize, positions);
    } else {
        shrink(grid, new_width, positions, max_rows);
    }
}

fn reflow_mixed_rows(
    grid: &mut Grid,
    new_width: u32,
    positions: &mut [Position],
    max_rows: usize,
) {
    // Do not split a soft-wrapped line or the rows occupied by a rectangle.
    // Unrelated lines can still use the ordinary row reflow.
    let mut segments: Vec<(usize, bool)> = Vec::new();
    let mut through = 0;
    let mut has_multiline = false;
    let last = grid.rows.len() - 1;
    for (index, row) in grid.rows.iter().enumerate() {
        for slice in &row.sized_text {
            if slice.row_offset == 0 && slice.size.rows() > 1 {
                through = through.max(index + usize::from(slice.size.rows()) - 1);
                has_multiline = true;
            }
        }
        if (index >= through && !row.wrapped) || index == last {
            let end = index + 1;
            if !has_multiline && let Some((previous_end, false)) = segments.last_mut() {
                *previous_end = end;
            } else {
                segments.push((end, has_multiline));
            }
            has_multiline = false;
        }
    }

    let mut source = std::mem::take(&mut grid.rows).into_iter();
    let mut output = super::GridRows::default();
    let mut start = 0;
    // Positions include discarded rows. The resize caller subtracts the
    // front trim when resolving them in the retained grid.
    let mut destination_start = 0;
    let popped_at_start = grid.total_popped;
    let mut ordered = positions_in_source_order(positions);
    let mut remaining = ordered.as_mut_slice();
    let mut segment_positions = Vec::new();
    for (end, has_multiline) in segments {
        grid.rows.extend(source.by_ref().take(end - start));
        let count = remaining.partition_point(|p| p.row < end);
        let (segment, rest) = std::mem::take(&mut remaining).split_at_mut(count);
        remaining = rest;
        segment_positions.clear();
        segment_positions.extend(segment.iter().map(|p| Position {
            row: p.row - start,
            col: p.col,
        }));
        let popped_before = grid.total_popped;
        if has_multiline {
            multiline::reflow(grid, new_width, &mut segment_positions, max_rows);
        } else {
            reflow_linear_rows(grid, new_width, &mut segment_positions, max_rows);
        }
        for (original, p) in segment.iter_mut().zip(&segment_positions) {
            **original = Position {
                row: destination_start + p.row,
                col: p.col,
            };
        }
        let segment_popped = grid.total_popped - popped_before;
        destination_start += segment_popped + grid.rows.len();

        // Keep both the completed output and the current segment bounded,
        // then free any displaced rows before appending the segment.
        let mut segment = std::mem::replace(&mut grid.rows, output);
        if segment_popped > 0 {
            // The segment already filled the budget. Its last popped row is
            // newer than any of the rows it now displaces.
            grid.total_popped += grid.rows.len();
            grid.rows.clear();
        } else {
            trim_reflowed_rows(grid, max_rows - segment.len());
        }
        grid.rows.append(&mut segment);
        output = std::mem::take(&mut grid.rows);
        start = end;
    }
    grid.rows = output;
    // Wait until placement is finished so trimming a block's anchor cannot
    // release the reservations below it while text is still flowing around it.
    if grid.total_popped > popped_at_start {
        super::sized::erase_split_at(grid, 0);
    }
}

fn trim_reflowed_rows(
    grid: &mut Grid,
    max_rows: usize,
) {
    let excess = grid.rows.len().saturating_sub(max_rows);
    if let Some(last) = grid.rows.drain(..excess).next_back() {
        grid.total_popped += excess;
        grid.last_popped_wrapped = last.wrapped;
    }
}

fn grow(
    grid: &mut Grid,
    new_width: usize,
    positions: &mut [Position],
) {
    let fg = grid.default_fg;
    let fg_source = grid.default_fg_source;
    let bg = grid.default_bg;
    let bg_source = grid.default_bg_source;
    for p in positions.iter_mut() {
        if p.col == 1 && grid.rows.get(p.row).is_some_and(|row| row.clipped_wide) {
            p.col = 2;
        }
    }
    let mut positions = OrderedPositions::new(positions);
    for row in grid.rows.iter_mut() {
        if row.clipped_wide {
            row.resize_styled(2, fg, fg_source, bg, bg_source);
        }
    }
    let mut dst = 0;
    let mut dst_col = grid.rows[0].reflow_len();
    let mut src = 1;
    let mut src_col: usize = 0;
    let mut dst_is_scratch = false;

    while dst < grid.rows.len() && src < grid.rows.len() {
        grid.rows[dst].resize_styled(new_width as u32, fg, fg_source, bg, bg_source);

        if !grid.rows[dst].wrapped {
            dst += 1;
            dst_is_scratch = dst < src;
            dst_col = if dst == src && grid.rows[dst].wrapped {
                grid.rows[dst].reflow_len()
            } else {
                0
            };
            if dst == src {
                src += 1;
            }
            continue;
        }

        let (d, s) = split_current_next(grid, dst, src);
        dst_is_scratch = false;
        if dst_col == 0 {
            d.line_attr = s.line_attr;
        }
        let target_cols = d.line_attr.display_cols(new_width as u32) as usize;
        let s_content = s.reflow_len();
        let available_end = src_col + target_cols.saturating_sub(dst_col);
        let limit = available_end.min(s_content);
        let boundary = s.block_boundary(limit);
        let n = boundary - src_col;
        let copy_end = if !s.wrapped && boundary == s_content {
            s.cells.len().min(available_end)
        } else {
            boundary
        };
        d.copy_cells_from(s, src_col..copy_end, dst_col);
        if boundary == s_content || n > 0 {
            let last = if boundary == s_content {
                usize::MAX
            } else {
                boundary - 1
            };
            positions.map(src, last, dst, |col| dst_col + col - src_col);
        }
        move_markers_in_copied_range(d, s, src_col, copy_end, dst_col, boundary == s_content);
        dst_col += n;
        src_col += n;

        if src_col >= s_content {
            d.wrapped = s.wrapped;
            d.wrap_end = d.wrapped.then_some(dst_col);
            s.clear_styled(fg, fg_source, bg, bg_source);
            s.line_attr = LineAttr::Normal;
            s.wrapped = true;
            src += 1;
            src_col = 0;
        }

        if dst_col >= target_cols || boundary < limit {
            if src_col > 0 {
                grid.rows[dst].wrapped = true;
            }
            if grid.rows[dst].wrapped {
                grid.rows[dst].wrap_end = Some(dst_col);
            }
            dst += 1;
            dst_is_scratch = dst < src;
            dst_col = 0;
            if dst == src {
                let content = grid.rows[dst].reflow_len();
                positions.map(src, usize::MAX, dst, |col| col.saturating_sub(src_col));
                grid.rows[dst].copy_within(src_col.., 0);
                shift_sized_text_left(&mut grid.rows[dst], src_col);
                shift_markers_left(&mut grid.rows[dst], src_col);
                let len = grid.rows[dst].len() as usize;
                grid.rows[dst].clear_expanded_range(
                    len - src_col..len,
                    fg,
                    fg_source,
                    bg,
                    bg_source,
                );
                dst_col = content - src_col;
                grid.rows[dst].wrap_end = grid.rows[dst].wrapped.then_some(dst_col);
                src += 1;
                src_col = 0;
            }
        }
    }

    if dst_is_scratch {
        grid.rows.truncate(dst);
    } else {
        grid.rows[dst].resize_styled(new_width as u32, fg, fg_source, bg, bg_source);
        grid.rows.truncate(dst + 1);
    }
}

fn shrink(
    grid: &mut Grid,
    new_width: u32,
    positions: &mut [Position],
    max_rows: usize,
) {
    let source_rows = grid.rows.len();
    let mut source = std::mem::take(&mut grid.rows)
        .into_iter()
        .enumerate()
        .peekable();
    let mut positions = OrderedPositions::new(positions);
    let mut dst_row = 0;
    let mut start = 0;
    while let Some((src_row, mut line)) = source.next() {
        let content = line.reflow_len();
        let len = line.len() as usize;
        // Keep the source rows in place. Each output row owns only its chunk,
        // and no split copies or allocates space for the remaining suffix.
        while len - start > new_width as usize {
            let target_cols = line.line_attr.display_cols(new_width) as usize;
            if content - start <= target_cols {
                break;
            }
            let boundary = line.block_boundary(start + target_cols);
            let clipped_wide = boundary == start;
            // At one writable column, keep the wide glyph's anchor.
            let end = if clipped_wide { start + 2 } else { boundary };
            if clipped_wide && end == content {
                break;
            }
            let mut piece = shrink_piece(grid, &mut line, start..end, new_width);
            piece.wrapped = true;
            piece.wrap_end = (end - start < new_width as usize).then_some(end - start);
            move_markers_after_split(&mut piece, &mut line, (end - start) as u32);
            positions.map(src_row, end - 1, dst_row, |col| {
                if end - start > target_cols {
                    0
                } else {
                    col - start
                }
            });
            push_reflowed_row(grid, piece, max_rows);
            line.line_attr = LineAttr::Normal;
            start = end;
            dst_row += 1;
        }

        let target_cols = line.line_attr.display_cols(new_width) as usize;
        let clipped_last = len - start > new_width as usize && content - start > target_cols;
        // Only an explicit short wrap (or a shortened fragment) can have room
        // to pull text from the next source row.
        let can_pull =
            !clipped_last && (len - start <= new_width as usize || line.wrap_end.is_some());
        let mut filled = line.wrap_end.unwrap_or(len) - start;
        let mut piece = shrink_piece(grid, &mut line, start..len, new_width);
        piece.wrapped = line.wrapped && (can_pull || clipped_last);
        positions.map(src_row, usize::MAX, dst_row, |col| {
            if clipped_last {
                usize::from(col >= start + 2)
            } else {
                col - start
            }
        });

        start = 0;
        while can_pull
            && piece.wrapped
            && filled < target_cols
            && let Some((next, continuation)) = source.peek_mut()
        {
            let next_content = continuation.reflow_len();
            let to_copy = continuation.block_boundary((target_cols - filled).min(next_content));
            let consumed = to_copy >= next_content;
            if consumed || to_copy > 0 {
                let last = if consumed { usize::MAX } else { to_copy - 1 };
                positions.map(*next, last, dst_row, |col| filled + col);
            }
            if to_copy > 0 {
                piece.copy_cells_from(continuation, 0..to_copy, filled);
            }
            move_markers_in_copied_range(&mut piece, continuation, 0, to_copy, filled, consumed);
            filled += to_copy;
            if consumed {
                piece.wrapped = continuation.wrapped;
                source.next();
            } else {
                start = to_copy;
                shift_markers_left(continuation, start);
                continuation.wrap_end = continuation.wrapped.then_some(next_content);
                break;
            }
        }

        if clipped_last {
            filled = 2;
        }
        piece.wrap_end = (piece.wrapped && filled < new_width as usize).then_some(filled);
        push_reflowed_row(grid, piece, max_rows);
        dst_row += 1;
    }
    positions.rebase_after_source(source_rows, dst_row);
}

fn shrink_piece(
    grid: &Grid,
    line: &mut Row,
    columns: Range<usize>,
    new_width: u32,
) -> Row {
    // Copy the continuation cell too so truncate can detect a clipped glyph.
    let end = columns.end.min(columns.start + (new_width as usize).max(2));
    let mut piece = line.snap_range(columns.start, end);
    let first = line
        .sized_text
        .partition_point(|slice| slice.col < columns.start);
    piece.sized_text.extend(
        line.sized_text[first..]
            .iter()
            .take_while(|slice| slice.col < columns.end.min(columns.start + new_width as usize))
            .cloned()
            .map(|mut slice| {
                slice.col -= columns.start;
                slice
            }),
    );
    piece.line_attr = line.line_attr;
    piece.prompt_start = std::mem::take(&mut line.prompt_start);
    piece.bookmark = std::mem::take(&mut line.bookmark);
    piece.authenticated_prompt = line.authenticated_prompt.take();
    piece.exit_status = line.exit_status.take();
    piece.command_start_col = line.command_start_col.take();
    piece.output_start = std::mem::take(&mut line.output_start);
    piece.output_start_col = line.output_start_col.take();
    if piece.len() > new_width {
        piece.truncate(new_width);
    } else if piece.len() < new_width {
        piece.resize_styled(
            new_width,
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
    }
    piece
}

fn positions_in_source_order(positions: &mut [Position]) -> Vec<&mut Position> {
    // Keep the caller's indices stable while visiting each source position
    // once, even when a source row is split across several destinations.
    let mut ordered: Vec<_> = positions.iter_mut().collect();
    ordered.sort_unstable_by_key(|p| (p.row, p.col));
    ordered
}

struct OrderedPositions<'a> {
    remaining: Peekable<IntoIter<&'a mut Position>>,
}

impl<'a> OrderedPositions<'a> {
    fn new(positions: &'a mut [Position]) -> Self {
        Self {
            remaining: positions_in_source_order(positions).into_iter().peekable(),
        }
    }

    fn map(
        &mut self,
        src_row: usize,
        last_col: usize,
        dst_row: usize,
        map_col: impl Fn(usize) -> usize,
    ) {
        // During growth, some rows are already in place and need no mapping.
        while self.remaining.next_if(|p| p.row < src_row).is_some() {}
        while let Some(p) = self
            .remaining
            .next_if(|p| p.row == src_row && p.col <= last_col)
        {
            p.row = dst_row;
            p.col = map_col(p.col);
        }
    }

    fn rebase_after_source(
        self,
        source_rows: usize,
        dst_rows: usize,
    ) {
        for p in self.remaining {
            p.row = dst_rows + (p.row - source_rows);
        }
    }
}

fn push_reflowed_row(
    grid: &mut Grid,
    row: Row,
    max_rows: usize,
) {
    grid.rows.push_back(row);
    if grid.rows.len() > max_rows {
        grid.pop_front_row();
    }
}

fn shift_sized_text_left(
    row: &mut Row,
    columns: usize,
) {
    row.sized_text.retain_mut(|slice| {
        let Some(col) = slice.col.checked_sub(columns) else {
            return false;
        };
        slice.col = col;
        true
    });
}

fn move_markers_after_split(
    row: &mut Row,
    overflow: &mut Row,
    split_col: u32,
) {
    let split_col = split_col as usize;
    move_command_start_after_split(row, overflow, split_col);
    move_output_start_after_split(row, overflow, split_col);
}

fn move_command_start_after_split(
    row: &mut Row,
    overflow: &mut Row,
    split_col: usize,
) {
    let Some(col) = row.command_start_col else {
        return;
    };
    let col = col as usize;
    if col < split_col {
        return;
    }
    row.command_start_col = None;
    overflow.command_start_col = Some((col - split_col) as u32);
}

fn move_output_start_after_split(
    row: &mut Row,
    overflow: &mut Row,
    split_col: usize,
) {
    if !row.output_start {
        return;
    }
    let col = row.output_start_col.unwrap_or(0) as usize;
    if col < split_col {
        return;
    }
    row.output_start = false;
    row.output_start_col = None;
    overflow.output_start = true;
    overflow.output_start_col = Some((col - split_col) as u32);
}

fn move_markers_in_copied_range(
    dst: &mut Row,
    src: &mut Row,
    src_start: usize,
    src_end: usize,
    dst_start: usize,
    consumed: bool,
) {
    if src_start == 0 && (src_end > 0 || consumed) {
        dst.bookmark |= std::mem::take(&mut src.bookmark);
    }
    if src_start == 0 && (src_end > 0 || consumed) && src.prompt_start {
        dst.prompt_start = true;
        dst.authenticated_prompt = src.authenticated_prompt.take();
        dst.exit_status = src.exit_status.take();
        src.prompt_start = false;
    }
    move_command_start_in_copied_range(dst, src, src_start, src_end, dst_start, consumed);
    move_output_start_in_copied_range(dst, src, src_start, src_end, dst_start, consumed);
}

fn copied_marker_column(
    col: usize,
    start: usize,
    end: usize,
    consumed: bool,
) -> Option<usize> {
    // A marker in discarded padding stays at the end of the copied row.
    (col >= start && (col < end || consumed)).then(|| col.min(end) - start)
}

fn move_command_start_in_copied_range(
    dst: &mut Row,
    src: &mut Row,
    src_start: usize,
    src_end: usize,
    dst_start: usize,
    consumed: bool,
) {
    let Some(col) = src.command_start_col else {
        return;
    };
    let Some(col) = copied_marker_column(col as usize, src_start, src_end, consumed) else {
        return;
    };
    src.command_start_col = None;
    dst.command_start_col = Some((dst_start + col) as u32);
}

fn move_output_start_in_copied_range(
    dst: &mut Row,
    src: &mut Row,
    src_start: usize,
    src_end: usize,
    dst_start: usize,
    consumed: bool,
) {
    if !src.output_start {
        return;
    }
    let col = src.output_start_col.unwrap_or(0);
    let Some(col) = copied_marker_column(col as usize, src_start, src_end, consumed) else {
        return;
    };
    src.output_start = false;
    src.output_start_col = None;
    dst.output_start = true;
    dst.output_start_col = Some((dst_start + col) as u32);
}

fn shift_markers_left(
    row: &mut Row,
    amount: usize,
) {
    if amount == 0 {
        return;
    }
    if let Some(col) = row.command_start_col {
        row.command_start_col = col.checked_sub(amount as u32);
    }
    if row.output_start {
        let col = row.output_start_col.unwrap_or(0) as usize;
        if col >= amount {
            row.output_start_col = Some((col - amount) as u32);
        } else {
            row.output_start = false;
            row.output_start_col = None;
        }
    }
}

fn split_current_next(
    grid: &mut Grid,
    row: usize,
    next: usize,
) -> (&mut Row, &mut Row) {
    let (front, back) = grid.rows.as_mut_slices();

    if row < front.len() && next >= front.len() {
        let next = next - front.len();
        (&mut front[row], &mut back[next])
    } else if next < front.len() && row >= front.len() {
        (&mut back[row - front.len()], &mut front[next])
    } else if next < front.len() {
        let (first, second) = front.split_at_mut(next);
        (&mut first[row], &mut second[0])
    } else {
        let (first, second) = back.split_at_mut(next - front.len());
        (&mut first[row - front.len()], &mut second[0])
    }
}

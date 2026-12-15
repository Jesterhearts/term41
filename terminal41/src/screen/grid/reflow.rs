use crate::screen::grid::Grid;
use crate::screen::row::LineAttr;
use crate::screen::row::Row;
use crate::screen::row::cells_contain_wide;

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

    if grid
        .rows
        .iter()
        .any(|row| row.sized_text.iter().any(|slice| slice.size.rows() > 1))
    {
        reflow_mixed_rows(grid, new_width, positions);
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
    let mut output = std::collections::VecDeque::new();
    let mut start = 0;
    let source_positions = positions.to_vec();
    for (end, has_multiline) in segments {
        grid.rows.extend(source.by_ref().take(end - start));
        let segment_indices = source_positions
            .iter()
            .enumerate()
            .filter_map(|(index, p)| (start..end).contains(&p.row).then_some(index))
            .collect::<Vec<_>>();
        let mut segment_positions = segment_indices
            .iter()
            .map(|&index| {
                let p = source_positions[index];
                Position {
                    row: p.row - start,
                    col: p.col,
                }
            })
            .collect::<Vec<_>>();
        if has_multiline {
            multiline::reflow(grid, new_width, &mut segment_positions);
        } else {
            reflow_linear_rows(grid, new_width, &mut segment_positions, usize::MAX);
        }
        for (index, mut position) in segment_indices.into_iter().zip(segment_positions) {
            position.row += output.len();
            positions[index] = position;
        }
        output.append(&mut grid.rows);
        start = end;
    }
    grid.rows = output;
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
    for row in &mut grid.rows {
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
        move_positions_in_copied_range(
            positions,
            src,
            src_col,
            src_col + n,
            dst,
            dst_col,
            s_content,
        );
        move_markers_in_copied_range(
            d,
            s,
            src_col,
            src_col + n,
            dst_col,
            src_col + n >= s_content,
        );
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
                for p in positions.iter_mut().filter(|p| p.row == src) {
                    p.col = p.col.saturating_sub(src_col);
                }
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
    let mut source = std::mem::take(&mut grid.rows);
    let mut row = 0;
    while let Some(mut line) = source.pop_front() {
        let content = line.reflow_len();
        let target_cols = line.line_attr.display_cols(new_width) as usize;
        if line.len() > new_width {
            if content > target_cols {
                let boundary = line.block_boundary(target_cols);
                // A wide glyph in a one-column terminal keeps its anchor,
                // as it does when printed directly at that width.
                let split = if boundary == 0 { 2 } else { boundary };
                let wrap_end = (split < new_width as usize).then_some(split);
                if split > target_cols && content == split {
                    line.truncate(new_width);
                    line.wrap_end = wrap_end.filter(|_| line.wrapped);
                    line.has_wide_cells = cells_contain_wide(&line.cells);
                    for p in positions.iter_mut().filter(|p| p.row == row) {
                        p.col = usize::from(p.col >= split);
                    }
                    push_reflowed_row(grid, line, max_rows);
                    row += 1;
                    continue;
                }
                for p in positions.iter_mut() {
                    if p.row == row && p.col >= split {
                        p.row += 1;
                        p.col -= split;
                    } else if p.row > row {
                        p.row += 1;
                    } else if p.row == row && split > target_cols {
                        p.col = 0;
                    }
                }
                let cells = line.cells.split_off(split);
                let has_wide_cells = cells_contain_wide(&cells);
                let first_slice = line.sized_text.partition_point(|slice| slice.col < split);
                let mut overflow = Row {
                    cells,
                    spaces: line.spaces.split_off(split),
                    fg: line.fg.split_off(split),
                    fg_index: line.fg_index.split_off(split),
                    bg: line.bg.split_off(split),
                    bg_index: line.bg_index.split_off(split),
                    attrs: line.attrs.split_off(split),
                    underline_color: line.underline_color.split_off(split),
                    underline_index: line.underline_index.split_off(split),
                    links: line.links.split_off(split),
                    wrapped: line.wrapped,
                    wrap_end: line.wrapped.then_some(content - split),
                    prompt_start: false,
                    command_start_col: None,
                    output_start: false,
                    output_start_col: None,
                    exit_status: None,
                    line_attr: LineAttr::Normal,
                    sized_text: line.sized_text.split_off(first_slice),
                    has_wide_cells,
                    clipped_wide: false,
                    may_have_kitty_placeholder: line.may_have_kitty_placeholder,
                    kitty_placeholders: parking_lot::Mutex::new(None),
                };
                shift_sized_text_left(&mut overflow, split);
                move_markers_after_split(&mut line, &mut overflow, split as u32);

                line.wrapped = true;
                line.wrap_end = wrap_end;
                line.resize_styled(
                    new_width,
                    grid.default_fg,
                    grid.default_fg_source,
                    grid.default_bg,
                    grid.default_bg_source,
                );
                line.has_wide_cells = cells_contain_wide(&line.cells);
                line.invalidate_kitty_placeholders();
                push_reflowed_row(grid, line, max_rows);
                source.push_front(overflow);
                row += 1;
                continue;
            }
            if line.wrap_end.is_none() {
                line.wrapped = false;
                line.truncate(new_width);
                push_reflowed_row(grid, line, max_rows);
                row += 1;
                continue;
            }
        }
        {
            let mut content = line.wrap_end.unwrap_or(line.len() as usize);
            line.resize_styled(
                new_width,
                grid.default_fg,
                grid.default_fg_source,
                grid.default_bg,
                grid.default_bg_source,
            );

            while line.wrapped
                && let Some(continuation) = source.front_mut()
            {
                let room = target_cols.saturating_sub(content);
                if room == 0 {
                    break;
                }

                let next = row + 1;
                let next_content = continuation.reflow_len();
                let to_copy = continuation.block_boundary(room.min(next_content));
                move_positions_in_copied_range(
                    positions,
                    next,
                    0,
                    to_copy,
                    row,
                    content,
                    next_content,
                );

                if to_copy > 0 {
                    line.copy_cells_from(continuation, 0..to_copy, content);
                    move_markers_in_copied_range(
                        &mut line,
                        continuation,
                        0,
                        to_copy,
                        content,
                        to_copy >= next_content,
                    );
                }

                content += to_copy;
                if to_copy >= next_content {
                    line.wrapped = continuation.wrapped;
                    source.pop_front();
                    for p in positions.iter_mut().filter(|p| p.row > next) {
                        p.row -= 1;
                    }
                } else {
                    for p in positions.iter_mut().filter(|p| p.row == next) {
                        p.col -= to_copy;
                    }
                    continuation.copy_within(to_copy.., 0);
                    shift_sized_text_left(continuation, to_copy);
                    shift_markers_left(continuation, to_copy);
                    let remaining = continuation.len() as usize - to_copy;
                    continuation.truncate(remaining as u32);
                    continuation.wrap_end = continuation.wrapped.then_some(next_content - to_copy);
                    break;
                }
            }
            line.wrap_end = (line.wrapped && content < new_width as usize).then_some(content);
        }
        push_reflowed_row(grid, line, max_rows);
        row += 1;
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

fn move_positions_in_copied_range(
    positions: &mut [Position],
    src_row: usize,
    src_start: usize,
    src_end: usize,
    dst_row: usize,
    dst_start: usize,
    src_content: usize,
) {
    for p in positions.iter_mut().filter(|p| {
        p.row == src_row && p.col >= src_start && (p.col < src_end || src_end == src_content)
    }) {
        p.row = dst_row;
        p.col = dst_start + p.col - src_start;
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
    include_end: bool,
) {
    move_command_start_in_copied_range(dst, src, src_start, src_end, dst_start, include_end);
    move_output_start_in_copied_range(dst, src, src_start, src_end, dst_start, include_end);
}

fn point_in_copied_range(
    col: usize,
    start: usize,
    end: usize,
    include_end: bool,
) -> bool {
    col >= start && (col < end || (include_end && col == end))
}

fn move_command_start_in_copied_range(
    dst: &mut Row,
    src: &mut Row,
    src_start: usize,
    src_end: usize,
    dst_start: usize,
    include_end: bool,
) {
    let Some(col) = src.command_start_col else {
        return;
    };
    let col = col as usize;
    if !point_in_copied_range(col, src_start, src_end, include_end) {
        return;
    }
    src.command_start_col = None;
    dst.command_start_col = Some((dst_start + col.saturating_sub(src_start)) as u32);
}

fn move_output_start_in_copied_range(
    dst: &mut Row,
    src: &mut Row,
    src_start: usize,
    src_end: usize,
    dst_start: usize,
    include_end: bool,
) {
    if !src.output_start {
        return;
    }
    let col = src.output_start_col.unwrap_or(0) as usize;
    if !point_in_copied_range(col, src_start, src_end, include_end) {
        return;
    }
    src.output_start = false;
    src.output_start_col = None;
    dst.output_start = true;
    dst.output_start_col = Some((dst_start + col.saturating_sub(src_start)) as u32);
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

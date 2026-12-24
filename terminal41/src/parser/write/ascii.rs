use super::CellStyle;
use super::cell::clear_overlapping_cells;
use super::target::WriteTarget;
use super::target::advance_target_cursor;
use super::target::prepare_ascii_cursor;
use super::target::set_target_last_char;
use super::target::target_clear_anchored_cells;
use super::target::target_cols;
use super::target::target_cursor_col;
use super::target::target_row_mut;
use super::target::target_shift_chars;
use super::target::target_style;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::charset;
use crate::parser::ascii_cell;
use crate::screen;
use crate::screen::main_print_cols;
use crate::screen::row::CellSpace;
use crate::screen::scroll;
use crate::screen::scroll::ScrollRegion;

#[inline(always)]
pub(super) fn put_ascii_run_fast(
    screen: &mut Screen,
    viewport: &Viewport,
    target: WriteTarget,
    run: &[u8],
    insert_mode: bool,
) {
    debug_assert_printable_ascii_run(run);
    let Some(style) = target_style(screen, target) else {
        return;
    };
    let mut i = 0;
    while i < run.len() {
        if run.len() - i >= viewport.cols as usize
            && matches!(target, WriteTarget::Main { .. })
            && !insert_mode
            && write_recycled_ascii_row(screen, viewport, &run[i..], style)
        {
            i += viewport.cols as usize;
            set_target_last_char(screen, target, ascii_cell(run[i - 1]), 1);
            continue;
        }
        if !prepare_ascii_cursor(screen, viewport, target) {
            // Skipping a lower slice can move the cursor past a blocked byte.
            i += 1;
            continue;
        }

        let col = target_cursor_col(screen, target).unwrap() as usize;
        let cols = target_cols(screen, viewport, target).unwrap() as usize;
        let remaining_cols = ascii_run_end(screen, viewport, target, col, cols, insert_mode) - col;
        let chunk_len = (run.len() - i).min(remaining_cols);
        if insert_mode {
            target_shift_chars(screen, viewport, target, col, chunk_len);
        }
        target_clear_anchored_cells(screen, viewport, target, col, col + chunk_len);
        write_ascii_chunk(
            target_row_mut(screen, viewport, target).unwrap(),
            col,
            &run[i..i + chunk_len],
            style,
        );
        advance_target_cursor(screen, target, chunk_len as u32);
        i += chunk_len;
        set_target_last_char(screen, target, ascii_cell(run[i - 1]), 1);
    }
}

#[inline(always)]
fn ascii_run_end(
    screen: &Screen,
    viewport: &Viewport,
    target: WriteTarget,
    col: usize,
    cols: usize,
    insert_mode: bool,
) -> usize {
    if matches!(target, WriteTarget::Status) {
        return cols;
    }
    let row = screen::active_row_index(screen, viewport);
    // In insert mode a run outside the margins stops at the left margin.
    let left = screen.left_margin as usize;
    let limit = if insert_mode && col < left {
        cols.min(left)
    } else {
        cols
    };
    screen.grid.rows[row]
        .sized_text
        .iter()
        .filter(|slice| slice.row_offset != 0 && slice.col > col)
        .map(|slice| slice.col)
        .min()
        .unwrap_or(limit)
        .min(limit)
}

pub(crate) fn paced_ascii_chunk_len(
    screen: &Screen,
    viewport: &Viewport,
    len: usize,
) -> usize {
    if screen::status_line_selected(screen) || screen.cursor.row > screen.scroll_bottom {
        return len;
    }
    let viewport = screen::screen_viewport(screen, viewport);
    let row = screen::active_row_index(screen, &viewport);
    if screen
        .grid
        .rows
        .get(row)
        .is_some_and(|row| !row.sized_text.is_empty())
    {
        // Reserved cells in lower slices can force an early wrap.
        return 1;
    }
    if !screen.autowrap {
        return len;
    }
    if screen.charset.single_shift.is_some()
        || charset::gl_charset_requires_translation(&screen.charset, screen.nrc_mode)
        || (screen.grapheme_continuation
            && screen
                .last_char
                .as_ref()
                .is_some_and(|last| !last.text.is_ascii()))
    {
        return 1;
    }
    let remaining = main_print_cols(screen, &viewport).saturating_sub(screen.cursor.col);
    // At a pending wrap, write just the byte that triggers the scroll.
    len.min(remaining.max(1) as usize)
}

/// A full row written immediately after a bottom-edge wrap can replace the
/// evicted row in one pass. Selection tracking needs the intermediate blank.
fn write_recycled_ascii_row(
    screen: &mut Screen,
    viewport: &Viewport,
    run: &[u8],
    style: CellStyle,
) -> bool {
    if screen.cursor.col != viewport.cols
        || !screen.autowrap
        || screen.cursor.row != screen.scroll_bottom
        || !matches!(
            scroll::margin_scroll_region(screen, viewport),
            ScrollRegion::Viewport
        )
        || screen.page_memory.is_some()
        || screen.grid.watched_rows_overlap(
            viewport.top_index(screen.grid.rows.len())..screen.grid.rows.len(),
        )
        || !screen.grid.can_recycle_row(viewport)
        || screen.grid.rows[0].len() != viewport.cols
    {
        return false;
    }
    let grid = &mut screen.grid;
    let bottom = grid.rows.len() - 1;
    let previous = &mut grid.rows[bottom];
    if previous.line_attr != screen::row::LineAttr::Normal {
        return false;
    }
    previous.wrapped = true;
    previous.wrap_end = None;
    let mut row = grid.pop_front_row().expect("full grid has a front row");
    row.reset_for_overwrite();
    let width = viewport.cols as usize;
    write_ascii_chunk(&mut row, 0, &run[..width], style);
    grid.rows.push_back(row);
    screen.images.trim_front(1);
    screen.images.clear_written_cells(bottom, 0, width);
    screen.scroll_generation = screen.scroll_generation.wrapping_add(1);
    true
}

#[inline(always)]
fn write_ascii_chunk(
    row: &mut Row,
    col: usize,
    chunk: &[u8],
    style: CellStyle,
) {
    let end = col + chunk.len();
    if col == 0 {
        row.clipped_wide = false;
    }
    if row.wrap_end.is_some_and(|wrap_end| end > wrap_end) {
        row.wrap_end = None;
    }
    if row.has_wide_cells {
        clear_overlapping_cells(row, col, end, style);
    }
    row.invalidate_kitty_placeholders();
    let cells = &mut row.cells[col..end];
    let meta = &mut row.meta[col..end];
    meta.fill(style.meta());
    for ((cell, meta), &byte) in cells.iter_mut().zip(meta).zip(chunk) {
        *cell = ascii_cell(byte);
        if byte == b' ' {
            meta.set_space(CellSpace::Printed);
        }
    }
}

#[inline(always)]
pub(super) fn debug_assert_printable_ascii_run(run: &[u8]) {
    debug_assert!(
        run.iter().all(|&b| (0x20..=0x7E).contains(&b)),
        "put_ascii_run_fast requires printable ASCII bytes"
    );
}

use crate::LineAttr;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::screen::main_print_cols;
use crate::screen::print_cols_at;
use crate::screen::scroll;
use crate::screen::scroll::ScrollRegion;
use crate::screen::uses_right_print_margin;
use crate::screen::{
    self,
};

pub(super) fn early_wrap_end(
    screen: &Screen,
    viewport: &Viewport,
    cols: usize,
) -> Option<usize> {
    let col = screen.cursor.col as usize;
    (col < cols).then(|| {
        let row = screen::active_row_index(screen, viewport);
        // Keep printed cells after the cursor and exclude unused padding.
        col.max(screen.grid.rows[row].printed_len())
    })
}

pub(super) fn soft_wrap(
    screen: &mut Screen,
    viewport: &Viewport,
    preserve_top_origin_scrollback: bool,
    wrap_end: Option<usize>,
) {
    let viewport = &screen::screen_viewport(screen, viewport);
    let (col, region) = soft_wrap_destination(screen, viewport, screen.cursor.col);
    screen.cursor.col = col;
    if !matches!(region, ScrollRegion::Rectangle { .. }) {
        let r = screen::active_row_index(screen, viewport);
        screen.grid.track_row_damage(r);
        let row = &mut screen.grid.rows[r];
        row.wrapped = true;
        row.wrap_end = wrap_end.or_else(|| {
            (row.line_attr != crate::screen::row::LineAttr::Normal)
                .then(|| row.line_attr.display_cols(viewport.cols) as usize)
        });
    }
    if screen.cursor.row == screen.scroll_bottom {
        scroll::scroll_up(screen, viewport, region, 1, preserve_top_origin_scrollback);
    } else if screen.cursor.row < viewport.rows - 1 {
        screen.cursor.row += 1;
    }
    // A double-width destination can end before the left margin.
    crate::parser::clamp_cursor_to_row_width(screen, viewport);
}

fn soft_wrap_destination(
    screen: &Screen,
    viewport: &Viewport,
    col: u32,
) -> (u32, ScrollRegion) {
    if uses_right_print_margin(screen, col) {
        (
            screen.left_margin,
            scroll::margin_scroll_region(screen, viewport),
        )
    } else {
        (0, scroll::full_width_scroll_region(screen, viewport))
    }
}

pub(super) fn wrapped_predecessor(
    screen: &Screen,
    active_row: usize,
) -> Option<(usize, usize)> {
    let prev_row = active_row.checked_sub(1)?;
    if screen
        .page_memory
        .as_ref()
        .is_some_and(|page| prev_row < page.active_page_start())
    {
        return None;
    }
    let row = screen.grid.rows.get(prev_row)?;
    if !row.wrapped {
        return None;
    }
    let right = row.wrap_end.unwrap_or(row.cells.len()).min(row.cells.len());
    Some((prev_row, right.checked_sub(1)?))
}

/// Locate a write before changing cells, wrap markers, or scrollback.
/// The plan records only the columns from which to wrap and the destination.
pub(super) struct WriteFit {
    pub(super) row: u32,
    pub(super) col: usize,
    pub(super) row_scrolls: u32,
    rectangle_cleared: bool,
    wraps: Vec<usize>,
    pub(super) skipped_slice: bool,
}

impl WriteFit {
    pub(super) fn new(screen: &Screen) -> Self {
        Self {
            row: screen.cursor.row,
            col: screen.cursor.col as usize,
            row_scrolls: 0,
            rectangle_cleared: false,
            wraps: Vec::new(),
            skipped_slice: false,
        }
    }

    pub(super) fn relocate_grapheme(
        screen: &Screen,
        viewport: &Viewport,
        col: usize,
        width: usize,
        overhang: bool,
    ) -> Option<(Self, usize)> {
        let mut fit = Self::new(screen);
        let mut width = width;
        if overhang {
            fit.wrap(screen, viewport);
            width = width.min(fit.print_cols(screen, viewport).saturating_sub(fit.col));
        } else {
            fit.col = col;
        }
        (width > 0 && fit.skip_lower_slices(screen, viewport, width)).then_some((fit, width))
    }

    pub(super) fn print_cols(
        &self,
        screen: &Screen,
        viewport: &Viewport,
    ) -> usize {
        let attr = self
            .source_row(screen, viewport, self.row)
            .map_or(LineAttr::Normal, |row| row.line_attr);
        print_cols_at(screen, attr.display_cols(viewport.cols), self.col as u32) as usize
    }

    pub(super) fn source_row<'a>(
        &self,
        screen: &'a Screen,
        viewport: &Viewport,
        mut row: u32,
    ) -> Option<&'a Row> {
        // Whole-row scrolling maps each affected row back to its original
        // position. The last rows are blank unless the page reveals more rows.
        if self.row_scrolls != 0 && row >= screen.scroll_top {
            let below = if matches!(
                scroll::full_width_scroll_region(screen, viewport),
                ScrollRegion::Viewport
            ) {
                page_rows_below(screen, viewport)
            } else {
                0
            };
            let last_source = screen.scroll_bottom + below;
            if row <= last_source {
                row += self.row_scrolls;
                if row > last_source {
                    return None;
                }
            }
        }
        screen
            .grid
            .rows
            .get(screen::visible_row_index(screen, viewport, row))
    }

    pub(super) fn wrap(
        &mut self,
        screen: &Screen,
        viewport: &Viewport,
    ) {
        self.wraps.push(self.col);
        let (col, region) = soft_wrap_destination(screen, viewport, self.col as u32);
        self.col = col as usize;
        if self.row == screen.scroll_bottom {
            if matches!(region, ScrollRegion::Rectangle { .. }) {
                self.rectangle_cleared = true;
            } else {
                self.row_scrolls += 1;
                self.rectangle_cleared = false;
            }
        } else if self.row < viewport.rows - 1 {
            self.row += 1;
        }
        self.col = self.col.min(self.print_cols(screen, viewport) - 1);
    }

    pub(super) fn skip_lower_slices(
        &mut self,
        screen: &Screen,
        viewport: &Viewport,
        width: usize,
    ) -> bool {
        loop {
            let cols = self.print_cols(screen, viewport);
            if self.col + width > cols {
                return false;
            }
            // A rectangular wrap starts at the left edge of the cleared
            // interval, and the fit check keeps the write inside that interval.
            if self.rectangle_cleared {
                return true;
            }
            let Some(row) = self.source_row(screen, viewport, self.row) else {
                return true;
            };
            let next = skip_lower_slices_in_row(row, self.col, width, cols);
            self.skipped_slice |= next != self.col;
            if next + width <= cols {
                self.col = next;
                return true;
            }
            if !can_wrap_past_row(screen, viewport, self.row) {
                self.col = next;
                return false;
            }
            // The slice can extend beyond the margin that caused the wrap.
            self.wrap(screen, viewport);
        }
    }

    pub(super) fn apply(
        self,
        screen: &mut Screen,
        viewport: &Viewport,
        preserve_scrollback: bool,
        mut wrap_end: Option<usize>,
    ) {
        for col in self.wraps {
            screen.cursor.col = col as u32;
            screen::ensure_cursor_row_exists(screen, viewport);
            soft_wrap(screen, viewport, preserve_scrollback, wrap_end.take());
        }
        debug_assert_eq!(screen.cursor.row, self.row);
        screen.cursor.col = self.col as u32;
        screen.grid.edits.sized_text_changed |= self.skipped_slice;
    }
}

pub(super) fn page_rows_below(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    screen.page_memory.as_ref().map_or(0, |page| {
        page.lines_per_page
            .saturating_sub(viewport.rows + page.display_top)
    })
}

/// Find enough contiguous cells for a write, skipping the reserved cells
/// in lower slices even when DECAWM is off.
pub(super) fn fit_main_write(
    screen: &mut Screen,
    viewport: &Viewport,
    width: usize,
    preserve_scrollback: bool,
) -> Option<usize> {
    screen::ensure_cursor_row_exists(screen, viewport);
    let row = screen::active_row_index(screen, viewport);
    if screen.grid.rows[row].sized_text.is_empty() {
        let cols = main_print_cols(screen, viewport) as usize;
        return (screen.cursor.col as usize + width <= cols).then_some(width);
    }
    let mut fit = WriteFit::new(screen);
    let fits = fit.skip_lower_slices(screen, viewport, width);
    // Ordinary writes keep cursor movement past reserved cells even on failure.
    fit.apply(screen, viewport, preserve_scrollback, None);
    fits.then_some(width)
}

fn can_wrap_past_row(
    screen: &Screen,
    viewport: &Viewport,
    row: u32,
) -> bool {
    row < viewport.rows - 1 || row == screen.scroll_bottom
}

pub(super) fn skip_lower_slices_in_row(
    row: &Row,
    mut col: usize,
    width: usize,
    cols: usize,
) -> usize {
    for slice in &row.sized_text {
        if slice.row_offset != 0 && slice.intersects(&(col..col + width)) {
            col = slice.columns().end;
            if col + width > cols {
                break;
            }
        }
    }
    col
}

#[cfg(test)]
use std::collections::BTreeMap;
#[cfg(test)]
use std::collections::VecDeque;
use std::ops::Range;

use palette::Srgb;

use crate::color::ColorSource;
use crate::screen::row::Row;

mod content;
mod edit;
mod rect;
mod reflow;
mod scroll;
pub(crate) mod sized;

pub(crate) use self::content::GridRows;
pub(crate) use self::edit::delete_chars;
pub(crate) use self::edit::erase_chars;
pub(crate) use self::edit::erase_in_display;
pub(crate) use self::edit::erase_in_display_selective;
pub(crate) use self::edit::erase_in_line;
pub(crate) use self::edit::erase_in_line_selective;
pub(crate) use self::edit::shift_chars;
pub(crate) use self::rect::AttrEdit;
pub(crate) use self::rect::copy_rect;
pub(crate) use self::rect::edit_attrs_rect;
pub(crate) use self::rect::erase_rect;
pub(crate) use self::rect::erase_rect_selective;
pub(crate) use self::rect::fill_rect;
pub(crate) use self::reflow::Position as ReflowPosition;
#[cfg(test)]
pub(crate) use self::reflow::reflow;
pub(crate) use self::reflow::reflow_rows;
pub(crate) use self::scroll::delete_cols;
pub(crate) use self::scroll::insert_cols;
pub(crate) use self::scroll::scroll_down_in_rect;
pub(crate) use self::scroll::scroll_down_in_region;
pub(crate) use self::scroll::scroll_left;
pub(crate) use self::scroll::scroll_right;
pub(crate) use self::scroll::scroll_up_in_rect;
pub(crate) use self::scroll::scroll_up_in_region;
pub(crate) use self::scroll::scroll_up_in_region_with_scrollback_policy;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    /// Zero-based column.
    pub col: u32,
    /// Zero-based row.
    pub row: u32,
}

/// Whether DECCARA/DECRARA treat the range as a character stream or rectangle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AttrChangeExtent {
    /// Walk row-by-row as a stream of character positions.
    #[default]
    Stream,
    /// Treat coordinates as an inclusive rectangle.
    Rectangle,
}

/// Dimensions of the rendered terminal window, shared by both screens.
/// Per-screen state (scroll region, scrollback offset) lives on
/// [`super::Screen`].
#[derive(Debug, Default, Clone, Copy)]
pub struct Viewport {
    /// Visible row count.
    pub rows: u32,
    /// Visible column count.
    pub cols: u32,
    /// Local-row index of the top visible row inside the backing grid.
    pub top: usize,
}

impl Viewport {
    /// Clamp and return the top visible row index for a backing row count.
    pub fn top_index(
        &self,
        total_rows: usize,
    ) -> usize {
        self.top.min(total_rows.saturating_sub(self.rows as usize))
    }
}

/// Backing row storage plus scrollback accounting.
#[derive(Debug)]
pub struct Grid {
    /// Rows in storage order, including scrollback and visible rows.
    pub rows: GridRows,
    /// Maximum number of scrollback rows retained.
    pub scrollback_limit: u32,
    /// Running count of rows popped from the front (for image position
    /// tracking).
    pub total_popped: usize,
    pub(crate) last_popped_wrapped: bool,
    pub(crate) edits: GridEditJournal,
    /// Default foreground color for new / cleared cells (from palette).
    pub default_fg: Srgb<u8>,
    pub(crate) default_fg_source: ColorSource,
    /// Default background color for new / cleared cells (from palette).
    pub default_bg: Srgb<u8>,
    pub(crate) default_bg_source: ColorSource,
}

/// Exact rectangular span of mutated cells in absolute grid rows or document
/// rows, with a uniform cell column scale (`1` normal, `2` double-width).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MutatedCellSpan<R> {
    pub(crate) rows: Range<R>,
    pub(crate) cols: Range<usize>,
    pub(crate) scale: u8,
}

/// Cell/row mutation region tracked during an action when multiple views exist.
///
/// Spans are run-length merged only when exact (adjacent/overlapping columns
/// on the same row with the same scale, or adjacent rows with identical column
/// range and scale), so multi-row edits with differing column spans never
/// falsely mark untouched cells as damaged.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MutatedRegion {
    pub(crate) cell_spans: Vec<MutatedCellSpan<usize>>,
    /// Wrap-padding tail spans `(wrap_end..row_len)` exposed when a write lands
    /// past `wrap_end` on a wrapped row. These only affect selections that
    /// continue past the row onto a subsequent row.
    pub(crate) wrap_padding_spans: Vec<MutatedCellSpan<usize>>,
    pub(crate) full_rows: Vec<Range<usize>>,
}

impl MutatedRegion {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.cell_spans.is_empty()
            && self.wrap_padding_spans.is_empty()
            && self.full_rows.is_empty()
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.cell_spans.clear();
        self.wrap_padding_spans.clear();
        self.full_rows.clear();
    }
}

fn push_merged_span(
    spans: &mut Vec<MutatedCellSpan<usize>>,
    absolute_row: usize,
    cols: Range<usize>,
    scale: u8,
) {
    if let Some(last) = spans.last_mut()
        && last.scale == scale
    {
        if last.rows.start == absolute_row
            && last.rows.end == absolute_row + 1
            && cols.start <= last.cols.end
            && last.cols.start <= cols.end
        {
            last.cols.start = last.cols.start.min(cols.start);
            last.cols.end = last.cols.end.max(cols.end);
            return;
        }
        if last.cols == cols {
            if last.rows.contains(&absolute_row) {
                return;
            }
            if last.rows.end == absolute_row {
                last.rows.end = absolute_row + 1;
                return;
            }
            if absolute_row + 1 == last.rows.start {
                last.rows.start = absolute_row;
                return;
            }
        }
    }
    // Fold a completed trailing span into its predecessor when both cover
    // the exact same column range and scale on adjacent rows (for example,
    // per-cell writes advancing row by row).
    if spans.len() >= 2 {
        let last_idx = spans.len() - 1;
        let prev_idx = last_idx - 1;
        let can_fold = spans[prev_idx].scale == spans[last_idx].scale
            && spans[prev_idx].cols == spans[last_idx].cols
            && (spans[prev_idx].rows.end == spans[last_idx].rows.start
                || spans[last_idx].rows.end == spans[prev_idx].rows.start);
        if can_fold {
            let tail = spans.pop().unwrap();
            let prev = &mut spans[prev_idx];
            prev.rows.start = prev.rows.start.min(tail.rows.start);
            prev.rows.end = prev.rows.end.max(tail.rows.end);
            if prev.scale == scale && prev.cols == cols {
                if prev.rows.contains(&absolute_row) {
                    return;
                }
                if prev.rows.end == absolute_row {
                    prev.rows.end = absolute_row + 1;
                    return;
                }
                if absolute_row + 1 == prev.rows.start {
                    prev.rows.start = absolute_row;
                    return;
                }
            }
        }
    }
    spans.push(MutatedCellSpan {
        rows: absolute_row..absolute_row + 1,
        cols,
        scale,
    });
}

#[derive(Debug, Default)]
pub(crate) struct GridEditJournal {
    /// A write can touch sized text outside the cursor row.
    pub(crate) sized_text_changed: bool,
    pub(crate) combined_predecessor_row: Option<usize>,
    /// Absolute rows whose soft wraps changed, including rows in history.
    pub(crate) changed_wrap_rows: Option<Range<usize>>,
    /// Whole-row shifts to apply to shell metadata at the end of this action.
    pub(crate) row_shifts: Vec<RowShift>,
    pub(crate) scrolled_rows: Vec<Range<usize>>,
    /// Watched document cells and the offset from absolute grid rows.
    pub(crate) cell_watch: Option<CellWatch>,
    pub(crate) document_offset: u64,
    pub(crate) damaged_rows: Vec<RowDamage>,
    /// Whether detached views require tracking exact mutated absolute rows.
    pub(crate) track_mutated_rows: bool,
    /// Bounding region of absolute grid rows (or narrow columns on a single
    /// row) whose cells were written or erased during the current action.
    pub(crate) mutated_rows: MutatedRegion,
    /// Sized-text cell ranges `(document_row, columns)` erased by a
    /// height-shrinking resize on this screen (active grid and archive),
    /// propagated to attached views.
    pub(crate) erased_sized_cells: Vec<(u64, Range<usize>)>,
    /// Prompt row and half-open command cell range in absolute grid
    /// coordinates.
    pub(crate) command_cells: Option<(u64, Range<(u64, u32)>)>,
    pub(crate) command_cells_touched: bool,
}

#[derive(Debug)]
pub(crate) enum CellWatchColumns {
    Linear { first_col: usize, last_col: usize },
    Rectangular { left_col: usize, right_col: usize },
}

#[derive(Debug)]
pub(crate) struct CellWatch {
    pub(crate) rows: std::ops::RangeInclusive<u64>,
    pub(crate) columns: CellWatchColumns,
}

#[derive(Debug)]
pub(crate) struct RowDamage {
    pub(crate) row: u64,
    columns: Range<usize>,
}

impl GridEditJournal {
    #[inline]
    pub(crate) fn record_mutated_row(
        &mut self,
        absolute_row: usize,
    ) {
        if !self.track_mutated_rows {
            return;
        }
        let region = &mut self.mutated_rows;
        if let Some(last) = region.full_rows.last_mut() {
            if last.contains(&absolute_row) {
                return;
            }
            if absolute_row == last.end {
                last.end = absolute_row + 1;
                return;
            }
            if absolute_row + 1 == last.start {
                last.start = absolute_row;
                return;
            }
        }
        region.full_rows.push(absolute_row..absolute_row + 1);
    }

    #[inline]
    pub(crate) fn record_mutated_cells(
        &mut self,
        absolute_row: usize,
        cols: Range<usize>,
        columns_per_cell: u8,
    ) {
        if !self.track_mutated_rows || cols.is_empty() {
            return;
        }
        let scale = columns_per_cell.max(1);
        let region = &mut self.mutated_rows;
        if region
            .full_rows
            .last()
            .is_some_and(|range| range.contains(&absolute_row))
        {
            return;
        }
        push_merged_span(&mut region.cell_spans, absolute_row, cols, scale);
    }

    #[inline]
    pub(crate) fn record_wrap_padding_cells(
        &mut self,
        absolute_row: usize,
        cols: Range<usize>,
        columns_per_cell: u8,
    ) {
        if !self.track_mutated_rows || cols.is_empty() {
            return;
        }
        let scale = columns_per_cell.max(1);
        let region = &mut self.mutated_rows;
        if region
            .full_rows
            .last()
            .is_some_and(|range| range.contains(&absolute_row))
        {
            return;
        }
        push_merged_span(&mut region.wrap_padding_spans, absolute_row, cols, scale);
    }

    pub(crate) fn record_damage(
        &mut self,
        row: u64,
        columns: Range<usize>,
        columns_per_cell: usize,
    ) {
        let Some(watch) = &self.cell_watch else {
            return;
        };
        let outside = match watch.columns {
            CellWatchColumns::Linear {
                first_col,
                last_col,
            } => {
                (row == *watch.rows.start() && columns.end <= first_col)
                    || (row == *watch.rows.end() && columns.start > last_col)
            }
            CellWatchColumns::Rectangular {
                left_col,
                right_col,
            } => {
                let scale = columns_per_cell.max(1);
                let start = columns.start.saturating_mul(scale);
                let end = columns.end.saturating_mul(scale);
                end <= left_col || start > right_col
            }
        };
        if !watch.rows.contains(&row) || columns.is_empty() || outside {
            return;
        }
        if let Some(last) = self.damaged_rows.last_mut()
            && last.row == row
        {
            last.columns.start = last.columns.start.min(columns.start);
            last.columns.end = last.columns.end.max(columns.end);
        } else {
            self.damaged_rows.push(RowDamage { row, columns });
        }
    }
}

#[derive(Debug)]
pub(crate) struct RowShift {
    pub(crate) rows: Range<u64>,
    pub(crate) delta: i64,
    pub(crate) clipped: bool,
}

impl RowShift {
    pub(crate) fn map(
        &self,
        row: u64,
    ) -> Option<u64> {
        if !self.rows.contains(&row) {
            return Some(row);
        }
        let dest = row.checked_add_signed(self.delta)?;
        (!self.clipped || self.rows.contains(&dest)).then_some(dest)
    }
}

impl Grid {
    #[inline]
    pub(crate) fn track_command_cell_edit(
        &mut self,
        local: usize,
        mut columns: Range<usize>,
    ) {
        let Some((_, watch)) = self.edits.command_cells.as_ref() else {
            return;
        };
        let row = (self.total_popped + local) as u64;
        if self.edits.command_cells_touched
            || row < watch.start.0
            || row > watch.end.0
            || columns.is_empty()
        {
            return;
        }
        if let Some(row) = self.rows.get(local)
            && row.has_wide_cells
        {
            // An edit at either edge can clear the other half of a wide cell.
            if let Some(span) = row.grapheme_span_at(columns.start) {
                columns.start = span.start;
            }
            if let Some(span) = row.grapheme_span_at(columns.end - 1) {
                columns.end = columns.end.max(span.end);
            }
        }
        self.edits.command_cells_touched = (row > watch.start.0
            || columns.end > watch.start.1 as usize)
            && (row < watch.end.0 || columns.start < watch.end.1 as usize);
    }

    pub(crate) fn track_command_rows_removed(
        &mut self,
        rows: Range<usize>,
    ) {
        let Some((_, watch)) = self.edits.command_cells.as_ref() else {
            return;
        };
        let first = (self.total_popped + rows.start) as u64;
        let end = (self.total_popped + rows.end) as u64;
        let watched_end = watch.end.0 + u64::from(watch.end.1 > 0);
        self.edits.command_cells_touched |= first < watched_end && watch.start.0 < end;
    }

    pub(crate) fn clear_scroll_bottom_wrap(
        &mut self,
        viewport: &Viewport,
        bottom: u32,
    ) {
        let first = self.ensure_viewport_rows(viewport);
        self.clear_predecessor_wrap(first + bottom as usize + 1);
    }

    pub(crate) fn clear_predecessor_wrap(
        &mut self,
        row: usize,
    ) {
        if let Some(prev) = row.checked_sub(1)
            && self.rows[prev].wrapped
        {
            self.track_row_damage(prev);
            self.rows[prev].wrapped = false;
            self.rows[prev].wrap_end = None;
            let absolute = self.total_popped + prev;
            let changed = self
                .edits
                .changed_wrap_rows
                .get_or_insert(absolute..absolute + 1);
            changed.start = changed.start.min(absolute);
            changed.end = changed.end.max(absolute + 1);
        }
    }

    pub(crate) fn track_row_damage(
        &mut self,
        local: usize,
    ) {
        let absolute = self.total_popped + local;
        self.edits.record_mutated_row(absolute);
        let document = self.edits.document_offset + absolute as u64;
        self.edits.record_damage(document, 0..usize::MAX, 1);
    }

    #[inline]
    pub(crate) fn track_cell_damage(
        &mut self,
        local: usize,
        mut columns: Range<usize>,
    ) {
        if columns.is_empty() {
            return;
        }
        if self.edits.track_mutated_rows {
            let absolute = self.total_popped + local;
            let mut mutated_cols = columns.clone();
            let mut columns_per_cell = 1u8;
            let mut wrap_padding_cols = None;
            if let Some(row) = self.rows.get(local) {
                columns_per_cell = row.line_attr.text_layout().0.columns_per_cell().max(1);
                if row.has_wide_cells {
                    mutated_cols = row.expand_grapheme_erase_range(mutated_cols);
                }
                if row.wrapped
                    && let Some(end) = row.wrap_end
                    && mutated_cols.end > end
                {
                    // Keep wrap-padding damage separate from the actual cell
                    // edit range so selections ending on this row are not
                    // cleared when an untouched padding tail is exposed.
                    wrap_padding_cols = Some(mutated_cols.start.min(end)..row.cells.len());
                }
            }
            self.edits
                .record_mutated_cells(absolute, mutated_cols, columns_per_cell);
            if let Some(wrap_cols) = wrap_padding_cols {
                self.edits
                    .record_wrap_padding_cells(absolute, wrap_cols, columns_per_cell);
            }
        }
        let Some(watch) = &self.edits.cell_watch else {
            return;
        };
        let document = self.edits.document_offset + (self.total_popped + local) as u64;
        if !watch.rows.contains(&document) {
            return;
        }
        let mut columns_per_cell = 1;
        if let Some(row) = self.rows.get(local) {
            columns_per_cell = usize::from(row.line_attr.text_layout().0.columns_per_cell());
            if row.has_wide_cells {
                // An overwrite can also erase the part of a wide cell outside
                // its range.
                columns = row.expand_grapheme_erase_range(columns);
            }
            if document < *watch.rows.end()
                && row.wrapped
                && let Some(end) = row.wrap_end
                && columns.end > end
            {
                // Extending a wrap can expose cells between the old end and the
                // write.
                columns.start = columns.start.min(end);
                columns.end = row.cells.len();
            }
        }
        self.edits
            .record_damage(document, columns, columns_per_cell);
    }

    pub(crate) fn watched_rows_overlap(
        &self,
        local: Range<usize>,
    ) -> bool {
        let base = self.edits.document_offset + self.total_popped as u64;
        self.edits.cell_watch.as_ref().is_some_and(|watch| {
            base + (local.start as u64) <= *watch.rows.end()
                && *watch.rows.start() < base + local.end as u64
        })
    }

    pub(crate) fn record_scrolled_rows(
        &mut self,
        rows: Range<usize>,
    ) {
        if rows.is_empty() {
            return;
        }
        let rows = self.total_popped + rows.start..self.total_popped + rows.end;
        if let Some(last) = self.edits.scrolled_rows.last_mut()
            && last.start <= rows.end
            && rows.start <= last.end
        {
            last.start = last.start.min(rows.start);
            last.end = last.end.max(rows.end);
        } else {
            self.edits.scrolled_rows.push(rows);
        }
    }

    fn record_row_shift(
        &mut self,
        rows: Range<usize>,
        delta: i64,
        clipped: bool,
    ) {
        if rows.is_empty() {
            return;
        }
        let rows = (self.total_popped + rows.start) as u64..(self.total_popped + rows.end) as u64;
        // A print run can scroll repeatedly. Keep a single entry for each
        // repeated scroll of the same region or insertion before the same tail.
        if let Some(last) = self.edits.row_shifts.last_mut()
            && last.clipped == clipped
            && last.delta.signum() == delta.signum()
            && ((clipped && last.rows == rows)
                || (!clipped
                    && last.rows.start.checked_add_signed(last.delta) == Some(rows.start)
                    && last.rows.end.checked_add_signed(last.delta) == Some(rows.end)))
        {
            last.delta += delta;
        } else {
            self.edits.row_shifts.push(RowShift {
                rows,
                delta,
                clipped,
            });
        }
    }

    /// Back the viewport's implicit blank rows and return its starting index.
    pub(crate) fn ensure_viewport_rows(
        &mut self,
        viewport: &Viewport,
    ) -> usize {
        let top = viewport.top_index(self.rows.len());
        self.ensure_row_count(top + viewport.rows as usize, viewport.cols);
        top
    }

    /// Back missing rows with blanks without moving existing rows or trimming
    /// history.
    pub(crate) fn ensure_row_count(
        &mut self,
        rows: usize,
        cols: u32,
    ) {
        while self.rows.len() < rows {
            self.rows.push_back(Row::new_styled(
                cols,
                self.default_fg,
                self.default_fg_source,
                self.default_bg,
                self.default_bg_source,
            ));
        }
    }

    /// Number of rows currently above the visible viewport.
    #[cfg(test)]
    pub fn scrollback_len(
        &self,
        viewport: &Viewport,
    ) -> u32 {
        (self.rows.len() as u32).saturating_sub(viewport.rows)
    }

    pub(crate) fn can_recycle_row(
        &self,
        viewport: &Viewport,
    ) -> bool {
        let max_rows = viewport.rows as usize + self.scrollback_limit as usize;
        max_rows > 0 && self.rows.len() >= max_rows
    }

    /// Push a new blank row at the live bottom, recycling scrollback when full.
    pub fn push_visible_row(
        &mut self,
        viewport: &Viewport,
    ) {
        self.ensure_viewport_rows(viewport);

        if self.can_recycle_row(viewport) {
            let mut recycled = self.pop_front_row().expect("full grid has a front row");
            recycled.reset_for_reuse(
                viewport.cols,
                self.default_fg,
                self.default_fg_source,
                self.default_bg,
                self.default_bg_source,
            );
            self.rows.push_back(recycled);
        } else {
            self.rows.push_back(Row::new_styled(
                viewport.cols,
                self.default_fg,
                self.default_fg_source,
                self.default_bg,
                self.default_bg_source,
            ));
        }
    }

    pub(crate) fn pop_front_row(&mut self) -> Option<Row> {
        self.track_command_rows_removed(0..1);
        sized::erase_split_at(self, 1);
        let row = self.rows.pop_front()?;
        self.total_popped += 1;
        self.last_popped_wrapped = row.wrapped;
        Some(row)
    }

    /// Convert a cursor row to the local backing-row index.
    pub fn active_row_index(
        &self,
        cursor: &Cursor,
        viewport: &Viewport,
    ) -> usize {
        viewport.top_index(self.rows.len()) + cursor.row as usize
    }
}

#[cfg(test)]
mod tests {

    use config41::default_bg;
    use config41::default_fg;
    use palette::Srgb;

    use super::*;

    trait GridTestOps {
        fn reflow(
            &mut self,
            new_width: u32,
        );
        fn scroll_up_in_region(
            &mut self,
            viewport: &Viewport,
            images: &mut BTreeMap<u64, crate::screen::placement::PlacedImage>,
            top: u32,
            bottom: u32,
            n: u32,
        );
        fn scroll_down_in_region(
            &mut self,
            viewport: &Viewport,
            images: &mut BTreeMap<u64, crate::screen::placement::PlacedImage>,
            top: u32,
            bottom: u32,
            n: u32,
        );
    }

    impl GridTestOps for Grid {
        fn reflow(
            &mut self,
            new_width: u32,
        ) {
            reflow(self, new_width);
        }

        fn scroll_up_in_region(
            &mut self,
            viewport: &Viewport,
            images: &mut BTreeMap<u64, crate::screen::placement::PlacedImage>,
            top: u32,
            bottom: u32,
            n: u32,
        ) {
            scroll_up_in_region(self, viewport, images, top, bottom, n);
        }

        fn scroll_down_in_region(
            &mut self,
            viewport: &Viewport,
            images: &mut BTreeMap<u64, crate::screen::placement::PlacedImage>,
            top: u32,
            bottom: u32,
            n: u32,
        ) {
            scroll_down_in_region(self, viewport, images, top, bottom, n);
        }
    }

    /// Build a grid from `(text, wrapped)` pairs. Each row is padded to `width`
    /// with spaces.
    fn make_grid(
        width: u32,
        rows: &[(&str, bool)],
    ) -> Grid {
        let mut grid_rows = VecDeque::new();
        for &(text, wrapped) in rows {
            let mut row = Row::new(width, default_fg(), default_bg());
            for (i, ch) in text.chars().enumerate() {
                if i < width as usize {
                    row.cells[i] = char_cell(ch);
                }
            }
            row.wrapped = wrapped;
            grid_rows.push_back(row);
        }
        Grid {
            rows: grid_rows.into(),
            scrollback_limit: 1000,
            total_popped: 0,
            last_popped_wrapped: false,
            edits: Default::default(),
            default_fg: default_fg(),
            default_fg_source: ColorSource::Default,
            default_bg: default_bg(),
            default_bg_source: ColorSource::Default,
        }
    }

    fn char_cell(ch: char) -> smol_str::SmolStr {
        let mut buf = [0u8; 4];
        smol_str::SmolStr::new_inline(ch.encode_utf8(&mut buf))
    }

    fn row_chars(row: &Row) -> String {
        let mut s = String::new();
        for cell in &row.cells {
            s.push_str(cell);
        }
        s
    }

    // ── Reflow: grow with no wrapping ───────────────────────────────

    #[test]
    fn reflow_grow_no_wrapping() {
        let mut grid = make_grid(3, &[("abc", false), ("def", false)]);
        grid.reflow(5);
        assert_eq!(row_chars(&grid.rows[0]), "abc  ");
        assert_eq!(row_chars(&grid.rows[1]), "def  ");
        assert!(!grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_same_width_is_noop() {
        let mut grid = make_grid(4, &[("abcd", false), ("efgh", false)]);
        grid.reflow(4);
        assert_eq!(row_chars(&grid.rows[0]), "abcd");
        assert_eq!(row_chars(&grid.rows[1]), "efgh");
        assert_eq!(grid.rows.len(), 2);
    }

    // ── Reflow: grow merges wrapped rows ────────────────────────────

    #[test]
    fn reflow_grow_merges_two_wrapped_rows() {
        // "abcdef" soft-wrapped at width 3 into two rows.
        let mut grid = make_grid(
            3,
            &[
                ("abc", true),
                ("def", false), // continuation
            ],
        );
        // Growing to 6 should merge them into one row.
        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "abcdef");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(grid.rows.len(), 1);
    }

    #[test]
    fn reflow_grow_merges_three_wrapped_rows() {
        // "abcdefghi" soft-wrapped at width 3.
        let mut grid = make_grid(3, &[("abc", true), ("def", true), ("ghi", false)]);
        grid.reflow(9);
        assert_eq!(row_chars(&grid.rows[0]), "abcdefghi");
        assert_eq!(grid.rows.len(), 1);
    }

    #[test]
    fn reflow_grow_partial_merge() {
        // "abcdefghi" at width 3, grow to 5.
        // Should become two rows: "abcde" / "fghi_".
        let mut grid = make_grid(3, &[("abc", true), ("def", true), ("ghi", false)]);
        grid.reflow(5);
        assert_eq!(row_chars(&grid.rows[0]), "abcde");
        assert_eq!(row_chars(&grid.rows[1]), "fghi ");
        assert!(grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_grow_mixed_wrapped_and_unwrapped() {
        // Two logical lines: "abcdef" (wrapped) then "ghi" (not wrapped).
        let mut grid = make_grid(3, &[("abc", true), ("def", false), ("ghi", false)]);
        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "abcdef");
        assert_eq!(row_chars(&grid.rows[1]), "ghi   ");
        assert!(!grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_grow_preserves_unwrapped_between_wrapped() {
        // "abcdef" (wrapped), then standalone "xx", then "ghijkl" (wrapped).
        let mut grid = make_grid(
            3,
            &[
                ("abc", true),
                ("def", false),
                ("xx ", false),
                ("ghi", true),
                ("jkl", false),
            ],
        );
        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "abcdef");
        assert_eq!(row_chars(&grid.rows[1]), "xx    ");
        assert_eq!(row_chars(&grid.rows[2]), "ghijkl");
        assert_eq!(grid.rows.len(), 3);
    }

    // ── Reflow: single row ──────────────────────────────────────────

    #[test]
    fn reflow_single_row_grow() {
        let mut grid = make_grid(3, &[("abc", false)]);
        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "abc   ");
        assert_eq!(grid.rows.len(), 1);
    }

    // ── Reflow: grow collision ────────────────────────────────────

    #[test]
    fn reflow_grow_collision_preserves_line_boundary() {
        // "abcdef" (wrapped at width 3) then "ghi" (unwrapped). Grow to 4.
        // The collision on "def" must not merge content from "ghi".
        let mut grid = make_grid(3, &[("abc", true), ("def", false), ("ghi", false)]);
        grid.reflow(4);
        assert_eq!(row_chars(&grid.rows[0]), "abcd");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "ef  ");
        assert!(!grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "ghi ");
        assert!(!grid.rows[2].wrapped);
        assert_eq!(grid.rows.len(), 3);
    }

    #[test]
    fn reflow_grow_collision_continues_when_wrapped() {
        // "abcdefghi" at width 3, grow to 4. Collision on row 1 which IS
        // wrapped - merging should continue through the chain.
        let mut grid = make_grid(3, &[("abc", true), ("def", true), ("ghi", false)]);
        grid.reflow(4);
        assert_eq!(row_chars(&grid.rows[0]), "abcd");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "efgh");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "i   ");
        assert!(!grid.rows[2].wrapped);
        assert_eq!(grid.rows.len(), 3);
    }

    // ── Reflow: shrink splits rows ─────────────────────────────────

    #[test]
    fn reflow_shrink_no_content_overflow() {
        // "abc" and "def" padded to width 6; trailing spaces discarded.
        let mut grid = make_grid(6, &[("abc   ", false), ("def   ", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert!(!grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_shrink_splits_full_row() {
        let mut grid = make_grid(6, &[("abcdef", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert!(grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_shrink_splits_into_three() {
        let mut grid = make_grid(9, &[("abcdefghi", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert_eq!(row_chars(&grid.rows[2]), "ghi");
        assert!(grid.rows[0].wrapped);
        assert!(grid.rows[1].wrapped);
        assert!(!grid.rows[2].wrapped);
        assert_eq!(grid.rows.len(), 3);
    }

    #[test]
    fn reflow_shrink_two_logical_lines() {
        let mut grid = make_grid(6, &[("abcdef", false), ("ghijkl", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert_eq!(row_chars(&grid.rows[2]), "ghi");
        assert_eq!(row_chars(&grid.rows[3]), "jkl");
        assert!(grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert!(grid.rows[2].wrapped);
        assert!(!grid.rows[3].wrapped);
        assert_eq!(grid.rows.len(), 4);
    }

    #[test]
    fn reflow_shrink_already_wrapped() {
        // "abcdefghijkl" soft-wrapped at width 6, shrink to 3.
        let mut grid = make_grid(6, &[("abcdef", true), ("ghijkl", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert_eq!(row_chars(&grid.rows[2]), "ghi");
        assert_eq!(row_chars(&grid.rows[3]), "jkl");
        assert!(grid.rows[0].wrapped);
        assert!(grid.rows[1].wrapped);
        assert!(grid.rows[2].wrapped);
        assert!(!grid.rows[3].wrapped);
        assert_eq!(grid.rows.len(), 4);
    }

    #[test]
    fn reflow_shrink_uneven_split() {
        // 5 chars into width 3: "abcde" -> "abc" + "de "
        let mut grid = make_grid(5, &[("abcde", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert_eq!(row_chars(&grid.rows[1]), "de ");
        assert!(grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_shrink_preserves_unwrapped_between_wrapped() {
        // "abcdef" (wrapped), standalone "xx", "ghijkl" (wrapped).
        let mut grid = make_grid(
            6,
            &[("abcdef", false), ("xx    ", false), ("ghijkl", false)],
        );
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert_eq!(row_chars(&grid.rows[2]), "xx ");
        assert_eq!(row_chars(&grid.rows[3]), "ghi");
        assert_eq!(row_chars(&grid.rows[4]), "jkl");
        assert!(grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert!(!grid.rows[2].wrapped);
        assert!(grid.rows[3].wrapped);
        assert!(!grid.rows[4].wrapped);
        assert_eq!(grid.rows.len(), 5);
    }

    #[test]
    fn reflow_shrink_pulls_from_continuation() {
        // "abcde" wrapped into "fg" - overflow "de" (len 2) should pull "f"
        // from the continuation row to produce "def".
        let mut grid = make_grid(5, &[("abcde", true), ("fg   ", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "g  ");
        assert!(!grid.rows[2].wrapped);
        assert_eq!(grid.rows.len(), 3);
    }

    #[test]
    fn reflow_shrink_pull_fully_consumes_next() {
        // Overflow "de" (len 2) pulls "f" from a single-char continuation,
        // fully consuming it.
        let mut grid = make_grid(5, &[("abcde", true), ("f    ", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_shrink_pull_chains_through_main_loop() {
        // Multiple overflow rows each pull from the next continuation,
        // cascading through the main loop.
        let mut grid = make_grid(4, &[("abcd", true), ("efgh", true), ("ij  ", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "ghi");
        assert!(grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "j  ");
        assert!(!grid.rows[3].wrapped);
        assert_eq!(grid.rows.len(), 4);
    }

    #[test]
    fn reflow_shrink_pull_preserves_colors() {
        // Color on the next row should land at the right position after pull.
        let mut grid = make_grid(5, &[("abcde", true), ("fg   ", false)]);
        let red = Srgb::new(255, 0, 0);
        grid.rows[1].meta[0].fg = red; // 'f' is red
        grid.reflow(3);
        // "def" in row 1 - 'f' is at col 2.
        assert_eq!(grid.rows[1].cells[2], "f");
        assert_eq!(grid.rows[1].meta[2].fg, red);
    }

    // ── Reflow: trailing space stripping ────────────────────────────

    #[test]
    fn reflow_grow_strips_trailing_spaces() {
        // "ab" with trailing padding on a wrapped row, then "cd".
        let mut grid = make_grid(5, &[("ab   ", true), ("cd   ", false)]);
        grid.reflow(10);
        assert_eq!(row_chars(&grid.rows[0]), "ab   cd   ");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(grid.rows.len(), 1);
    }

    #[test]
    fn reflow_shrink_drops_trailing_space_overflow() {
        // Wrapped row where overflow portion is all spaces - no split needed.
        let mut grid = make_grid(6, &[("abc   ", true), ("def   ", false)]);
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert_eq!(row_chars(&grid.rows[1]), "   ");
        assert_eq!(row_chars(&grid.rows[2]), "def");
        assert!(grid.rows[0].wrapped);
        assert!(grid.rows[1].wrapped);
        assert!(!grid.rows[2].wrapped);
        assert_eq!(grid.rows.len(), 3);
    }

    #[test]
    fn reflow_shrink_grow_maintains_space() {
        let mut grid = make_grid(6, &[("abc   ", false), ("def   ", false)]);
        grid.reflow(3);
        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "abc   ");
        assert_eq!(row_chars(&grid.rows[1]), "def   ");
        assert!(!grid.rows[0].wrapped);
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_shrink_grow_roundtrip_with_trailing_spaces() {
        // Shrink then grow should recover original content, modulo trailing
        // spaces.
        let mut grid = make_grid(10, &[("hello     ", true), ("world     ", false)]);
        grid.reflow(5);
        grid.reflow(10);
        assert_eq!(row_chars(&grid.rows[0]), "hello     ");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "world     ");
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    // ── Helpers for scroll region / push_visible_row tests ──────────

    fn make_viewport(
        rows: u32,
        cols: u32,
    ) -> Viewport {
        Viewport { rows, cols, top: 0 }
    }

    /// Build a grid with `scrollback` history rows + `visible` visible rows.
    /// Each row is labeled with a single char repeated to fill the width.
    fn make_grid_with_scrollback(
        width: u32,
        visible: u32,
        labels: &[char],
    ) -> (Grid, Viewport) {
        let mut vp = make_viewport(visible, width);
        vp.top = labels.len().saturating_sub(visible as usize);
        let mut rows = VecDeque::new();
        for &ch in labels {
            let mut row = Row::new(width, default_fg(), default_bg());
            for c in row.cells.iter_mut() {
                *c = char_cell(ch);
            }
            rows.push_back(row);
        }
        let grid = Grid {
            rows: rows.into(),
            scrollback_limit: 1000,
            total_popped: 0,
            last_popped_wrapped: false,
            edits: Default::default(),
            default_fg: default_fg(),
            default_fg_source: ColorSource::Default,
            default_bg: default_bg(),
            default_bg_source: ColorSource::Default,
        };
        (grid, vp)
    }

    fn all_chars(grid: &Grid) -> Vec<String> {
        grid.rows.iter().map(row_chars).collect()
    }

    // ── 1. Scroll region tests ──────────────────────────────────────

    #[test]
    fn scroll_partial_region_across_ring_boundary_reuses_rows() {
        for down in [false, true] {
            let (mut grid, vp) =
                make_grid_with_scrollback(1, 7, &['A', 'B', 'C', 'D', 'E', 'F', 'G', 'H']);
            for _ in 0..3 {
                let row = grid.rows.pop_front().unwrap();
                grid.rows.push_back(row);
            }
            assert_eq!(grid.rows.as_slices().0.len(), 5);
            let discarded = if down { 5..7 } else { 2..4 };
            let mut buffers = Vec::new();
            for row in grid.rows.range_mut(discarded) {
                row.cells.reserve(32);
                buffers.push(row.cells.as_ptr());
                row.marks.prompt_start = true;
                row.wrapped = true;
                row.line_attr = crate::screen::row::LineAttr::DoubleWidth;
            }
            let blanks = if down {
                grid.scroll_down_in_region(&vp, &mut BTreeMap::new(), 1, 5, 2);
                assert_eq!(all_chars(&grid), ["D", "E", " ", " ", "F", "G", "H", "C"]);
                2..4
            } else {
                grid.scroll_up_in_region(&vp, &mut BTreeMap::new(), 1, 5, 2);
                assert_eq!(all_chars(&grid), ["D", "E", "H", "A", "B", " ", " ", "C"]);
                5..7
            };
            assert_eq!(grid.rows.as_slices().0.len(), 5);
            for row in grid.rows.range(blanks) {
                assert!(buffers.contains(&row.cells.as_ptr()));
                assert!(!row.marks.prompt_start && !row.wrapped);
                assert_eq!(row.line_attr, crate::screen::row::LineAttr::Normal);
            }
        }
    }

    #[test]
    fn scroll_top_region_recycles_history_and_preserves_tail() {
        let (mut grid, vp) = make_grid_with_scrollback(1, 5, &['X', 'Y', 'A', 'B', 'C', 'D', 'E']);
        grid.scrollback_limit = 2;
        grid.rows[1].wrapped = true;
        let buffers = [grid.rows[0].cells.as_ptr(), grid.rows[1].cells.as_ptr()];
        scroll_up_in_region_with_scrollback_policy(
            &mut grid,
            &vp,
            &mut BTreeMap::new(),
            0,
            2,
            2,
            true,
        );
        assert_eq!(all_chars(&grid), ["A", "B", "C", " ", " ", "D", "E"]);
        assert_eq!(grid.total_popped, 2);
        assert!(grid.last_popped_wrapped);
        for row in grid.rows.range(3..5) {
            assert!(buffers.contains(&row.cells.as_ptr()));
            assert!(!row.wrapped);
        }
    }

    #[test]
    fn scroll_up_region_full_viewport() {
        // Scroll up the full viewport: top row removed, blank inserted at
        // bottom.
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['A', 'B', 'C']);
        grid.scroll_up_in_region(&vp, &mut BTreeMap::new(), 0, 2, 1);
        assert_eq!(all_chars(&grid), vec!["BBB", "CCC", "   "]);
    }

    #[test]
    fn scroll_up_region_partial() {
        // Scroll region covers only rows 1-2 of a 4-row viewport.
        let (mut grid, vp) = make_grid_with_scrollback(3, 4, &['A', 'B', 'C', 'D']);
        grid.scroll_up_in_region(&vp, &mut BTreeMap::new(), 1, 2, 1);
        // Row 0 and 3 unchanged; row 1 (B) removed, blank at row 2.
        assert_eq!(all_chars(&grid), vec!["AAA", "CCC", "   ", "DDD"]);
    }

    #[test]
    fn scroll_up_region_n_greater_than_1() {
        let (mut grid, vp) = make_grid_with_scrollback(3, 4, &['A', 'B', 'C', 'D']);
        grid.scroll_up_in_region(&vp, &mut BTreeMap::new(), 0, 3, 2);
        assert_eq!(all_chars(&grid), vec!["CCC", "DDD", "   ", "   "]);
    }

    #[test]
    fn scroll_up_region_n_clamped_to_region_size() {
        // n=100 but region is only 3 rows, should clamp.
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['A', 'B', 'C']);
        grid.scroll_up_in_region(&vp, &mut BTreeMap::new(), 0, 2, 100);
        assert_eq!(all_chars(&grid), vec!["   ", "   ", "   "]);
    }

    #[test]
    fn scroll_down_region_full_viewport() {
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['A', 'B', 'C']);
        grid.scroll_down_in_region(&vp, &mut BTreeMap::new(), 0, 2, 1);
        assert_eq!(all_chars(&grid), vec!["   ", "AAA", "BBB"]);
    }

    #[test]
    fn scroll_down_region_partial() {
        // Scroll region covers only rows 1-2 of a 4-row viewport.
        let (mut grid, vp) = make_grid_with_scrollback(3, 4, &['A', 'B', 'C', 'D']);
        grid.scroll_down_in_region(&vp, &mut BTreeMap::new(), 1, 2, 1);
        assert_eq!(all_chars(&grid), vec!["AAA", "   ", "BBB", "DDD"]);
    }

    #[test]
    fn scroll_down_region_n_greater_than_1() {
        let (mut grid, vp) = make_grid_with_scrollback(3, 4, &['A', 'B', 'C', 'D']);
        grid.scroll_down_in_region(&vp, &mut BTreeMap::new(), 0, 3, 2);
        assert_eq!(all_chars(&grid), vec!["   ", "   ", "AAA", "BBB"]);
    }

    #[test]
    fn scroll_down_region_n_clamped() {
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['A', 'B', 'C']);
        grid.scroll_down_in_region(&vp, &mut BTreeMap::new(), 0, 2, 100);
        assert_eq!(all_chars(&grid), vec!["   ", "   ", "   "]);
    }

    #[test]
    fn scroll_up_region_with_scrollback() {
        // 2 scrollback rows + 3 visible. Scroll region is rows 0-2 of the
        // viewport. Scrollback should be untouched.
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['S', 'T', 'A', 'B', 'C']);
        grid.scroll_up_in_region(&vp, &mut BTreeMap::new(), 0, 2, 1);
        assert_eq!(all_chars(&grid), vec!["SSS", "TTT", "BBB", "CCC", "   "]);
    }

    #[test]
    fn scroll_down_region_with_scrollback() {
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['S', 'T', 'A', 'B', 'C']);
        grid.scroll_down_in_region(&vp, &mut BTreeMap::new(), 0, 2, 1);
        assert_eq!(all_chars(&grid), vec!["SSS", "TTT", "   ", "AAA", "BBB"]);
    }

    #[test]
    fn scroll_up_preserves_colors() {
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['A', 'B', 'C']);
        let red = Srgb::new(255, 0, 0);
        grid.rows[1].meta[0].fg = red; // row B, first cell
        grid.scroll_up_in_region(&vp, &mut BTreeMap::new(), 0, 2, 1);
        // B is now row 0; its color should survive.
        assert_eq!(grid.rows[0].meta[0].fg, red);
        // New blank row at bottom should have default colors.
        assert_eq!(grid.rows[2].meta[0].fg, default_fg());
    }

    #[test]
    fn scroll_down_preserves_colors() {
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['A', 'B', 'C']);
        let blue = Srgb::new(0, 0, 255);
        grid.rows[1].meta[0].fg = blue; // row B
        grid.scroll_down_in_region(&vp, &mut BTreeMap::new(), 0, 2, 1);
        // B moved from row 1 to row 2.
        assert_eq!(grid.rows[2].meta[0].fg, blue);
        // New blank row at top should have default colors.
        assert_eq!(grid.rows[0].meta[0].fg, default_fg());
    }

    #[test]
    fn scroll_up_single_row_region() {
        // A 1-row region: scrolling should just blank it.
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['A', 'B', 'C']);
        grid.scroll_up_in_region(&vp, &mut BTreeMap::new(), 1, 1, 1);
        assert_eq!(all_chars(&grid), vec!["AAA", "   ", "CCC"]);
    }

    #[test]
    fn scroll_down_single_row_region() {
        let (mut grid, vp) = make_grid_with_scrollback(3, 3, &['A', 'B', 'C']);
        grid.scroll_down_in_region(&vp, &mut BTreeMap::new(), 1, 1, 1);
        assert_eq!(all_chars(&grid), vec!["AAA", "   ", "CCC"]);
    }

    // ── 2. Reflow with scrollback ───────────────────────────────────

    #[test]
    fn reflow_grow_with_scrollback_unwrapped() {
        // Scrollback rows should be resized but not merged with visible rows.
        let mut grid = make_grid(
            5,
            &[
                ("SSSSS", false), // scrollback
                ("AAAAA", false), // visible
                ("BBBBB", false),
            ],
        );
        grid.reflow(8);
        assert_eq!(grid.rows.len(), 3);
        assert_eq!(row_chars(&grid.rows[0]), "SSSSS   ");
        assert_eq!(row_chars(&grid.rows[1]), "AAAAA   ");
    }

    #[test]
    fn reflow_grow_with_scrollback_wrapped() {
        // Wrapped rows in the scrollback should merge just like visible ones.
        let mut grid = make_grid(
            5,
            &[
                ("hello", true),  // scrollback, wraps into next
                ("world", false), // scrollback
                ("AAAAA", false), // visible
            ],
        );
        grid.reflow(10);
        assert_eq!(row_chars(&grid.rows[0]), "helloworld");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_shrink_with_scrollback() {
        let mut grid = make_grid(
            6,
            &[
                ("abcdef", false), // scrollback
                ("ghijkl", false), // visible
            ],
        );
        grid.reflow(3);
        // Both rows should split.
        assert_eq!(grid.rows.len(), 4);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert!(!grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "ghi");
        assert!(grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "jkl");
    }

    #[test]
    fn reflow_mixed_wrapping_shrink_then_grow() {
        // Three logical lines at width 8:
        //   "Hi"                 - short unwrapped
        //   "ABCDEFGHIJKLMNOP"   - 16-char wrapped across two rows
        //   "Bye"                - short unwrapped
        let mut grid = make_grid(
            8,
            &[
                ("Hi      ", false),
                ("ABCDEFGH", true),
                ("IJKLMNOP", false),
                ("Bye     ", false),
            ],
        );

        // Shrink to width 4: "Hi" fits, "ABCD"/"EFGH"/"IJKL"/"MNOP", "Bye"
        // fits.
        grid.reflow(4);
        assert_eq!(row_chars(&grid.rows[0]), "Hi  ");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "ABCD");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "EFGH");
        assert!(grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "IJKL");
        assert!(grid.rows[3].wrapped);
        assert_eq!(row_chars(&grid.rows[4]), "MNOP");
        assert!(!grid.rows[4].wrapped);
        assert_eq!(row_chars(&grid.rows[5]), "Bye ");
        assert!(!grid.rows[5].wrapped);
        assert_eq!(grid.rows.len(), 6);

        // Grow 4 -> 6: wrapped chains partially re-merge.
        // 16 chars at width 6 = three rows: 6 + 6 + 4.
        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "Hi    ");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "ABCDEF");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "GHIJKL");
        assert!(grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "MNOP  ");
        assert!(!grid.rows[3].wrapped);
        assert_eq!(row_chars(&grid.rows[4]), "Bye   ");
        assert!(!grid.rows[4].wrapped);
        assert_eq!(grid.rows.len(), 5);
    }

    #[test]
    fn reflow_multiple_wrapped_shrink_then_grow() {
        // Two logical lines, each wrapped across two rows at width 6.
        let mut grid = make_grid(
            6,
            &[
                ("abcdef", true),
                ("ghijkl", true),
                ("mnopqr", false),
                ("stuvwx", true),
                ("yz0123", false),
                ("      ", false),
            ],
        );

        // Shrink to width 3: each wrapped line splits into two.
        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "ghi");
        assert!(grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "jkl");
        assert!(grid.rows[3].wrapped);
        assert_eq!(row_chars(&grid.rows[4]), "mno");
        assert!(grid.rows[4].wrapped);
        assert_eq!(row_chars(&grid.rows[5]), "pqr");
        assert!(!grid.rows[5].wrapped);
        assert_eq!(row_chars(&grid.rows[6]), "stu");
        assert!(grid.rows[6].wrapped);
        assert_eq!(row_chars(&grid.rows[7]), "vwx");
        assert!(grid.rows[7].wrapped);
        assert_eq!(row_chars(&grid.rows[8]), "yz0");
        assert!(grid.rows[8].wrapped);
        assert_eq!(row_chars(&grid.rows[9]), "123");
        assert!(!grid.rows[9].wrapped);
        assert_eq!(row_chars(&grid.rows[10]), "   ");
        assert!(!grid.rows[10].wrapped);
        assert_eq!(grid.rows.len(), 11);

        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "abcdef");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "ghijkl");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "mnopqr");
        assert!(!grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "stuvwx");
        assert!(grid.rows[3].wrapped);
        assert_eq!(row_chars(&grid.rows[4]), "yz0123");
        assert!(!grid.rows[4].wrapped);
    }

    #[test]
    fn reflow_mixed_wrapping_roundtrip() {
        // Shrink then grow back to original width with mixed lines.
        //   "Hi"             - short unwrapped
        //   "abcdefghijkl"   - 12-char wrapped across two rows
        //   "Lo"             - short unwrapped

        let mut grid = make_grid(
            6,
            &[
                ("Hi    ", false),
                ("abcdef", true),
                ("ghijkl", false),
                ("Lo    ", false),
            ],
        );

        grid.reflow(3);
        assert_eq!(row_chars(&grid.rows[0]), "Hi ");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "abc");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "def");
        assert!(grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "ghi");
        assert!(grid.rows[3].wrapped);
        assert_eq!(row_chars(&grid.rows[4]), "jkl");
        assert!(!grid.rows[4].wrapped);
        assert_eq!(row_chars(&grid.rows[5]), "Lo ");
        assert!(!grid.rows[5].wrapped);
        assert_eq!(grid.rows.len(), 6);

        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "Hi    ");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "abcdef");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "ghijkl");
        assert!(!grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "Lo    ");
        assert!(!grid.rows[3].wrapped);
        assert_eq!(grid.rows.len(), 4);
    }

    // ── 3. Reflow edge cases ────────────────────────────────────────

    #[test]
    fn reflow_empty_grid() {
        let mut grid = Grid {
            rows: Default::default(),
            scrollback_limit: 1000,
            total_popped: 0,
            last_popped_wrapped: false,
            edits: Default::default(),
            default_fg: default_fg(),
            default_fg_source: ColorSource::Default,
            default_bg: default_bg(),
            default_bg_source: ColorSource::Default,
        };
        grid.reflow(10); // should not panic
        assert_eq!(grid.rows.len(), 0);
    }

    #[test]
    fn reflow_shrink_exact_fit_no_overflow() {
        // Content exactly fills the new width - no split needed.
        let mut grid = make_grid(6, &[("abc   ", false)]);
        grid.reflow(3);
        // "abc" fits in 3 cols, trailing spaces are not content.
        assert_eq!(grid.rows.len(), 1);
        assert_eq!(row_chars(&grid.rows[0]), "abc");
    }

    #[test]
    fn reflow_shrink_preserves_colors() {
        let mut grid = make_grid(6, &[("abcdef", false)]);
        let red = Srgb::new(255, 0, 0);
        grid.rows[0].meta[3].fg = red; // 'd' is red
        grid.reflow(3);
        // 'd' is now at row 1, col 0.
        assert_eq!(grid.rows[1].meta[0].fg, red);
    }

    #[test]
    fn reflow_grow_preserves_colors() {
        let mut grid = make_grid(3, &[("abc", true), ("def", false)]);
        let red = Srgb::new(255, 0, 0);
        grid.rows[1].meta[0].fg = red; // 'd' is red
        grid.reflow(6);
        // Merged into one row: "abcdef". 'd' is at col 3.
        assert_eq!(grid.rows[0].meta[3].fg, red);
    }

    // ── 4. push_visible_row ─────────────────────────────────────────

    #[test]
    fn push_visible_row_adds_blank() {
        let vp = make_viewport(3, 4);
        let (mut grid, _) = make_grid_with_scrollback(4, 3, &['A', 'B', 'C']);
        grid.push_visible_row(&vp);
        assert_eq!(grid.rows.len(), 4);
        assert_eq!(row_chars(grid.rows.back().unwrap()), "    ");
    }

    #[test]
    fn push_visible_row_trims_scrollback() {
        let vp = make_viewport(3, 4);
        let mut grid = Grid {
            rows: Default::default(),
            scrollback_limit: 2,
            total_popped: 0,
            last_popped_wrapped: false,
            edits: Default::default(),
            default_fg: default_fg(),
            default_fg_source: ColorSource::Default,
            default_bg: default_bg(),
            default_bg_source: ColorSource::Default,
        };
        // Fill 3 visible + 2 scrollback = 5 rows (at the limit).
        for ch in ['S', 'T', 'A', 'B', 'C'] {
            let mut row = Row::new(4, default_fg(), default_bg());
            row.cells.fill(char_cell(ch));
            grid.rows.push_back(row);
        }
        assert_eq!(grid.rows.len(), 5); // at limit
        grid.push_visible_row(&vp);
        // Should have trimmed the oldest scrollback row.
        assert_eq!(grid.rows.len(), 5);
        assert_eq!(grid.total_popped, 1);
        assert_eq!(row_chars(&grid.rows[0]), "TTTT"); // 'S' row was removed
    }

    #[test]
    fn push_visible_row_total_popped_accumulates() {
        let vp = make_viewport(2, 3);
        let mut grid = Grid {
            rows: Default::default(),
            scrollback_limit: 0,
            total_popped: 0,
            last_popped_wrapped: false,
            edits: Default::default(),
            default_fg: default_fg(),
            default_fg_source: ColorSource::Default,
            default_bg: default_bg(),
            default_bg_source: ColorSource::Default,
        };
        // Start with 2 visible rows.
        for ch in ['A', 'B'] {
            let mut row = Row::new(3, default_fg(), default_bg());
            row.cells.fill(char_cell(ch));
            grid.rows.push_back(row);
        }
        // Push 3 more rows - each should pop one.
        grid.push_visible_row(&vp);
        grid.push_visible_row(&vp);
        grid.push_visible_row(&vp);
        assert_eq!(grid.total_popped, 3);
        assert_eq!(grid.rows.len(), 2);
    }

    // ── 5. reflow_soft_grow across VecDeque split ───────────────────

    #[test]
    fn reflow_grow_across_deque_boundary() {
        // Force wrapped rows to straddle the VecDeque's internal ring buffer
        // boundary. Rotating by exactly `len` preserves logical order while
        // advancing the internal head pointer. With 3 rows and typical
        // capacity 4, head lands at position 3 and elements wrap around.
        let mut grid = make_grid(3, &[("abc", true), ("def", true), ("ghi", false)]);
        let n = grid.rows.len();
        let cap = grid.rows.capacity();
        if cap > n {
            // Rotate by len to preserve order but shift the head pointer.
            for _ in 0..n {
                let row = grid.rows.pop_front().unwrap();
                grid.rows.push_back(row);
            }
        }
        grid.reflow(9);
        assert_eq!(row_chars(&grid.rows[0]), "abcdefghi");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(grid.rows.len(), 1);
    }

    #[test]
    fn reflow_grow_across_deque_boundary_partial_merge() {
        // 4 rows where only the first 2 are wrapped - merge should stop at
        // the unwrapped boundary. Rotation forces ring buffer wrap-around.
        let mut grid = make_grid(
            3,
            &[("abc", true), ("def", false), ("ghi", true), ("jkl", false)],
        );
        let n = grid.rows.len();
        let cap = grid.rows.capacity();
        if cap > n {
            for _ in 0..n {
                let row = grid.rows.pop_front().unwrap();
                grid.rows.push_back(row);
            }
        }
        grid.reflow(6);
        assert_eq!(row_chars(&grid.rows[0]), "abcdef");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "ghijkl");
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    // ── Reflow: shrink-then-grow with long lines ───────────────────
    //
    // These tests exercise the merge path where the grow width is more
    // than double the shrunk width, requiring multiple source rows to
    // be pulled into a single destination row. This is the common case
    // for long log lines: a wide terminal shrinks narrow, creating many
    // wrapped rows, then grows back.

    #[test]
    fn reflow_shrink_grow_roundtrip_long_line() {
        // "abcdefghij" at width 10, shrink to 3 then grow back to 10.
        // Ratio 10:3 means each destination row consumes ~3 source rows.
        let mut grid = make_grid(10, &[("abcdefghij", false)]);

        grid.reflow(3);
        // "abc"W "def"W "ghi"W "j  "U
        assert_eq!(row_chars(&grid.rows[0]), "abc");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "def");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "ghi");
        assert!(grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "j  ");
        assert!(!grid.rows[3].wrapped);
        assert_eq!(grid.rows.len(), 4);

        grid.reflow(10);
        // Should recover the original single row.
        assert_eq!(row_chars(&grid.rows[0]), "abcdefghij");
        assert!(!grid.rows[0].wrapped);
        assert_eq!(grid.rows.len(), 1);
    }

    #[test]
    fn reflow_shrink_grow_long_line_partial_grow() {
        // 20-char line shrunk to 4, then grown to 10 (not back to original).
        // Content should reflow into two correctly packed rows.
        let mut grid = make_grid(20, &[("abcdefghijklmnopqrst", false)]);

        grid.reflow(4);
        // "abcd"W "efgh"W "ijkl"W "mnop"W "qrst"U
        assert_eq!(grid.rows.len(), 5);
        assert_eq!(row_chars(&grid.rows[0]), "abcd");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "efgh");
        assert!(grid.rows[1].wrapped);
        assert_eq!(row_chars(&grid.rows[2]), "ijkl");
        assert!(grid.rows[2].wrapped);
        assert_eq!(row_chars(&grid.rows[3]), "mnop");
        assert!(grid.rows[3].wrapped);
        assert_eq!(row_chars(&grid.rows[4]), "qrst");
        assert!(!grid.rows[4].wrapped);
        assert_eq!(grid.rows.len(), 5);

        grid.reflow(10);
        // 20 chars at width 10 = two rows.
        assert_eq!(row_chars(&grid.rows[0]), "abcdefghij");
        assert!(grid.rows[0].wrapped);
        assert_eq!(row_chars(&grid.rows[1]), "klmnopqrst");
        assert!(!grid.rows[1].wrapped);
        assert_eq!(grid.rows.len(), 2);
    }

    #[test]
    fn reflow_shrink_grow_long_line_colors_roundtrip() {
        // Per-cell colors must survive a shrink-then-grow roundtrip even
        // when the grow width is more than double the shrunk width.
        let mut grid = make_grid(10, &[("abcdefghij", false)]);
        let red = Srgb::new(255, 0, 0);
        grid.rows[0].meta[6].fg = red; // 'g' is red

        grid.reflow(3);
        // After shrink: "abc"W "def"W "ghi"W "j  "U - 'g' at row 2 col 0.
        assert_eq!(grid.rows[2].cells[0], "g");
        assert_eq!(grid.rows[2].meta[0].fg, red);

        grid.reflow(10);
        // After roundtrip: 'g' should be back at col 6 with its red color.
        assert_eq!(grid.rows[0].cells[6], "g");
        assert_eq!(grid.rows[0].meta[6].fg, red);
    }
}

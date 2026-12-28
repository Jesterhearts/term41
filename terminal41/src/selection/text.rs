use std::collections::HashMap;
use std::ops::Range;
use std::ops::RangeInclusive;

use clip41::Clipboard;
use clip41::ClipboardKind;

use super::document::rendered_row_ref;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::screen;
use crate::screen::row::RowText;

/// Upper bound on retained per-row baseline bytes for edit invalidation.
/// Rows outside the live editable viewport or beyond this cap are treated as
/// changed if damaged, keeping close-search and selection capture bounded.
pub(crate) const MAX_SELECTION_BASELINE_BYTES: usize = 64 * 1024;

/// Document rows in `selection` that live in mutable screen storage (the live
/// viewport plus one wrap predecessor row, or all active pages in page memory).
/// Archived command blocks and deeper scrollback rows are immutable.
pub(crate) fn editable_selection_rows(
    screen: &Screen,
    viewport: &Viewport,
    selection: &Selection,
) -> Option<RangeInclusive<u64>> {
    let len = screen.grid.rows.len();
    if len == 0 {
        return None;
    }
    let active_base = screen::active_block_document_base(screen);
    let active_end = active_base + (len as u64 - 1);
    let first_local = if screen::page_memory_active(screen) {
        0
    } else {
        screen::screen_viewport(screen, viewport)
            .top_index(len)
            .saturating_sub(1)
    };
    let editable_start = active_base + first_local as u64;
    let (start, end) = selection.ordered();
    let from = start.row.max(editable_start);
    let to = end.row.min(active_end);
    (from <= to).then_some(from..=to)
}

/// Grow a baseline buffer in powers of two without exceeding `max_bytes`,
/// preventing `Vec`/`String` doubling from retaining more than the cap.
pub(crate) fn reserve_bounded(
    buf_len: usize,
    buf_cap: usize,
    additional: usize,
    max_bytes: usize,
    reserve_exact: impl FnOnce(usize),
) {
    let needed = buf_len.saturating_add(additional);
    if needed <= buf_cap {
        return;
    }
    let target = needed.next_power_of_two().min(max_bytes);
    reserve_exact(target - buf_len);
}

/// Copy text by document row so a write only needs to compare affected rows.
#[derive(Debug, Default, Clone)]
pub(crate) struct SelectionTextBaseline {
    text: String,
    rows: HashMap<u64, Range<usize>>,
    /// Editable rows of the selection that did not fit within the byte budget.
    uncaptured_rows: Option<std::ops::RangeInclusive<u64>>,
}

impl SelectionTextBaseline {
    pub(crate) fn capture(
        selection: Option<&Selection>,
        screen: &Screen,
        viewport: &Viewport,
    ) -> Self {
        let mut baseline = Self::default();
        let Some(selection) = selection.filter(|selection| !selection.is_empty()) else {
            return baseline;
        };
        let Some(editable) = editable_selection_rows(screen, viewport, selection) else {
            return baseline;
        };
        let (start, end) = selection.ordered();
        let active_base = screen::active_block_document_base(screen);
        let first = (*editable.start() - active_base) as usize;
        let last = (*editable.end() - active_base) as usize;
        for local in (first..=last).rev() {
            let id = active_base + local as u64;
            let row = &screen.grid.rows[local];
            let row_bytes = selected_row_byte_len(row, selection.mode, id, start, end);
            if baseline.text.len().saturating_add(row_bytes) > MAX_SELECTION_BASELINE_BYTES {
                baseline.uncaptured_rows = Some(*editable.start()..=id);
                break;
            }
            reserve_bounded(
                baseline.text.len(),
                baseline.text.capacity(),
                row_bytes,
                MAX_SELECTION_BASELINE_BYTES,
                |additional| baseline.text.reserve_exact(additional),
            );
            let offset = baseline.text.len();
            append_selected_row(&mut baseline.text, row, selection.mode, id, start, end);
            baseline.rows.insert(id, offset..baseline.text.len());
        }
        baseline
    }

    pub(crate) fn rebase_rows(
        &mut self,
        from: u64,
        subtract: u64,
    ) {
        if subtract != 0 {
            self.rows = self
                .rows
                .drain()
                .map(|(row, text)| {
                    let row = if row >= from { row - subtract } else { row };
                    (row, text)
                })
                .collect();
            if let Some(uncaptured) = self.uncaptured_rows.take() {
                let start = if *uncaptured.start() >= from {
                    *uncaptured.start() - subtract
                } else {
                    *uncaptured.start()
                };
                let end = if *uncaptured.end() >= from {
                    *uncaptured.end() - subtract
                } else {
                    *uncaptured.end()
                };
                self.uncaptured_rows = Some(start..=end);
            }
        }
    }

    pub(crate) fn uncaptured_rows(&self) -> Option<&std::ops::RangeInclusive<u64>> {
        self.uncaptured_rows.as_ref()
    }

    pub(crate) fn contains_row(
        &self,
        row: u64,
    ) -> bool {
        self.rows.contains_key(&row)
    }

    pub(crate) fn captured_row_count(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn row_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.rows.keys().copied()
    }

    pub(crate) fn matches_row(
        &self,
        selection: &Selection,
        screen: &Screen,
        id: u64,
        text: &mut String,
    ) -> bool {
        #[cfg(test)]
        ROWS_COMPARED.set(ROWS_COMPARED.get() + 1);

        let baseline = self.rows.get(&id);
        let Some(row) = rendered_row_ref(screen, id) else {
            return baseline.is_none();
        };
        let Some(range) = baseline else {
            return false;
        };
        let (start, end) = selection.ordered();
        text.clear();
        append_selected_row(text, row, selection.mode, id, start, end);
        self.text[range.clone()] == *text
    }

    #[cfg(test)]
    pub(crate) fn retained_capacity(&self) -> usize {
        self.text.capacity()
    }
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static ROWS_COMPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Extract selected text from the screen.
pub fn selection_text(
    selection: Option<&Selection>,
    screen: &Screen,
) -> Option<String> {
    let selection = selection?;
    if selection.is_empty() {
        return None;
    }
    let (start, end) = selection.ordered();
    // Copy only while both selected endpoints are retained.
    rendered_row_ref(screen, start.row)?;
    rendered_row_ref(screen, end.row)?;

    let mut out = String::new();
    let active_base = crate::screen::active_block_document_base(screen);
    for (base, rows) in crate::screen::document_row_blocks(screen, start.row) {
        if base > end.row {
            break;
        }
        let separator = base + rows.len() as u64;
        let first = start.row.saturating_sub(base) as usize;
        let stop = end
            .row
            .saturating_add(1)
            .saturating_sub(base)
            .min(rows.len() as u64) as usize;
        for (local, row) in (first..stop).zip(rows.range(first.min(stop)..stop)) {
            append_selected_row(
                &mut out,
                row,
                selection.mode,
                base + local as u64,
                start,
                end,
            );
        }
        if base < active_base && (start.row..end.row).contains(&separator) {
            out.push('\n');
        }
    }
    Some(out)
}

pub(crate) fn append_selected_row(
    out: &mut String,
    row: &Row,
    mode: SelectionMode,
    abs_row: u64,
    start: SelectionPoint,
    end: SelectionPoint,
) {
    append_selected_text(out, row.text(), mode, abs_row, start, end);
}

fn selected_row_byte_len(
    row: &Row,
    mode: SelectionMode,
    abs_row: u64,
    start: SelectionPoint,
    end: SelectionPoint,
) -> usize {
    let row = row.text();
    let (columns, trim, newline) = selected_row_span(row, mode, abs_row, start, end);
    let text_len = columns.map_or(0, |range| row.text_byte_len(range, trim));
    text_len.saturating_add(usize::from(newline))
}

fn selected_row_span(
    row: RowText<'_>,
    mode: SelectionMode,
    abs_row: u64,
    start: SelectionPoint,
    end: SelectionPoint,
) -> (Option<Range<usize>>, bool, bool) {
    let continues = abs_row < end.row;
    let newline = match mode {
        // Rectangular selections keep each visual row on its own line, even
        // across soft-wrapped text.
        SelectionMode::Block => continues,
        _ => continues && !row.wrapped,
    };
    if row.cells.is_empty() {
        return (None, false, newline);
    }
    let last_col = row.cells.len() as u32 - 1;
    let (first, last, trim) = match mode {
        SelectionMode::Line => (0, last_col, !continues || newline),
        SelectionMode::Block => {
            let scale = u32::from(row.line_attr.text_layout().0.columns_per_cell());
            let (left, right) = if start.col <= end.col {
                (start.col, end.col)
            } else {
                (end.col, start.col)
            };
            (left / scale, right / scale, true)
        }
        SelectionMode::Char | SelectionMode::Exact | SelectionMode::Word => {
            let first = if abs_row == start.row { start.col } else { 0 };
            let last = if continues { last_col } else { end.col };
            (first, last, newline)
        }
    };
    let width = if continues {
        row.wrapped_text_limit()
    } else {
        row.cells.len()
    };
    let end = (last as usize + 1).min(width);
    let columns = ((first as usize) < end).then_some(first as usize..end);
    (columns, trim, newline)
}

pub(super) fn append_selected_text(
    out: &mut String,
    row: RowText<'_>,
    mode: SelectionMode,
    abs_row: u64,
    start: SelectionPoint,
    end: SelectionPoint,
) {
    let (columns, trim, newline) = selected_row_span(row, mode, abs_row, start, end);
    if let Some(columns) = columns {
        row.append_text(out, columns, trim);
    }
    if newline {
        out.push('\n');
    }
}

/// Copy selected text into the requested clipboard selection.
pub fn copy_selection(
    clipboard: &Clipboard,
    selection: Option<&Selection>,
    screen: &Screen,
    kind: ClipboardKind,
) {
    if let Some(text) = selection_text(selection, screen) {
        clipboard.set(kind, &text);
    }
}

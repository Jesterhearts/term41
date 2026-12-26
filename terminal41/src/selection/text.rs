use std::collections::HashMap;
use std::ops::Range;

use clip41::Clipboard;
use clip41::ClipboardKind;

use super::document::rendered_row_ref;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use crate::Row;
use crate::Screen;
use crate::screen;
use crate::screen::row::RowText;

/// Copy text by document row so a write only needs to compare affected rows.
#[derive(Debug, Default)]
pub(crate) struct SelectionTextBaseline {
    text: String,
    rows: HashMap<u64, Range<usize>>,
}

impl SelectionTextBaseline {
    pub(crate) fn capture(
        selection: Option<&Selection>,
        screen: &Screen,
    ) -> Self {
        let mut baseline = Self::default();
        let Some(selection) = selection.filter(|selection| !selection.is_empty()) else {
            return baseline;
        };
        let (start, end) = selection.ordered();
        for (base, rows) in screen::document_row_blocks(screen, start.row) {
            if base > end.row {
                break;
            }
            let first = start.row.saturating_sub(base).min(rows.len() as u64) as usize;
            let stop = end
                .row
                .saturating_sub(base)
                .saturating_add(1)
                .min(rows.len() as u64) as usize;
            for (index, row) in rows.range(first..stop).enumerate() {
                let id = base + (first + index) as u64;
                let offset = baseline.text.len();
                append_selected_row(&mut baseline.text, row, selection.mode, id, start, end);
                baseline.rows.insert(id, offset..baseline.text.len());
            }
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
        }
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
        let (start, end) = selection.ordered();
        text.clear();
        append_selected_row(text, row, selection.mode, id, start, end);
        baseline.is_some_and(|range| self.text[range.clone()] == *text)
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

pub(super) fn append_selected_text(
    out: &mut String,
    row: RowText<'_>,
    mode: SelectionMode,
    abs_row: u64,
    start: SelectionPoint,
    end: SelectionPoint,
) {
    let continues = abs_row < end.row;
    let newline = match mode {
        // Rectangular selections keep each visual row on its own line, even
        // across soft-wrapped text.
        SelectionMode::Block => continues,
        _ => continues && !row.wrapped,
    };
    if !row.cells.is_empty() {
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
        if (first as usize) < end {
            row.append_text(out, first as usize..end, trim);
        }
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

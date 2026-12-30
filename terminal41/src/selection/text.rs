use std::collections::hash_map::DefaultHasher;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::hash::Hasher;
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

/// Upper bound on retained per-row hashes for edit invalidation.
/// Rows outside the live editable viewport or beyond this cap are treated as
/// changed if damaged, keeping close-search and selection capture bounded.
pub(crate) const MAX_SELECTION_BASELINE_ROWS: usize = 2048;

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

struct RowHasher {
    lo: DefaultHasher,
    hi: DefaultHasher,
}

impl RowHasher {
    fn new(states: &(RandomState, RandomState)) -> Self {
        Self {
            lo: states.0.build_hasher(),
            hi: states.1.build_hasher(),
        }
    }

    fn write_bytes(
        &mut self,
        bytes: &[u8],
    ) {
        self.lo.write(bytes);
        self.hi.write(bytes);
    }

    fn write_usize(
        &mut self,
        value: usize,
    ) {
        self.lo.write_usize(value);
        self.hi.write_usize(value);
    }

    fn write_u8(
        &mut self,
        value: u8,
    ) {
        self.lo.write_u8(value);
        self.hi.write_u8(value);
    }

    fn finish(self) -> u128 {
        (u128::from(self.hi.finish()) << 64) | u128::from(self.lo.finish())
    }
}

fn hash_selection_row(
    hashers: &(RandomState, RandomState),
    selection: &Selection,
    is_search: bool,
    cols: u32,
    id: u64,
    row: &Row,
) -> Option<u128> {
    let (start, end) = selection.ordered();
    let mut hasher = RowHasher::new(hashers);
    let row_text = row.text();
    let (columns, trim, newline) = selected_row_span(row_text, selection.mode, id, start, end);
    if let Some(columns) = columns {
        for cell in row_text.text_slice(columns, trim) {
            hasher.write_bytes(font41::drcs_cell_text(cell).as_bytes());
        }
    }
    if newline {
        hasher.write_u8(b'\n');
    }
    if is_search {
        let selected = super::search::selected_search_row_from(row, id, start, end, cols)?;
        // 0xff cannot appear in valid UTF-8 text, separating copy text from
        // length-prefixed searchable cells.
        hasher.write_u8(0xff);
        hasher.write_usize(selected.len());
        for cell in selected {
            hasher.write_usize(cell.len());
            hasher.write_bytes(cell.as_bytes());
        }
    }
    Some(hasher.finish())
}

/// Bounded per-row 128-bit hashes for selection and search-selection edit
/// invalidation.
#[derive(Debug, Default, Clone)]
pub(crate) struct SelectionRowHashes {
    hashers: (RandomState, RandomState),
    /// Sorted ascending by document row ID.
    rows: Vec<(u64, u128)>,
}

impl SelectionRowHashes {
    pub(crate) fn capture(
        selection: Option<&Selection>,
        screen: &Screen,
        viewport: &Viewport,
    ) -> Self {
        let Some(selection) = selection.filter(|selection| !selection.is_empty()) else {
            return Self::default();
        };
        Self::capture_inner(selection, false, screen, viewport).unwrap_or_default()
    }

    pub(crate) fn capture_search(
        selection: &Selection,
        screen: &Screen,
        viewport: &Viewport,
    ) -> Option<Self> {
        let (start, end) = selection.ordered();
        let start_row = rendered_row_ref(screen, start.row)?;
        super::search::selected_search_row_from(start_row, start.row, start, end, viewport.cols)?;
        if end.row != start.row {
            let end_row = rendered_row_ref(screen, end.row)?;
            super::search::selected_search_row_from(end_row, end.row, start, end, viewport.cols)?;
        }
        Self::capture_inner(selection, true, screen, viewport)
    }

    fn capture_inner(
        selection: &Selection,
        is_search: bool,
        screen: &Screen,
        viewport: &Viewport,
    ) -> Option<Self> {
        let mut baseline = Self::default();
        let Some(editable) = editable_selection_rows(screen, viewport, selection) else {
            return Some(baseline);
        };
        let active_base = screen::active_block_document_base(screen);
        let first_editable = (*editable.start() - active_base) as usize;
        let last = (*editable.end() - active_base) as usize;
        // Keep the newest mutable rows closest to the live viewport if the
        // editable region exceeds MAX_SELECTION_BASELINE_ROWS.
        let first = first_editable.max(last.saturating_sub(MAX_SELECTION_BASELINE_ROWS - 1));
        baseline.rows.reserve_exact(last - first + 1);
        for local in first..=last {
            let id = active_base + local as u64;
            let row = &screen.grid.rows[local];
            let digest = hash_selection_row(
                &baseline.hashers,
                selection,
                is_search,
                viewport.cols,
                id,
                row,
            )?;
            baseline.rows.push((id, digest));
        }
        Some(baseline)
    }

    pub(crate) fn rebase_rows(
        &mut self,
        from: u64,
        subtract: u64,
    ) {
        if subtract == 0 {
            return;
        }
        for (row, _) in &mut self.rows {
            if *row >= from {
                *row -= subtract;
            }
        }
        if !self.rows.is_sorted_by_key(|&(row, _)| row) {
            self.rows.sort_unstable_by_key(|&(row, _)| row);
        }
    }

    pub(crate) fn contains_row(
        &self,
        row: u64,
    ) -> bool {
        self.rows.binary_search_by_key(&row, |&(id, _)| id).is_ok()
    }

    pub(crate) fn captured_row_count(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn row_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.rows.iter().map(|&(id, _)| id)
    }

    pub(crate) fn matches_row(
        &self,
        selection: &Selection,
        is_search: bool,
        screen: &Screen,
        cols: u32,
        id: u64,
    ) -> bool {
        #[cfg(test)]
        ROWS_COMPARED.set(ROWS_COMPARED.get() + 1);

        let expected = self
            .rows
            .binary_search_by_key(&id, |&(row, _)| row)
            .ok()
            .map(|index| self.rows[index].1);
        let Some(row) = rendered_row_ref(screen, id) else {
            return expected.is_none();
        };
        let Some(expected) = expected else {
            return false;
        };
        hash_selection_row(&self.hashers, selection, is_search, cols, id, row) == Some(expected)
    }

    #[cfg(test)]
    pub(crate) fn retained_bytes(&self) -> usize {
        self.rows.capacity() * std::mem::size_of::<(u64, u128)>()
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

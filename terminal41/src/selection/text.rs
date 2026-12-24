use clip41::Clipboard;
use clip41::ClipboardKind;

use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use super::rendered::rendered_row_ref;
use crate::Row;
use crate::Screen;
use crate::screen::row::RowText;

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
    if selection.rendered {
        return rendered_selection_text(selection, screen, start, end);
    }
    let popped = screen.grid.total_popped as u64;
    let first = usize::try_from(start.row.checked_sub(popped)?).ok()?;
    let last = usize::try_from(end.row.checked_sub(popped)?).ok()?;
    if last >= screen.grid.rows.len() {
        return None;
    }

    let mut out = String::new();
    for (local, row) in (first..=last).zip(screen.grid.rows.range(first..=last)) {
        let abs_row = popped + local as u64;
        append_selected_row(&mut out, row, selection.mode, abs_row, start, end);
    }

    Some(out)
}

fn rendered_selection_text(
    selection: &Selection,
    screen: &Screen,
    start: SelectionPoint,
    end: SelectionPoint,
) -> Option<String> {
    // Copy only while both selected endpoints are retained.
    rendered_row_ref(screen, start.row)?;
    rendered_row_ref(screen, end.row)?;

    let mut out = String::new();
    for (base, block) in screen.archive.blocks_from(start.row) {
        if base > end.row {
            break;
        }
        let separator = base + crate::screen::command_block_rendered_rows_len(block) as u64;
        for abs_row in start.row.max(base)..=end.row.min(separator.saturating_sub(1)) {
            if let Some(row) = block.grid.rows.get((abs_row - base) as usize) {
                append_selected_row(&mut out, row, selection.mode, abs_row, start, end);
            }
        }
        if (start.row..end.row).contains(&separator) {
            out.push('\n');
        }
    }
    let base = crate::screen::active_block_document_base(screen);
    for abs_row in start.row.max(base)..=end.row {
        if let Some(row) = screen.grid.rows.get((abs_row - base) as usize) {
            append_selected_row(&mut out, row, selection.mode, abs_row, start, end);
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
    let newline = continues && !row.wrapped;
    if !row.cells.is_empty() {
        let last_col = row.cells.len() as u32 - 1;
        let (first, last, trim) = match mode {
            SelectionMode::Line => (0, last_col, !continues || newline),
            _ => {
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
    clipboard: &mut Clipboard,
    selection: Option<&Selection>,
    screen: &Screen,
    kind: ClipboardKind,
) {
    if let Some(text) = selection_text(selection, screen) {
        clipboard.set(kind, &text);
    }
}

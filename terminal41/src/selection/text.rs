use clip41::Clipboard;
use clip41::ClipboardKind;

use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use super::rendered::rendered_row_ref;
use crate::Row;
use crate::Screen;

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
    let last_idx = screen.grid.rows.len().saturating_sub(1);

    let mut out = String::new();
    for abs_row in start.row..=end.row {
        let local = abs_row.checked_sub(popped)? as usize;
        if local > last_idx {
            break;
        }
        let row = &screen.grid.rows[local];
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
    let mut out = String::new();
    for abs_row in start.row..=end.row {
        let Some(row) = rendered_row_ref(screen, abs_row) else {
            if abs_row < end.row {
                out.push('\n');
            }
            continue;
        };
        append_selected_row(&mut out, row, selection.mode, abs_row, start, end);
    }
    Some(out)
}

fn append_selected_row(
    out: &mut String,
    row: &Row,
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
        let last = last.min(copy_end(row, continues));
        if first <= last {
            row.append_text(out, first as usize..last as usize + 1, trim);
        }
    }
    if newline {
        out.push('\n');
    }
}

fn copy_end(
    row: &Row,
    continues: bool,
) -> u32 {
    let width = if continues && row.wrapped {
        row.wrap_end.map_or(row.len(), |end| end as u32)
    } else {
        row.len()
    };
    width.saturating_sub(1)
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

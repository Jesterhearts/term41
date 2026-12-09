use super::active::extend_selection;
use super::active::start_selection;
use super::coords::rendered_screen_row_at_viewport_row;
use super::endpoints::extend_to_hit;
use super::endpoints::start_at_hit;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::screen;

fn rendered_view_top(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
    if screen::page_memory_active(screen) {
        let page = screen::screen_viewport(screen, viewport);
        return (screen::completed_block_rendered_rows_len(screen) as usize + page.top) as u32;
    }
    let rendered_len = screen::rendered_rows_len_for_viewport(screen, viewport) as u32;
    let visible_rows = rendered_len.min(viewport.rows).max(1);
    let row_offset = viewport.rows.saturating_sub(visible_rows);
    let max_top = rendered_len.saturating_sub(visible_rows);
    max_top
        .saturating_sub(screen.offset)
        .saturating_sub(row_offset)
}

pub fn rendered_document_row_at_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
    viewport_row: u32,
) -> Option<u64> {
    let screen_row =
        rendered_screen_row_at_viewport_row(screen, viewport, on_alt_screen, viewport_row)?;
    if on_alt_screen {
        return Some(screen_row as u64);
    }
    let local_row = rendered_view_top(screen, viewport) + screen_row;
    screen::document_row_for_local_row(screen, viewport, local_row as usize)
}

pub(super) fn rendered_row_ref(
    screen: &Screen,
    rendered_row: u64,
) -> Option<&Row> {
    let idx = rendered_row;
    for (base, block) in screen::completed_document_blocks(screen) {
        let block_rows = screen::command_block_rendered_rows_len(block) as u64;
        if idx < base + block_rows {
            let local = idx.checked_sub(base)? as usize;
            return block.grid.rows.get(local);
        }
        if idx == base + block_rows {
            return None;
        }
    }
    let local = idx.checked_sub(screen::active_block_document_base(screen))? as usize;
    screen.grid.rows.get(local)
}

pub(crate) fn rendered_selection_point(
    screen: &Screen,
    rendered_row: u64,
    col: u32,
) -> Option<(SelectionPoint, &Row)> {
    let row = rendered_row_ref(screen, rendered_row)?;
    let (row_offset, col) = row.text_hit(col);
    let rendered_row = rendered_row.checked_sub(u64::from(row_offset))?;
    let row = if row_offset == 0 {
        row
    } else {
        rendered_row_ref(screen, rendered_row)?
    };
    Some((
        SelectionPoint {
            row: rendered_row,
            col,
        },
        row,
    ))
}

#[must_use]
pub fn start_rendered_selection(
    screen: &Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
    col: u32,
    viewport_row: u32,
    mode: SelectionMode,
) -> Option<Selection> {
    if on_alt_screen {
        return start_selection(screen, viewport, col, viewport_row, mode);
    }
    let row = rendered_document_row_at_viewport_row(screen, viewport, on_alt_screen, viewport_row)?;
    start_document_selection(screen, row, col, mode)
}

/// Start a selection on a document row, including one shown as a pinned prompt.
pub fn start_document_selection(
    screen: &Screen,
    rendered_row: u64,
    col: u32,
    mode: SelectionMode,
) -> Option<Selection> {
    let hit = rendered_selection_point(screen, rendered_row, col)?;
    Some(start_at_hit(hit, mode, true))
}

#[must_use]
pub fn extend_rendered_selection(
    selection: &Selection,
    screen: &Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
    col: u32,
    viewport_row: u32,
) -> Option<Selection> {
    if on_alt_screen {
        return extend_selection(selection, screen, viewport, col, viewport_row);
    }
    if !selection.rendered {
        return extend_selection(selection, screen, viewport, col, viewport_row);
    }
    let row = rendered_document_row_at_viewport_row(screen, viewport, on_alt_screen, viewport_row)?;
    extend_document_selection(selection, screen, row, col)
}

/// Extend a rendered selection to a document row.
pub fn extend_document_selection(
    selection: &Selection,
    screen: &Screen,
    rendered_row: u64,
    col: u32,
) -> Option<Selection> {
    if !selection.rendered {
        return None;
    }
    let hit = rendered_selection_point(screen, rendered_row, col)?;
    let origin_row = rendered_row_ref(screen, selection.origin.row)?;
    Some(extend_to_hit(selection, origin_row, hit))
}

pub fn is_rendered_cell_selected(
    selection: Option<&Selection>,
    rendered_row: u64,
    screen_col: u32,
) -> bool {
    let Some(selection) = selection else {
        return false;
    };
    if !selection.rendered || selection.is_empty() {
        return false;
    }
    selection.contains(SelectionPoint {
        row: rendered_row,
        col: screen_col,
    })
}

use super::active::extend_selection;
use super::active::start_selection;
use super::endpoints::extend_to_hit;
use super::endpoints::start_at_hit;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::screen;

pub fn rendered_document_row_at_viewport_row(
    screen: &Screen,
    viewport: &Viewport,
    on_alt_screen: bool,
    viewport_row: u32,
) -> Option<u64> {
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport.rows, on_alt_screen);
    let local = layout.viewport_row_to_local(viewport_row)?;
    layout.local_to_document_row(local)
}

pub(super) fn rendered_row_ref(
    screen: &Screen,
    rendered_row: u64,
) -> Option<&Row> {
    use screen::DocumentRowRef;
    match screen::resolve_document_row(screen, rendered_row)? {
        DocumentRowRef::Archived { block, local, .. } => Some(&block.grid.rows[local]),
        DocumentRowRef::Active { local, .. } => Some(&screen.grid.rows[local]),
        DocumentRowRef::Separator => None,
    }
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
    let (point, row) = rendered_selection_point(screen, rendered_row, col)?;
    Some(start_at_hit((point, row.text()), mode, true))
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
    let (point, head_row) = rendered_selection_point(screen, rendered_row, col)?;
    let origin_row = rendered_row_ref(screen, selection.origin.row)?;
    Some(extend_to_hit(
        selection,
        origin_row.text(),
        (point, head_row.text()),
    ))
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

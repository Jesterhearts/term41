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
    offset: u32,
    viewport_row: u32,
) -> Option<u64> {
    let layout = screen::RenderedLayout::compute(screen, viewport, viewport.rows, offset);
    let local = layout.viewport_row_to_local(viewport_row)?;
    layout.local_to_document_row(local)
}

pub(crate) fn rendered_row_ref(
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

pub(crate) fn rendered_selection_point_for_mode(
    screen: &Screen,
    rendered_row: u64,
    col: u32,
    mode: SelectionMode,
) -> Option<(SelectionPoint, &Row)> {
    if mode == SelectionMode::Block {
        // Rectangular selection tracks screen columns directly so mixed
        // double-width rows and wide characters stay aligned to the drag box.
        let row = rendered_row_ref(screen, rendered_row)?;
        return Some((
            SelectionPoint {
                row: rendered_row,
                col,
            },
            row,
        ));
    }
    rendered_selection_point(screen, rendered_row, col)
}

#[must_use]
pub fn start_rendered_selection(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    col: u32,
    viewport_row: u32,
    mode: SelectionMode,
) -> Option<Selection> {
    let row = rendered_document_row_at_viewport_row(screen, viewport, offset, viewport_row)?;
    start_document_selection(screen, row, col, mode)
}

/// Start a selection on a document row, including one shown as a pinned prompt.
pub fn start_document_selection(
    screen: &Screen,
    rendered_row: u64,
    col: u32,
    mode: SelectionMode,
) -> Option<Selection> {
    let (point, row) = rendered_selection_point_for_mode(screen, rendered_row, col, mode)?;
    Some(start_at_hit((point, row.text()), mode))
}

/// Anchor a Shift-click extension at the selection's top-left corner, scaling
/// the start column into screen coordinates when switching to rectangular mode.
pub fn restart_document_selection(
    selection: &Selection,
    screen: &Screen,
    rectangular: bool,
) -> Selection {
    let (start, _) = selection.ordered();
    let scale = rendered_row_ref(screen, start.row).map_or(1, |row| {
        u32::from(row.line_attr.text_layout().0.columns_per_cell())
    });
    selection.restart_for_extension(rectangular, scale)
}

#[must_use]
pub fn extend_rendered_selection(
    selection: &Selection,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    col: u32,
    viewport_row: u32,
) -> Option<Selection> {
    let row = rendered_document_row_at_viewport_row(screen, viewport, offset, viewport_row)?;
    extend_document_selection(selection, screen, row, col)
}

/// Extend a rendered selection to a document row.
pub fn extend_document_selection(
    selection: &Selection,
    screen: &Screen,
    rendered_row: u64,
    col: u32,
) -> Option<Selection> {
    let (point, head_row) =
        rendered_selection_point_for_mode(screen, rendered_row, col, selection.mode)?;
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
    is_rendered_row_cell_selected(selection, rendered_row, screen_col, 1)
}

pub(crate) fn is_rendered_row_cell_selected(
    selection: Option<&Selection>,
    rendered_row: u64,
    col: u32,
    columns_per_cell: u32,
) -> bool {
    let Some(selection) = selection else {
        return false;
    };
    if selection.is_empty() {
        return false;
    }
    selection.contains_in_row(
        SelectionPoint {
            row: rendered_row,
            col,
        },
        columns_per_cell,
    )
}

#[cfg(test)]
use super::coords::absolute_row_to_local;
#[cfg(test)]
use super::coords::screen_row_to_absolute;

#[cfg(test)]
fn selection_hit<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
    col: u32,
    mode: SelectionMode,
) -> Option<(SelectionPoint, &'a Row)> {
    let abs_row = screen_row_to_absolute(screen, viewport, offset, screen_row);
    let local = absolute_row_to_local(screen, abs_row)?;
    if mode == SelectionMode::Block {
        return Some((
            SelectionPoint {
                row: screen::active_document_offset(screen) + abs_row,
                col,
            },
            &screen.grid.rows[local],
        ));
    }
    let (offset, col) = screen.grid.rows[local].text_hit(col);
    let row = &screen.grid.rows[local.checked_sub(usize::from(offset))?];
    Some((
        SelectionPoint {
            row: screen::active_document_offset(screen) + abs_row - u64::from(offset),
            col,
        },
        row,
    ))
}

#[must_use]
/// Start a selection at a viewport cell.
#[cfg(test)]
pub fn start_selection(
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    col: u32,
    screen_row: u32,
    mode: SelectionMode,
) -> Option<Selection> {
    let (point, row) = selection_hit(screen, viewport, offset, screen_row, col, mode)?;
    Some(start_at_hit((point, row.text()), mode))
}

#[must_use]
/// Extend an existing selection to a new viewport cell.
#[cfg(test)]
pub fn extend_selection(
    selection: &Selection,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    col: u32,
    screen_row: u32,
) -> Option<Selection> {
    let (point, head_row) =
        selection_hit(screen, viewport, offset, screen_row, col, selection.mode)?;
    let origin_local = absolute_row_to_local(
        screen,
        selection
            .origin
            .row
            .checked_sub(screen::active_document_offset(screen))?,
    )?;
    let origin_row = &screen.grid.rows[origin_local];
    Some(extend_to_hit(
        selection,
        origin_row.text(),
        (point, head_row.text()),
    ))
}

#[must_use]
/// Extend from the current ordered start of a selection to a new viewport
/// cell. This is used for shift-click extension, where the fixed endpoint is
/// the visible selection start rather than the original drag origin.
#[cfg(test)]
pub fn extend_selection_from_start(
    selection: &Selection,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    col: u32,
    screen_row: u32,
) -> Option<Selection> {
    extend_selection(
        &restart_document_selection(selection, screen, false),
        screen,
        viewport,
        offset,
        col,
        screen_row,
    )
}

/// Whether a viewport cell is covered by the current selection.
#[cfg(test)]
pub fn is_cell_selected(
    selection: Option<&Selection>,
    screen: &Screen,
    viewport: &Viewport,
    offset: u32,
    screen_row: u32,
    screen_col: u32,
) -> bool {
    selection_hit(
        screen,
        viewport,
        offset,
        screen_row,
        screen_col,
        SelectionMode::Char,
    )
    .is_some_and(|(point, row)| {
        let scale = u32::from(row.line_attr.text_layout().0.columns_per_cell());
        is_rendered_row_cell_selected(selection, point.row, point.col, scale)
    })
}

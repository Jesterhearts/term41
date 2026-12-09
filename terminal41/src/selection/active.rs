use super::coords::absolute_row_to_local;
use super::coords::screen_row_to_absolute;
use super::endpoints::extend_to_hit;
use super::endpoints::start_at_hit;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use crate::Row;
use crate::Screen;
use crate::Viewport;

fn selection_hit<'a>(
    screen: &'a Screen,
    viewport: &Viewport,
    screen_row: u32,
    col: u32,
) -> Option<(SelectionPoint, &'a Row)> {
    let abs_row = screen_row_to_absolute(screen, viewport, screen_row);
    let local = absolute_row_to_local(screen, abs_row)?;
    let (offset, col) = screen.grid.rows[local].text_hit(col);
    let row = &screen.grid.rows[local.checked_sub(usize::from(offset))?];
    Some((
        SelectionPoint {
            row: abs_row - u64::from(offset),
            col,
        },
        row,
    ))
}

#[must_use]
/// Start a selection at a viewport cell.
pub fn start_selection(
    screen: &Screen,
    viewport: &Viewport,
    col: u32,
    screen_row: u32,
    mode: SelectionMode,
) -> Option<Selection> {
    let hit = selection_hit(screen, viewport, screen_row, col)?;
    Some(start_at_hit(hit, mode, false))
}

#[must_use]
/// Extend an existing selection to a new viewport cell.
pub fn extend_selection(
    selection: &Selection,
    screen: &Screen,
    viewport: &Viewport,
    col: u32,
    screen_row: u32,
) -> Option<Selection> {
    let hit = selection_hit(screen, viewport, screen_row, col)?;
    let origin_local = absolute_row_to_local(screen, selection.origin.row)?;
    let origin_row = &screen.grid.rows[origin_local];
    Some(extend_to_hit(selection, origin_row, hit))
}

#[must_use]
/// Extend from the current ordered start of a selection to a new viewport
/// cell. This is used for shift-click extension, where the fixed endpoint is
/// the visible selection start rather than the original drag origin.
pub fn extend_selection_from_start(
    selection: &Selection,
    screen: &Screen,
    viewport: &Viewport,
    col: u32,
    screen_row: u32,
) -> Option<Selection> {
    let (start, _) = selection.ordered();
    absolute_row_to_local(screen, start.row)?;
    let (head, _) = selection_hit(screen, viewport, screen_row, col)?;

    Some(Selection {
        anchor: start,
        head,
        mode: SelectionMode::Char,
        rendered: selection.rendered,
        origin: start,
    })
}

/// Whether a viewport cell is covered by the current selection.
pub fn is_cell_selected(
    selection: Option<&Selection>,
    screen: &Screen,
    viewport: &Viewport,
    screen_row: u32,
    screen_col: u32,
) -> bool {
    selection_hit(screen, viewport, screen_row, screen_col)
        .is_some_and(|(point, _)| is_absolute_cell_selected(selection, point.row, point.col))
}

/// Test a cell using its absolute active-grid row: trimmed rows plus local
/// index. Empty selections and rendered-document selections do not match.
pub fn is_absolute_cell_selected(
    selection: Option<&Selection>,
    absolute_row: u64,
    col: u32,
) -> bool {
    let Some(selection) = selection else {
        return false;
    };
    if selection.is_empty() {
        return false;
    }
    if selection.rendered {
        return false;
    }
    selection.contains(SelectionPoint {
        row: absolute_row,
        col,
    })
}

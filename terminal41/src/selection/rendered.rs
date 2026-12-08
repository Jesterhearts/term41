use super::active::extend_selection;
use super::active::start_selection;
use super::coords::rendered_screen_row_at_viewport_row;
use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use super::word::expand_to_line;
use super::word::expand_to_word;
use crate::Row;
use crate::Screen;
use crate::Viewport;
use crate::screen;

fn rendered_view_top(
    screen: &Screen,
    viewport: &Viewport,
) -> u32 {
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
    let (origin, row) = rendered_selection_point(screen, rendered_row, col)?;
    let col = origin.col;
    let (anchor, head) = match mode {
        SelectionMode::Char | SelectionMode::Exact => (origin, origin),
        SelectionMode::Word => {
            let (s, e) = expand_to_word(row, col);
            (
                SelectionPoint {
                    row: origin.row,
                    col: s,
                },
                SelectionPoint {
                    row: origin.row,
                    col: e,
                },
            )
        }
        SelectionMode::Line => {
            let (s, e) = expand_to_line(row);
            (
                SelectionPoint {
                    row: origin.row,
                    col: s,
                },
                SelectionPoint {
                    row: origin.row,
                    col: e,
                },
            )
        }
    };
    Some(Selection {
        anchor,
        head,
        mode,
        rendered: true,
        origin,
    })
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
    let (new_point, head_row) = rendered_selection_point(screen, rendered_row, col)?;
    let col = new_point.col;
    let origin_row = rendered_row_ref(screen, selection.origin.row)?;
    let forward = (new_point.row, new_point.col) >= (selection.origin.row, selection.origin.col);
    let (anchor, head) = match selection.mode {
        SelectionMode::Char | SelectionMode::Exact => (selection.origin, new_point),
        SelectionMode::Word => {
            let (o_start, o_end) = expand_to_word(origin_row, selection.origin.col);
            let (h_start, h_end) = expand_to_word(head_row, col);
            if forward {
                (
                    SelectionPoint {
                        row: selection.origin.row,
                        col: o_start,
                    },
                    SelectionPoint {
                        row: new_point.row,
                        col: h_end,
                    },
                )
            } else {
                (
                    SelectionPoint {
                        row: selection.origin.row,
                        col: o_end,
                    },
                    SelectionPoint {
                        row: new_point.row,
                        col: h_start,
                    },
                )
            }
        }
        SelectionMode::Line => {
            let (o_start, o_end) = expand_to_line(origin_row);
            let (h_start, h_end) = expand_to_line(head_row);
            if forward {
                (
                    SelectionPoint {
                        row: selection.origin.row,
                        col: o_start,
                    },
                    SelectionPoint {
                        row: new_point.row,
                        col: h_end,
                    },
                )
            } else {
                (
                    SelectionPoint {
                        row: selection.origin.row,
                        col: o_end,
                    },
                    SelectionPoint {
                        row: new_point.row,
                        col: h_start,
                    },
                )
            }
        }
    };
    Some(Selection {
        anchor,
        head,
        mode: selection.mode,
        rendered: true,
        origin: selection.origin,
    })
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

use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use super::word::line_columns;
use super::word::word_columns;
use crate::screen::row::RowText;

fn expanded_columns(
    mode: SelectionMode,
    point: SelectionPoint,
    row: RowText<'_>,
) -> (u32, u32) {
    match mode {
        SelectionMode::Char | SelectionMode::Exact => (point.col, point.col),
        SelectionMode::Word => word_columns(row, point.col),
        SelectionMode::Line => line_columns(row),
    }
}

pub(super) fn start_at_hit(
    (origin, row): (SelectionPoint, RowText<'_>),
    mode: SelectionMode,
    rendered: bool,
) -> Selection {
    let (start, end) = expanded_columns(mode, origin, row);
    Selection {
        anchor: SelectionPoint {
            col: start,
            ..origin
        },
        head: SelectionPoint { col: end, ..origin },
        mode,
        rendered,
        origin,
    }
}

pub(super) fn extend_to_hit(
    selection: &Selection,
    origin_row: RowText<'_>,
    (point, head_row): (SelectionPoint, RowText<'_>),
) -> Selection {
    let origin = selection.origin;
    let mode = selection.mode;
    let (origin_start, origin_end) = expanded_columns(mode, origin, origin_row);
    let (head_start, head_end) = expanded_columns(mode, point, head_row);
    let (anchor, head) = if point.as_tuple() >= origin.as_tuple() {
        (origin_start, head_end)
    } else {
        (origin_end, head_start)
    };
    Selection {
        anchor: SelectionPoint {
            col: anchor,
            ..origin
        },
        head: SelectionPoint { col: head, ..point },
        mode,
        rendered: selection.rendered,
        origin,
    }
}

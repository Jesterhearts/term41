use super::model::Selection;
use super::model::SelectionMode;
use super::model::SelectionPoint;
use super::word::expand_to_line;
use super::word::expand_to_word;
use crate::Row;

fn expanded_columns(
    mode: SelectionMode,
    point: SelectionPoint,
    row: &Row,
) -> (u32, u32) {
    match mode {
        SelectionMode::Char | SelectionMode::Exact => (point.col, point.col),
        SelectionMode::Word => expand_to_word(row, point.col),
        SelectionMode::Line => expand_to_line(row),
    }
}

pub(super) fn start_at_hit(
    (origin, row): (SelectionPoint, &Row),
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
    origin_row: &Row,
    (point, head_row): (SelectionPoint, &Row),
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

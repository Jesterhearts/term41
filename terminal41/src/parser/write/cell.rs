use smol_str::SmolStr;

use super::CellStyle;
use crate::Row;
use crate::Screen;
use crate::screen::row::CellSpace;
use crate::screen::row::continuation_cell;

#[inline(always)]
pub(super) fn cell_anchor(
    cells: &[SmolStr],
    mut col: usize,
) -> usize {
    while col > 0 && cells[col].is_empty() {
        col -= 1;
    }
    col
}

pub(super) fn cell_width_at(
    cells: &[SmolStr],
    anchor: usize,
) -> usize {
    1 + cells[anchor + 1..]
        .iter()
        .take_while(|cell| cell.is_empty())
        .count()
}

pub(super) fn clear_overlapping_cells(
    row: &mut Row,
    start: usize,
    end: usize,
    style: CellStyle,
) {
    // The renderer uses the stored continuation cells. Text width can differ
    // from that span, for example after a change to mode 2027.
    let first = cell_anchor(&row.cells, start);
    let last = cell_anchor(&row.cells, end - 1);
    let last_end = last + cell_width_at(&row.cells, last);
    for range in [first..start, end..last_end] {
        if !range.is_empty() {
            row.clear_expanded_range(
                range,
                style.pen.fg,
                style.pen.fg_index,
                style.pen.bg,
                style.pen.bg_index,
            );
        }
    }
}

#[inline(always)]
pub(super) fn write_styled_glyph(
    row: &mut Row,
    col: usize,
    width: usize,
    style: CellStyle,
    s: &SmolStr,
) {
    if col == 0 {
        row.clipped_wide = false;
    }
    if row.wrap_end.is_some_and(|wrap_end| col + width > wrap_end) {
        row.wrap_end = None;
    }
    if row.has_wide_cells {
        clear_overlapping_cells(row, col, col + width, style);
    }
    row.cells[col] = s.clone();
    if s.starts_with(crate::screen::placement::KITTY_UNICODE_PLACEHOLDER) {
        row.note_kitty_placeholder();
    }
    if width > 1 {
        row.cells[col + 1..col + width].fill(continuation_cell());
        row.has_wide_cells = true;
    }

    fill_row_style(row, col, width, style);
    row.meta[col].set_space(CellSpace::from_printed_space(s == " "));
}

#[inline(always)]
pub(super) fn fill_row_style(
    row: &mut Row,
    col: usize,
    width: usize,
    style: CellStyle,
) {
    row.invalidate_kitty_placeholders();
    row.meta[col..col + width].fill(style.meta());
}

pub(super) fn cell_style(
    row: &Row,
    col: usize,
) -> CellStyle {
    let meta = row.meta[col];
    CellStyle {
        pen: crate::color::PenState {
            fg: meta.fg,
            fg_index: meta.fg_index(),
            bg: meta.bg,
            bg_index: meta.bg_index(),
            attrs: meta.attrs,
            underline_color: meta.underline_color,
            underline_index: meta.underline_index(),
        },
        link: meta.link,
    }
}

#[inline(always)]
pub(super) fn screen_style(screen: &Screen) -> CellStyle {
    CellStyle::from_pen(screen.pen, screen.current_hyperlink)
}

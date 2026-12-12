#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;

use font41::attrs::CellAttrs;
use palette::Srgb;
use smol_str::SmolStr;

use super::sized;
use crate::Viewport;
use crate::color::ColorSource;
use crate::image::PlacedImage;
use crate::image::clear_anchored_cells;
use crate::image::clear_anchored_row_spans;
use crate::screen::grid::AttrChangeExtent;
use crate::screen::grid::Grid;
use crate::screen::row::CellSpace;

#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_rect(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    left: u32,
    bottom: u32,
    right: u32,
    ch: SmolStr,
    fg: Srgb<u8>,
    fg_index: ColorSource,
    bg: Srgb<u8>,
    bg_index: ColorSource,
    attrs: CellAttrs,
    underline_color: Option<Srgb<u8>>,
    underline_index: ColorSource,
) {
    let first_visible = grid.ensure_viewport_rows(viewport);
    let left = left as usize;
    let right_excl = (right as usize + 1).min(viewport.cols as usize);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        sized::erase_intersecting(grid, abs, left..right_excl, false);
        grid.track_selection_row(abs);
        erase_wide_at_rect_edges(grid, abs, left, right_excl);
        let row = &mut grid.rows[abs];
        row.extend_wrap_end(right_excl);
        row.invalidate_kitty_placeholders();
        row.may_have_kitty_placeholder |= ch.starts_with(crate::image::KITTY_UNICODE_PLACEHOLDER);
        for c in left..right_excl {
            row.cells[c] = ch.clone();
            row.spaces[c] = CellSpace::from_printed_space(ch == " ");
            row.fg[c] = fg;
            row.fg_index[c] = fg_index;
            row.bg[c] = bg;
            row.bg_index[c] = bg_index;
            row.attrs[c] = attrs;
            row.underline_color[c] = underline_color;
            row.underline_index[c] = underline_index;
            row.links[c] = None;
        }
    }
    clear_anchored_cells(
        images,
        first_visible + top as usize,
        first_visible + bottom as usize + 1,
        left,
        right_excl,
    );
}

pub(crate) fn erase_rect(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    left: u32,
    bottom: u32,
    right: u32,
) {
    let first_visible = grid.ensure_viewport_rows(viewport);
    let left = left as usize;
    let right_excl = (right as usize + 1).min(viewport.cols as usize);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        sized::erase_intersecting(grid, abs, left..right_excl, false);
        grid.track_selection_row(abs);
        grid.rows[abs].clear_range_styled(
            left..right_excl,
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
    }
    clear_anchored_cells(
        images,
        first_visible + top as usize,
        first_visible + bottom as usize + 1,
        left,
        right_excl,
    );
}

pub(crate) fn erase_rect_selective(
    grid: &mut Grid,
    viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    top: u32,
    left: u32,
    bottom: u32,
    right: u32,
) {
    let first_visible = grid.ensure_viewport_rows(viewport);
    let left = left as usize;
    let right_excl = (right as usize + 1).min(viewport.cols as usize);
    for r in top..=bottom {
        let abs = first_visible + r as usize;
        sized::erase_intersecting(grid, abs, left..right_excl, true);
        grid.track_selection_row(abs);
        grid.rows[abs].clear_range_selective_styled(
            left..right_excl,
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
    }
    clear_anchored_cells(
        images,
        first_visible + top as usize,
        first_visible + bottom as usize + 1,
        left,
        right_excl,
    );
}

pub(crate) fn copy_rect(
    grid: &mut Grid,
    src_viewport: &Viewport,
    images: &mut BTreeMap<u64, PlacedImage>,
    src_top: u32,
    src_left: u32,
    src_bottom: u32,
    src_right: u32,
    dst_top: u32,
    dst_left: u32,
    dst_viewport: &Viewport,
) {
    let src_first_visible = grid.ensure_viewport_rows(src_viewport);
    let dst_first_visible = grid.ensure_viewport_rows(dst_viewport);
    let src_rows = src_viewport.rows as usize;
    let src_cols = src_viewport.cols as usize;
    let dst_rows = dst_viewport.rows as usize;
    let dst_cols = dst_viewport.cols as usize;

    let src_left = src_left as usize;
    let src_right_excl = (src_right as usize + 1).min(src_cols);
    let dst_left = dst_left as usize;

    let snaps: Vec<_> = (src_top..=src_bottom)
        .filter(|&r| (r as usize) < src_rows)
        .map(|r| {
            let abs = src_first_visible + r as usize;
            let source = &grid.rows[abs];
            let count = (src_right_excl - src_left).min(dst_cols.saturating_sub(dst_left));
            let end = (src_left + count).min(source.cells.len());
            let mut snap = source.snap_range(src_left, end);
            for space in &mut snap.spaces {
                if *space == CellSpace::ResizePadding {
                    *space = CellSpace::Ordinary;
                }
            }
            // DECCRA copies a row slice, which cannot reproduce a block
            // spanning several rows or only partly inside the rectangle.
            for slice in &source.sized_text {
                let columns = slice.columns();
                let start = columns.start.max(src_left);
                let end = columns.end.min(end);
                if start >= end {
                    continue;
                }
                if slice.size.rows() == 1 && start == columns.start && end == columns.end {
                    let mut slice = slice.clone();
                    slice.col -= src_left;
                    snap.sized_text.push(slice);
                } else {
                    let blank = start - src_left..end - src_left;
                    snap.cells[blank.clone()].fill_with(crate::screen::row::blank_cell);
                    snap.spaces[blank].fill(CellSpace::Ordinary);
                }
            }
            for cut in [src_left, end] {
                if let Some(span) = source.grapheme_span_at(cut)
                    && span.start < cut
                {
                    snap.clear_expanded_range(
                        span.start.max(src_left) - src_left..span.end.min(end) - src_left,
                        grid.default_fg,
                        grid.default_fg_source,
                        grid.default_bg,
                        grid.default_bg_source,
                    );
                }
            }
            snap
        })
        .collect();

    let mut copied_widths = Vec::with_capacity(snaps.len());
    for (i, snap) in snaps.iter().enumerate() {
        let dst_r = dst_top as usize + i;
        if dst_r >= dst_rows || dst_left >= dst_cols {
            break;
        }
        let abs = dst_first_visible + dst_r;
        let available = grid.rows[abs]
            .cells
            .len()
            .min(dst_cols)
            .saturating_sub(dst_left);
        let count = snap.cells.len().min(available);
        copied_widths.push(count);
        if count == 0 {
            continue;
        }
        sized::erase_intersecting(grid, abs, dst_left..dst_left + count, false);
        grid.track_selection_row(abs);
        erase_wide_at_rect_edges(grid, abs, dst_left, dst_left + count);
        grid.rows[abs].paste_range(snap, dst_left, count);
        grid.rows[abs].extend_wrap_end(dst_left + count);
        if let Some(span) = snap.grapheme_span_at(count)
            && span.start < count
        {
            grid.rows[abs].clear_expanded_range(
                dst_left + span.start..dst_left + count,
                grid.default_fg,
                grid.default_fg_source,
                grid.default_bg,
                grid.default_bg_source,
            );
        }
        for slice in &snap.sized_text {
            let columns = slice.columns();
            if columns.end <= count && grid.rows[abs].line_attr == crate::LineAttr::Normal {
                let mut slice = slice.clone();
                slice.col += dst_left;
                grid.rows[abs].insert_text_slice(slice);
            } else {
                let blank = dst_left + columns.start.min(count)..dst_left + columns.end.min(count);
                let row = &mut grid.rows[abs];
                row.cells[blank.clone()].fill_with(crate::screen::row::blank_cell);
                row.spaces[blank].fill(CellSpace::Ordinary);
            }
        }
    }
    clear_anchored_row_spans(
        images,
        dst_first_visible + dst_top as usize,
        dst_left,
        &copied_widths,
    );
}

pub(super) fn erase_wide_at_rect_edges(
    grid: &mut Grid,
    row: usize,
    left: usize,
    right: usize,
) {
    for cut in [left, right] {
        grid.rows[row].erase_wide_at_cut(
            cut,
            grid.default_fg,
            grid.default_fg_source,
            grid.default_bg,
            grid.default_bg_source,
        );
    }
}

pub(crate) fn change_attrs_rect(
    grid: &mut Grid,
    viewport: &Viewport,
    top: u32,
    left: u32,
    bottom: u32,
    right: u32,
    sgr_params: &[u16],
    extent: AttrChangeExtent,
) {
    let first_visible = grid.ensure_viewport_rows(viewport);
    match extent {
        AttrChangeExtent::Rectangle => {
            let left = left as usize;
            let right_excl = (right as usize + 1).min(viewport.cols as usize);
            for r in top..=bottom {
                let abs = first_visible + r as usize;
                grid.rows[abs].apply_attrs_in_range(left, right_excl, sgr_params);
            }
        }
        AttrChangeExtent::Stream => {
            let cols = viewport.cols as usize;
            for r in top..=bottom {
                let abs = first_visible + r as usize;
                let row = &mut grid.rows[abs];
                let start = if r == top { left as usize } else { 0 };
                let end_excl = if r == bottom {
                    (right as usize + 1).min(cols)
                } else {
                    cols
                };
                row.apply_attrs_in_range(
                    start,
                    end_excl.min(row.content_len() as usize),
                    sgr_params,
                );
            }
        }
    }
}

pub(crate) fn reverse_attrs_rect(
    grid: &mut Grid,
    viewport: &Viewport,
    top: u32,
    left: u32,
    bottom: u32,
    right: u32,
    sgr_params: &[u16],
    extent: AttrChangeExtent,
) {
    let first_visible = grid.ensure_viewport_rows(viewport);
    match extent {
        AttrChangeExtent::Rectangle => {
            let left = left as usize;
            let right_excl = (right as usize + 1).min(viewport.cols as usize);
            for r in top..=bottom {
                let abs = first_visible + r as usize;
                grid.rows[abs].toggle_attrs_in_range(left, right_excl, sgr_params);
            }
        }
        AttrChangeExtent::Stream => {
            let cols = viewport.cols as usize;
            for r in top..=bottom {
                let abs = first_visible + r as usize;
                let row = &mut grid.rows[abs];
                let start = if r == top { left as usize } else { 0 };
                let end_excl = if r == bottom {
                    (right as usize + 1).min(cols)
                } else {
                    cols
                };
                row.toggle_attrs_in_range(
                    start,
                    end_excl.min(row.content_len() as usize),
                    sgr_params,
                );
            }
        }
    }
}

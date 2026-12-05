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
use crate::screen::grid::AttrChangeExtent;
use crate::screen::grid::Grid;

#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_rect(
    grid: &mut Grid,
    viewport: &Viewport,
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
        let row = &mut grid.rows[abs];
        row.invalidate_kitty_placeholders();
        row.may_have_kitty_placeholder |= ch.starts_with(crate::image::KITTY_UNICODE_PLACEHOLDER);
        for c in left..right_excl {
            row.cells[c] = ch.clone();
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
            let mut snap = source.snap_range(src_left, src_right_excl);
            // DECCRA copies a row slice, which cannot reproduce a block
            // spanning several rows or only partly inside the rectangle.
            for slice in &source.sized_text {
                let columns = slice.columns();
                let start = columns.start.max(src_left);
                let end = columns.end.min(src_right_excl);
                if start >= end {
                    continue;
                }
                if slice.size.rows() == 1 && start == columns.start && end == columns.end {
                    let mut slice = slice.clone();
                    slice.col -= src_left;
                    snap.sized_text.push(slice);
                } else {
                    snap.cells[start - src_left..end - src_left]
                        .fill_with(crate::screen::row::blank_cell);
                }
            }
            snap
        })
        .collect();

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
        if count == 0 {
            continue;
        }
        sized::erase_intersecting(grid, abs, dst_left..dst_left + count, false);
        grid.rows[abs].paste_range(snap, dst_left);
        for slice in &snap.sized_text {
            let columns = slice.columns();
            if columns.end <= count && grid.rows[abs].line_attr == crate::LineAttr::Normal {
                let mut slice = slice.clone();
                slice.col += dst_left;
                grid.rows[abs].insert_text_slice(slice);
            } else {
                grid.rows[abs].cells
                    [dst_left + columns.start.min(count)..dst_left + columns.end.min(count)]
                    .fill_with(crate::screen::row::blank_cell);
            }
        }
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
                for c in start..end_excl {
                    if row.has_drawn_cell_at(c) {
                        row.apply_attrs_at(c, sgr_params);
                    }
                }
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
                for c in start..end_excl {
                    if row.has_drawn_cell_at(c) {
                        row.toggle_attrs_at(c, sgr_params);
                    }
                }
            }
        }
    }
}

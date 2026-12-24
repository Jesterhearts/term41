#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;

use font41::attrs::CellAttrs;
use palette::Srgb;
use smol_str::SmolStr;

use super::sized;
use crate::Viewport;
use crate::color::ColorSource;
use crate::color::PenState;
use crate::screen::grid::AttrChangeExtent;
use crate::screen::grid::Grid;
use crate::screen::placement::PlacedImage;
use crate::screen::placement::clear_anchored_cells;
use crate::screen::placement::clear_anchored_row_spans;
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
        grid.track_command_cell_edit(abs, left..right_excl);
        sized::erase_intersecting(grid, abs, left..right_excl, false);
        grid.track_cell_damage(abs, left..right_excl);
        erase_wide_at_rect_edges(grid, abs, left, right_excl);
        let row = &mut grid.rows[abs];
        if left == 0 && right_excl > 0 {
            row.clipped_wide = false;
        }
        row.extend_wrap_end(right_excl);
        if ch.starts_with(crate::screen::placement::KITTY_UNICODE_PLACEHOLDER) {
            row.note_kitty_placeholder();
        }
        row.invalidate_kitty_placeholders();
        row.cells[left..right_excl].fill(ch.clone());
        let pen = PenState {
            fg,
            fg_index,
            bg,
            bg_index,
            attrs,
            underline_color,
            underline_index,
        };
        row.meta[left..right_excl].fill(
            crate::CellMeta::from_pen(pen, None)
                .with_space(CellSpace::from_printed_space(ch == " ")),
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
        grid.track_command_cell_edit(abs, left..right_excl);
        sized::erase_intersecting(grid, abs, left..right_excl, false);
        grid.track_cell_damage(abs, left..right_excl);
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
        grid.track_command_cell_edit(abs, left..right_excl);
        sized::erase_intersecting(grid, abs, left..right_excl, true);
        grid.track_cell_damage(abs, left..right_excl);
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
            for cell in &mut snap.meta {
                if cell.space() == CellSpace::ResizePadding {
                    cell.set_space(CellSpace::Ordinary);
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
                    for cell in &mut snap.meta[blank] {
                        cell.set_space(CellSpace::Ordinary);
                    }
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
        grid.track_command_cell_edit(abs, dst_left..dst_left + count);
        sized::erase_intersecting(grid, abs, dst_left..dst_left + count, false);
        grid.track_cell_damage(abs, dst_left..dst_left + count);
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
                for cell in &mut row.meta[blank] {
                    cell.set_space(CellSpace::Ordinary);
                }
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

#[derive(Debug, Clone, Copy)]
pub(crate) enum AttrEdit {
    Apply,
    Toggle,
}

pub(crate) fn edit_attrs_rect(
    grid: &mut Grid,
    viewport: &Viewport,
    top: u32,
    left: u32,
    bottom: u32,
    right: u32,
    sgr_params: &[u16],
    extent: AttrChangeExtent,
    edit: AttrEdit,
) {
    let stream = extent == AttrChangeExtent::Stream;
    if top > bottom || (left > right && (!stream || top == bottom)) {
        return;
    }

    let first_visible = grid.ensure_viewport_rows(viewport);
    let cols = viewport.cols as usize;
    let left = left as usize;
    let right_excl = (right as usize + 1).min(cols);
    for r in top..=bottom {
        let local = first_visible + r as usize;
        let start = if !stream || r == top { left } else { 0 };
        let end = if !stream || r == bottom {
            right_excl
        } else {
            cols
        };
        let end = if stream {
            end.min(grid.rows[local].content_len() as usize)
        } else {
            end
        };
        if start >= end {
            continue;
        }
        grid.track_command_cell_edit(local, start..end);
        let row = &mut grid.rows[local];
        match edit {
            AttrEdit::Apply => row.apply_attrs_in_range(start, end, sgr_params),
            AttrEdit::Toggle => row.toggle_attrs_in_range(start, end, sgr_params),
        }
    }
}

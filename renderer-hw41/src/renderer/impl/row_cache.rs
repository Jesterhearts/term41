use config41::ColorPalette;
use config41::CursorShape;
use font41::attrs::CellAttrs;
use renderer41::paint::blink_animation_enabled;
use renderer41::paint::row_paintable_cols;
use renderer41::paint::visible_row_cols;
use terminal41::LineAttr;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;

use super::CursorRenderState;

/// Reuse tracks baked pixels in the terminal layer, not atlas-backed geometry.
/// A cache hit holds no atlas references and does not need frame pins.
pub(super) struct CachedRowKey {
    pub(super) key: RowRenderKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RowRenderKey {
    pub(super) layout: RowLayoutKey,
    pub(super) cursor: RowCursorKey,
    pub(super) blink: RowBlinkKey,
    pub(super) gutter_marker: RowGutterMarkerKey,
    pub(super) background_present: bool,
    pub(super) screen_reverse: bool,
    pub(super) bg_alpha: u8,
    pub(super) viewport_cols: u32,
    pub(super) total_rows: u32,
    pub(super) drcs_generation: u64,
    pub(super) font_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RowLayoutKey {
    pub(super) cell_w: u32,
    pub(super) cell_h: u32,
    pub(super) baseline_bits: u32,
    pub(super) gutter_px: u32,
    pub(super) tab_bar_h: u32,
    pub(super) block_y_offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowCursorKey {
    None,
    Block { col: u32 },
    Underline { col: u32 },
    Beam { col: u32 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RowBlinkKey {
    blink_off: bool,
    rapid_blink_off: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RowGutterMarkerKey {
    pub(super) prompt_start: bool,
    pub(super) exit_status: Option<i32>,
    pub(super) block_separator: bool,
}

pub(super) fn invalidate_row_cache_with_neighbors(
    row_geometry_cache: &mut [Option<CachedRowKey>],
    row: usize,
) {
    if row_geometry_cache.is_empty() {
        return;
    }
    let start = row.saturating_sub(1);
    let end = (row + 1).min(row_geometry_cache.len().saturating_sub(1));
    for cache in &mut row_geometry_cache[start..=end] {
        *cache = None;
    }
}

pub(super) fn row_cursor_key(
    cursor_state: CursorRenderState,
    row: u32,
) -> RowCursorKey {
    match cursor_state {
        CursorRenderState::Hidden => RowCursorKey::None,
        CursorRenderState::Visible { row: r, col, shape } if r == row => match shape {
            CursorShape::Block => RowCursorKey::Block { col },
            CursorShape::Underline => RowCursorKey::Underline { col },
            CursorShape::Beam => RowCursorKey::Beam { col },
        },
        CursorRenderState::Visible { .. } => RowCursorKey::None,
    }
}

pub(super) fn row_suspended_by_terminal_area(
    snap_row: &RowSnapshot,
    snap: &TermSnapshot,
    suspend_terminal_area: bool,
) -> bool {
    suspend_terminal_area && snap.status_line_row != Some(snap_row.screen_row)
}

pub(super) fn row_blink_attrs(
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
) -> CellAttrs {
    let blink_mask = CellAttrs::BLINK | CellAttrs::RAPID_BLINK;
    let mut blink_attrs = CellAttrs::empty();
    for &attrs in &snap_row.attrs[..visible_row_cols(snap, snap_row) as usize] {
        if blink_animation_enabled(snap, attrs) {
            blink_attrs |= attrs & blink_mask;
            if blink_attrs == blink_mask {
                break;
            }
        }
    }
    blink_attrs
}

pub(super) fn row_blink_key(
    blink_attrs: CellAttrs,
    blink_off: bool,
    rapid_blink_off: bool,
) -> RowBlinkKey {
    RowBlinkKey {
        blink_off: blink_off && blink_attrs.contains(CellAttrs::BLINK),
        rapid_blink_off: rapid_blink_off && blink_attrs.contains(CellAttrs::RAPID_BLINK),
    }
}

pub(super) fn blank_cached_row(
    screen_row: u32,
    cols: u32,
    palette: &ColorPalette,
) -> RowSnapshot {
    let cols = cols as usize;
    RowSnapshot {
        screen_row,
        generation: 0,
        cells: vec![smol_str::SmolStr::new_inline(" "); cols],
        attrs: vec![CellAttrs::default(); cols],
        fg: vec![palette.fg; cols],
        bg: vec![palette.bg; cols],
        fg_source: vec![terminal41::ColorSource::Default; cols],
        bg_source: vec![terminal41::ColorSource::Default; cols],
        underline_color: vec![None; cols],
        has_link: vec![false; cols],
        line_attr: LineAttr::Normal,
        sized_text: Vec::new(),
        selected: vec![false; cols],
        matched: vec![false; cols],
        active_match: vec![false; cols],
        prompt_start: false,
        exit_status: None,
        block_separator: false,
        sticky_prompt: false,
        selection_row: None,
    }
}

pub(super) fn cached_rows_match_snapshot_shape(
    rows: &[std::sync::Arc<RowSnapshot>],
    snap: &TermSnapshot,
) -> bool {
    rows.iter()
        .all(|row| row_paintable_cols(row) == snap.viewport_cols as usize)
}

pub(super) fn update_cached_row(
    incoming: &std::sync::Arc<RowSnapshot>,
    cached: &mut std::sync::Arc<RowSnapshot>,
    generation: &mut u64,
    geometry: &mut [Option<CachedRowKey>],
) {
    if *generation == incoming.generation
        && cached.sticky_prompt == incoming.sticky_prompt
        && (!incoming.sticky_prompt || cached == incoming)
    {
        return;
    }
    *generation = incoming.generation;
    cached.clone_from(incoming);
    invalidate_row_cache_with_neighbors(geometry, incoming.screen_row as usize);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn sticky_prompt_replaces_same_generation_and_can_be_unpinned() {
        let original = Arc::new(blank_cached_row(0, 2, &ColorPalette::default()));
        let mut pinned = original.as_ref().clone();
        pinned.sticky_prompt = true;
        pinned.cells[0] = smol_str::SmolStr::new_inline("$");
        let pinned = Arc::new(pinned);
        let mut cached = original.clone();
        let mut generation = original.generation;
        let mut geometry = [None];
        update_cached_row(&pinned, &mut cached, &mut generation, &mut geometry);
        assert!(Arc::ptr_eq(&cached, &pinned));
        update_cached_row(&original, &mut cached, &mut generation, &mut geometry);
        assert!(Arc::ptr_eq(&cached, &original));
    }
}

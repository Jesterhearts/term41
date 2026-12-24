use std::sync::Arc;
use std::time::Instant;

use config41::CursorShape;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use palette::Srgba;
use renderer41::TabId;
use renderer41::frame_state::RAPID_TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::blink_phase_off;
use renderer41::frame_state::cursor_blink_phase;
use renderer41::frame_state::next_text_blink_deadline;
use renderer41::frame_state::terminal_cursor;
use renderer41::layout::ClipRect;
use renderer41::layout::snapshot_row_y_edges;
use renderer41::paint::ImageCoverage;
use renderer41::paint::ImageCoverageBand;
use renderer41::paint::blink_animation_enabled;
use renderer41::paint::block_cursor_columns;
use renderer41::paint::cell_background_spans;
use renderer41::paint::raw_blink_attrs;
use renderer41::paint::resolve_painted_row_cell;
use renderer41::row_cache::RowChanges;
use renderer41::text::raster_terminal_glyph_x;
use renderer41::text::raster_terminal_glyph_y;
use renderer41::text::terminal_ink_rows;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::selection::CapturedSelection;

use super::AtlasMiss;
use super::CursorRenderState;
use super::FrameLayout;
use super::RenderGeometry;
use super::Renderer;
use super::RowGeometry;
use super::collect_row_glyphs;
use super::drcs_geometry_class;
use super::geometry::BgGeometry;
use super::geometry::LayerRect;
use super::gutter::append_gutter_marker;
use super::gutter_fill_bg_for_col0;
use super::pack_color;
use super::push_fg_quad;
use super::push_rect;
use super::row_hidden_by_sticky_prompt;
use super::visible_row_cols;

pub(super) fn apply_terminal_snapshot_rows(
    renderer: &mut Renderer,
    tab_id: TabId,
    snap: &TermSnapshot,
    block_y_offset_rows: u32,
    selection: Option<&Arc<CapturedSelection>>,
) {
    let layout_changed = renderer.terminal_block_y_offset_rows != block_y_offset_rows;
    renderer.terminal_block_y_offset_rows = block_y_offset_rows;
    let changes = renderer
        .terminal_rows
        .update_with_selection(tab_id, snap, selection);
    let reset = matches!(changes, RowChanges::Reset);
    if let RowChanges::Updated(indices) = changes {
        for &index in indices {
            if index < renderer.row_geometry_cache.len() {
                invalidate_row_cache_with_neighbors(&mut renderer.row_geometry_cache, index);
            }
        }
    }
    if reset
        || layout_changed
        || renderer.row_geometry_cache.len() != renderer.terminal_rows.rows().len()
    {
        invalidate_terminal_layer(renderer);
        renderer
            .row_geometry_cache
            .resize_with(renderer.terminal_rows.rows().len(), || None);
    }
}

pub(super) fn apply_terminal_snapshot_status_row(
    renderer: &mut Renderer,
    snap: &TermSnapshot,
) {
    if let Some(index) = renderer.terminal_rows.update_status_row(snap) {
        renderer
            .row_geometry_cache
            .resize_with(renderer.terminal_rows.rows().len(), || None);
        // The status line can update while its neighbors keep their baked
        // pixels. Preserve any pending glyph retries for those frozen rows.
        renderer.row_geometry_cache[index] = None;
    }
}

pub(super) fn invalidate_terminal_layer(renderer: &mut Renderer) {
    renderer.row_geometry_cache.clear();
    renderer.terminal_layer.needs_full_repaint = true;
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_terminal_rows(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    layout: &FrameLayout,
    deep_image_coverage: &ImageCoverage,
    command_editor: Option<&commands41::CommandLineView>,
    suspend_terminal_area: bool,
    frame_time: Instant,
    geometry: &mut RenderGeometry,
) {
    let elapsed = frame_time.duration_since(renderer.app_started);
    let (cursor_off, cursor_deadline) = cursor_blink_phase(frame_time, elapsed);
    renderer.cursor_blink_deadline = cursor_deadline;
    let cursor = terminal_cursor(snap, command_editor, cursor_off).map(|cursor| {
        (
            cursor.shape,
            renderer41::paint::text_cursor(snap, cursor.row, cursor.col),
        )
    });
    let blink_off = blink_phase_off(elapsed, TEXT_BLINK_HALF_PERIOD);
    let rapid_blink_off = blink_phase_off(elapsed, RAPID_TEXT_BLINK_HALF_PERIOD);
    let mut visible_blink_attrs = CellAttrs::empty();
    let raster = RowRasterKey::from(&*font_system);
    renderer
        .terminal_layer
        .cutouts
        .reset_rows(rows.len(), renderer.terminal_layer.needs_full_repaint);

    for snap_row in rows {
        let row = snap_row.screen_row;
        let cached = renderer
            .row_geometry_cache
            .get(row as usize)
            .and_then(Option::as_ref);
        let frozen = suspend_terminal_area && snap.status_line_row != Some(row);
        let frozen_retry = cached.filter(|cached| cached.retry_glyphs && frozen);
        if frozen && frozen_retry.is_none() {
            continue;
        }
        if snap.status_line_row != Some(row)
            && row.saturating_add(renderer.terminal_block_y_offset_rows) >= snap.viewport_rows
            && !snap_row.sticky_prompt
        {
            // Padding for sparse snapshots must never share status-row damage.
            continue;
        }
        if row_hidden_by_sticky_prompt(snap_row, snap, layout) {
            renderer
                .terminal_layer
                .cutouts
                .set_row(row as usize, Vec::new());
            push_terminal_dirty_rect(
                geometry,
                snap,
                row,
                layout,
                renderer.surface_config.width,
                renderer.surface_config.height,
            );
            if let Some(cache) = renderer.row_geometry_cache.get_mut(row as usize) {
                *cache = None;
            }
            continue;
        }
        let blink = RowBlinkAttrs::resolve(snap, snap_row, cached.map(|row| row.blink));
        let (cursor_state, blink_key) = if let Some(cached) = frozen_retry {
            // Fill in missing glyphs without advancing the frozen cursor or
            // text blink.
            (cached.key.cursor, cached.key.blink)
        } else {
            let cursor_state = cursor
                .as_ref()
                .and_then(|(shape, cursor)| {
                    let col = cursor.column_on_row(row, *shape)?;
                    Some(CursorRenderState::Visible {
                        row,
                        col,
                        shape: *shape,
                    })
                })
                .unwrap_or(CursorRenderState::Hidden);
            let blink_attrs = blink.enabled(snap);
            visible_blink_attrs |= blink_attrs;
            (
                cursor_state,
                row_blink_key(blink_attrs, blink_off, rapid_blink_off),
            )
        };
        let cache_key = row_render_key(
            renderer,
            snap,
            snap_row,
            cursor_state,
            blink_key,
            raster,
            layout,
        );
        let (top, bottom) = snapshot_row_y_edges(row, snap, layout);
        let coverage = deep_image_coverage.for_row(top, bottom);
        if let Some(cached) = cached
            && !cached.retry_glyphs
            && cached.key == cache_key
            && cached.deep_image_coverage == coverage
            && cached.fallback.is_current(font_system)
        {
            continue;
        }

        push_terminal_dirty_rect(
            geometry,
            snap,
            row,
            layout,
            renderer.surface_config.width,
            renderer.surface_config.height,
        );
        let mut row_geometry = geometry.begin_row();
        let misses = font_system.fallback_misses();
        let was_incomplete = cached.is_some_and(|row| row.retry_glyphs);
        let cell_background_rect = append_row_geometry(
            renderer,
            font_system,
            snap,
            snap_row,
            row,
            cursor_state,
            blink_key.blink_off,
            blink_key.rapid_blink_off,
            layout,
            coverage,
            &mut row_geometry,
        );
        if was_incomplete && !row_geometry.retry_glyphs {
            // This row can now keep its baked pixels and leave slots for other
            // rows on the next frame.
            renderer.glyph_retries = 0;
        }
        renderer
            .terminal_layer
            .cutouts
            .set_row(row as usize, cell_background_rect);
        if row as usize >= renderer.row_geometry_cache.len() {
            renderer
                .row_geometry_cache
                .resize_with(row as usize + 1, || None);
        }
        renderer.row_geometry_cache[row as usize] = Some(CachedRowKey {
            key: cache_key,
            blink,
            deep_image_coverage: coverage.to_vec(),
            fallback: font_system.fallback_since(misses),
            retry_glyphs: row_geometry.retry_glyphs,
        });
    }
    renderer.text_blink_deadline =
        next_text_blink_deadline(frame_time, elapsed, visible_blink_attrs);
}

fn push_terminal_dirty_rect(
    geometry: &mut RenderGeometry,
    snap: &TermSnapshot,
    row: u32,
    layout: &FrameLayout,
    surface_width: u32,
    surface_height: u32,
) {
    let (top, bottom) = snapshot_row_y_edges(row, snap, layout);
    let top = top.max(0.0);
    let bottom = bottom.min(surface_height as f32);
    let h = (bottom - top).max(0.0);
    if h <= 0.0 {
        return;
    }
    geometry.terminal_dirty_rects.push(LayerRect {
        x: 0.0,
        y: top,
        w: surface_width as f32,
        h,
    });
}

fn row_render_key(
    renderer: &Renderer,
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    cursor_state: CursorRenderState,
    blink: RowBlinkKey,
    raster: RowRasterKey,
    layout: &FrameLayout,
) -> RowRenderKey {
    RowRenderKey {
        layout: RowLayoutKey::from(layout),
        cursor: cursor_state,
        blink,
        gutter_marker: RowGutterMarkerKey {
            prompt_start: snap_row.prompt_start,
            exit_status: snap_row.exit_status,
            block_separator: snap_row.block_separator,
        },
        wallpaper_present: renderer.has_wallpaper(),
        screen_reverse: snap.screen_reverse,
        bg_alpha: renderer.bg_alpha,
        viewport_cols: snap.viewport_cols,
        total_rows: snap.total_rows,
        drcs_generation: snap.drcs_generation,
        raster,
    }
}

/// Reuse tracks baked pixels in the terminal layer, not atlas-backed geometry.
/// A cache hit holds no atlas references and does not need frame pins.
pub(super) struct CachedRowKey {
    key: RowRenderKey,
    blink: RowBlinkAttrs,
    deep_image_coverage: Vec<ImageCoverageBand>,
    fallback: font41::FallbackDependency,
    retry_glyphs: bool,
}

#[derive(Clone, Copy)]
struct RowBlinkAttrs {
    generation: u64,
    cols: u32,
    attrs: CellAttrs,
}

impl RowBlinkAttrs {
    fn resolve(
        snap: &TermSnapshot,
        row: &RowSnapshot,
        cached: Option<Self>,
    ) -> Self {
        let cols = visible_row_cols(snap, row);
        // Snapshot replacement also invalidates the enclosing geometry cache,
        // including sticky prompts that share a generation.
        if let Some(previous) = cached
            && previous.generation == row.generation
            && previous.cols == cols
        {
            return previous;
        }
        Self {
            generation: row.generation,
            cols,
            attrs: raw_blink_attrs(&row.attrs[..cols as usize]),
        }
    }

    fn enabled(
        self,
        snap: &TermSnapshot,
    ) -> CellAttrs {
        if blink_animation_enabled(snap, self.attrs) {
            self.attrs
        } else {
            CellAttrs::empty()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RowRenderKey {
    layout: RowLayoutKey,
    cursor: CursorRenderState,
    blink: RowBlinkKey,
    gutter_marker: RowGutterMarkerKey,
    wallpaper_present: bool,
    screen_reverse: bool,
    bg_alpha: u8,
    viewport_cols: u32,
    total_rows: u32,
    drcs_generation: u64,
    raster: RowRasterKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RowLayoutKey {
    cell_w: u32,
    cell_h: u32,
    baseline_bits: u32,
    gutter_px: u32,
    tab_bar_h: u32,
    block_y_offset: u32,
}

impl From<&FrameLayout> for RowLayoutKey {
    fn from(layout: &FrameLayout) -> Self {
        Self {
            cell_w: layout.cell_w.to_bits(),
            cell_h: layout.cell_h.to_bits(),
            baseline_bits: layout.baseline.to_bits(),
            gutter_px: layout.gutter_px.to_bits(),
            tab_bar_h: layout.tab_bar_h.to_bits(),
            block_y_offset: layout.block_y_offset.to_bits(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RowRasterKey {
    context: font41::RasterContext,
    generation: u64,
}

impl From<&FontSystem> for RowRasterKey {
    fn from(fonts: &FontSystem) -> Self {
        Self {
            context: fonts.raster_context(),
            generation: fonts.font_generation(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RowBlinkKey {
    blink_off: bool,
    rapid_blink_off: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowGutterMarkerKey {
    prompt_start: bool,
    exit_status: Option<i32>,
    block_separator: bool,
}

fn invalidate_row_cache_with_neighbors(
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

fn row_blink_key(
    blink_attrs: CellAttrs,
    blink_off: bool,
    rapid_blink_off: bool,
) -> RowBlinkKey {
    RowBlinkKey {
        blink_off: blink_off && blink_attrs.contains(CellAttrs::BLINK),
        rapid_blink_off: rapid_blink_off && blink_attrs.contains(CellAttrs::RAPID_BLINK),
    }
}

fn append_row_geometry(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    cursor_state: CursorRenderState,
    blink_off: bool,
    rapid_blink_off: bool,
    layout: &FrameLayout,
    deep_image_coverage: &[ImageCoverageBand],
    geometry: &mut RowGeometry<'_>,
) -> Vec<LayerRect> {
    let (y, nominal_bottom) = snapshot_row_y_edges(row, snap, layout);
    if snap_row.block_separator {
        append_block_separator_row(snap, y, layout, renderer.has_wallpaper(), geometry);
        return Vec::new();
    }
    let effective_cell_w =
        layout.cell_w * f32::from(snap_row.line_attr.text_layout().0.columns_per_cell());
    let has_wallpaper = renderer.has_wallpaper();
    let visible_cols = visible_row_cols(snap, snap_row);
    let mut cutouts: Vec<LayerRect> = Vec::new();
    let block_cursor = cursor_state.block_cursor();
    let cursor_columns = block_cursor_columns(snap_row, row, block_cursor);

    for col in 0..visible_cols {
        let x = col as f32 * effective_cell_w + layout.gutter_px;
        let painted =
            resolve_painted_row_cell(snap, snap_row, col, cursor_columns.as_ref(), has_wallpaper);
        if col == 0
            && layout.gutter_px > 0.0
            && let Some(gutter_bg) =
                gutter_fill_bg_for_col0(snap, snap_row, row, block_cursor, has_wallpaper)
        {
            let gutter =
                renderer41::paint::background_paint(gutter_bg, renderer.bg_alpha, has_wallpaper);
            append_background_rect(
                ClipRect {
                    left: 0.0,
                    top: y,
                    right: layout.gutter_px,
                    bottom: nominal_bottom,
                },
                gutter,
                renderer.bg_alpha < 255,
                geometry,
                &mut cutouts,
            );
        }
        for span in cell_background_spans(
            snap,
            snap_row,
            row,
            col,
            &painted,
            has_wallpaper,
            (
                layout.gutter_px,
                effective_cell_w,
                renderer.surface_config.width as f32,
            ),
        ) {
            span.paint_rects(
                (y, nominal_bottom),
                renderer.bg_alpha,
                has_wallpaper,
                deep_image_coverage,
                |rect, fill| {
                    // Default fills yield where images draw. Their opaque
                    // fragments already replace the base in uncovered areas.
                    let cutout =
                        renderer.bg_alpha < 255 || (fill.alpha == 255 && !span.yields_to_image);
                    append_background_rect(rect, fill, cutout, geometry, &mut cutouts);
                },
            );
        }

        append_cell_decorations(
            snap,
            snap_row,
            col as usize,
            (x, y, effective_cell_w, layout.cell_h),
            nominal_bottom,
            painted.fg,
            (blink_off, rapid_blink_off),
            geometry.decorations,
        );
    }

    append_gutter_marker(snap_row, layout.gutter_px, layout.cell_h, y, geometry);

    append_bar_cursor(snap, snap_row, cursor_state, layout, geometry.cursor);

    append_row_glyphs(
        renderer,
        font_system,
        snap,
        snap_row,
        row,
        (y, nominal_bottom),
        effective_cell_w,
        visible_cols,
        cursor_state,
        blink_off,
        rapid_blink_off,
        layout,
        geometry,
    );
    cutouts
}

fn append_background_rect(
    rect: ClipRect,
    fill: Srgba<u8>,
    cut_out_surface: bool,
    geometry: &mut RowGeometry<'_>,
    cutouts: &mut Vec<LayerRect>,
) {
    let height = rect.bottom - rect.top;
    let Some(rect) = cell_background_cutout(rect.left, rect.right, rect.top, height) else {
        return;
    };
    if cut_out_surface {
        if let Some(previous) = cutouts.last_mut()
            && previous.y == rect.y
            && previous.h == rect.h
            && previous.x + previous.w >= rect.x
        {
            previous.w = rect.x + rect.w - previous.x;
        } else {
            cutouts.push(rect);
        }
    }
    let color = pack_color(&fill.color, fill.alpha);
    // Background quads use push_rect's corner order. Extend only a shared
    // edge: overlapping translucent fills must still blend twice.
    if let Some([_, top_right, _, bottom_right]) = geometry.last_background_quad()
        && top_right.color == color
        && top_right.pos == [rect.x, rect.y]
        && bottom_right.pos == [rect.x, rect.y + rect.h]
    {
        top_right.pos[0] = rect.x + rect.w;
        bottom_right.pos[0] = rect.x + rect.w;
        return;
    }
    push_rect(
        rect.x,
        rect.y,
        rect.w,
        rect.h,
        color,
        &mut geometry.bg.vertices,
        &mut geometry.bg.indices,
    );
}

fn append_cell_decorations(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    col: usize,
    (x, row_top, w, cell_h): (f32, f32, f32, f32),
    row_bottom: f32,
    fg: Srgba<u8>,
    (blink_off, rapid_blink_off): (bool, bool),
    geometry: &mut BgGeometry,
) {
    let attrs = row.attrs[col];
    if ((blink_off && attrs.contains(CellAttrs::BLINK))
        || (rapid_blink_off && attrs.contains(CellAttrs::RAPID_BLINK)))
        && blink_animation_enabled(snap, attrs)
    {
        return;
    }
    renderer41::decorations::cell_decoration_spans(
        snap,
        row,
        col,
        (x, row_top, w, cell_h),
        fg.color,
        |(x, y, w, h), color| {
            // Row updates only clear pixels inside this row's damage rect.
            let top = y.max(row_top);
            let bottom = (y + h).min(row_bottom);
            if top >= bottom {
                return;
            }
            push_rect(
                x,
                top,
                w,
                bottom - top,
                pack_color(&color, fg.alpha),
                &mut geometry.vertices,
                &mut geometry.indices,
            );
        },
    );
}

fn append_block_separator_row(
    snap: &TermSnapshot,
    y: f32,
    layout: &FrameLayout,
    has_background_image: bool,
    geometry: &mut RowGeometry<'_>,
) {
    let (x, y, width, thickness) = renderer41::decorations::block_separator_span(snap, y, layout);
    let foreground = renderer41::paint::block_separator_foreground(snap, has_background_image);
    push_rect(
        x,
        y,
        width,
        thickness,
        pack_color(&foreground, 72),
        &mut geometry.decorations.vertices,
        &mut geometry.decorations.indices,
    );
}

pub(super) fn cell_background_cutout(
    left: f32,
    right: f32,
    y: f32,
    height: f32,
) -> Option<LayerRect> {
    if left >= right {
        return None;
    }
    Some(LayerRect {
        x: left,
        y,
        w: right - left,
        h: height,
    })
}

fn append_bar_cursor(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    cursor: CursorRenderState,
    layout: &FrameLayout,
    geometry: &mut BgGeometry,
) {
    if let CursorRenderState::Visible { col, shape, .. } = cursor
        && let Some(([x, y, w, h], color)) =
            renderer41::paint::bar_cursor_rect(snap, row, col, shape, layout)
    {
        push_rect(
            x,
            y,
            w,
            h,
            pack_color(&color.color, color.alpha),
            &mut geometry.vertices,
            &mut geometry.indices,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn append_row_glyphs(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    row_edges: (f32, f32),
    effective_cell_w: f32,
    visible_cols: u32,
    cursor_state: CursorRenderState,
    blink_off: bool,
    rapid_blink_off: bool,
    layout: &FrameLayout,
    geometry: &mut RowGeometry<'_>,
) {
    let block_cursor = match cursor_state {
        CursorRenderState::Visible {
            row,
            col,
            shape: CursorShape::Block,
        } => Some((row, col)),
        _ => None,
    };
    let glyphs = collect_row_glyphs(
        font_system,
        snap,
        snap_row,
        row,
        visible_cols,
        block_cursor,
        blink_off,
        rapid_blink_off,
    );
    let drcs = drcs_geometry_class(snap).map(|geometry| font41::DrcsContext {
        geometry,
        glyphs: &snap.drcs_glyphs,
    });
    for glyph in glyphs {
        let request = glyph.raster_request(drcs);
        let raster_scale = request.raster_scale;
        let slot = match renderer.glyph_atlas.ensure_cached(
            &renderer.device,
            &renderer.queue,
            font_system,
            request,
        ) {
            Ok(slot) => slot,
            Err(AtlasMiss::TooLarge) => continue,
            Err(AtlasMiss::Pinned) => {
                geometry.retry_glyphs = true;
                continue;
            }
        };
        if slot.is_empty() {
            continue;
        }

        let sx = slot.x();
        let sy = slot.y();
        let sw = slot.width();
        let sh = slot.height();
        let Some((glyph_x, atlas_x)) = raster_terminal_glyph_x(
            &glyph,
            layout.gutter_px,
            effective_cell_w,
            layout.cell_w,
            slot.bearing_x as f32 / raster_scale[0] + glyph.x_offset,
            sx as f32..(sx + sw) as f32,
            raster_scale[0],
        ) else {
            continue;
        };

        let glyph_offset =
            layout.baseline - slot.bearing_y as f32 / raster_scale[1] - glyph.y_offset;
        let (glyph_top, glyph_cell_h) = glyph.row_band(row_edges, layout.cell_h);
        let Some((glyph_y, atlas_y)) = raster_terminal_glyph_y(
            glyph.fills_cell,
            glyph_top,
            glyph_cell_h,
            glyph.layout,
            glyph_offset,
            sy as f32..(sy + sh) as f32,
            terminal_ink_rows(
                slot.ink_rows,
                slot.is_color,
                layout.cell_h,
                font_system.cell_height,
            ),
            raster_scale[1],
        ) else {
            continue;
        };

        let baseline_y = glyph
            .layout
            .baseline_y(glyph_top, glyph_cell_h, layout.baseline);
        let shear = renderer41::text::italic_shear(glyph.synth_italic, glyph.layout);
        let shear_at = |vy: f32| -> f32 { shear * (baseline_y - vy) };
        let fg_color = pack_color(&glyph.fg.color, glyph.fg.alpha);
        push_fg_quad(
            geometry.fg,
            slot.page_index,
            [
                [glyph_x.start + shear_at(glyph_y.start), glyph_y.start],
                [glyph_x.end + shear_at(glyph_y.start), glyph_y.start],
                [glyph_x.start + shear_at(glyph_y.end), glyph_y.end],
                [glyph_x.end + shear_at(glyph_y.end), glyph_y.end],
            ],
            [atlas_x.start, atlas_y.start, atlas_x.end, atlas_y.end],
            fg_color,
            slot.is_color,
        );
    }
}

#[cfg(test)]
mod tests {
    use palette::Srgb;
    use renderer41::text::GlyphLayout;
    use renderer41::text::glyph_y;
    use terminal41::LineAttr;

    use super::super::tests::snapshot;
    use super::*;

    #[test]
    fn touching_backgrounds_in_different_rows_keep_separate_quads() {
        let mut frame = RenderGeometry::default();
        let fill = Srgba::new(32, 64, 96, 128);
        for left in [0.0, 8.0] {
            let rect = ClipRect {
                left,
                right: left + 8.0,
                top: 0.0,
                bottom: 16.0,
            };
            append_background_rect(rect, fill, false, &mut frame.begin_row(), &mut Vec::new());
        }
        let bg = &frame.terminal_bg;
        assert_eq!(bg.vertices.len(), 8);
        assert_eq!(bg.vertices[3].pos, [8.0, 16.0]);
        assert_eq!(bg.vertices[7].pos, [16.0, 16.0]);
        assert_eq!(bg.indices.len(), 12);
        assert!(bg.indices[6..].iter().all(|i| (4..8).contains(i)));
    }

    #[test]
    fn rows_share_adjacent_glyph_batches_but_reset_retries() {
        let mut frame = RenderGeometry::default();
        let mut first = frame.begin_row();
        first.retry_glyphs = true;
        push_fg_quad(first.fg, 2, [[0.0; 2]; 4], [0.0; 4], 1, false);
        assert!(first.retry_glyphs);

        let second = frame.begin_row();
        assert!(!second.retry_glyphs);
        for (page, color) in [(2, 2), (1, 3), (2, 4)] {
            push_fg_quad(second.fg, page, [[0.0; 2]; 4], [0.0; 4], color, false);
        }
        let batches = &frame.terminal_fg.batches;
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].page_index, 2);
        assert_eq!(batches[0].vertices[0].color, 1);
        assert_eq!(batches[0].vertices[4].color, 2);
        assert_eq!(&batches[0].indices[6..], &[4, 5, 6, 6, 5, 7]);
        assert_eq!(batches[1].page_index, 1);
        assert_eq!(batches[2].page_index, 2);
        assert_eq!(batches[2].indices, [0, 1, 2, 2, 1, 3]);
    }

    #[test]
    fn background_runs_preserve_cutouts_gaps_and_blending() {
        let mut frame = RenderGeometry::default();
        let mut geometry = frame.begin_row();
        let mut cutouts = Vec::new();
        let fill = Srgba::new(32, 64, 96, 128);
        let cell = |x: f32| ClipRect {
            left: x,
            right: x + 8.0,
            top: 0.0,
            bottom: 16.0,
        };
        for col in 0..200 {
            append_background_rect(
                cell(col as f32 * 8.0),
                fill,
                col < 100,
                &mut geometry,
                &mut cutouts,
            );
        }
        assert_eq!(geometry.bg.vertices.len(), 4);
        assert_eq!(geometry.bg.indices.len(), 6);
        assert_eq!(geometry.bg.vertices[3].pos, [1600.0, 16.0]);
        assert_eq!(cutouts.len(), 1);
        assert_eq!(cutouts[0].w, 800.0);

        let opaque = Srgba::new(32, 64, 96, 255);
        for (rect, color) in [
            (cell(1599.0), fill),
            (cell(1608.0), fill),
            (cell(1616.0), opaque),
            (
                ClipRect {
                    top: 1.0,
                    ..cell(1624.0)
                },
                opaque,
            ),
            (
                ClipRect {
                    top: 1.0,
                    bottom: 15.0,
                    ..cell(1632.0)
                },
                opaque,
            ),
        ] {
            append_background_rect(rect, color, false, &mut geometry, &mut cutouts);
        }
        assert_eq!(geometry.bg.vertices.len(), 6 * 4);
        assert_eq!(geometry.bg.indices.len(), 6 * 6);
    }

    #[test]
    fn cached_blink_tracks_visible_columns_and_live_color_policy() {
        let mut snap = snapshot(4, 1);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.attrs[0] = CellAttrs::BLINK;
        row.attrs[2] = CellAttrs::RAPID_BLINK;
        let both = RowBlinkAttrs::resolve(&snap, &snap.rows[0], None);
        assert_eq!(
            both.enabled(&snap),
            CellAttrs::BLINK | CellAttrs::RAPID_BLINK
        );
        snap.dec_color.lookup_table = terminal41::DecColorLookupTable::AlternateWithAttrs;
        snap.dec_color.alternate_blink_text = false;
        assert!(both.enabled(&snap).is_empty());
        snap.dec_color.alternate_blink_text = true;
        Arc::make_mut(&mut snap.rows[0]).line_attr = LineAttr::DoubleWidth;
        let narrow = RowBlinkAttrs::resolve(&snap, &snap.rows[0], Some(both));
        assert_eq!(narrow.enabled(&snap), CellAttrs::BLINK);
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.generation += 1;
        row.attrs[0] = CellAttrs::empty();
        let cleared = RowBlinkAttrs::resolve(&snap, &snap.rows[0], Some(narrow));
        assert!(cleared.enabled(&snap).is_empty());
    }

    #[test]
    fn cell_decoration_geometry_follows_the_text_blink_phase() {
        let mut snap = snapshot(1, 1);
        let decorations =
            CellAttrs::SINGLE_UNDERLINE | CellAttrs::OVERLINE | CellAttrs::STRIKETHROUGH;
        for (attrs, slow_off, rapid_off, quads) in [
            (CellAttrs::BLINK, false, true, 3),
            (CellAttrs::BLINK, true, false, 0),
            (CellAttrs::RAPID_BLINK, true, false, 3),
            (CellAttrs::RAPID_BLINK, false, true, 0),
            (CellAttrs::empty(), true, true, 3),
        ] {
            Arc::make_mut(&mut snap.rows[0]).attrs[0] = attrs | decorations;
            let mut geometry = BgGeometry::default();
            append_cell_decorations(
                &snap,
                &snap.rows[0],
                0,
                (0.0, 0.0, 8.0, 16.0),
                16.0,
                Srgba::new(255, 255, 255, 255),
                (slow_off, rapid_off),
                &mut geometry,
            );
            assert_eq!(geometry.vertices.len(), quads * 4, "{attrs:?}");
        }
    }

    #[test]
    fn double_underline_stays_inside_a_two_pixel_row() {
        let mut snap = snapshot(1, 2);
        Arc::make_mut(&mut snap.rows[1]).attrs[0] = CellAttrs::DOUBLE_UNDERLINE;
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 2.0,
            baseline: 1.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let mut geometry = RenderGeometry::default();
        push_terminal_dirty_rect(&mut geometry, &snap, 1, &layout, 8, 4);
        let clear = &geometry.terminal_dirty_rects[0];
        let (top, bottom) = snapshot_row_y_edges(1, &snap, &layout);
        let mut decorations = BgGeometry::default();

        append_cell_decorations(
            &snap,
            &snap.rows[1],
            0,
            (0.0, top, layout.cell_w, layout.cell_h),
            bottom,
            Srgba::new(255, 255, 255, 255),
            (false, false),
            &mut decorations,
        );

        assert_eq!(decorations.vertices.len(), 4);
        let bottom = clear.y + clear.h;
        for (vertex, y) in
            decorations
                .vertices
                .iter()
                .zip([bottom - 1.0, bottom - 1.0, bottom, bottom])
        {
            assert_eq!(vertex.pos[1], y);
        }
    }

    #[test]
    fn block_separator_leaves_the_surface_base_visible() {
        let mut snap = snapshot(4, 1);
        snap.palette.bg = Srgb::new(32, 64, 96);
        snap.palette.fg = Srgb::new(255, 255, 255);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 15.0,
            gutter_px: 10.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };

        for (reverse, has_image, expected) in [
            (false, false, [255, 255, 255, 72]),
            (true, false, [32, 64, 96, 72]),
            (true, true, [255, 255, 255, 72]),
        ] {
            snap.screen_reverse = reverse;
            let mut frame = RenderGeometry::default();
            let mut geometry = frame.begin_row();
            append_block_separator_row(&snap, 0.0, &layout, has_image, &mut geometry);
            assert!(geometry.bg.vertices.is_empty());
            assert_eq!(geometry.decorations.vertices.len(), 4);
            assert!(
                geometry
                    .decorations
                    .vertices
                    .iter()
                    .all(|vertex| vertex.color.to_be_bytes() == expected)
            );
        }
    }

    #[test]
    fn block_cursor_at_col0_does_not_fill_gutter_with_cursor_color() {
        let mut snap = snapshot(4, 5);
        snap.palette.cursor = Some(Srgb::new(255, 0, 0));
        Arc::make_mut(&mut snap.rows[0]).bg[0] = Srgb::new(0, 32, 64);

        let fill = gutter_fill_bg_for_col0(&snap, &snap.rows[0], 0, Some((0, 0)), false);

        assert_eq!(
            fill,
            Some(terminal41::BackgroundColor::Window(Srgb::new(0, 32, 64)))
        );
    }

    #[test]
    fn block_cursor_at_col0_leaves_default_background_image_gutter_unfilled() {
        let snap = snapshot(4, 5);

        let fill = gutter_fill_bg_for_col0(&snap, &snap.rows[0], 0, Some((0, 0)), true);

        assert_eq!(fill, None);
    }

    #[test]
    fn reverse_video_cursor_bars_emit_contrasting_geometry_only_when_visible() {
        let mut snap = snapshot(1, 1);
        snap.palette.cursor = None;
        let row = Arc::make_mut(&mut snap.rows[0]);
        row.attrs[0] = CellAttrs::REVERSE;
        row.fg[0] = Srgb::new(255, 0, 0);
        row.bg[0] = Srgb::new(0, 0, 255);
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let mut geometry = BgGeometry::default();
        let row = &snap.rows[0];
        append_bar_cursor(
            &snap,
            row,
            CursorRenderState::Hidden,
            &layout,
            &mut geometry,
        );
        assert!(geometry.vertices.is_empty());
        for shape in [CursorShape::Beam, CursorShape::Underline] {
            append_bar_cursor(
                &snap,
                row,
                CursorRenderState::Visible {
                    row: 0,
                    col: 0,
                    shape,
                },
                &layout,
                &mut geometry,
            );
        }
        assert_eq!(geometry.vertices.len(), 8);
        assert!(
            geometry
                .vertices
                .iter()
                .all(|vertex| vertex.color == pack_color(&row.bg[0], 255))
        );
    }

    #[test]
    fn status_dirty_rect_uses_status_row_position() {
        let mut snap = snapshot(80, 24);
        snap.status_line_row = Some(24);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.0,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 20.0,
            block_y_offset: 80.0,
            sticky_prompt_at_top: false,
        };
        let mut geometry = RenderGeometry::default();

        push_terminal_dirty_rect(&mut geometry, &snap, 24, &layout, 800, 1000);

        assert_eq!(geometry.terminal_dirty_rects.len(), 1);
        assert_eq!(geometry.terminal_dirty_rects[0].y, 500.0);
        assert_eq!(geometry.terminal_dirty_rects[0].h, 20.0);
    }

    #[test]
    fn overhanging_glyph_stays_inside_the_row_clear_rect() {
        let snap = snapshot(80, 24);
        let layout = FrameLayout {
            cell_w: 10.0,
            cell_h: 20.25,
            baseline: 14.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let mut geometry = RenderGeometry::default();
        let (row_top, _) = snapshot_row_y_edges(1, &snap, &layout);
        push_terminal_dirty_rect(&mut geometry, &snap, 1, &layout, 800, 1000);
        let clear = &geometry.terminal_dirty_rects[0];

        let (draw_y, atlas_y) = glyph_y(
            row_top,
            layout.cell_h,
            GlyphLayout::line(LineAttr::Normal),
            -3.0,
            64.0..90.0,
        )
        .expect("visible glyph");

        assert_eq!(draw_y, clear.y..clear.y + clear.h);
        assert_eq!(atlas_y, 67.25..87.5);
    }
}

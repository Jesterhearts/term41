use std::sync::Arc;
use std::time::Instant;

use config41::CursorShape;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::CommandPaletteView;
use renderer41::GutterPopup;
use renderer41::HistoryConfirmationModal;
use renderer41::HistoryDeletionView;
use renderer41::PermissionModal;
use renderer41::PreeditState;
use renderer41::RecordingPopup;
use renderer41::TabId;
use renderer41::Toast;
use renderer41::card::CardStyle;
use renderer41::frame_state::RAPID_TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::TEXT_BLINK_HALF_PERIOD;
use renderer41::frame_state::blink_phase_off;
use renderer41::frame_state::next_text_blink_deadline;
use renderer41::paint::cell_background_spans;
use renderer41::text::terminal_glyph_y;
use smol_str::SmolStr;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::VisibleImage;

use super::CachedRowKey;
use super::ClipRect;
use super::CursorRenderState;
use super::FgVertex;
use super::FrameLayout;
use super::GeometryUpload;
use super::ImageGeometry;
use super::ImageQuad;
use super::ImageVertex;
use super::PageGeometryUpload;
use super::RenderGeometry;
use super::Renderer;
use super::RendererUploads;
use super::RowGeometry;
use super::RowGutterMarkerKey;
use super::RowLayoutKey;
use super::RowRenderKey;
use super::TabBarEntry;
use super::TerminalLayer;
use super::WindowControls;
use super::append_cached_row_geometry;
use super::append_gutter_marker;
use super::blank_cached_row;
use super::cached_rows_match_snapshot_shape;
use super::chrome::cursor_blink_phase;
use super::chrome::cursor_state_from_snapshot;
use super::chrome::render_command_editor;
use super::chrome::render_gutter_popup;
use super::chrome::render_overlay;
use super::chrome::render_status_line_chrome;
use super::chrome::render_tab_bar;
use super::chrome::render_tab_tooltip;
use super::clip_image_quad;
use super::collect_row_glyphs;
use super::dirty_rect_clear_geometry;
use super::drcs_geometry_class;
use super::geometry::LayerRect;
use super::glyph_x;
use super::gutter_fill_bg_for_col0;
use super::image_batch_for_page;
use super::image_render_order;
use super::image_vertex_z;
use super::invalidate_row_cache_with_neighbors;
use super::pack_color;
use super::pipelines::BgPipeline;
use super::push_fg_quad;
use super::push_rect;
use super::push_terminal_dirty_rect;
use super::resolve_painted_cell;
use super::row_blink_key;
use super::row_cache::RowBlinkKey;
use super::row_cache::row_blink_attrs;
use super::row_cursor_key;
use super::row_hidden_by_sticky_prompt;
use super::row_suspended_by_terminal_area;
use super::snapshot_row_y;
use super::upload_fg_geometry;
use super::upload_image_geometry;
use super::visible_row_cols;
use crate::renderer::background::Background;
use crate::renderer::glyph_atlas::GlyphAtlas;
use crate::renderer::image_atlas::IMAGE_ATLAS_SIZE;
use crate::renderer::image_atlas::ImageAtlas;
use crate::renderer::image_atlas::ImagePixels;

pub(super) fn apply_terminal_snapshot_rows(
    renderer: &mut Renderer,
    tab_id: TabId,
    snap: &TermSnapshot,
    block_y_offset_rows: u32,
) {
    let total_rows = snap
        .rows
        .iter()
        .map(|row| row.screen_row as usize + 1)
        .max()
        .unwrap_or(0);
    let previous = renderer
        .terminal_snapshot_applied
        .replace((tab_id, snap.generation));
    if previous.is_none_or(|(tab, generation)| {
        tab != tab_id || (snap.reset_cached_rows && generation != snap.generation)
    }) || renderer.terminal_rows.len() != total_rows
        || renderer.terminal_block_y_offset_rows != block_y_offset_rows
        || !cached_rows_match_snapshot_shape(&renderer.terminal_rows, snap)
    {
        renderer.terminal_rows = (0..total_rows)
            .map(|row| blank_cached_row(row as u32, snap.viewport_cols, &snap.palette).into())
            .collect();
        renderer.terminal_row_generations = vec![u64::MAX; total_rows];
        renderer.row_geometry_cache.clear();
        renderer.row_geometry_cache.resize_with(total_rows, || None);
        renderer.terminal_layer.needs_full_repaint = true;
        renderer.terminal_block_y_offset_rows = block_y_offset_rows;
    } else if renderer.row_geometry_cache.len() != total_rows {
        renderer
            .terminal_row_generations
            .resize(total_rows, u64::MAX);
        renderer.row_geometry_cache.clear();
        renderer.row_geometry_cache.resize_with(total_rows, || None);
        renderer.terminal_layer.needs_full_repaint = true;
    }

    for (idx, row) in renderer.terminal_rows.iter_mut().enumerate() {
        if renderer.terminal_row_generations[idx] == u64::MAX
            && (row.fg.first() != Some(&snap.palette.fg)
                || row.bg.first() != Some(&snap.palette.bg))
        {
            *row = blank_cached_row(idx as u32, snap.viewport_cols, &snap.palette).into();
            invalidate_row_cache_with_neighbors(&mut renderer.row_geometry_cache, idx);
        }
    }

    for row in &snap.rows {
        let idx = row.screen_row as usize;
        if idx >= renderer.terminal_rows.len() {
            renderer.terminal_rows.resize_with(idx + 1, || {
                blank_cached_row(idx as u32, snap.viewport_cols, &snap.palette).into()
            });
            renderer.terminal_row_generations.resize(idx + 1, u64::MAX);
            renderer.row_geometry_cache.resize_with(idx + 1, || None);
        }
        super::row_cache::update_cached_row(
            row,
            &mut renderer.terminal_rows[idx],
            &mut renderer.terminal_row_generations[idx],
            &mut renderer.row_geometry_cache,
        );
    }
}

pub(super) fn apply_terminal_snapshot_status_row(
    renderer: &mut Renderer,
    snap: &TermSnapshot,
) {
    let Some(status_row_idx) = snap.status_line_row.map(|row| row as usize) else {
        return;
    };
    let Some(row) = snap
        .rows
        .iter()
        .find(|row| row.screen_row as usize == status_row_idx)
    else {
        return;
    };
    if status_row_idx >= renderer.terminal_rows.len() {
        renderer.terminal_rows.resize_with(status_row_idx + 1, || {
            blank_cached_row(status_row_idx as u32, snap.viewport_cols, &snap.palette).into()
        });
        renderer
            .terminal_row_generations
            .resize(status_row_idx + 1, u64::MAX);
        renderer
            .row_geometry_cache
            .resize_with(status_row_idx + 1, || None);
    }
    super::row_cache::update_cached_row(
        row,
        &mut renderer.terminal_rows[status_row_idx],
        &mut renderer.terminal_row_generations[status_row_idx],
        &mut renderer.row_geometry_cache,
    );
}

pub(super) fn frame_layout(
    renderer: &Renderer,
    font_system: &FontSystem,
    tabs: &[TabBarEntry],
) -> FrameLayout {
    FrameLayout::new(
        font_system,
        renderer.gutter_width_px(font_system.cell_width),
        !tabs.is_empty(),
        renderer.surface_config.height,
    )
}

pub(super) fn build_image_geometry(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    image_atlas: &mut ImageAtlas,
    tab_id: TabId,
    visible_images: &[VisibleImage],
    layout: &FrameLayout,
    content_clip: ClipRect,
    z_indices: std::ops::RangeInclusive<i32>,
) -> ImageGeometry {
    let mut geometry = ImageGeometry::default();
    let mut ordered_images: Vec<&VisibleImage> = visible_images
        .iter()
        .filter(|vis| z_indices.contains(&vis.z_index))
        .collect();
    ordered_images.sort_by(|left, right| image_render_order(left, right, layout));
    let draw_count = ordered_images.len();

    for (draw_index, vis) in ordered_images.into_iter().enumerate() {
        let z = image_vertex_z(draw_index, draw_count);
        let clip = content_clip.for_image(vis, layout);
        let (base_x, base_y, display_width, display_height) = layout.image_rect(vis);
        if base_x.max(clip.left) >= (base_x + display_width).min(clip.right)
            || base_y.max(clip.top) >= (base_y + display_height).min(clip.bottom)
        {
            continue;
        }
        let Some(pixels) = ImagePixels::new(
            &vis.image,
            vis.frame_index,
            vis.source_bounds(),
            [display_width, display_height],
        ) else {
            continue;
        };
        let [sampled_width, sampled_height] = pixels.sampled_size;
        let scale_x = display_width / sampled_width as f32;
        let scale_y = display_height / sampled_height as f32;
        let target_x = |x| base_x + x as f32 * scale_x;
        let target_y = |y| base_y + y as f32 * scale_y;

        for region in pixels.regions() {
            let tile_clip = ClipRect {
                left: clip.left.max(target_x(region.src_x)),
                top: clip.top.max(target_y(region.src_y)),
                right: clip.right.min(target_x(region.src_x + region.width)),
                bottom: clip.bottom.min(target_y(region.src_y + region.height)),
            };
            if tile_clip.left >= tile_clip.right || tile_clip.top >= tile_clip.bottom {
                continue;
            }
            let tile =
                image_atlas.ensure_tile(device, queue, (tab_id, vis.into()), &pixels, &region);
            let a = tile.alloc;
            let [left, top, right, bottom] = region.padding;
            let u0 = a.x as f32 / IMAGE_ATLAS_SIZE as f32;
            let v0 = a.y as f32 / IMAGE_ATLAS_SIZE as f32;
            let u1 = (a.x + a.width) as f32 / IMAGE_ATLAS_SIZE as f32;
            let v1 = (a.y + a.height) as f32 / IMAGE_ATLAS_SIZE as f32;
            let Some(vertices) = clip_image_quad(
                ImageQuad {
                    left: target_x(region.src_x - left),
                    top: target_y(region.src_y - top),
                    right: target_x(region.src_x + region.width + right),
                    bottom: target_y(region.src_y + region.height + bottom),
                    u0,
                    v0,
                    u1,
                    v1,
                    z,
                },
                tile_clip,
            ) else {
                continue;
            };
            let batch = image_batch_for_page(&mut geometry, tile.page_index);
            let ii = batch.vertices.len() as u32;
            batch.vertices.extend_from_slice(&vertices);
            batch
                .indices
                .extend_from_slice(&[ii, ii + 1, ii + 2, ii + 2, ii + 1, ii + 3]);
        }
    }
    geometry
}

pub(super) fn surface_clear_color(
    snap: &TermSnapshot,
    bg_alpha: u8,
) -> wgpu::Color {
    let background = renderer41::paint::terminal_base_background(snap);
    let alpha = f64::from(bg_alpha) / 255.0;
    wgpu::Color {
        r: f64::from(background.red) / 255.0 * alpha,
        g: f64::from(background.green) / 255.0 * alpha,
        b: f64::from(background.blue) / 255.0 * alpha,
        a: alpha,
    }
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

pub(super) fn build_render_geometry(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    rows: &[Arc<RowSnapshot>],
    tabs: &[TabBarEntry],
    new_tab_text: SmolStr,
    controls: &WindowControls,
    visible_images: &[VisibleImage],
    gutter_popup: Option<&GutterPopup>,
    recording_popup: Option<&RecordingPopup>,
    permission_modal: Option<&PermissionModal>,
    command_palette: Option<&CommandPaletteView>,
    history_confirmation: Option<&HistoryConfirmationModal>,
    history_deletion: Option<&HistoryDeletionView>,
    toast: Option<&Toast>,
    preedit: Option<&PreeditState>,
    command_editor: Option<&commands41::CommandLineView>,
    layout: &FrameLayout,
    suspend_terminal_area: bool,
    blink_sampled_at: Instant,
) -> RenderGeometry {
    if !suspend_terminal_area {
        renderer.terminal_layer.surface_clear_color = surface_clear_color(snap, renderer.bg_alpha);
    }
    let mut geometry = RenderGeometry::default();
    let frame_time = blink_sampled_at;
    let elapsed = frame_time.duration_since(renderer.app_started);
    let (cursor_off, cursor_deadline) = cursor_blink_phase(frame_time, elapsed);
    renderer.cursor_blink_deadline = cursor_deadline;
    let cursor = cursor_state_from_snapshot(snap, command_editor, cursor_off);
    let text_cursor = match cursor {
        CursorRenderState::Visible { row, col, .. } => {
            Some(renderer41::paint::text_cursor(snap, row, col))
        }
        CursorRenderState::Hidden => None,
    };
    let chrome_layout = FrameLayout {
        cell_w: font_system.cell_width as f32,
        cell_h: font_system.cell_height as f32,
        ..*layout
    };
    let blink_off = blink_phase_off(elapsed, TEXT_BLINK_HALF_PERIOD);
    let rapid_blink_off = blink_phase_off(elapsed, RAPID_TEXT_BLINK_HALF_PERIOD);
    let mut visible_blink_attrs = CellAttrs::empty();
    let font_generation = font_system.font_generation();
    if renderer.terminal_layer.needs_full_repaint {
        renderer.terminal_layer.cell_background_rects.clear();
    }
    renderer
        .terminal_layer
        .cell_background_rects
        .resize_with(rows.len(), Vec::new);

    for snap_row in rows {
        if row_suspended_by_terminal_area(snap_row, snap, suspend_terminal_area) {
            continue;
        }
        let row = snap_row.screen_row;
        if snap.status_line_row != Some(row)
            && row.saturating_add(renderer.terminal_block_y_offset_rows) >= snap.viewport_rows
            && !snap_row.sticky_prompt
        {
            // Padding for sparse snapshots must never share status-row damage.
            continue;
        }
        let cursor_state = match (cursor, &text_cursor) {
            (CursorRenderState::Visible { shape, .. }, Some(cursor))
                if cursor.rows.contains(&(row as i32))
                    && (shape != CursorShape::Underline || row as i32 == cursor.rows.end - 1) =>
            {
                CursorRenderState::Visible {
                    row,
                    col: cursor.col,
                    shape,
                }
            }
            _ => CursorRenderState::Hidden,
        };
        if row_hidden_by_sticky_prompt(snap_row, snap, layout) {
            renderer.terminal_layer.cell_background_rects[row as usize].clear();
            push_terminal_dirty_rect(
                &mut geometry,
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
        if snap.search_active && row == snap.viewport_rows - 1 {
            renderer.terminal_layer.cell_background_rects[row as usize].clear();
            push_terminal_dirty_rect(
                &mut geometry,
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
        let blink_attrs = row_blink_attrs(snap, snap_row);
        visible_blink_attrs |= blink_attrs;
        let blink_key = row_blink_key(blink_attrs, blink_off, rapid_blink_off);
        let cache_key = row_render_key(
            renderer,
            snap,
            snap_row,
            row,
            cursor_state,
            blink_key,
            font_generation,
            layout,
        );
        if let Some(cached) = renderer
            .row_geometry_cache
            .get(row as usize)
            .and_then(Option::as_ref)
            && cached.key == cache_key
        {
            continue;
        }

        push_terminal_dirty_rect(
            &mut geometry,
            snap,
            row,
            layout,
            renderer.surface_config.width,
            renderer.surface_config.height,
        );
        let mut row_geometry = RowGeometry::default();
        let cell_background_rect = append_row_geometry(
            renderer,
            font_system,
            snap,
            snap_row,
            row,
            cursor_state,
            blink_off,
            rapid_blink_off,
            layout,
            &mut row_geometry,
        );
        renderer.terminal_layer.cell_background_rects[row as usize] = cell_background_rect;
        let cache_key = row_render_key(
            renderer,
            snap,
            snap_row,
            row,
            cursor_state,
            blink_key,
            font_generation,
            layout,
        );
        append_cached_row_geometry(&mut geometry, &row_geometry);
        if row as usize >= renderer.row_geometry_cache.len() {
            renderer
                .row_geometry_cache
                .resize_with(row as usize + 1, || None);
        }
        renderer.row_geometry_cache[row as usize] =
            (!row_geometry.incomplete_glyphs).then_some(CachedRowKey { key: cache_key });
    }
    renderer.text_blink_deadline =
        next_text_blink_deadline(frame_time, elapsed, visible_blink_attrs);

    append_visual_bell_overlay(renderer, &mut geometry);

    render_status_line_chrome(
        renderer,
        font_system,
        snap,
        layout,
        &mut geometry.terminal_overlay_bg_vertices,
        &mut geometry.terminal_overlay_bg_indices,
        &mut geometry.terminal_overlay_fg,
    );

    let tab_tooltip = render_tab_bar(
        renderer,
        font_system,
        tabs,
        &snap.palette,
        new_tab_text,
        controls,
        layout.tab_bar_h,
        &mut geometry.bg_vertices,
        &mut geometry.bg_indices,
        &mut geometry.fg,
        &mut geometry.overlay_bg_vertices,
        &mut geometry.overlay_bg_indices,
        &mut geometry.overlay_fg,
    );
    render_overlay(
        renderer,
        font_system,
        renderer41::overlay::search_bar(snap, layout, renderer.surface_config.width as f32),
        layout,
        &mut geometry.terminal_overlay_bg_vertices,
        &mut geometry.terminal_overlay_bg_indices,
        &mut geometry.terminal_overlay_fg,
    );
    if let Some(preedit) = preedit
        && !snap.search_active
    {
        render_overlay(
            renderer,
            font_system,
            renderer41::overlay::preedit(snap, preedit, layout),
            layout,
            &mut geometry.terminal_overlay_bg_vertices,
            &mut geometry.terminal_overlay_bg_indices,
            &mut geometry.terminal_overlay_fg,
        );
    }

    let surface_size = (
        renderer.surface_config.width as f32,
        renderer.surface_config.height as f32,
    );
    let card_style = CardStyle::new(&snap.palette, chrome_layout.cell_h);
    if let Some(popup) = recording_popup {
        render_overlay(
            renderer,
            font_system,
            renderer41::overlay::recording_popup(popup, &chrome_layout, &card_style, surface_size),
            &chrome_layout,
            &mut geometry.overlay_bg_vertices,
            &mut geometry.overlay_bg_indices,
            &mut geometry.overlay_fg,
        );
    }

    if let Some(tooltip) = &tab_tooltip {
        render_tab_tooltip(
            renderer,
            font_system,
            tooltip,
            layout.tab_bar_h,
            &card_style,
            &mut geometry.top_overlay_bg_vertices,
            &mut geometry.top_overlay_bg_indices,
            &mut geometry.top_overlay_fg,
        );
    }

    if !suspend_terminal_area
        && !snap.search_active
        && command_editor
            .is_none_or(|editor| editor.completion.is_none() && editor.candidates.is_empty())
        && let Some(pointer) = controls.image_hover_pointer
        && let Some(tooltip) = renderer41::overlay::image_tooltip(
            visible_images,
            pointer,
            layout,
            &card_style,
            surface_size,
            layout.terminal_image_clip(snap, surface_size.0, surface_size.1),
        )
    {
        render_overlay(
            renderer,
            font_system,
            tooltip,
            layout,
            &mut geometry.top_overlay_bg_vertices,
            &mut geometry.top_overlay_bg_indices,
            &mut geometry.top_overlay_fg,
        );
    }

    if let Some(toast) = toast {
        render_overlay(
            renderer,
            font_system,
            renderer41::overlay::toast(toast, &chrome_layout, &card_style, surface_size),
            &chrome_layout,
            &mut geometry.toast_bg_vertices,
            &mut geometry.toast_bg_indices,
            &mut geometry.toast_fg,
        );
    }

    if let Some(command_palette) = command_palette
        && history_confirmation.is_none()
    {
        render_overlay(
            renderer,
            font_system,
            renderer41::overlay::command_palette(
                command_palette,
                &chrome_layout,
                &card_style,
                surface_size,
            ),
            &chrome_layout,
            &mut geometry.dialog_bg_vertices,
            &mut geometry.dialog_bg_indices,
            &mut geometry.dialog_fg,
        );
    }

    if let Some(history_deletion) = history_deletion
        && history_confirmation.is_none()
    {
        render_overlay(
            renderer,
            font_system,
            renderer41::overlay::history_deletion(
                history_deletion,
                &chrome_layout,
                &card_style,
                surface_size,
            ),
            &chrome_layout,
            &mut geometry.dialog_bg_vertices,
            &mut geometry.dialog_bg_indices,
            &mut geometry.dialog_fg,
        );
    }

    if let Some(command_editor) = command_editor
        && !snap.search_active
    {
        render_command_editor(
            renderer,
            font_system,
            snap,
            command_editor,
            layout,
            &mut geometry.overlay_bg_vertices,
            &mut geometry.overlay_bg_indices,
            &mut geometry.overlay_fg,
            &mut geometry.terminal_overlay_fg,
        );
    }

    if layout.gutter_px > 0.0
        && let Some(popup) = gutter_popup
    {
        render_gutter_popup(
            renderer,
            font_system,
            popup,
            layout.gutter_px,
            chrome_layout.cell_w,
            chrome_layout.cell_h,
            layout.tab_bar_h,
            &card_style,
            &mut geometry.top_overlay_bg_vertices,
            &mut geometry.top_overlay_bg_indices,
            &mut geometry.top_overlay_fg,
        );
    }

    let modal = permission_modal
        .map(|modal| renderer41::overlay::permission_modal(modal, &chrome_layout, surface_size))
        .or_else(|| {
            history_confirmation.map(|modal| {
                renderer41::overlay::history_confirmation_modal(modal, &chrome_layout, surface_size)
            })
        });
    if let Some(modal) = modal {
        geometry.top_overlay_bg_vertices.clear();
        geometry.top_overlay_bg_indices.clear();
        geometry.top_overlay_fg = Default::default();
        geometry.toast_bg_vertices.clear();
        geometry.toast_bg_indices.clear();
        geometry.toast_fg = Default::default();
        geometry.dialog_bg_vertices.clear();
        geometry.dialog_bg_indices.clear();
        geometry.dialog_fg = Default::default();
        render_overlay(
            renderer,
            font_system,
            modal,
            &chrome_layout,
            &mut geometry.dialog_bg_vertices,
            &mut geometry.dialog_bg_indices,
            &mut geometry.dialog_fg,
        );
    }

    geometry
}

#[allow(clippy::too_many_arguments)]
pub(super) fn row_render_key(
    renderer: &Renderer,
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    cursor_state: CursorRenderState,
    blink: RowBlinkKey,
    font_generation: u64,
    layout: &FrameLayout,
) -> RowRenderKey {
    RowRenderKey {
        layout: RowLayoutKey {
            cell_w: layout.cell_w.to_bits(),
            cell_h: layout.cell_h.to_bits(),
            baseline_bits: layout.baseline.to_bits(),
            gutter_px: layout.gutter_px.to_bits(),
            tab_bar_h: layout.tab_bar_h.to_bits(),
            block_y_offset: layout.block_y_offset.to_bits(),
        },
        cursor: row_cursor_key(cursor_state, row),
        blink,
        gutter_marker: RowGutterMarkerKey {
            prompt_start: snap_row.prompt_start,
            exit_status: snap_row.exit_status,
            block_separator: snap_row.block_separator,
        },
        background_present: renderer.background.is_some() || renderer.under_text_images_visible,
        screen_reverse: snap.screen_reverse,
        bg_alpha: renderer.bg_alpha,
        viewport_cols: snap.viewport_cols,
        total_rows: snap.total_rows,
        drcs_generation: snap.drcs_generation,
        font_generation,
    }
}

pub(super) fn append_row_geometry(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    cursor_state: CursorRenderState,
    blink_off: bool,
    rapid_blink_off: bool,
    layout: &FrameLayout,
    geometry: &mut RowGeometry,
) -> Vec<LayerRect> {
    let y = snapshot_row_y(row, snap, layout);
    if snap_row.block_separator {
        append_block_separator_row(snap, y, layout, renderer.background.is_some(), geometry);
        return Vec::new();
    }
    let effective_cell_w =
        layout.cell_w * f32::from(snap_row.line_attr.text_layout().0.columns_per_cell());
    let show_behind_cells = renderer.background.is_some() || renderer.under_text_images_visible;
    let visible_cols = visible_row_cols(snap, snap_row);
    let mut cutouts: Vec<LayerRect> = Vec::new();

    for col in 0..visible_cols {
        let x = col as f32 * effective_cell_w + layout.gutter_px;
        let block_cursor = cursor_state.block_cursor();
        let painted =
            resolve_painted_cell(snap, snap_row, row, col, block_cursor, show_behind_cells);
        let mut left = x;
        if col == 0
            && layout.gutter_px > 0.0
            && let Some(gutter_bg) =
                gutter_fill_bg_for_col0(snap, snap_row, row, block_cursor, show_behind_cells)
        {
            left = 0.0;
            push_rect(
                0.0,
                y,
                layout.gutter_px,
                layout.cell_h,
                pack_color(&gutter_bg, renderer.bg_alpha),
                &mut geometry.bg.vertices,
                &mut geometry.bg.indices,
            );
        }
        for span in cell_background_spans(
            snap,
            snap_row,
            row,
            col,
            &painted,
            show_behind_cells,
            (x, effective_cell_w, renderer.surface_config.width as f32),
        ) {
            if let Some(cutout) = cell_background_cutout(left, span.right, y, layout.cell_h) {
                if let Some(previous) = cutouts.last_mut()
                    && previous.x + previous.w >= left
                {
                    previous.w = span.right - previous.x;
                } else {
                    cutouts.push(cutout);
                }
            }
            left = span.right;
            let alpha = if span.is_block_cursor {
                255
            } else {
                renderer.bg_alpha
            };
            push_rect(
                span.left,
                y,
                span.right - span.left,
                layout.cell_h,
                pack_color(&span.color, alpha),
                &mut geometry.bg.vertices,
                &mut geometry.bg.indices,
            );
        }

        renderer41::decorations::cell_decoration_spans(
            snap,
            snap_row,
            col as usize,
            (x, y, effective_cell_w, layout.cell_h),
            painted.fg,
            |(x, y, w, h), color| {
                push_rect(
                    x,
                    y,
                    w,
                    h,
                    pack_color(&color, 255),
                    &mut geometry.decorations.vertices,
                    &mut geometry.decorations.indices,
                )
            },
        );
    }

    append_gutter_marker(snap_row, layout.gutter_px, layout.cell_h, y, geometry);

    append_bar_cursor(snap, snap_row, cursor_state, layout, &mut geometry.cursor);

    append_row_glyphs(
        renderer,
        font_system,
        snap,
        snap_row,
        row,
        y,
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

pub(super) fn append_bar_cursor(
    snap: &TermSnapshot,
    row: &RowSnapshot,
    cursor: CursorRenderState,
    layout: &FrameLayout,
    geometry: &mut super::geometry::BgGeometry,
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
            pack_color(&color, 255),
            &mut geometry.vertices,
            &mut geometry.indices,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn append_row_glyphs(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    row: u32,
    y: f32,
    effective_cell_w: f32,
    visible_cols: u32,
    cursor_state: CursorRenderState,
    blink_off: bool,
    rapid_blink_off: bool,
    layout: &FrameLayout,
    geometry: &mut RowGeometry,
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
    for glyph in glyphs {
        let slot = match renderer.glyph_atlas.ensure_cached(
            &renderer.device,
            &renderer.queue,
            font_system,
            glyph.font_index,
            glyph.glyph_id,
            glyph.cells_wide,
            glyph.synth_bold,
            drcs_geometry_class(snap).map(|geometry| (geometry, snap.drcs_glyphs.clone())),
            [glyph.fg.red, glyph.fg.green, glyph.fg.blue],
        ) {
            Some(e) => e,
            None => {
                geometry.incomplete_glyphs = true;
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
        let Some((glyph_x, atlas_x)) = glyph_x(
            glyph.col as f32 * effective_cell_w + layout.gutter_px,
            layout.cell_w,
            glyph.layout,
            slot.bearing_x as f32 + glyph.x_offset,
            sx as f32..(sx + sw) as f32,
        ) else {
            continue;
        };

        let glyph_offset = layout.baseline - slot.bearing_y as f32 - glyph.y_offset;
        let Some((glyph_y, atlas_y)) = terminal_glyph_y(
            glyph.fills_cell,
            y,
            layout.cell_h,
            glyph.layout,
            glyph_offset,
            sy as f32..(sy + sh) as f32,
        ) else {
            continue;
        };

        let baseline_y = glyph.layout.baseline_y(y, layout.cell_h, layout.baseline);
        let shear = renderer41::text::italic_shear(glyph.synth_italic, glyph.layout);
        let shear_at = |vy: f32| -> f32 { shear * (baseline_y - vy) };
        let fg_color = pack_color(&glyph.fg, 255);
        push_fg_quad(
            &mut geometry.fg,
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

pub(super) fn append_visual_bell_overlay(
    renderer: &mut Renderer,
    geometry: &mut RenderGeometry,
) {
    if let Some(start) = renderer.bell_started {
        let elapsed = start.elapsed();
        if let Some(alpha) = renderer41::frame_state::bell_flash_alpha(elapsed) {
            let surface_w = renderer.surface_config.width as f32;
            let surface_h = renderer.surface_config.height as f32;
            let color = u32::from_be_bytes([255, 255, 255, alpha]);
            push_rect(
                0.0,
                0.0,
                surface_w,
                surface_h,
                color,
                &mut geometry.terminal_overlay_bg_vertices,
                &mut geometry.terminal_overlay_bg_indices,
            );
        } else {
            renderer.bell_started = None;
        }
    }
}

pub(super) fn upload_surface_cutouts(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    upload: &mut GeometryUpload,
    layer: &TerminalLayer,
    bg_alpha: u8,
    has_deep_images: bool,
) {
    // At partial opacity, the base and cell would otherwise both add alpha.
    let cutouts_needed = (1..255).contains(&bg_alpha) || has_deep_images;
    let (vertices, indices) = dirty_rect_clear_geometry(
        layer
            .cell_background_rects
            .iter()
            .flatten()
            .filter(|_| cutouts_needed),
    );
    upload.upload(
        device,
        queue,
        "surface_clear_verts",
        "surface_clear_idx",
        &vertices,
        &indices,
    );
}

pub(super) fn upload_render_geometry(
    renderer: &mut Renderer,
    geometry: &RenderGeometry,
    under_text_image_geometry: &ImageGeometry,
    middle_image_geometry: &ImageGeometry,
    over_text_image_geometry: &ImageGeometry,
) {
    let device = &renderer.device;
    let queue = &renderer.queue;

    let (terminal_clear_vertices, terminal_clear_indices) =
        dirty_rect_clear_geometry(geometry.terminal_dirty_rects.iter());
    renderer.uploads.terminal_clear.upload(
        device,
        queue,
        "terminal_clear_verts",
        "terminal_clear_idx",
        &terminal_clear_vertices,
        &terminal_clear_indices,
    );
    upload_surface_cutouts(
        device,
        queue,
        &mut renderer.uploads.surface_clear,
        &renderer.terminal_layer,
        renderer.bg_alpha,
        !under_text_image_geometry.batches.is_empty(),
    );
    renderer.uploads.terminal_bg.upload(
        device,
        queue,
        "terminal_bg_verts",
        "terminal_bg_idx",
        &geometry.terminal_bg_vertices,
        &geometry.terminal_bg_indices,
    );
    renderer.uploads.terminal_decorations.upload(
        device,
        queue,
        "terminal_decorations_verts",
        "terminal_decorations_idx",
        &geometry.terminal_decoration_vertices,
        &geometry.terminal_decoration_indices,
    );
    renderer.uploads.terminal_cursor.upload(
        device,
        queue,
        "terminal_cursor_verts",
        "terminal_cursor_idx",
        &geometry.terminal_cursor_vertices,
        &geometry.terminal_cursor_indices,
    );
    renderer.uploads.bg.upload(
        device,
        queue,
        "bg_verts",
        "bg_idx",
        &geometry.bg_vertices,
        &geometry.bg_indices,
    );
    renderer.uploads.terminal_overlay_bg.upload(
        device,
        queue,
        "terminal_overlay_bg_verts",
        "terminal_overlay_bg_idx",
        &geometry.terminal_overlay_bg_vertices,
        &geometry.terminal_overlay_bg_indices,
    );
    renderer.uploads.overlay_bg.upload(
        device,
        queue,
        "overlay_bg_verts",
        "overlay_bg_idx",
        &geometry.overlay_bg_vertices,
        &geometry.overlay_bg_indices,
    );
    renderer.uploads.top_overlay_bg.upload(
        device,
        queue,
        "top_overlay_bg_verts",
        "top_overlay_bg_idx",
        &geometry.top_overlay_bg_vertices,
        &geometry.top_overlay_bg_indices,
    );
    renderer.uploads.dialog_bg.upload(
        device,
        queue,
        "dialog_bg_verts",
        "dialog_bg_idx",
        &geometry.dialog_bg_vertices,
        &geometry.dialog_bg_indices,
    );
    renderer.uploads.toast_bg.upload(
        device,
        queue,
        "toast_bg_verts",
        "toast_bg_idx",
        &geometry.toast_bg_vertices,
        &geometry.toast_bg_indices,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.terminal_fg,
        &geometry.terminal_fg,
    );
    upload_fg_geometry(device, queue, &mut renderer.uploads.fg, &geometry.fg);
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.terminal_overlay_fg,
        &geometry.terminal_overlay_fg,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.overlay_fg,
        &geometry.overlay_fg,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.top_overlay_fg,
        &geometry.top_overlay_fg,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.toast_fg,
        &geometry.toast_fg,
    );
    upload_fg_geometry(
        device,
        queue,
        &mut renderer.uploads.dialog_fg,
        &geometry.dialog_fg,
    );
    upload_image_geometry(
        device,
        queue,
        &mut renderer.uploads.under_image,
        under_text_image_geometry,
    );
    upload_image_geometry(
        device,
        queue,
        &mut renderer.uploads.middle_image,
        middle_image_geometry,
    );
    upload_image_geometry(
        device,
        queue,
        &mut renderer.uploads.over_image,
        over_text_image_geometry,
    );
}

pub(super) fn submit_render_passes(
    renderer: &mut Renderer,
    acquired: (wgpu::SurfaceTexture, wgpu::TextureView),
    geometry: RenderGeometry,
    under_text_image_geometry: ImageGeometry,
    middle_image_geometry: ImageGeometry,
    over_text_image_geometry: ImageGeometry,
) {
    upload_render_geometry(
        renderer,
        &geometry,
        &under_text_image_geometry,
        &middle_image_geometry,
        &over_text_image_geometry,
    );
    let (frame, view) = acquired;
    let mut encoder = renderer
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());

    update_terminal_layer(renderer, &mut encoder);

    encode_terminal_scene(
        &mut encoder,
        &view,
        &TerminalScene {
            device: &renderer.device,
            queue: &renderer.queue,
            screen: &renderer.screen_size_bind_group,
            background_pipeline: &renderer.bg_pipeline,
            layer_pipeline: &renderer.layer_pipeline,
            glyph_pipeline: &renderer.fg_pipeline,
            image_pipeline: &renderer.image_pipeline,
            image_depth: &renderer.image_depth.view,
            glyph_atlas: &renderer.glyph_atlas,
            image_atlas: &renderer.image_atlas,
            layer: &renderer.terminal_layer,
            uploads: &renderer.uploads,
            wallpaper: renderer
                .background
                .as_ref()
                .map(|background| (&renderer.bg_image_pipeline, background, renderer.bg_alpha)),
        },
    );

    // Finish drawing each layer's text before the next layer's backgrounds
    // so an opaque popup can cover a terminal overlay completely.
    let overlay_layers = [
        (
            &renderer.uploads.terminal_overlay_bg,
            &renderer.uploads.terminal_overlay_fg,
        ),
        (&renderer.uploads.overlay_bg, &renderer.uploads.overlay_fg),
        (
            &renderer.uploads.top_overlay_bg,
            &renderer.uploads.top_overlay_fg,
        ),
        (&renderer.uploads.toast_bg, &renderer.uploads.toast_fg),
        (&renderer.uploads.dialog_bg, &renderer.uploads.dialog_fg),
    ];
    if overlay_layers
        .iter()
        .any(|(bg, fg)| bg.has_indices || fg.is_drawable())
    {
        let mut pass = color_pass(&mut encoder, &view, "overlay_pass", wgpu::LoadOp::Load);
        for (bg, fg) in overlay_layers {
            draw_bg_upload(
                &mut pass,
                &renderer.bg_pipeline.overlay,
                &renderer.screen_size_bind_group,
                bg,
            );
            draw_fg_upload(
                &mut pass,
                &renderer.fg_pipeline,
                &renderer.screen_size_bind_group,
                &renderer.glyph_atlas,
                fg,
            );
        }
    }

    renderer.queue.submit(Some(encoder.finish()));
    renderer.queue.present(frame);
}

pub(super) struct TerminalScene<'a> {
    pub(super) device: &'a wgpu::Device,
    pub(super) queue: &'a wgpu::Queue,
    pub(super) screen: &'a wgpu::BindGroup,
    pub(super) background_pipeline: &'a BgPipeline,
    pub(super) layer_pipeline: &'a wgpu::RenderPipeline,
    pub(super) glyph_pipeline: &'a wgpu::RenderPipeline,
    pub(super) image_pipeline: &'a wgpu::RenderPipeline,
    pub(super) image_depth: &'a wgpu::TextureView,
    pub(super) glyph_atlas: &'a GlyphAtlas,
    pub(super) image_atlas: &'a ImageAtlas,
    pub(super) layer: &'a TerminalLayer,
    pub(super) uploads: &'a RendererUploads,
    pub(super) wallpaper: Option<(&'a wgpu::RenderPipeline, &'a Background, u8)>,
}

pub(super) fn encode_terminal_scene(
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    scene: &TerminalScene<'_>,
) {
    {
        let mut pass = color_pass(
            encoder,
            view,
            "bg_pass",
            wgpu::LoadOp::Clear(scene.layer.surface_clear_color),
        );
        if let Some((pipeline, background, opacity)) = scene.wallpaper {
            draw_wallpaper(&mut pass, pipeline, scene.screen, background, opacity);
        }
    }

    submit_image_pass(scene, encoder, view, &scene.uploads.under_image);

    let draw_middle_image = scene.layer.ink.is_some() && scene.uploads.middle_image.is_drawable();
    if draw_middle_image {
        let mut pass = surface_content_pass(encoder, view);
        draw_cell_backgrounds(&mut pass, scene);
        drop(pass);
        submit_image_pass(scene, encoder, view, &scene.uploads.middle_image);
    }

    {
        let mut pass = surface_content_pass(encoder, view);
        if !draw_middle_image {
            draw_cell_backgrounds(&mut pass, scene);
        }
        if let Some(ink) = &scene.layer.ink {
            draw_terminal_layer_quad(
                &mut pass,
                scene.layer_pipeline,
                scene.screen,
                scene.layer,
                &ink.bind_group,
            );
        }
        draw_bg_upload(
            &mut pass,
            &scene.background_pipeline.replace,
            scene.screen,
            &scene.uploads.bg,
        );
        draw_fg_upload(
            &mut pass,
            scene.glyph_pipeline,
            scene.screen,
            scene.glyph_atlas,
            &scene.uploads.fg,
        );
    }

    submit_image_pass(scene, encoder, view, &scene.uploads.over_image);
}

fn draw_cell_backgrounds<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    scene: &TerminalScene<'pass>,
) {
    // A cell background replaces everything behind it, even when its own
    // alpha is zero. Middle-layer images draw later and are not masked.
    draw_bg_upload(
        pass,
        &scene.background_pipeline.replace,
        scene.screen,
        &scene.uploads.surface_clear,
    );
    draw_terminal_layer_quad(
        pass,
        scene.layer_pipeline,
        scene.screen,
        scene.layer,
        &scene.layer.background.bind_group,
    );
}

pub(super) fn draw_wallpaper(
    pass: &mut wgpu::RenderPass<'_>,
    pipeline: &wgpu::RenderPipeline,
    screen: &wgpu::BindGroup,
    background: &Background,
    bg_alpha: u8,
) {
    let opacity = f64::from(bg_alpha) / 255.0;
    pass.set_pipeline(pipeline);
    pass.set_blend_constant(wgpu::Color {
        r: opacity,
        g: opacity,
        b: opacity,
        a: opacity,
    });
    pass.set_bind_group(0, screen, &[]);
    pass.set_bind_group(1, background.bind_group(), &[]);
    pass.set_vertex_buffer(0, background.vbuf().slice(..));
    pass.set_index_buffer(background.ibuf().slice(..), wgpu::IndexFormat::Uint32);
    pass.draw_indexed(0..6, 0, 0..1);
}

pub(super) fn update_terminal_layer(
    renderer: &mut Renderer,
    encoder: &mut wgpu::CommandEncoder,
) {
    if !renderer.terminal_layer.needs_full_repaint
        && !renderer.uploads.terminal_clear.has_indices
        && !renderer.uploads.terminal_bg.has_indices
        && !renderer.uploads.terminal_decorations.has_indices
        && !renderer.uploads.terminal_cursor.has_indices
        && !renderer.uploads.terminal_fg.is_drawable()
    {
        return;
    }

    {
        let mut pass = terminal_texture_pass(
            encoder,
            &renderer.terminal_layer.background.view,
            renderer.terminal_layer.needs_full_repaint,
        );

        draw_bg_upload(
            &mut pass,
            &renderer.bg_pipeline.replace,
            &renderer.screen_size_bind_group,
            &renderer.uploads.terminal_clear,
        );
        draw_bg_upload(
            &mut pass,
            &renderer.bg_pipeline.replace,
            &renderer.screen_size_bind_group,
            &renderer.uploads.terminal_bg,
        );
        if renderer.terminal_layer.ink.is_none() {
            draw_terminal_ink(&mut pass, renderer);
        }
    }
    if let Some(ink) = &renderer.terminal_layer.ink {
        let mut pass = terminal_texture_pass(
            encoder,
            &ink.view,
            renderer.terminal_layer.needs_full_repaint,
        );
        draw_bg_upload(
            &mut pass,
            &renderer.bg_pipeline.replace,
            &renderer.screen_size_bind_group,
            &renderer.uploads.terminal_clear,
        );
        draw_terminal_ink(&mut pass, renderer);
    }

    renderer.terminal_layer.needs_full_repaint = false;
}

fn draw_terminal_ink<'a>(
    pass: &mut wgpu::RenderPass<'a>,
    renderer: &'a Renderer,
) {
    draw_bg_upload(
        pass,
        &renderer.bg_pipeline.replace,
        &renderer.screen_size_bind_group,
        &renderer.uploads.terminal_decorations,
    );
    draw_fg_upload(
        pass,
        &renderer.fg_pipeline,
        &renderer.screen_size_bind_group,
        &renderer.glyph_atlas,
        &renderer.uploads.terminal_fg,
    );
    draw_bg_upload(
        pass,
        &renderer.bg_pipeline.replace,
        &renderer.screen_size_bind_group,
        &renderer.uploads.terminal_cursor,
    );
}

fn terminal_texture_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    repaint: bool,
) -> wgpu::RenderPass<'a> {
    let load = if repaint {
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
    } else {
        wgpu::LoadOp::Load
    };
    color_pass(encoder, view, "terminal_layer_update", load)
}

fn surface_content_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
) -> wgpu::RenderPass<'a> {
    color_pass(encoder, view, "main_content_pass", wgpu::LoadOp::Load)
}

fn color_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    label: &str,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        ..Default::default()
    })
}

fn submit_image_pass(
    scene: &TerminalScene<'_>,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    image_upload: &PageGeometryUpload<ImageVertex>,
) {
    if !image_upload.is_drawable() {
        return;
    }
    let Some(vertex_buffer) = image_upload.vertex_buffer.buffer() else {
        return;
    };
    let Some(index_buffer) = image_upload.index_buffer.buffer() else {
        return;
    };

    let ranges = &image_upload.ranges;
    let mut start = 0;
    while start < ranges.len() {
        let page_index = ranges[start].page_index;
        let (end, overflow) = if ImageAtlas::is_overflow(page_index) {
            let next_encoder = scene
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let commands = std::mem::replace(encoder, next_encoder).finish();
            let Some(submission_index) = scene.queue.submit([commands]) else {
                return;
            };
            if let Err(error) = scene.device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission_index),
                timeout: None,
            }) {
                warn!("could not submit inline image batch: {error}");
                return;
            }
            (
                start + 1,
                Some(scene.image_atlas.upload_overflow(scene.queue, page_index)),
            )
        } else {
            let cached = ranges[start..]
                .iter()
                .take_while(|range| !ImageAtlas::is_overflow(range.page_index))
                .count();
            (start + cached, None)
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("image_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: scene.image_depth,
                depth_ops: Some(wgpu::Operations {
                    load: if start == 0 {
                        wgpu::LoadOp::Clear(0.0)
                    } else {
                        wgpu::LoadOp::Load
                    },
                    store: if end == ranges.len() {
                        wgpu::StoreOp::Discard
                    } else {
                        wgpu::StoreOp::Store
                    },
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        pass.set_pipeline(scene.image_pipeline);
        pass.set_bind_group(0, scene.screen, &[]);
        pass.set_vertex_buffer(0, vertex_buffer.slice(..));
        pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        for range in &ranges[start..end] {
            let bind_group =
                overflow.unwrap_or_else(|| scene.image_atlas.bind_group(range.page_index).unwrap());
            pass.set_bind_group(1, bind_group, &[]);
            pass.draw_indexed(
                range.index_start..range.index_start + range.index_count,
                0,
                0..1,
            );
        }
        start = end;
    }
}

pub(super) fn append_block_separator_row(
    snap: &TermSnapshot,
    y: f32,
    layout: &FrameLayout,
    has_background_image: bool,
    geometry: &mut RowGeometry,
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

fn draw_terminal_layer_quad<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    layer_pipeline: &'pass wgpu::RenderPipeline,
    screen_size_bind_group: &'pass wgpu::BindGroup,
    terminal_layer: &'pass TerminalLayer,
    texture: &'pass wgpu::BindGroup,
) {
    pass.set_pipeline(layer_pipeline);
    pass.set_bind_group(0, screen_size_bind_group, &[]);
    pass.set_bind_group(1, texture, &[]);
    pass.set_vertex_buffer(0, terminal_layer.vertex_buffer.slice(..));
    pass.set_index_buffer(
        terminal_layer.index_buffer.slice(..),
        wgpu::IndexFormat::Uint32,
    );
    pass.draw_indexed(0..6, 0, 0..1);
}

pub(super) fn draw_bg_upload<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    bg_pipeline: &'pass wgpu::RenderPipeline,
    screen_size_bind_group: &'pass wgpu::BindGroup,
    upload: &'pass GeometryUpload,
) {
    if !upload.has_indices {
        return;
    }
    let Some(vertex_buffer) = upload.vertex_buffer.buffer() else {
        return;
    };
    let Some(index_buffer) = upload.index_buffer.buffer() else {
        return;
    };

    pass.set_pipeline(bg_pipeline);
    pass.set_bind_group(0, screen_size_bind_group, &[]);
    pass.set_vertex_buffer(0, vertex_buffer.slice(..));
    pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
    pass.draw_indexed(0..upload.index_count, 0, 0..1);
}

fn draw_fg_upload<'pass>(
    pass: &mut wgpu::RenderPass<'pass>,
    fg_pipeline: &'pass wgpu::RenderPipeline,
    screen_size_bind_group: &'pass wgpu::BindGroup,
    glyph_atlas: &'pass GlyphAtlas,
    fg_upload: &'pass PageGeometryUpload<FgVertex>,
) {
    if !fg_upload.is_drawable() {
        return;
    }
    let Some(vertex_buffer) = fg_upload.vertex_buffer.buffer() else {
        return;
    };
    let Some(index_buffer) = fg_upload.index_buffer.buffer() else {
        return;
    };

    pass.set_pipeline(fg_pipeline);
    pass.set_bind_group(0, screen_size_bind_group, &[]);
    pass.set_vertex_buffer(0, vertex_buffer.slice(..));
    pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
    for range in &fg_upload.ranges {
        let Some(bind_group) = glyph_atlas.bind_group(range.page_index) else {
            continue;
        };
        pass.set_bind_group(1, bind_group, &[]);
        pass.draw_indexed(
            range.index_start..range.index_start + range.index_count,
            0,
            0..1,
        );
    }
}

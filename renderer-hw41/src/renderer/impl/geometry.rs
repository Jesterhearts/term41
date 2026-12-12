use terminal41::TermSnapshot;

use super::BgVertex;
use super::FgVertex;
use super::FrameLayout;
use super::push_rect;
use super::snapshot_row_y;

#[derive(Clone, Default)]
pub(super) struct BgGeometry {
    pub(super) vertices: Vec<BgVertex>,
    pub(super) indices: Vec<u32>,
}

pub(super) type FgGeometry = PageGeometry<FgVertex>;

#[derive(Clone)]
pub(super) struct PageGeometry<V> {
    pub(super) batches: Vec<PageDrawBatch<V>>,
}

impl<V> Default for PageGeometry<V> {
    fn default() -> Self {
        Self {
            batches: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub(super) struct PageDrawBatch<V> {
    pub(super) page_index: usize,
    pub(super) vertices: Vec<V>,
    pub(super) indices: Vec<u32>,
}

fn batch_for_page<V>(
    geometry: &mut PageGeometry<V>,
    page_index: usize,
) -> &mut PageDrawBatch<V> {
    // Only adjacent draws can share a batch without changing compositing order.
    if !geometry
        .batches
        .last()
        .is_some_and(|batch| batch.page_index == page_index)
    {
        geometry.batches.push(PageDrawBatch {
            page_index,
            vertices: Vec::new(),
            indices: Vec::new(),
        });
    }
    geometry.batches.last_mut().unwrap()
}

pub(super) fn push_page_quad<V: Copy>(
    geometry: &mut PageGeometry<V>,
    page_index: usize,
    vertices: &[V; 4],
) {
    let batch = batch_for_page(geometry, page_index);
    let base = batch.vertices.len() as u32;
    batch.vertices.extend_from_slice(vertices);
    batch
        .indices
        .extend_from_slice(&[base, base + 1, base + 2, base + 2, base + 1, base + 3]);
}

pub(super) fn push_fg_quad(
    geometry: &mut FgGeometry,
    page_index: usize,
    positions: [[f32; 2]; 4],
    [u0, v0, u1, v1]: [f32; 4],
    color: u32,
    is_color: bool,
) {
    let uv = [[u0, v0], [u1, v0], [u0, v1], [u1, v1]];
    let vertices: [_; 4] = std::array::from_fn(|index| FgVertex {
        pos: positions[index],
        uv: uv[index],
        color,
        flags: u32::from(is_color),
    });
    push_page_quad(geometry, page_index, &vertices);
}

pub(super) fn push_label_quad(
    geometry: &mut FgGeometry,
    slot: crate::renderer::glyph_atlas::GlyphSlot,
    x: f32,
    y: f32,
    color: u32,
) {
    let (u, v) = (slot.x(), slot.y());
    let (width, height) = (slot.width(), slot.height());
    let right = x + width as f32;
    let bottom = y + height as f32;
    push_fg_quad(
        geometry,
        slot.page_index,
        [[x, y], [right, y], [x, bottom], [right, bottom]],
        [u as f32, v as f32, (u + width) as f32, (v + height) as f32],
        color,
        slot.is_color,
    );
}

#[derive(Clone, Default)]
pub(super) struct RowGeometry {
    pub(super) bg: BgGeometry,
    pub(super) decorations: BgGeometry,
    pub(super) cursor: BgGeometry,
    pub(super) fg: FgGeometry,
    pub(super) incomplete_glyphs: bool,
}

#[derive(Clone, Copy)]
pub(super) struct LayerRect {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) w: f32,
    pub(super) h: f32,
}

pub(super) fn append_bg_geometry(
    target_vertices: &mut Vec<BgVertex>,
    target_indices: &mut Vec<u32>,
    source: &BgGeometry,
) {
    let base = target_vertices.len() as u32;
    target_vertices.extend_from_slice(&source.vertices);
    target_indices.extend(source.indices.iter().map(|index| base + *index));
}

pub(super) fn append_fg_geometry(
    target: &mut FgGeometry,
    source: &FgGeometry,
) {
    for source_batch in &source.batches {
        let target_batch = batch_for_page(target, source_batch.page_index);
        let base = target_batch.vertices.len() as u32;
        target_batch
            .vertices
            .extend_from_slice(&source_batch.vertices);
        target_batch
            .indices
            .extend(source_batch.indices.iter().map(|index| base + *index));
    }
}

pub(super) fn append_cached_row_geometry(
    target: &mut RenderGeometry,
    row: &RowGeometry,
) {
    append_bg_geometry(
        &mut target.terminal_bg_vertices,
        &mut target.terminal_bg_indices,
        &row.bg,
    );
    append_fg_geometry(&mut target.terminal_fg, &row.fg);
    append_bg_geometry(
        &mut target.terminal_decoration_vertices,
        &mut target.terminal_decoration_indices,
        &row.decorations,
    );
    append_bg_geometry(
        &mut target.terminal_cursor_vertices,
        &mut target.terminal_cursor_indices,
        &row.cursor,
    );
}

pub(super) fn push_terminal_dirty_rect(
    geometry: &mut RenderGeometry,
    snap: &TermSnapshot,
    row: u32,
    layout: &FrameLayout,
    surface_width: u32,
    surface_height: u32,
) {
    let y = snapshot_row_y(row, snap, layout);
    let top = y.max(0.0);
    let bottom = (y + layout.cell_h).min(surface_height as f32);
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

pub(super) fn dirty_rect_clear_geometry<'a>(
    rects: impl Iterator<Item = &'a LayerRect>
) -> (Vec<BgVertex>, Vec<u32>) {
    let (min_rects, _) = rects.size_hint();
    let mut vertices = Vec::with_capacity(min_rects * 4);
    let mut indices = Vec::with_capacity(min_rects * 6);
    for rect in rects {
        push_rect(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            0,
            &mut vertices,
            &mut indices,
        );
    }
    (vertices, indices)
}

#[derive(Default)]
pub(super) struct RenderGeometry {
    pub(super) terminal_dirty_rects: Vec<LayerRect>,
    pub(super) terminal_bg_vertices: Vec<BgVertex>,
    pub(super) terminal_bg_indices: Vec<u32>,
    pub(super) terminal_fg: FgGeometry,
    pub(super) terminal_decoration_vertices: Vec<BgVertex>,
    pub(super) terminal_decoration_indices: Vec<u32>,
    pub(super) terminal_cursor_vertices: Vec<BgVertex>,
    pub(super) terminal_cursor_indices: Vec<u32>,
    pub(super) bg_vertices: Vec<BgVertex>,
    pub(super) bg_indices: Vec<u32>,
    pub(super) fg: FgGeometry,
    pub(super) terminal_overlay_bg_vertices: Vec<BgVertex>,
    pub(super) terminal_overlay_bg_indices: Vec<u32>,
    pub(super) terminal_overlay_fg: FgGeometry,
    pub(super) overlay_bg_vertices: Vec<BgVertex>,
    pub(super) overlay_bg_indices: Vec<u32>,
    pub(super) overlay_fg: FgGeometry,
    pub(super) top_overlay_bg_vertices: Vec<BgVertex>,
    pub(super) top_overlay_bg_indices: Vec<u32>,
    pub(super) top_overlay_fg: FgGeometry,
    pub(super) toast_bg_vertices: Vec<BgVertex>,
    pub(super) toast_bg_indices: Vec<u32>,
    pub(super) toast_fg: FgGeometry,
    pub(super) dialog_bg_vertices: Vec<BgVertex>,
    pub(super) dialog_bg_indices: Vec<u32>,
    pub(super) dialog_fg: FgGeometry,
}

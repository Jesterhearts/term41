use super::BgVertex;
use super::FgQuad;
use super::push_rect;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum WindowOverlayLayer {
    Overlay,
    Top,
    Toast,
    Dialog,
}

impl WindowOverlayLayer {
    pub(super) const COUNT: usize = 4;
    pub(super) const ORDER: [Self; Self::COUNT] =
        [Self::Overlay, Self::Top, Self::Toast, Self::Dialog];
}

#[derive(Clone, Default)]
pub(super) struct BgGeometry {
    pub(super) vertices: Vec<BgVertex>,
    pub(super) indices: Vec<u32>,
}

#[derive(Clone, Default)]
pub(super) struct FgGeometry {
    pub(super) batches: Vec<FgDrawBatch>,
    spare_batches: Vec<FgDrawBatch>,
}

#[derive(Clone)]
pub(super) struct FgDrawBatch {
    pub(super) page_index: usize,
    pub(super) quads: Vec<FgQuad>,
}

impl FgGeometry {
    pub(super) fn clear(&mut self) {
        self.spare_batches.extend(self.batches.drain(..).rev());
    }
}

fn fg_batch_for_page(
    geometry: &mut FgGeometry,
    page_index: usize,
) -> &mut FgDrawBatch {
    // Only adjacent draws can share a batch without changing compositing order.
    if !geometry
        .batches
        .last()
        .is_some_and(|batch| batch.page_index == page_index)
    {
        let mut batch = geometry.spare_batches.pop().unwrap_or_else(|| FgDrawBatch {
            page_index,
            quads: Vec::new(),
        });
        batch.page_index = page_index;
        batch.quads.clear();
        geometry.batches.push(batch);
    }
    geometry.batches.last_mut().unwrap()
}

#[derive(Clone)]
pub(super) struct PageGeometry<V> {
    pub(super) batches: Vec<PageDrawBatch<V>>,
    spare_batches: Vec<PageDrawBatch<V>>,
}

impl<V> Default for PageGeometry<V> {
    fn default() -> Self {
        Self {
            batches: Vec::new(),
            spare_batches: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub(super) struct PageDrawBatch<V> {
    pub(super) page_index: usize,
    pub(super) vertices: Vec<V>,
    pub(super) indices: Vec<u32>,
}

impl<V> PageGeometry<V> {
    pub(super) fn clear(&mut self) {
        self.spare_batches.extend(self.batches.drain(..).rev());
    }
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
        let mut batch = geometry
            .spare_batches
            .pop()
            .unwrap_or_else(|| PageDrawBatch {
                page_index,
                vertices: Vec::new(),
                indices: Vec::new(),
            });
        batch.page_index = page_index;
        batch.vertices.clear();
        batch.indices.clear();
        geometry.batches.push(batch);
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

const FG_FLAG_COLOR: u32 = 1 << 0;
const FG_FLAG_LINEAR: u32 = 1 << 1;

pub(super) fn push_fg_quad(
    geometry: &mut FgGeometry,
    page_index: usize,
    quad: renderer41::text::AtlasQuad,
    color: u32,
    is_color: bool,
    sampling: renderer41::text::GlyphSampling,
) {
    let flags = if is_color { FG_FLAG_COLOR } else { 0 }
        | if sampling == renderer41::text::GlyphSampling::Linear {
            FG_FLAG_LINEAR
        } else {
            0
        };
    let quad_min_x = quad.positions[0][0].min(quad.positions[2][0]);
    let quad_max_x = quad.positions[1][0].max(quad.positions[3][0]);
    let clip_x = quad
        .clip_x
        .unwrap_or([quad_min_x.floor() - 1.0, quad_max_x.ceil() + 1.0]);
    let batch = fg_batch_for_page(geometry, page_index);
    batch.quads.push(FgQuad {
        top_x: [quad.positions[0][0], quad.positions[1][0]],
        bottom_x: [quad.positions[2][0], quad.positions[3][0]],
        y: [quad.positions[0][1], quad.positions[2][1]],
        uv: quad.samples,
        uv_bounds: quad.bounds,
        clip_x,
        color,
        flags,
    });
}

pub(super) struct RowGeometry<'a> {
    pub(super) bg: &'a mut BgGeometry,
    pub(super) decorations: &'a mut BgGeometry,
    pub(super) cursor: &'a mut BgGeometry,
    pub(super) fg: &'a mut FgGeometry,
    bg_start: usize,
    pub(super) retry_glyphs: bool,
}

impl RowGeometry<'_> {
    pub(super) fn last_background_quad(&mut self) -> Option<&mut [BgVertex; 4]> {
        // A row may merge adjacent fills only within its own damage region.
        self.bg.vertices[self.bg_start..].last_chunk_mut()
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct LayerRect {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) w: f32,
    pub(super) h: f32,
}

impl PaneRenderGeometry {
    pub(super) fn begin_row(&mut self) -> RowGeometry<'_> {
        RowGeometry {
            bg_start: self.terminal.bg.vertices.len(),
            bg: &mut self.terminal.bg,
            decorations: &mut self.terminal_decorations,
            cursor: &mut self.terminal_cursor,
            fg: &mut self.terminal.fg,
            retry_glyphs: false,
        }
    }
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

impl BgGeometry {
    pub(super) fn clear(&mut self) {
        self.vertices.clear();
        self.indices.clear();
    }
}

#[derive(Default)]
pub(super) struct PaintLayer {
    pub(super) bg: BgGeometry,
    pub(super) fg: FgGeometry,
}

impl PaintLayer {
    pub(super) fn clear(&mut self) {
        self.bg.clear();
        self.fg.clear();
    }
}

#[derive(Default)]
pub(super) struct PaneRenderGeometry {
    pub(super) terminal_dirty_rects: Vec<LayerRect>,
    pub(super) terminal_decorations: BgGeometry,
    pub(super) terminal_cursor: BgGeometry,
    pub(super) terminal: PaintLayer,
}

impl PaneRenderGeometry {
    pub(super) fn clear(&mut self) {
        self.terminal_dirty_rects.clear();
        self.terminal_decorations.clear();
        self.terminal_cursor.clear();
        self.terminal.clear();
    }
}

#[derive(Default)]
pub(super) struct WindowGeometry {
    pub(super) pane_bg_clears: BgGeometry,
    pub(super) chrome: PaintLayer,
    pub(super) bell: BgGeometry,
    pub(super) pane_dims: BgGeometry,
    pub(super) dragged_tab: PaintLayer,
    pub(super) tab_tooltip: PaintLayer,
    pub(super) dividers: BgGeometry,
    pub(super) overlays: [PaintLayer; WindowOverlayLayer::COUNT],
}

impl WindowGeometry {
    pub(super) fn clear(&mut self) {
        self.pane_bg_clears.clear();
        self.bell.clear();
        self.pane_dims.clear();
        self.dividers.clear();
        for layer in [
            &mut self.chrome,
            &mut self.dragged_tab,
            &mut self.tab_tooltip,
        ]
        .into_iter()
        .chain(self.overlays.iter_mut())
        {
            layer.clear();
        }
    }
}

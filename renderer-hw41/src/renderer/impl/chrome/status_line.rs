use font41::FontSystem;
use renderer41::layout::FrameLayout;
use renderer41::layout::snapshot_row_y_edges;
use renderer41::paint::status_line_border_rects;
use renderer41::paint::status_line_chrome_color;
use renderer41::paint::status_line_marker_glyph;
use renderer41::paint::status_line_marker_rect;
use terminal41::TermSnapshot;

use super::super::geometry::PaintLayer;
use super::super::geometry::push_fg_quad;
use super::super::vertices::pack_color;
use super::super::vertices::push_rect;
use super::GlyphUploader;

pub(in crate::renderer::r#impl) fn render_status_line_chrome(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    surface_w: f32,
    layout: &FrameLayout,
    layer: &mut PaintLayer,
) {
    let Some(row) = snap.status_line_row else {
        return;
    };
    let (y, bottom) = snapshot_row_y_edges(row, snap, layout);
    let border = pack_color(&status_line_chrome_color(snap), 255);
    for (x, y, w, h) in status_line_border_rects(y, bottom, surface_w, layout.cell_h) {
        push_rect(
            x,
            y,
            w,
            h,
            border,
            &mut layer.bg.vertices,
            &mut layer.bg.indices,
        );
    }

    if layout.gutter_px <= 0.0 {
        return;
    }

    let Some(glyph) = status_line_marker_glyph(font_system) else {
        return;
    };
    let [red, green, blue, _] = border.to_be_bytes();
    let Ok(slot) = uploader.atlas.ensure_cached(
        uploader.device,
        uploader.queue,
        font_system,
        font41::GlyphRasterRequest::unscaled(&glyph, [red, green, blue]),
    ) else {
        return;
    };
    let Some(rect) = status_line_marker_rect(layout, y, slot.width(), slot.height()) else {
        return;
    };
    let (u, v) = (slot.x() as f32, slot.y() as f32);
    let bounds = [u, v, u + slot.width() as f32, v + slot.height() as f32];
    push_fg_quad(
        &mut layer.fg,
        slot.page_index,
        renderer41::text::AtlasQuad {
            positions: [
                [rect.left, rect.top],
                [rect.right, rect.top],
                [rect.left, rect.bottom],
                [rect.right, rect.bottom],
            ],
            samples: bounds,
            bounds,
        },
        border,
        slot.is_color,
        renderer41::text::glyph_sampling(glyph.font_id, glyph.glyph_id),
    );
}

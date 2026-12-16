use renderer41::paint::status_line_chrome_color;
use renderer41::paint::status_line_marker_glyph;
use renderer41::paint::status_line_marker_rect;

use super::super::*;

pub(in crate::renderer::r#impl) fn render_status_line_chrome(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    layout: &FrameLayout,
    bg_vertices: &mut Vec<BgVertex>,
    bg_indices: &mut Vec<u32>,
    fg: &mut FgGeometry,
) {
    let Some(row) = snap.status_line_row else {
        return;
    };
    let y = snapshot_row_y(row, snap, layout);
    let border = pack_color(&status_line_chrome_color(snap), 255);
    let left = 0.0;
    let width = renderer.surface_config.width as f32;
    let thickness = renderer41::layout::status_border_thickness(layout.cell_h);
    push_rect(left, y, width, thickness, border, bg_vertices, bg_indices);
    push_rect(
        left,
        y + layout.cell_h - thickness,
        width,
        thickness,
        border,
        bg_vertices,
        bg_indices,
    );
    push_rect(
        left,
        y,
        thickness,
        layout.cell_h,
        border,
        bg_vertices,
        bg_indices,
    );
    push_rect(
        left + width - thickness,
        y,
        thickness,
        layout.cell_h,
        border,
        bg_vertices,
        bg_indices,
    );

    if layout.gutter_px <= 0.0 {
        return;
    }

    let Some(glyph) = status_line_marker_glyph(font_system) else {
        return;
    };
    let [red, green, blue, _] = border.to_be_bytes();
    let Ok(slot) = renderer.glyph_atlas.ensure_cached(
        &renderer.device,
        &renderer.queue,
        font_system,
        font41::GlyphRasterRequest::unscaled(&glyph, [red, green, blue]),
    ) else {
        return;
    };
    let Some(rect) = status_line_marker_rect(layout, y, slot.width(), slot.height()) else {
        return;
    };
    let (u, v) = (slot.x(), slot.y());
    push_fg_quad(
        fg,
        slot.page_index,
        [
            [rect.left, rect.top],
            [rect.right, rect.top],
            [rect.left, rect.bottom],
            [rect.right, rect.bottom],
        ],
        [
            u as f32,
            v as f32,
            (u + slot.width()) as f32,
            (v + slot.height()) as f32,
        ],
        border,
        slot.is_color,
    );
}

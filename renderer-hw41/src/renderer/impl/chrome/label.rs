use super::super::*;

/// Shape a short text string and emit foreground glyph quads at the
/// given position. Used by the tab bar for both tab labels and window
/// control button glyphs.
pub(in crate::renderer::r#impl) fn shape_and_render_label(
    renderer: &mut Renderer,
    font_system: &mut FontSystem,
    text: &str,
    attrs: CellAttrs,
    x: f32,
    y: f32,
    baseline: f32,
    cell_w: f32,
    centered_width: Option<f32>,
    fitted_height: Option<f32>,
    color: u32,
    fg: &mut FgGeometry,
) {
    let shaped = shape_chrome_label(font_system, text, attrs);
    let mut glyphs = Vec::with_capacity(shaped.len());
    let [red, green, blue, _] = color.to_be_bytes();

    for sg in &shaped {
        let slot = match renderer.glyph_atlas.ensure_cached(
            &renderer.device,
            &renderer.queue,
            font_system,
            font41::GlyphRasterRequest {
                synthetic_bold: attrs.contains(CellAttrs::BOLD)
                    && !font_system.font_is_bold(sg.font_index),
                ..font41::GlyphRasterRequest::unscaled(sg, [red, green, blue])
            },
        ) {
            Some(e) => e,
            None => continue,
        };
        if slot.is_empty() {
            continue;
        }

        glyphs.push(LabelGlyph {
            slot,
            col: sg.col,
            x_offset: sg.x_offset,
            y_offset: sg.y_offset,
        });
    }

    let control = centered_width.map(|width| (x, x + width));
    let x = match (centered_width, label_ink_bounds(&glyphs, cell_w)) {
        (Some(width), Some((left, right))) => centered_ink_origin_x(x, width, left, right),
        _ => x,
    };
    let y = match (fitted_height, label_ink_y_bounds(&glyphs, baseline)) {
        (Some(height), Some((top, bottom))) => fitted_ink_origin_y(y, height, top, bottom),
        _ => y,
    };

    for glyph in glyphs {
        let gx = x + glyph.col as f32 * cell_w + glyph.slot.bearing_x as f32 + glyph.x_offset;
        let gx = gx.floor();

        let gy = y + baseline - glyph.slot.bearing_y as f32 - glyph.y_offset;
        let gy = gy.floor();

        let slot = glyph.slot;
        let Some(span) = renderer41::paint::label_glyph_span(gx, slot.width() as f32, control)
        else {
            continue;
        };
        let (u, v) = (slot.x() as f32, slot.y() as f32);
        let bottom = gy + slot.height() as f32;
        super::super::geometry::push_fg_quad(
            fg,
            slot.page_index,
            [
                [span.start, gy],
                [span.end, gy],
                [span.start, bottom],
                [span.end, bottom],
            ],
            [
                u + (span.start - gx),
                v,
                u + (span.end - gx),
                v + slot.height() as f32,
            ],
            color,
            slot.is_color,
        );
    }
}
use renderer41::paint::shape_chrome_label;

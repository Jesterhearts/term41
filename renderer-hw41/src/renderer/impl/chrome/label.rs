use font41::FontSystem;
use font41::attrs::CellAttrs;
use renderer41::paint::chrome_label_origin;
use renderer41::paint::chrome_label_raster_request;
use renderer41::paint::place_chrome_label_glyph;
use renderer41::paint::shape_chrome_label;

use super::super::geometry::FgGeometry;
use super::super::geometry::push_fg_quad;
use super::super::vertices::LabelGlyph;
use super::super::vertices::label_ink_bounds;
use super::super::vertices::label_ink_y_bounds;
use super::GlyphUploader;

/// Shape a short text string and emit foreground glyph quads at the
/// given position. Used by the tab bar for both tab labels and window
/// control button glyphs.
pub(in crate::renderer::r#impl) fn shape_and_render_label(
    uploader: &mut GlyphUploader<'_>,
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
        let Ok(slot) = uploader.atlas.ensure_cached(
            uploader.device,
            uploader.queue,
            font_system,
            chrome_label_raster_request(font_system, sg, attrs, [red, green, blue]),
        ) else {
            continue;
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
    let Some((left, right)) = label_ink_bounds(&glyphs, cell_w) else {
        return;
    };
    let Some((top, bottom)) = label_ink_y_bounds(&glyphs, baseline) else {
        return;
    };
    let origin = chrome_label_origin(
        (x, y),
        centered_width,
        fitted_height,
        [left, top, right, bottom],
    );

    for glyph in glyphs {
        let slot = glyph.slot;
        let gx = glyph.col as f32 * cell_w + slot.bearing_x as f32 + glyph.x_offset;
        let gy = baseline - slot.bearing_y as f32 - glyph.y_offset;
        let Some(placed) =
            place_chrome_label_glyph(origin, (gx, gy), (slot.width(), slot.height()), control)
        else {
            continue;
        };
        let (u, v) = (slot.x() as f32, slot.y() as f32);
        push_fg_quad(
            fg,
            slot.page_index,
            [
                [placed.x.start, placed.y.start],
                [placed.x.end, placed.y.start],
                [placed.x.start, placed.y.end],
                [placed.x.end, placed.y.end],
            ],
            [
                u + placed.sample_x.start,
                v + placed.sample_y.start,
                u + placed.sample_x.end,
                v + placed.sample_y.end,
            ],
            color,
            slot.is_color,
        );
    }
}

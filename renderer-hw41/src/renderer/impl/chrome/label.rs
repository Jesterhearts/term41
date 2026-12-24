use font41::FontSystem;
use renderer41::paint::ChromeGlyphInk;
use renderer41::paint::ChromeLabelSpec;
use renderer41::paint::chrome_label_raster_request;
use renderer41::paint::layout_chrome_label;
use renderer41::paint::shape_chrome_label;

use super::super::geometry::FgGeometry;
use super::super::geometry::push_fg_quad;
use super::GlyphUploader;

/// Shape a short text string and emit foreground glyph quads at the
/// given position. Used by the tab bar for both tab labels and window
/// control button glyphs.
pub(in crate::renderer::r#impl) fn shape_and_render_label(
    uploader: &mut GlyphUploader<'_>,
    font_system: &mut FontSystem,
    text: &str,
    spec: ChromeLabelSpec,
    color: u32,
    fg: &mut FgGeometry,
) {
    let shaped = shape_chrome_label(font_system, text, spec.attrs);
    let cell = (
        font_system.cell_width() as f32,
        font_system.baseline_offset(),
    );
    let mut glyphs = Vec::with_capacity(shaped.len());
    let [red, green, blue, _] = color.to_be_bytes();

    for sg in &shaped {
        let Ok(slot) = uploader.atlas.ensure_cached(
            uploader.device,
            uploader.queue,
            font_system,
            chrome_label_raster_request(font_system, sg, spec.attrs, [red, green, blue]),
        ) else {
            continue;
        };
        if slot.is_empty() {
            continue;
        }

        let ink = ChromeGlyphInk::new(
            sg,
            (slot.bearing_x, slot.bearing_y),
            (slot.width(), slot.height()),
            cell,
        );
        glyphs.push((ink, slot));
    }
    let Some(layout) = layout_chrome_label(spec, glyphs.iter().map(|(ink, _)| ink)) else {
        return;
    };
    for (ink, slot) in glyphs {
        let Some(placed) = layout.place(&ink) else {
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

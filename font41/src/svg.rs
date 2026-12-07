//! Rasterise emoji from the OpenType `SVG ` table via `resvg`.
//!
//! OpenType SVG documents are plain SVG (optionally gzip-compressed) whose
//! coordinate system matches the font's em grid. A single document often
//! carries several glyphs side-by-side in a `<defs>` block and tags each
//! one with `id="glyphN"`; we render only the matching subtree so nearby
//! glyphs don't leak into the cell. When the document contains no such id
//! (common for single-glyph documents) we render the whole tree.

use std::io::Read;
use std::sync::Arc;
use std::sync::Mutex;

use flate2::read::GzDecoder;
use read_fonts::FontRef;
use read_fonts::TableProvider;
use read_fonts::types::GlyphId;
use resvg::tiny_skia::Pixmap;
use resvg::tiny_skia::Transform;
use resvg::usvg;

use super::RasterizedGlyph;

const MAX_SVG_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub(crate) struct SvgCache(Mutex<Option<CachedDocument>>);

struct CachedDocument {
    source: (usize, usize),
    tree: Option<Arc<usvg::Tree>>,
}

/// Rasterise a glyph via the font's SVG table.
pub(crate) fn rasterize_svg(
    font: &FontRef<'_>,
    cache: &SvgCache,
    glyph_id: u16,
    cell_width: u32,
    cell_height: u32,
) -> Option<RasterizedGlyph> {
    let svg = font.svg().ok()?;
    let raw = svg.glyph_data(GlyphId::new(glyph_id as u32))?;
    let source = (raw.as_ptr() as usize, raw.len());
    let tree = {
        let mut cached = cache.0.lock().unwrap();
        if cached.as_ref().is_none_or(|doc| doc.source != source) {
            *cached = Some(CachedDocument {
                source,
                tree: parse_svg(raw).map(Arc::new),
            });
        }
        cached.as_ref()?.tree.clone()?
    };
    let scale = font_scale(font, cell_height);
    let pad = super::rasterize::COLOR_BITMAP_PAD;
    let id = format!("glyph{}", glyph_id);
    match tree.node_by_id(&id) {
        Some(node) => render_node(node, scale, cell_width, cell_height, pad),
        None => render_tree(&tree, scale, cell_width, cell_height, pad),
    }
}

fn parse_svg(raw: &[u8]) -> Option<usvg::Tree> {
    let decompressed = maybe_decompress(raw).or_else(|| {
        log::debug!("Skipping invalid or oversized SVG font document");
        None
    })?;
    let svg_bytes: &[u8] = decompressed.as_deref().unwrap_or(raw);

    let opts = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            // Font SVGs are self-contained. Disallow external references and
            // embedded image decoders, which have their own allocation rules.
            resolve_string: Box::new(|_, _| None),
            resolve_data: Box::new(|_, _, _| None),
        },
        ..usvg::Options::default()
    };
    usvg::Tree::from_data(svg_bytes, &opts).ok()
}

/// Returns the decompressed bytes when the input is gzip, `Some(None)` when
/// the input is a plain SVG (caller uses the original slice), and `None` on
/// a gzip decode failure or a document over the size limit in either form.
fn maybe_decompress(bytes: &[u8]) -> Option<Option<Vec<u8>>> {
    if bytes.len() >= 2 && bytes[0] == 0x1F && bytes[1] == 0x8B {
        let mut out = Vec::new();
        GzDecoder::new(bytes)
            .take((MAX_SVG_BYTES + 1) as u64)
            .read_to_end(&mut out)
            .ok()?;
        (out.len() <= MAX_SVG_BYTES).then_some(Some(out))
    } else {
        (bytes.len() <= MAX_SVG_BYTES).then_some(None)
    }
}

fn render_node(
    node: &usvg::Node,
    scale: f32,
    cell_width: u32,
    cell_height: u32,
    pad: u32,
) -> Option<RasterizedGlyph> {
    // `render_node` translates the node so its bounding box sits at pixmap
    // origin; we choose where in the pixmap that origin lands.
    let bbox = node.abs_layer_bounding_box()?;
    let scale = clamp_scale(scale, bbox.width(), bbox.height(), cell_width, cell_height);
    let (out_w, out_h, x_off, y_off) = layout(
        bbox.width(),
        bbox.height(),
        scale,
        cell_width,
        cell_height,
        pad,
    );

    if out_w.checked_mul(out_h)? > super::rasterize::MAX_GLYPH_PIXELS {
        return None;
    }
    let mut pixmap = Pixmap::new(out_w, out_h)?;
    let transform = Transform::from_translate(x_off, y_off).pre_scale(scale, scale);
    resvg::render_node(node, transform, &mut pixmap.as_mut());

    Some(finish(pixmap, out_w, out_h, pad))
}

fn render_tree(
    tree: &usvg::Tree,
    scale: f32,
    cell_width: u32,
    cell_height: u32,
    pad: u32,
) -> Option<RasterizedGlyph> {
    let size = tree.size();
    let scale = clamp_scale(scale, size.width(), size.height(), cell_width, cell_height);
    let (out_w, out_h, x_off, y_off) = layout(
        size.width(),
        size.height(),
        scale,
        cell_width,
        cell_height,
        pad,
    );

    if out_w.checked_mul(out_h)? > super::rasterize::MAX_GLYPH_PIXELS {
        return None;
    }
    let mut pixmap = Pixmap::new(out_w, out_h)?;
    let transform = Transform::from_translate(x_off, y_off).pre_scale(scale, scale);
    resvg::render(tree, transform, &mut pixmap.as_mut());

    Some(finish(pixmap, out_w, out_h, pad))
}

/// Cap the scale so the rendered content fits within `cell_width x
/// cell_height`, preserving aspect. SVG glyphs reach this code with a scale
/// that just fit vertical line height; for a width=1 cluster (cell_width <
/// cell_height) the content would otherwise overflow into the next cell.
fn clamp_scale(
    scale: f32,
    src_w: f32,
    src_h: f32,
    cell_width: u32,
    cell_height: u32,
) -> f32 {
    let mut scale = scale;
    let scaled_w = src_w * scale;
    let scaled_h = src_h * scale;
    if scaled_w > cell_width as f32 {
        scale *= cell_width as f32 / scaled_w;
    }
    if scaled_h > cell_height as f32 {
        scale *= cell_height as f32 / scaled_h;
    }
    scale
}

/// Pixmap dimensions and the in-pixmap offset that places the scaled content
/// centered inside the cell box (with `pad` of slack on every side). Bitmap
/// stays at `cell_* + 2*pad` so colour glyphs share one consistent layout
/// contract regardless of how much the artwork was shrunk.
fn layout(
    src_w: f32,
    src_h: f32,
    scale: f32,
    cell_width: u32,
    cell_height: u32,
    pad: u32,
) -> (u32, u32, f32, f32) {
    let scaled_w = (src_w * scale).round() as u32;
    let scaled_h = (src_h * scale).round() as u32;
    let out_w = cell_width.saturating_add(2 * pad);
    let out_h = cell_height.saturating_add(2 * pad);
    let x_off = pad as f32 + ((cell_width as f32 - scaled_w as f32) * 0.5).max(0.0);
    let y_off = pad as f32 + ((cell_height as f32 - scaled_h as f32) * 0.5).max(0.0);
    (out_w, out_h, x_off, y_off)
}

fn finish(
    pixmap: Pixmap,
    out_w: u32,
    out_h: u32,
    pad: u32,
) -> RasterizedGlyph {
    RasterizedGlyph {
        bitmap: pixmap.data().to_vec(),
        width: out_w,
        height: out_h,
        bearing_x: -(pad as i32),
        bearing_y: 0,
        is_color: true,
    }
}

/// Derive the SVG-to-pixel scale from the emoji
/// font's horizontal metrics. The OpenType SVG coord system is the font's
/// unit-per-em box, so fitting `ascender + |descender|` units into the cell
/// height lines the glyph up with surrounding text - same policy as the COLR
/// and bitmap paths.
fn font_scale(
    font: &FontRef<'_>,
    cell_height: u32,
) -> f32 {
    let Ok(hhea) = font.hhea() else {
        return 1.0;
    };
    let ascent_units = hhea.ascender().to_i16() as f32;
    let descent_units = -hhea.descender().to_i16() as f32;
    let line_h = (ascent_units + descent_units).max(1.0);
    cell_height as f32 / line_h
}

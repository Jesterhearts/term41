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
use crate::rasterize::ColorRasterSize;
use crate::rasterize::MAX_GLYPH_PIXELS;
use crate::rasterize::color_raster_dimensions;

const MAX_SVG_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub(crate) struct SvgCache(Mutex<Option<CachedDocument>>);

struct CachedDocument {
    source: (usize, usize),
    foreground: [u8; 3],
    tree: Option<Arc<usvg::Tree>>,
}

impl SvgCache {
    fn tree(
        &self,
        raw: &[u8],
        foreground: [u8; 3],
    ) -> Option<Arc<usvg::Tree>> {
        let source = (raw.as_ptr() as usize, raw.len());
        let mut cached = self.0.lock().unwrap();
        if cached
            .as_ref()
            .is_none_or(|doc| doc.source != source || doc.foreground != foreground)
        {
            *cached = Some(CachedDocument {
                source,
                foreground,
                tree: parse_svg(raw, foreground).map(Arc::new),
            });
        }
        cached.as_ref()?.tree.clone()
    }
}

/// Rasterise a glyph via the font's SVG table.
pub(crate) fn rasterize_svg(
    font: &FontRef<'_>,
    cache: &SvgCache,
    glyph_id: u16,
    cell_width: u32,
    cell_height: u32,
    supersample: u32,
    foreground: [u8; 3],
    layout_scale: [f32; 2],
) -> Option<RasterizedGlyph> {
    let svg = font.svg().ok()?;
    let raw = svg.glyph_data(GlyphId::new(glyph_id as u32))?;
    let tree = cache.tree(raw, foreground)?;
    let scale = font_scale(font, cell_height);
    let id = format!("glyph{}", glyph_id);
    render_svg(
        &tree,
        tree.node_by_id(&id),
        scale,
        cell_width,
        cell_height,
        supersample,
        layout_scale,
    )
}

fn parse_svg(
    raw: &[u8],
    [r, g, b]: [u8; 3],
) -> Option<usvg::Tree> {
    let decompressed = maybe_decompress(raw).or_else(|| {
        log::debug!("Skipping invalid or oversized SVG font document");
        None
    })?;
    let svg_bytes: &[u8] = decompressed.as_deref().unwrap_or(raw);

    let mut resolvers = usvg::Resolvers::default();
    // Font SVGs are self-contained. Disallow external references and
    // embedded image decoders, which have their own allocation rules.
    resolvers.image_href.resolve_string = Box::new(|_, _, _| None);
    resolvers.image_href.resolve_data = Box::new(|_, _, _, _| None);
    let options = usvg::Options::default();
    let text = std::str::from_utf8(svg_bytes).ok()?;
    let xml_options = usvg::roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let document = usvg::roxmltree::Document::parse_with_options(text, xml_options).ok()?;
    let root = document.root_element();
    if root.attribute("color").is_some() {
        return usvg::Tree::from_xmltree(&document, &options, &resolvers).ok();
    }

    // A root presentation attribute supplies the inherited default while
    // leaving authored styles and descendant color attributes in control.
    let name_start = root.range().start + 1;
    let name_end = name_start + text[name_start..].find([' ', '\t', '\n', '\r', '/', '>'])?;
    let with_foreground = format!(
        "{} color=\"#{r:02x}{g:02x}{b:02x}\"{}",
        &text[..name_end],
        &text[name_end..]
    );
    usvg::Tree::from_str(&with_foreground, &options, &resolvers).ok()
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

fn render_svg(
    tree: &usvg::Tree,
    node: Option<&usvg::Node>,
    scale: f32,
    cell_width: u32,
    cell_height: u32,
    supersample: u32,
    layout_scale: [f32; 2],
) -> Option<RasterizedGlyph> {
    // `render_node` translates the node so its bounding box starts at the
    // origin. Without a glyph node, fit the entire SVG viewport instead.
    let (src_w, src_h) = match node {
        Some(node) => {
            let bbox = node.abs_layer_bounding_box()?;
            (bbox.width(), bbox.height())
        }
        None => (tree.size().width(), tree.size().height()),
    };
    let scale = clamp_scale(scale, src_w, src_h, cell_width, cell_height);
    let scaled_w = (src_w * scale).round() as u32;
    let scaled_h = (src_h * scale).round() as u32;
    let size = ColorRasterSize::new(
        cell_width,
        cell_height,
        supersample,
        MAX_GLYPH_PIXELS,
        layout_scale,
    )?;
    let (_, _, pad_x, pad_y) = color_raster_dimensions(cell_width, cell_height, layout_scale)?;
    let [layout_x, layout_y] = layout_scale;
    let x_center = ((cell_width as f32 - scaled_w as f32) * 0.5).max(0.0);
    let y_center = ((cell_height as f32 - scaled_h as f32) * 0.5).max(0.0);
    let x_off = pad_x as f32 + x_center * layout_x;
    let y_off = pad_y as f32 + y_center * layout_y;
    let samples = size.samples_per_axis as f32;
    let transform = Transform::from_translate(x_off * samples, y_off * samples)
        .pre_scale(scale * layout_x * samples, scale * layout_y * samples);
    let mut pixmap = Pixmap::new(size.sample_width as u32, size.sample_height as u32)?;
    match node {
        Some(node) => {
            resvg::render_node(node, transform, &mut pixmap.as_mut());
        }
        None => resvg::render(tree, transform, &mut pixmap.as_mut()),
    }

    let pixels = pixmap.data().as_chunks::<4>().0;
    Some(size.finish(|index| pixels[index]))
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
    scale
        .min(cell_width as f32 / src_w)
        .min(cell_height as f32 / src_h)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rasterize::COLOR_BITMAP_PAD;

    #[test]
    fn current_color_follows_foreground_across_cached_renders() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="4">
            <rect width="4" height="4" fill="green"/>
            <rect x="4" width="4" height="4" fill="current&#67;olor"/>
        </svg>"#;
        let cache = SvgCache::default();
        for rgb in [[255, 0, 0], [0, 0, 255], [255, 0, 0]] {
            let tree = cache.tree(svg, rgb).unwrap();
            let glyph = render_svg(&tree, None, 1.0, 8, 4, 1, [1.0; 2]).unwrap();
            let pixel = |x, y| glyph.bitmap.as_chunks::<4>().0[y * glyph.width as usize + x];
            let pad = COLOR_BITMAP_PAD as usize;
            assert_eq!(pixel(pad + 1, pad + 1), [0, 128, 0, 255]);
            assert_eq!(pixel(pad + 5, pad + 1), [rgb[0], rgb[1], rgb[2], 255]);
        }
    }

    #[test]
    fn font_svg_ignores_embedded_images() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">
            <rect id="glyph1" width="8" height="8" fill="red"/>
            <image id="embedded" width="8" height="8"
                href="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='8'%20height='8'%3E%3Crect%20width='8'%20height='8'/%3E%3C/svg%3E"/>
        </svg>"#;
        let tree = parse_svg(svg, [0; 3]).unwrap();
        assert!(tree.node_by_id("glyph1").is_some());
        assert!(tree.node_by_id("embedded").is_none());
    }

    #[test]
    fn scaled_svg_preserves_base_fit_and_resolves_subpixel_detail() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="4">
            <g id="glyph1">
                <rect width="8" height="4" fill="red"/>
                <rect x="1" width="1" height="4" fill="blue"/>
            </g>
        </svg>"#;
        let tree = parse_svg(svg, [0; 3]).unwrap();
        for node in [None, Some(tree.node_by_id("glyph1").unwrap())] {
            let glyph = render_svg(&tree, node, 1.0, 4, 4, 1, [2.0, 3.0]).unwrap();
            assert_eq!((glyph.width, glyph.height), (16, 24));
            let pixel = |x: usize, y: usize| glyph.bitmap.as_chunks::<4>().0[y * 16 + x];
            assert_eq!(pixel(5, 8), [0; 4]);
            assert_eq!(pixel(4, 9), [255, 0, 0, 255]);
            assert_eq!(pixel(5, 9), [0, 0, 255, 255]);
            assert_eq!(pixel(6, 9), [255, 0, 0, 255]);
            assert_eq!(pixel(5, 14), [0, 0, 255, 255]);
            assert_eq!(pixel(5, 15), [0; 4]);
        }
    }

    #[test]
    fn supersampling_preserves_svg_layout_and_premultiplied_color() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">
            <path id="glyph1" d="M0 0 L8 1.7 L3.4 8 Z" fill="red" fill-opacity=".5"/>
        </svg>"#;
        let tree = parse_svg(svg, [0; 3]).unwrap();
        for node in [None, Some(tree.node_by_id("glyph1").unwrap())] {
            let native = render_svg(&tree, node, 1.0, 10, 8, 1, [1.0; 2]).unwrap();
            let sampled = render_svg(&tree, node, 1.0, 10, 8, 4, [1.0; 2]).unwrap();
            assert_eq!(
                (sampled.width, sampled.height),
                (native.width, native.height)
            );
            assert_eq!(
                (sampled.bearing_x, sampled.bearing_y),
                (native.bearing_x, native.bearing_y)
            );
            assert_ne!(sampled.bitmap, native.bitmap);

            let pixel = |x, y| sampled.bitmap.as_chunks::<4>().0[y * sampled.width as usize + x];
            assert_eq!(pixel(0, 0), [0; 4]);
            assert_eq!(pixel(6, 5), [128, 0, 0, 128]);
            assert!(
                sampled
                    .bitmap
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|&[r, g, b, a]| { (1..128).contains(&a) && [r, g, b] == [a, 0, 0] })
            );
        }
    }
}

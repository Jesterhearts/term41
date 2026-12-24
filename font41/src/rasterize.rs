#![allow(clippy::too_many_arguments)]

use log::debug;
use raqote::DrawOptions;
use raqote::DrawTarget;
use raqote::PathBuilder;
use raqote::SolidSource;
use raqote::Source;
use raqote::Transform;
use read_fonts::TableProvider;
use read_fonts::types::GlyphId;

use crate::FontSystem;
use crate::RasterizedGlyph;
use crate::bitmap;
use crate::colr;
use crate::drcs;
use crate::glyph_request::RasterRequest;
use crate::legacy;
use crate::loader::load_font_candidate;
use crate::loader::loaded_font_ref;
use crate::outline::Outline;
use crate::outline::collect_outline;
use crate::svg;

pub(crate) const MAX_GLYPH_PIXELS: u32 = 4 * 1024 * 1024;
pub(crate) const COLOR_BITMAP_PAD: u32 = 2;
pub(crate) const MISSING_FONT_INDEX: usize = usize::MAX - 2;

pub(crate) fn normalize_supersample(supersample: u32) -> u32 {
    supersample.clamp(1, 8)
}

pub(crate) fn rasterize_glyph(
    font_system: &FontSystem,
    request: RasterRequest<'_>,
) -> RasterizedGlyph {
    let synthetic_bold = request.synthetic_bold;
    let mut glyph = rasterize_glyph_bitmap(font_system, request);
    if synthetic_bold && glyph.is_color {
        embolden_color_bitmap(&mut glyph);
    }
    glyph
}

fn rasterize_glyph_bitmap(
    font_system: &FontSystem,
    request: RasterRequest<'_>,
) -> RasterizedGlyph {
    let RasterRequest {
        font_index,
        glyph_id: glyph_index,
        cells_wide,
        drcs,
        foreground,
        synthetic_bold,
        x_scale,
        raster_scale: layout_scale,
    } = request;
    let [layout_x, layout_y] = layout_scale;
    if !layout_scale
        .into_iter()
        .all(|scale| scale.is_finite() && scale > 0.0)
    {
        return empty_glyph();
    }
    if font_index == MISSING_FONT_INDEX {
        return missing_glyph(font_system, layout_scale);
    }
    // Legacy shapes (block elements, braille, sextants, SFLC 1/8 blocks)
    // bypass the font entirely -- they render as cell-filling solid tiles
    // so "pixel art" built from them tiles seamlessly across neighbouring
    // cells. See `legacy` for the full codepoint list.
    if font_index == legacy::FONT_INDEX {
        debug!("rasterizing legacy glyph {glyph_index} for cell span {cells_wide}");
        return legacy::rasterize(
            glyph_index,
            scaled_dimension(font_system.cell_width, layout_x),
            scaled_dimension(font_system.cell_height, layout_y),
            (font_system.ascent.floor() * layout_y).round(),
            font_system.supersample,
        );
    }
    if font_index == drcs::FONT_INDEX {
        if let Some(slot) = crate::glyph::Slot::from_id(glyph_index) {
            return drcs
                .and_then(|ctx| ctx.glyphs.registration(slot))
                .and_then(|glyph| {
                    glyph.rasterize_with_foreground(
                        scaled_dimension(font_system.cell_width.checked_mul(cells_wide)?, layout_x),
                        scaled_dimension(font_system.cell_height, layout_y),
                        (font_system.ascent.floor() * layout_y).round(),
                        foreground,
                    )
                })
                .unwrap_or_else(empty_glyph);
        }
        debug!("rasterizing DRCS glyph {glyph_index} for cell span {cells_wide}");
        return drcs::rasterize(
            glyph_index,
            font_system.cell_width,
            font_system.cell_height,
            font_system.ascent,
            drcs,
        );
    }

    let Some(font_candidate) =
        load_font_candidate(font_index, &font_system.fonts, &font_system.final_font)
    else {
        return empty_glyph();
    };
    let loaded = font_candidate.as_loaded();
    let scale = font_system.font_size / loaded.units_per_em;

    let Ok(font) = loaded_font_ref(loaded) else {
        return empty_glyph();
    };

    // Colour rasterisers receive the cell box scaled to the cluster's visual
    // span. The outline path doesn't read `cell_width` at all -- glyf
    // positioning derives entirely from the glyph's own bounding box and
    // `font_size` -- so it sees no behavioural change when a cluster covers
    // more than one cell.
    let target_w = font_system.cell_width.saturating_mul(cells_wide.max(1));

    if let Some(glyph) = colr::rasterize_colr(
        &font,
        glyph_index,
        target_w,
        font_system.cell_height,
        font_system.supersample,
        foreground,
        layout_scale,
    ) {
        debug!("rasterized COLR glyph {glyph_index} for cell span {cells_wide}");
        return position_color_bitmap(glyph, font_system.ascent, layout_scale);
    }
    if let Some(glyph) = svg::rasterize_svg(
        &font,
        &loaded.svg_cache,
        glyph_index,
        target_w,
        font_system.cell_height,
        font_system.supersample,
        foreground,
        layout_scale,
    ) {
        debug!("rasterized SVG glyph {glyph_index} for cell span {cells_wide}");
        return position_color_bitmap(glyph, font_system.ascent, layout_scale);
    }
    if let Some(glyph) = bitmap::rasterize_sbix(
        &font,
        glyph_index,
        target_w,
        font_system.cell_height,
        layout_scale,
    ) {
        debug!("rasterized sbix glyph {glyph_index} for cell span {cells_wide}");
        return position_color_bitmap(glyph, font_system.ascent, layout_scale);
    }
    if let Some(glyph) = bitmap::rasterize_cbdt(
        &font,
        glyph_index,
        target_w,
        font_system.cell_height,
        layout_scale,
    ) {
        debug!("rasterized CBDT glyph {glyph_index} for cell span {cells_wide}");
        return position_color_bitmap(glyph, font_system.ascent, layout_scale);
    }

    let loca = match font.loca(None) {
        Ok(l) => l,
        Err(_) => return empty_glyph(),
    };
    let glyf = match font.glyf() {
        Ok(g) => g,
        Err(_) => return empty_glyph(),
    };

    let gid = GlyphId::new(glyph_index as u32);
    let Some(outline) = loca
        .get_glyf(gid, &glyf)
        .ok()
        .flatten()
        .and_then(|glyph| collect_outline(glyph, &loca, &glyf))
    else {
        return empty_glyph();
    };
    rasterize_outline(
        &outline,
        scale,
        font_system.supersample,
        synthetic_bold,
        x_scale,
        layout_scale,
    )
}

fn scaled_dimension(
    base: u32,
    scale: f32,
) -> u32 {
    (base as f32 * scale).ceil() as u32
}

fn missing_glyph(
    font_system: &FontSystem,
    [scale_x, scale_y]: [f32; 2],
) -> RasterizedGlyph {
    let base_width = (font_system.cell_width / 2).max(1);
    let base_height = (font_system.cell_height / 2).max(1);
    let width = scaled_dimension(base_width, scale_x);
    let height = scaled_dimension(base_height, scale_y);
    let Some(area) = width
        .checked_mul(height)
        .filter(|&area| area <= MAX_GLYPH_PIXELS)
    else {
        return empty_glyph();
    };
    let mut pixels = Vec::with_capacity((area * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let border = x == 0 || y == 0 || x + 1 == width || y + 1 == height;
            pixels.extend_from_slice(&[0, 0, 0, if border { 255 } else { 0 }]);
        }
    }
    RasterizedGlyph {
        bitmap: pixels,
        width,
        height,
        bearing_x: (((font_system.cell_width - base_width) / 2) as f32 * scale_x).round() as i32,
        bearing_y: ((font_system.ascent.round()
            - ((font_system.cell_height - base_height) / 2) as f32)
            * scale_y)
            .round() as i32,
        is_color: false,
    }
}

pub(crate) fn has_standalone_color_glyph(
    font: &read_fonts::FontRef<'_>,
    glyph_index: u16,
) -> bool {
    let glyph = GlyphId::new(glyph_index.into());
    colr::has_color_glyph(font, glyph)
        || font
            .svg()
            .ok()
            .and_then(|svg| svg.glyph_data(glyph))
            .is_some()
        || bitmap::has_png_bitmap(font, glyph)
}

fn position_color_bitmap(
    mut glyph: RasterizedGlyph,
    ascent: f32,
    [scale_x, scale_y]: [f32; 2],
) -> RasterizedGlyph {
    // The color glyph paths draw within a cell box with equal padding on
    // each edge. Align that box to the terminal baseline, which can differ
    // from the emoji font's own ascent.
    glyph.bearing_x = -(scaled_dimension(COLOR_BITMAP_PAD, scale_x) as i32);
    glyph.bearing_y = (ascent.floor() * scale_y).round() as i32
        + scaled_dimension(COLOR_BITMAP_PAD, scale_y) as i32;
    glyph
}

pub(crate) fn color_raster_dimensions(
    cell_width: u32,
    cell_height: u32,
    [scale_x, scale_y]: [f32; 2],
) -> Option<(u32, u32, u32, u32)> {
    let pad_x = scaled_dimension(COLOR_BITMAP_PAD, scale_x);
    let pad_y = scaled_dimension(COLOR_BITMAP_PAD, scale_y);
    let width = scaled_dimension(cell_width, scale_x).checked_add(pad_x.checked_mul(2)?)?;
    let height = scaled_dimension(cell_height, scale_y).checked_add(pad_y.checked_mul(2)?)?;
    Some((width, height, pad_x, pad_y))
}

pub(crate) struct ColorRasterSize {
    width: i32,
    height: i32,
    pub(crate) sample_width: i32,
    pub(crate) sample_height: i32,
    pub(crate) samples_per_axis: i32,
}

impl ColorRasterSize {
    pub(crate) fn new(
        cell_width: u32,
        cell_height: u32,
        supersample: u32,
        pixel_limit: u32,
        layout_scale: [f32; 2],
    ) -> Option<Self> {
        let (width, height, _, _) = color_raster_dimensions(cell_width, cell_height, layout_scale)?;
        let width = i32::try_from(width).ok()?;
        let height = i32::try_from(height).ok()?;
        let (sample_width, sample_height, samples_per_axis) =
            supersampled_dimensions(width, height, supersample, pixel_limit)?;
        Some(Self {
            width,
            height,
            sample_width,
            sample_height,
            samples_per_axis,
        })
    }

    pub(crate) fn finish(
        &self,
        sample_rgba: impl Fn(usize) -> [u8; 4],
    ) -> RasterizedGlyph {
        let width = self.width as usize;
        let height = self.height as usize;
        let stride = self.sample_width as usize;
        let samples = self.samples_per_axis as usize;
        let area = (samples * samples) as u32;
        let mut bitmap = Vec::with_capacity(width * height * 4);
        // Average premultiplied channels together so transparent samples do
        // not introduce a fringe when the glyph is composited over text.
        for y in 0..height {
            for x in 0..width {
                let mut sums = [0; 4];
                for dy in 0..samples {
                    let row_start = (y * samples + dy) * stride + x * samples;
                    for dx in 0..samples {
                        for (sum, channel) in sums.iter_mut().zip(sample_rgba(row_start + dx)) {
                            *sum += u32::from(channel);
                        }
                    }
                }
                bitmap.extend(sums.map(|sum| ((sum + area / 2) / area) as u8));
            }
        }

        RasterizedGlyph {
            bitmap,
            width: self.width as u32,
            height: self.height as u32,
            bearing_x: -(COLOR_BITMAP_PAD as i32),
            bearing_y: 0,
            is_color: true,
        }
    }
}

pub(crate) fn outline_glyph_bounds(
    font: &read_fonts::FontRef<'_>,
    glyph_id: u16,
    scale: f32,
) -> Option<[f32; 4]> {
    let loca = font.loca(None).ok()?;
    let glyf = font.glyf().ok()?;
    let glyph = loca.get_glyf(GlyphId::new(glyph_id as u32), &glyf).ok()??;

    collect_outline(glyph, &loca, &glyf)?.bounds(scale)
}

pub(crate) fn outline_raster_x_bounds(
    font: &read_fonts::FontRef<'_>,
    glyph_id: u16,
    scale: f32,
    x_scale: f32,
    supersample: u32,
) -> Option<(f32, f32)> {
    let [left, _, right, _] = outline_glyph_bounds(font, glyph_id, scale)?;
    // The path starts inside the bitmap padding, and stem darkening can
    // extend it further at sharp corners.
    let inset = OUTLINE_INSET_SS_PX / supersample as f32;
    let darkening = 2.0 * STEM_DARKEN_SS_PX / supersample as f32;
    Some((
        ((left + inset - darkening) * x_scale).floor(),
        ((right + inset + darkening) * x_scale).ceil(),
    ))
}

pub(crate) fn fit_outline_x(
    left: f32,
    right: f32,
    capacity: f32,
) -> (f32, f32) {
    let inset = OUTLINE_INSET_SS_PX;
    let darkening = 2.0 * (STEM_DARKEN_SS_PX + SYNTHETIC_BOLD_PX);
    let margin = if capacity > 1.0 { 1.0 } else { 0.0 };
    let scale = (capacity - margin) / (right - left + 2.0 * darkening);
    (scale, margin + (darkening - inset - left) * scale)
}

pub(crate) fn empty_glyph() -> RasterizedGlyph {
    RasterizedGlyph {
        bitmap: vec![],
        width: 0,
        height: 0,
        bearing_x: 0,
        bearing_y: 0,
        is_color: false,
    }
}

fn rasterize_outline(
    outline: &Outline,
    scale: f32,
    supersample: u32,
    synthetic_bold: bool,
    x_scale: f32,
    [layout_x, layout_y]: [f32; 2],
) -> RasterizedGlyph {
    let scale_x = scale * layout_x;
    let scale_y = scale * layout_y;
    let Some([left, bottom, right, top]) = outline.bounds(1.0) else {
        return empty_glyph();
    };
    // Extra padding keeps expanded contours away from the bitmap edges.
    // Shift the bearings with the padding so the glyph stays on its baseline.
    let (padding, extra_darkening) = if synthetic_bold {
        (1.0, SYNTHETIC_BOLD_PX)
    } else {
        (0.0, 0.0)
    };
    let x_min = (left * scale_x * x_scale).floor() - padding;
    let y_max = (top * scale_y).ceil() + padding;
    let width = (((right * scale_x * x_scale).ceil() + padding - x_min) as i32).saturating_add(2);
    let height = ((y_max - (bottom * scale_y).floor() + padding) as i32).saturating_add(2);

    let Some((ss_w, ss_h, ss)) =
        supersampled_dimensions(width, height, supersample, MAX_GLYPH_PIXELS)
    else {
        return empty_glyph();
    };

    // Rasterize at supersampled resolution then downsample.
    let ss_scale_x = scale_x * ss as f32;
    let ss_scale_y = scale_y * ss as f32;
    let darkening = STEM_DARKEN_SS_PX + extra_darkening * ss as f32;
    let x_origin = if x_scale == 1.0 {
        x_min * ss as f32
    } else {
        0.0
    };
    let y_origin = y_max * ss as f32;
    let mut builder = PathBuilder::new();
    for contour in outline.contours() {
        let points = contour.iter().map(|point| {
            let x = point.position.x * ss_scale_x - x_origin + OUTLINE_INSET_SS_PX;
            let y = y_origin - point.position.y * ss_scale_y + OUTLINE_INSET_SS_PX;
            (x, y, point.on_curve)
        });
        append_contour(&mut builder, points, darkening);
    }
    let mut path = builder.finish();
    if x_scale != 1.0 {
        path = path.transform(&Transform::new(
            x_scale,
            0.0,
            0.0,
            1.0,
            -x_min * ss as f32,
            0.0,
        ));
    }
    let mut dt = DrawTarget::new(ss_w, ss_h);
    dt.fill(
        &path,
        &Source::Solid(SolidSource::from_unpremultiplied_argb(255, 255, 255, 255)),
        &DrawOptions::default(),
    );

    RasterizedGlyph {
        bitmap: downsample_alpha(dt.get_data(), ss_w, ss_h, width, height, ss),
        width: width as u32,
        height: height as u32,
        bearing_x: x_min as i32,
        bearing_y: y_max as i32,
        is_color: false,
    }
}

pub(crate) fn supersampled_dimensions(
    width: i32,
    height: i32,
    supersample: u32,
    pixel_limit: u32,
) -> Option<(i32, i32, i32)> {
    debug_assert!((1..=8).contains(&supersample));
    let cell_pixels = width.checked_mul(height)?;
    if width <= 0 || height <= 0 || cell_pixels > pixel_limit as i32 {
        return None;
    }
    // Reduce supersampling before dropping a glyph that fits at native size.
    let sample_budget = pixel_limit as i32 / cell_pixels;
    let ss = (supersample as i32).min(sample_budget.isqrt());
    Some((width * ss, height * ss, ss))
}

/// Box-filter downsample a supersampled raqote alpha buffer into an RGBA8
/// bitmap whose colour channels are zero. Each output pixel averages the
/// `ss x ss` block of source pixels that map to it, giving the glyph
/// `ss^2` levels of sub-pixel coverage -- noticeably smoother stems and
/// curves than the binary on/off coverage at 1x.
///
/// `pixels` is the raqote `DrawTarget::get_data()` buffer -- premultiplied
/// ARGB in platform byte order, `ss_w x ss_h` pixels. Output is
/// `out_w x out_h` RGBA8 with `rgb = 0`.
fn downsample_alpha(
    pixels: &[u32],
    ss_w: i32,
    ss_h: i32,
    out_w: i32,
    out_h: i32,
    ss: i32,
) -> Vec<u8> {
    let pixels_u8: Vec<u8> = pixels.iter().flat_map(|&p| p.to_le_bytes()).collect();
    downsample_alpha_u8(&pixels_u8, ss_w, ss_h, out_w, out_h, ss)
}

pub(crate) fn downsample_alpha_u8(
    pixels: &[u8],
    ss_w: i32,
    ss_h: i32,
    out_w: i32,
    out_h: i32,
    ss: i32,
) -> Vec<u8> {
    let mut bitmap = vec![0u8; (out_w * out_h * 4) as usize];
    let area = (ss * ss) as u32;
    for y in 0..out_h {
        for x in 0..out_w {
            let mut alpha_sum = 0u32;
            for dy in 0..ss {
                for dx in 0..ss {
                    let sx = x * ss + dx;
                    let sy = y * ss + dy;
                    if sx < ss_w && sy < ss_h {
                        let idx = (sy * ss_w + sx) as usize * 4;
                        alpha_sum += pixels[idx + 3] as u32;
                    }
                }
            }
            let idx = (y * out_w + x) as usize * 4;
            bitmap[idx + 3] = (alpha_sum / area) as u8;
        }
    }
    bitmap
}

/// Stem darkening amount in supersample pixels. Each contour point is moved
/// outward along its vertex normal by this amount, uniformly thickening
/// stems. 0.4 supersample px = 0.2 display pixels at SUPERSAMPLE=2.
const STEM_DARKEN_SS_PX: f32 = 0.4;
const OUTLINE_INSET_SS_PX: f32 = 1.0;
const SYNTHETIC_BOLD_PX: f32 = 0.45;

/// Keep the existing one-pixel horizontal dilation for color glyphs.
fn embolden_color_bitmap(glyph: &mut RasterizedGlyph) {
    let stride = glyph.width as usize * 4;
    if stride == 0 {
        return;
    }
    let original = glyph.bitmap.clone();
    for (row, src) in glyph
        .bitmap
        .chunks_exact_mut(stride)
        .zip(original.chunks_exact(stride))
    {
        for (i, channel) in row.iter_mut().enumerate() {
            let left = i.checked_sub(4).map_or(0, |left| src[left]);
            let right = src.get(i + 4).copied().unwrap_or(0);
            *channel = src[i].max(left).max(right);
        }
    }
}

/// Move each point in a closed contour outward along its vertex normal by
/// `amount` pixels. Outer contours expand; inner contours (holes) shrink --
/// both actions increase the filled area, thickening stems uniformly.
///
/// The vertex normal at each point is the average of the two adjacent edge
/// normals, normalised. At sharp corners (where the averaged normal is very
/// short), the offset is capped at `2 * amount` to prevent miter spikes.
fn embolden_contour(
    points: &mut [(f32, f32, bool)],
    amount: f32,
) {
    let n = points.len();
    if n < 3 || amount <= 0.0 {
        return;
    }

    let max_offset = 2.0 * amount;

    let offsets: Vec<(f32, f32)> = (0..n)
        .map(|i| {
            let prev = if i == 0 { n - 1 } else { i - 1 };
            let next = (i + 1) % n;

            let (px, py, _) = points[prev];
            let (cx, cy, _) = points[i];
            let (nx, ny, _) = points[next];

            let (e1x, e1y) = (cx - px, cy - py);
            let (e2x, e2y) = (nx - cx, ny - cy);

            let len1 = (e1x * e1x + e1y * e1y).sqrt().max(1e-6);
            let len2 = (e2x * e2x + e2y * e2y).sqrt().max(1e-6);
            // The rasterizer flips the Y axis before constructing the path.
            // This puts the unfilled side on the right of each outline edge.
            let (n1x, n1y) = (e1y / len1, -e1x / len1);
            let (n2x, n2y) = (e2y / len2, -e2x / len2);

            let (ax, ay) = (n1x + n2x, n1y + n2y);
            let alen = (ax * ax + ay * ay).sqrt().max(1e-6);
            // TrueType outer and inner contours wind in opposite directions.
            // The same directed normal expands the fill on both boundaries.
            let offset = (amount / alen).min(max_offset);
            (ax * offset, ay * offset)
        })
        .collect();

    for (i, &(dx, dy)) in offsets.iter().enumerate() {
        points[i].0 += dx;
        points[i].1 += dy;
    }
}

#[cfg(test)]
#[test]
fn emboldening_grows_outer_outline_and_shrinks_hole() {
    let mut outer = [
        (0., 0., true),
        (10., 0., true),
        (10., 10., true),
        (0., 10., true),
    ];
    let mut hole = [
        (3., 3., true),
        (3., 7., true),
        (7., 7., true),
        (7., 3., true),
    ];
    embolden_contour(&mut outer, 0.4);
    embolden_contour(&mut hole, 0.4);
    assert!(outer[0].0 < 0. && outer[0].1 < 0.);
    assert!(outer[2].0 > 10. && outer[2].1 > 10.);
    assert!(hole[0].0 > 3. && hole[0].1 > 3.);
    assert!(hole[2].0 < 7. && hole[2].1 < 7.);
}

#[cfg(test)]
#[test]
fn zero_supersampling_matches_one_for_fractional_text() {
    let mut zero = FontSystem::embedded(18.0, 0);
    let one = FontSystem::embedded(18.0, 1);
    assert!(zero.raster_context() == one.raster_context());
    let glyphs = zero.shape_row(&[smol_str::SmolStr::new("M")], &[crate::CellAttrs::empty()]);
    let glyph = &glyphs[0];
    let bounds = zero.outline_x_bounds(glyph).unwrap();
    assert!(bounds.0.is_finite() && bounds.1.is_finite());
    assert_eq!(Some(bounds), one.outline_x_bounds(glyph));

    let rasterize = |fonts: &FontSystem| {
        fonts.rasterize_styled_glyph_with_scale(
            glyph.font_index,
            glyph.glyph_id,
            u32::from(glyph.cells_wide),
            None,
            [0; 3],
            false,
            glyph.x_scale,
            [0.5, 0.5],
        )
    };
    let zero = rasterize(&zero);
    let one = rasterize(&one);
    assert!(zero.ink_rows().is_some());
    assert_eq!((zero.width, zero.height), (one.width, one.height));
    assert_eq!(
        (zero.bearing_x, zero.bearing_y),
        (one.bearing_x, one.bearing_y)
    );
    assert_eq!(zero.bitmap, one.bitmap);
}

#[cfg(test)]
#[test]
fn scaled_outline_matches_rasterizing_at_the_target_font_size() {
    let font = read_fonts::FontRef::new(crate::FAIRFAX_HD).unwrap();
    let loca = font.loca(None).unwrap();
    let glyf = font.glyf().unwrap();
    let id = GlyphId::new(crate::charmap::charmap_lookup(&font, 'O'));
    let outline =
        collect_outline(loca.get_glyf(id, &glyf).unwrap().unwrap(), &loca, &glyf).unwrap();
    let scale = 16.0 / f32::from(font.head().unwrap().units_per_em());
    for (samples, bold, fit) in [(1, false, 1.0), (4, true, 0.75)] {
        let scaled = rasterize_outline(&outline, scale, samples, bold, fit, [4.0; 2]);
        let native = rasterize_outline(&outline, scale * 4.0, samples, bold, fit, [1.0; 2]);
        assert_eq!((scaled.width, scaled.height), (native.width, native.height));
        assert_eq!(scaled.bearing_x, native.bearing_x);
        assert_eq!(scaled.bearing_y, native.bearing_y);
        assert!(scaled.bitmap == native.bitmap);
    }
}

#[cfg(test)]
#[test]
fn truetype_synthetic_bold_thickens_a_glyph_with_a_hole() {
    let font = read_fonts::FontRef::new(crate::FAIRFAX_HD).unwrap();
    let loca = font.loca(None).unwrap();
    let glyf = font.glyf().unwrap();
    let id = GlyphId::new(crate::charmap::charmap_lookup(&font, 'O'));
    let outline =
        collect_outline(loca.get_glyf(id, &glyf).unwrap().unwrap(), &loca, &glyf).unwrap();
    let scale = 19.0 / f32::from(font.head().unwrap().units_per_em());
    let ink = |bold| {
        rasterize_outline(&outline, scale, 4, bold, 1.0, [1.0, 1.0])
            .bitmap
            .into_iter()
            .map(u64::from)
            .sum::<u64>()
    };
    assert!(ink(true) > ink(false));
}

pub(crate) fn append_contour(
    pb: &mut PathBuilder,
    points: impl IntoIterator<Item = (f32, f32, bool)>,
    embolden: f32,
) {
    let mut expanded: Vec<(f32, f32, bool)> = Vec::new();
    for (px, py, on_curve) in points {
        if !on_curve && let Some(&(lx, ly, false)) = expanded.last() {
            expanded.push(((lx + px) / 2.0, (ly + py) / 2.0, true));
        }
        expanded.push((px, py, on_curve));
    }

    if expanded.is_empty() {
        return;
    }

    let (fx, fy, first_on) = expanded[0];
    let (lx, ly, last_on) = *expanded.last().unwrap();
    if !last_on && !first_on {
        expanded.push(((lx + fx) / 2.0, (ly + fy) / 2.0, true));
    }

    embolden_contour(&mut expanded, embolden);

    let start_idx = expanded.iter().position(|p| p.2).unwrap_or(0);
    let n = expanded.len();
    let (sx, sy, _) = expanded[start_idx];
    pb.move_to(sx, sy);

    let mut i = 1;
    while i < n {
        let idx = (start_idx + i) % n;
        let (px, py, on_curve) = expanded[idx];
        if on_curve {
            pb.line_to(px, py);
            i += 1;
        } else {
            let next_idx = (start_idx + i + 1) % n;
            let (nx, ny, _) = expanded[next_idx];
            pb.quad_to(px, py, nx, ny);
            i += 2;
        }
    }
    pb.close();
}

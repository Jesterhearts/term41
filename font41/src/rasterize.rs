#![allow(clippy::too_many_arguments)]

use log::debug;
use read_fonts::TableProvider;
use read_fonts::types::GlyphId;
use resvg::tiny_skia::FillRule;
use resvg::tiny_skia::Paint;
use resvg::tiny_skia::Pixmap;
use resvg::tiny_skia::Transform;

use crate::DisplayMetrics;
use crate::FontId;
use crate::FontSnapshot;
use crate::GlyphRasterRequest;
use crate::RasterizedGlyph;
use crate::bitmap;
use crate::colr;
use crate::drcs;
use crate::legacy;
use crate::loader::load_font_candidate;
use crate::loader::loaded_font_ref;
use crate::outline::Outline;
use crate::outline::OutlineSource;
use crate::outline::outline_raster_path;
use crate::svg;

pub(crate) const MAX_GLYPH_PIXELS: u32 = 4 * 1024 * 1024;
pub(crate) const COLOR_BITMAP_PAD: u32 = 2;

pub(crate) fn normalize_supersample(supersample: u32) -> u32 {
    supersample.clamp(1, 8)
}

pub(crate) fn rasterize_glyph(
    snapshot: &FontSnapshot,
    display: &DisplayMetrics,
    request: GlyphRasterRequest<'_>,
) -> RasterizedGlyph {
    let synthetic_bold = request.synthetic_bold;
    let mut glyph = rasterize_glyph_bitmap(snapshot, display, request);
    if synthetic_bold && glyph.is_color {
        embolden_color_bitmap(&mut glyph);
    }
    glyph
}

fn rasterize_glyph_bitmap(
    snapshot: &FontSnapshot,
    display: &DisplayMetrics,
    request: GlyphRasterRequest<'_>,
) -> RasterizedGlyph {
    let GlyphRasterRequest {
        font_id,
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
        return RasterizedGlyph::empty();
    }
    let cells_wide = u32::from(cells_wide);
    let candidate = match font_id {
        FontId::Missing => return missing_glyph(display, layout_scale),
        FontId::CellGraphic => {
            return legacy::rasterize(
                glyph_index,
                scaled_dimension(display.cell_width, layout_x),
                scaled_dimension(display.cell_height, layout_y),
                (display.ascent.floor() * layout_y).round(),
                display.supersample,
            );
        }
        FontId::Drcs => {
            return drcs::rasterize(
                glyph_index,
                display.cell_width,
                display.cell_height,
                display.ascent,
                drcs,
            );
        }
        FontId::Glossary => {
            return drcs
                .and_then(|ctx| crate::glyph::lookup(ctx.glyphs, glyph_index))
                .and_then(|glyph| {
                    glyph.rasterize_with_foreground(
                        scaled_dimension(display.cell_width.checked_mul(cells_wide)?, layout_x),
                        scaled_dimension(display.cell_height, layout_y),
                        (display.ascent.floor() * layout_y).round(),
                        foreground,
                    )
                })
                .unwrap_or_else(RasterizedGlyph::empty);
        }
        FontId::Face(_) | FontId::EmbeddedFallback => {
            load_font_candidate(font_id, &snapshot.fonts, &snapshot.final_font)
        }
    };
    let Some(font_candidate) = candidate else {
        return RasterizedGlyph::empty();
    };
    let loaded = font_candidate.as_loaded();
    let scale = display.font_size / loaded.units_per_em;

    let Ok(font) = loaded_font_ref(loaded) else {
        return RasterizedGlyph::empty();
    };

    // Colour rasterisers receive the cell box scaled to the cluster's visual
    // span. The outline path doesn't read `cell_width` at all -- glyf
    // positioning derives entirely from the glyph's own bounding box and
    // `font_size` -- so it sees no behavioural change when a cluster covers
    // more than one cell.
    let target_w = display.cell_width.saturating_mul(cells_wide.max(1));

    if let Some(glyph) = colr::rasterize_colr_with_model(
        &font,
        Some(&loaded.shaping_font),
        glyph_index,
        target_w,
        display.cell_height,
        display.supersample,
        foreground,
        layout_scale,
        display.ascent,
    ) {
        debug!("rasterized COLR glyph {glyph_index} for cell span {cells_wide}");
        return glyph;
    }
    if let Some(glyph) = svg::rasterize_svg(
        &font,
        &loaded.svg_cache,
        glyph_index,
        target_w,
        display.cell_height,
        display.supersample,
        foreground,
        layout_scale,
        display.ascent,
    ) {
        debug!("rasterized SVG glyph {glyph_index} for cell span {cells_wide}");
        return glyph;
    }
    if let Some(glyph) = bitmap::rasterize_sbix(
        &font,
        glyph_index,
        target_w,
        display.cell_height,
        layout_scale,
        display.ascent,
    ) {
        debug!("rasterized sbix glyph {glyph_index} for cell span {cells_wide}");
        return glyph;
    }
    if let Some(glyph) = bitmap::rasterize_cbdt(
        &font,
        glyph_index,
        target_w,
        display.cell_height,
        layout_scale,
        display.ascent,
    ) {
        debug!("rasterized CBDT glyph {glyph_index} for cell span {cells_wide}");
        return glyph;
    }

    let Some(outline) = OutlineSource::from_loaded(&loaded.shaping_font, &font)
        .and_then(|outlines| outlines.collect_outline(glyph_index))
    else {
        return RasterizedGlyph::empty();
    };
    rasterize_outline(
        &outline,
        scale,
        display.supersample,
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
    display: &DisplayMetrics,
    [scale_x, scale_y]: [f32; 2],
) -> RasterizedGlyph {
    let base_width = (display.cell_width / 2).max(1);
    let base_height = (display.cell_height / 2).max(1);
    let width = scaled_dimension(base_width, scale_x);
    let height = scaled_dimension(base_height, scale_y);
    let Some(area) = width
        .checked_mul(height)
        .filter(|&area| area <= MAX_GLYPH_PIXELS)
    else {
        return RasterizedGlyph::empty();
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
        bearing_x: (((display.cell_width - base_width) / 2) as f32 * scale_x).round() as i32,
        bearing_y: ((display.ascent.round() - ((display.cell_height - base_height) / 2) as f32)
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

pub(crate) fn hhea_vertical_metrics(font: &read_fonts::FontRef<'_>) -> Option<(f32, f32)> {
    let hhea = font.hhea().ok()?;
    let ascent = f32::from(hhea.ascender().to_i16());
    let descent = -f32::from(hhea.descender().to_i16());
    Some((ascent, (ascent + descent).max(1.0)))
}

pub(crate) fn centered_color_origin(
    cell: [u32; 2],
    ink: [f32; 2],
    layout_scale: [f32; 2],
    size: &ColorRasterSize,
) -> [f32; 2] {
    std::array::from_fn(|axis| {
        let offset = ((cell[axis] as f32 - ink[axis]) * 0.5).max(0.0);
        [size.pad_x, size.pad_y][axis] as f32 + offset * layout_scale[axis]
    })
}

pub(crate) struct ColorRasterSize {
    width: i32,
    height: i32,
    pad_x: i32,
    pad_y: i32,
    bearing_y: i32,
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
        ascent: f32,
    ) -> Option<Self> {
        let [scale_x, scale_y] = layout_scale;
        let pad_x = i32::try_from(scaled_dimension(COLOR_BITMAP_PAD, scale_x)).ok()?;
        let pad_y = i32::try_from(scaled_dimension(COLOR_BITMAP_PAD, scale_y)).ok()?;
        let width = i32::try_from(scaled_dimension(cell_width, scale_x))
            .ok()?
            .checked_add(pad_x.checked_mul(2)?)?;
        let height = i32::try_from(scaled_dimension(cell_height, scale_y))
            .ok()?
            .checked_add(pad_y.checked_mul(2)?)?;
        // Align the padded cell box to the terminal baseline.
        let bearing_y = ((ascent.floor() * scale_y).round() as i32).saturating_add(pad_y);
        let (sample_width, sample_height, samples_per_axis) =
            supersampled_dimensions(width, height, supersample, pixel_limit)?;
        Some(Self {
            width,
            height,
            pad_x,
            pad_y,
            bearing_y,
            sample_width,
            sample_height,
            samples_per_axis,
        })
    }

    pub(crate) fn finish(
        self,
        pixmap: Pixmap,
    ) -> RasterizedGlyph {
        debug_assert_eq!(pixmap.width(), self.sample_width as u32);
        debug_assert_eq!(pixmap.height(), self.sample_height as u32);
        let bitmap = if self.samples_per_axis == 1 {
            pixmap.take()
        } else {
            self.downsample(pixmap.data().as_chunks::<4>().0)
        };
        RasterizedGlyph {
            bitmap,
            width: self.width as u32,
            height: self.height as u32,
            bearing_x: -self.pad_x,
            bearing_y: self.bearing_y,
            is_color: true,
        }
    }

    fn downsample(
        &self,
        pixels: &[[u8; 4]],
    ) -> Vec<u8> {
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
                        for (sum, channel) in sums.iter_mut().zip(pixels[row_start + dx]) {
                            *sum += u32::from(channel);
                        }
                    }
                }
                bitmap.extend(sums.map(|sum| ((sum + area / 2) / area) as u8));
            }
        }

        bitmap
    }
}

pub(crate) fn outline_glyph_bounds(
    model: Option<&harfrust::Font>,
    font: &read_fonts::FontRef<'_>,
    glyph_id: u16,
    scale: f32,
) -> Option<[f32; 4]> {
    let outlines = match model {
        Some(model) => OutlineSource::from_loaded(model, font)?,
        None => OutlineSource::from_font_ref(font)?,
    };
    outlines.collect_outline(glyph_id)?.bounds(scale)
}

pub(crate) fn outline_raster_x_bounds(
    model: Option<&harfrust::Font>,
    font: &read_fonts::FontRef<'_>,
    glyph_id: u16,
    scale: f32,
    x_scale: f32,
) -> Option<(f32, f32)> {
    let [left, _, right, _] = outline_glyph_bounds(model, font, glyph_id, scale)?;
    // Stem darkening can extend sharp corners by up to twice the normal offset.
    let darkening = 2.0 * STEM_DARKEN_PX;
    Some((
        ((left - darkening) * x_scale).floor(),
        ((right + darkening) * x_scale).ceil(),
    ))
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
        return RasterizedGlyph::empty();
    };
    let darkening_px = STEM_DARKEN_PX
        + if synthetic_bold {
            SYNTHETIC_BOLD_PX
        } else {
            0.0
        };
    // Mitered corners can extend up to twice the normal offset. Pad every side
    // in display pixels and shift bearings to keep the glyph aligned.
    let padding_y = (2.0 * darkening_px).ceil();
    let padding_x = (2.0 * darkening_px * x_scale.max(1.0)).ceil();
    let x_min = (left * scale_x * x_scale).floor() - padding_x;
    let x_max = (right * scale_x * x_scale).ceil() + padding_x;
    let y_min = (bottom * scale_y).floor() - padding_y;
    let y_max = (top * scale_y).ceil() + padding_y;
    if ![x_min, x_max, y_min, y_max].into_iter().all(f32::is_finite) {
        return RasterizedGlyph::empty();
    }
    let width = (x_max - x_min) as i32;
    let height = (y_max - y_min) as i32;

    let Some((ss_w, ss_h, ss)) =
        supersampled_dimensions(width, height, supersample, MAX_GLYPH_PIXELS)
    else {
        return RasterizedGlyph::empty();
    };

    // Rasterize at supersampled resolution then downsample.
    let ss_scale_x = scale_x * ss as f32;
    let ss_scale_y = scale_y * ss as f32;
    let darkening = darkening_px * ss as f32;
    let x_origin = if x_scale == 1.0 {
        x_min * ss as f32
    } else {
        0.0
    };
    let y_origin = y_max * ss as f32;
    let Some(path) = outline_raster_path(
        outline, ss_scale_x, ss_scale_y, x_origin, y_origin, darkening,
    ) else {
        return RasterizedGlyph::empty();
    };
    let transform = if x_scale == 1.0 {
        Transform::identity()
    } else {
        Transform::from_row(x_scale, 0.0, 0.0, 1.0, -x_min * ss as f32, 0.0)
    };
    let Some(mut pixmap) = Pixmap::new(ss_w as u32, ss_h as u32) else {
        return RasterizedGlyph::empty();
    };
    pixmap.fill_path(&path, &Paint::default(), FillRule::Winding, transform, None);
    let pixels = pixmap.pixels();
    RasterizedGlyph {
        bitmap: downsample_alpha_to_rgba(ss_w, ss_h, width, height, ss, |idx| pixels[idx].alpha()),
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

/// Average each `ss x ss` block of source alpha into one RGBA8 pixel.
/// The output RGB channels stay zero so the renderer can tint the glyph.
pub(crate) fn downsample_alpha_to_rgba(
    ss_w: i32,
    ss_h: i32,
    out_w: i32,
    out_h: i32,
    ss: i32,
    sample_alpha: impl Fn(usize) -> u8,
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
                        let idx = (sy * ss_w + sx) as usize;
                        alpha_sum += u32::from(sample_alpha(idx));
                    }
                }
            }
            let idx = (y * out_w + x) as usize * 4;
            bitmap[idx + 3] = (alpha_sum / area) as u8;
        }
    }
    bitmap
}

/// Stem darkening amount in display pixels. Each contour point is moved
/// outward along its vertex normal by this amount, uniformly thickening
/// stems regardless of supersampling level.
const STEM_DARKEN_PX: f32 = 0.2;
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

#[cfg(test)]
#[test]
fn zero_supersampling_matches_one_for_fractional_text() {
    use crate::FontSystem;

    let mut zero = FontSystem::embedded(18.0, 0);
    let one = FontSystem::embedded(18.0, 1);
    assert!(zero.raster_context() == one.raster_context());
    let glyphs = zero.shape_row(&[smol_str::SmolStr::new("M")], &[crate::CellAttrs::empty()]);
    let glyph = &glyphs[0];
    let bounds = zero.outline_x_bounds(glyph).unwrap();
    assert!(bounds.0.is_finite() && bounds.1.is_finite());
    assert_eq!(Some(bounds), one.outline_x_bounds(glyph));

    let rasterize = |fonts: &FontSystem| {
        GlyphRasterRequest {
            raster_scale: [0.5, 0.5],
            ..GlyphRasterRequest::unscaled(glyph, [0; 3])
        }
        .rasterize(fonts)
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
    let id = GlyphId::new(crate::charmap::charmap_lookup(&font, 'O'));
    let outline = OutlineSource::from_font_ref(&font)
        .unwrap()
        .collect_outline(id.to_u32() as u16)
        .unwrap();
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
    let id = GlyphId::new(crate::charmap::charmap_lookup(&font, 'O'));
    let outline = OutlineSource::from_font_ref(&font)
        .unwrap()
        .collect_outline(id.to_u32() as u16)
        .unwrap();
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

#[cfg(test)]
#[test]
fn stem_darkening_and_bounds_stay_consistent_across_supersampling() {
    let font = read_fonts::FontRef::new(crate::FAIRFAX_HD).unwrap();
    let id = GlyphId::new(crate::charmap::charmap_lookup(&font, 'H'));
    let outline = OutlineSource::from_font_ref(&font)
        .unwrap()
        .collect_outline(id.to_u32() as u16)
        .unwrap();
    let scale = 18.0 / f32::from(font.head().unwrap().units_per_em());

    // Exact path geometry in display pixels must be invariant across all
    // supersampling factors.
    let base_path = outline_raster_path(&outline, scale, scale, 0.0, 0.0, STEM_DARKEN_PX).unwrap();
    let base_bounds = base_path.bounds();
    for ss in [2, 4, 8] {
        let factor = ss as f32;
        let ss_path = outline_raster_path(
            &outline,
            scale * factor,
            scale * factor,
            0.0,
            0.0,
            STEM_DARKEN_PX * factor,
        )
        .unwrap();
        let bounds = ss_path.bounds();
        assert!((bounds.left() / factor - base_bounds.left()).abs() < 1e-4);
        assert!((bounds.top() / factor - base_bounds.top()).abs() < 1e-4);
        assert!((bounds.right() / factor - base_bounds.right()).abs() < 1e-4);
        assert!((bounds.bottom() / factor - base_bounds.bottom()).abs() < 1e-4);
    }

    let scale_large = 36.0 / f32::from(font.head().unwrap().units_per_em());
    let rasters: Vec<_> = [1, 2, 4, 8]
        .map(|ss| rasterize_outline(&outline, scale_large, ss, false, 1.0, [1.0; 2]))
        .into_iter()
        .collect();
    for raster in &rasters[1..] {
        assert_eq!(
            (raster.width, raster.height),
            (rasters[0].width, rasters[0].height)
        );
        assert_eq!(
            (raster.bearing_x, raster.bearing_y),
            (rasters[0].bearing_x, rasters[0].bearing_y)
        );
    }
    let ink = |raster: &RasterizedGlyph| -> f64 {
        raster
            .bitmap
            .iter()
            .skip(3)
            .step_by(4)
            .map(|&a| f64::from(a))
            .sum()
    };
    let ink_2 = ink(&rasters[1]);
    let ink_4 = ink(&rasters[2]);
    let ink_8 = ink(&rasters[3]);
    assert!(
        (ink_2 - ink_8).abs() / ink_8 < 0.04,
        "ss=2 ink {ink_2} vs ss=8 ink {ink_8}"
    );
    assert!(
        (ink_4 - ink_8).abs() / ink_8 < 0.04,
        "ss=4 ink {ink_4} vs ss=8 ink {ink_8}"
    );

    let bounds = outline_raster_x_bounds(None, &font, id.to_u32() as u16, scale, 1.0).unwrap();
    let one = crate::FontSystem::embedded(18.0, 1);
    let mut eight = crate::FontSystem::embedded(18.0, 8);
    let glyph = eight
        .shape_row(&[smol_str::SmolStr::new("H")], &[crate::CellAttrs::empty()])
        .remove(0);
    assert_eq!(one.outline_x_bounds(&glyph), eight.outline_x_bounds(&glyph));
    assert_eq!(one.outline_x_bounds(&glyph), Some(bounds));
}

#[cfg(test)]
#[test]
fn cff_and_cff2_outlines_rasterize_bound_and_embolden_with_holes() {
    use std::sync::Arc;

    use crate::FontSystem;
    use crate::attrs::CellAttrs;
    use crate::families::FamilyVariants;
    use crate::loader::FontSet;
    use crate::loader::LazyFontFace;
    use crate::outline::tests::build_cff1_table;
    use crate::outline::tests::build_cff2_table;
    use crate::outline::tests::cff_square_with_hole_charstring;
    use crate::outline::tests::cff2_cubic_blend_charstring;
    use crate::outline::tests::sfnt_from_mixed_with_outline;

    let cff1_sfnt = sfnt_from_mixed_with_outline(
        *b"CFF ",
        build_cff1_table(&[
            vec![14],
            cff_square_with_hole_charstring(false),
            vec![14],
            vec![14],
        ]),
    );
    let cff2_sfnt = sfnt_from_mixed_with_outline(
        *b"CFF2",
        build_cff2_table(&[
            Vec::new(),
            cff2_cubic_blend_charstring(),
            Vec::new(),
            Vec::new(),
        ]),
    );

    for sfnt in [cff1_sfnt, cff2_sfnt] {
        let mut fonts = FontSystem::embedded(20.0, 4);
        fonts.discovery.pending_fonts = None;
        fonts.snapshot.fonts = Arc::new(FontSet {
            faces: vec![Arc::new(LazyFontFace::new(
                fontdb::Source::Binary(Arc::new(sfnt)),
                0,
                false,
                false,
                false,
            ))],
            families: vec![FamilyVariants {
                regular: FontId::Face(0),
                bold: None,
                italic: None,
                bold_italic: None,
            }],
            ..Default::default()
        });
        let glyphs = fonts.shape_row(&[smol_str::SmolStr::new("A")], &[CellAttrs::empty()]);
        assert_eq!(glyphs.len(), 1);
        let glyph = &glyphs[0];
        assert_eq!(glyph.font_id, FontId::Face(0));

        let (left, right) = fonts.outline_x_bounds(glyph).unwrap();
        assert!(left < right);

        let regular = GlyphRasterRequest::unscaled(glyph, [0; 3]).rasterize(&fonts);
        let bold = GlyphRasterRequest {
            synthetic_bold: true,
            ..GlyphRasterRequest::unscaled(glyph, [0; 3])
        }
        .rasterize(&fonts);
        assert!(!regular.is_color);
        assert!(regular.ink_rows().is_some());
        let ink = |g: &RasterizedGlyph| -> u64 {
            g.bitmap
                .iter()
                .skip(3)
                .step_by(4)
                .map(|&a| u64::from(a))
                .sum()
        };
        assert!(ink(&bold) > ink(&regular));
    }
}

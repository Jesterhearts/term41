//! COLR paint-graph rasterisation using tiny-skia.
//!
//! COLRv0 glyphs are simple ordered layer lists. COLRv1 glyphs are paint
//! graphs; we walk those graphs for a single base glyph, compose accumulated
//! transforms eagerly onto path and gradient coordinates, and fill into a
//! pixel-space pixmap. Variation paint nodes render their
//! default-instance values; this keeps variable COLR fonts visible even
//! though term41 does not thread variation coordinates through font41 yet.

#![allow(clippy::too_many_arguments)]

use std::ops::ControlFlow;

use read_fonts::FontRef;
use read_fonts::TableProvider;
use read_fonts::tables::colr::CompositeMode;
use read_fonts::tables::colr::Extend;
use read_fonts::tables::colr::Paint;
use read_fonts::tables::cpal::ColorRecord;
use read_fonts::types::GlyphId;
use resvg::tiny_skia::BlendMode;
use resvg::tiny_skia::FillRule;
use resvg::tiny_skia::Mask;
use resvg::tiny_skia::Paint as SkiaPaint;
use resvg::tiny_skia::Path;
use resvg::tiny_skia::PathBuilder;
use resvg::tiny_skia::Pixmap;
use resvg::tiny_skia::PixmapPaint;
use resvg::tiny_skia::Point;
use resvg::tiny_skia::Rect;
use resvg::tiny_skia::Transform;

use super::RasterizedGlyph;
use crate::color_math::ColrStop;
use crate::color_math::apply_alpha;
use crate::color_raster::composite_gradient;
use crate::colr_math::Gradient;
use crate::colr_math::palette_records;
use crate::colr_math::record_rgba;
use crate::colr_walk::ColorLineKind;
use crate::colr_walk::ColrPaintSink;
use crate::colr_walk::ColrWalker;
use crate::colr_walk::DEFAULT_MAX_DEPTH;
use crate::colr_walk::DEFAULT_MAX_PAINTS;
use crate::colr_walk::WalkLimits;
use crate::colr_walk::walk_colr_v1_base;
use crate::outline::OutlineSource;
use crate::outline::has_outlines;
use crate::outline::map_point;
use crate::outline::outline_path;
use crate::rasterize::ColorRasterSize;
use crate::rasterize::centered_color_origin;
use crate::rasterize::hhea_vertical_metrics;

const MAX_COLR_PIXELS: u32 = 1024 * 1024;
const FONT_WALK_LIMITS: WalkLimits = WalkLimits {
    max_depth: DEFAULT_MAX_DEPTH,
    max_paints: DEFAULT_MAX_PAINTS,
    allow_variations: true,
    allow_empty_layers: true,
    abort_on_invalid: false,
};

pub(crate) fn has_color_glyph(
    font: &FontRef<'_>,
    glyph: GlyphId,
) -> bool {
    font.colr().is_ok_and(|colr| {
        (colr.v1_base_glyph(glyph).is_some() || colr.v0_base_glyph(glyph).is_some())
            && has_outlines(font)
            && font
                .cpal()
                .ok()
                .and_then(|cpal| palette_records(&cpal))
                .is_some()
    })
}

/// Rasterise a glyph via the font's COLR table. Returns `None` if the font
/// has no COLR table, no base-glyph record for this id, or the outline tables
/// needed for layer/`PaintGlyph` resolution are missing.
///
/// Scaling and baseline use the color font's own metrics so glyphs fit
/// the cell and align with surrounding text regardless of the primary font.
#[cfg_attr(not(test), expect(dead_code))]
pub fn rasterize_colr(
    font: &FontRef<'_>,
    glyph_id: u16,
    cell_width: u32,
    cell_height: u32,
    supersample: u32,
    foreground: [u8; 3],
    layout_scale: [f32; 2],
    ascent: f32,
) -> Option<RasterizedGlyph> {
    rasterize_colr_with_model(
        font,
        None,
        glyph_id,
        cell_width,
        cell_height,
        supersample,
        foreground,
        layout_scale,
        ascent,
    )
}

pub(crate) fn rasterize_colr_with_model(
    font: &FontRef<'_>,
    model: Option<&harfrust::Font>,
    glyph_id: u16,
    cell_width: u32,
    cell_height: u32,
    supersample: u32,
    foreground: [u8; 3],
    layout_scale: [f32; 2],
    ascent: f32,
) -> Option<RasterizedGlyph> {
    let colr = font.colr().ok()?;
    let glyph = GlyphId::new(glyph_id.into());
    let has_v1 = colr.v1_base_glyph(glyph).is_some();
    let layers = if !has_v1 {
        Some(colr.v0_base_glyph(glyph)?)
    } else {
        None
    };
    let outlines = match model {
        Some(model) => OutlineSource::from_loaded(model, font)?,
        None => OutlineSource::from_font_ref(font)?,
    };
    let [red, green, blue] = foreground;
    let palette = ColrPalette {
        entries: palette_records(&font.cpal().ok()?)?,
        foreground: [red, green, blue, 255],
    };
    let layout = colr_layout(
        font,
        cell_width,
        cell_height,
        supersample,
        layout_scale,
        ascent,
    )?;
    let mut painter = Painter {
        palette,
        outlines,
        pixmap: Pixmap::new(
            layout.size.sample_width as u32,
            layout.size.sample_height as u32,
        )?,
        transform: layout.base_transform,
        layout_scale,
        current_path: None,
        outer_paths: Vec::new(),
    };
    if has_v1 {
        let _ = walk_colr_v1_base(&colr, glyph, FONT_WALK_LIMITS, &mut painter);
    } else if let Some(layers) = layers {
        for index in layers {
            if let Some((layer, palette_index)) = colr.v0_layer(index) {
                painter.paint_colr_v0_layer(layer.to_u16(), palette_index);
            }
        }
    }
    Some(layout.size.finish(painter.pixmap))
}

struct ColrLayout {
    size: ColorRasterSize,
    base_transform: Transform,
}

fn colr_layout(
    font: &FontRef<'_>,
    cell_width: u32,
    cell_height: u32,
    supersample: u32,
    layout_scale: [f32; 2],
    ascent: f32,
) -> Option<ColrLayout> {
    // Emoji font's own horizontal metrics. We fit the emoji's natural line
    // height (ascent + |descent|) to `cell_height`, and additionally cap the
    // scale so the rendered ink fits `cell_width`. `ascent_units` is the
    // closer proxy for visual ink extent than `line_height_units` - most
    // emoji occupy the above-baseline region and the descender area stays
    // empty - so width/height centering uses the ascent box rather than the
    // em box.
    let (ascent_units, line_height_units) = hhea_vertical_metrics(font)?;
    let scale_h = cell_height as f32 / line_height_units;
    let scale_w = cell_width as f32 / ascent_units.max(1.0);
    let scale = scale_h.min(scale_w);
    // COLR composites can allocate several render targets per glyph.
    let size = ColorRasterSize::new(
        cell_width,
        cell_height,
        supersample,
        MAX_COLR_PIXELS,
        layout_scale,
        ascent,
    )?;

    // Base transform: font units (y-up) -> pixel coords (y-down). Center the
    // approximate ink box (ascent-sized, square) inside the cell. The em
    // box would leave an unused descender strip that biases the glyph
    // upward; the ascent box is a better fit for where the ink actually is.
    let ink_box = ascent_units * scale;
    let [layout_x, layout_y] = layout_scale;
    let [x_origin, y_top] =
        centered_color_origin([cell_width, cell_height], [ink_box; 2], layout_scale, &size);
    let y_origin = y_top + ink_box * layout_y;
    let samples = size.samples_per_axis as f32;
    let base_transform = Transform::from_translate(x_origin * samples, y_origin * samples)
        .pre_scale(scale * layout_x * samples, -scale * layout_y * samples);
    Some(ColrLayout {
        size,
        base_transform,
    })
}

fn clip_box_path(
    [left, bottom, right, top]: [i16; 4],
    transform: Transform,
) -> Option<Path> {
    PathBuilder::from_rect(Rect::from_ltrb(
        left as f32,
        bottom as f32,
        right as f32,
        top as f32,
    )?)
    .transform(transform)
}

struct Painter<'a> {
    palette: ColrPalette<'a>,
    outlines: OutlineSource<'a>,
    pixmap: Pixmap,
    transform: Transform,
    layout_scale: [f32; 2],
    /// Base clip box or the current `PaintGlyph` outline.
    current_path: Option<Path>,
    outer_paths: Vec<Path>,
}

impl<'a> ColrPaintSink<'a> for Painter<'_> {
    fn solid(
        &mut self,
        palette_index: u16,
        alpha: f32,
    ) -> ControlFlow<()> {
        let rgba = apply_alpha(palette_color(&self.palette, palette_index), alpha);
        self.fill_current_solid(rgba);
        ControlFlow::Continue(())
    }

    fn linear_gradient(
        &mut self,
        points: [[f32; 2]; 3],
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()> {
        if let Some(path) = self.current_path.clone() {
            let stops = convert_color_stops(&line, &self.palette);
            self.fill_linear_gradient(&path, stops, line.extend(), points);
        }
        ControlFlow::Continue(())
    }

    fn radial_gradient(
        &mut self,
        start: [f32; 3],
        end: [f32; 3],
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()> {
        if let Some(path) = self.current_path.clone()
            && let Some(inverse) = self.transform.invert()
        {
            let stops = convert_color_stops(&line, &self.palette);
            let gradient = Gradient::Radial { start, end };
            self.fill_gradient(&path, &stops, line.extend(), &gradient, inverse);
        }
        ControlFlow::Continue(())
    }

    fn sweep_gradient(
        &mut self,
        gradient: Gradient,
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()> {
        if let Some(path) = self.current_path.clone()
            && let Some(inverse) = self.transform.invert()
        {
            let stops = convert_color_stops(&line, &self.palette);
            self.fill_gradient(&path, &stops, line.extend(), &gradient, inverse);
        }
        ControlFlow::Continue(())
    }

    fn glyph(
        &mut self,
        glyph_id: u32,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()> {
        // The outline renderer uses 16-bit glyph IDs. Skip larger IDs rather
        // than truncating them and drawing an unrelated glyph.
        let Ok(glyph_id) = u16::try_from(glyph_id) else {
            return ControlFlow::Continue(());
        };
        let Some(path) = self.extract_outline(glyph_id) else {
            return ControlFlow::Continue(());
        };
        self.paint_in_path(path, |painter| walker.walk_paint(child, painter))
    }

    fn colr_glyph(
        &mut self,
        clip_box: Option<[i16; 4]>,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()> {
        if let Some(path) = clip_box.and_then(|bounds| clip_box_path(bounds, self.transform)) {
            self.paint_in_path(path, |painter| walker.walk_paint(child, painter))
        } else {
            walker.walk_paint(child, self)
        }
    }

    fn transform(
        &mut self,
        local: Transform,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()> {
        let parent = self.transform;
        self.transform = parent.pre_concat(local);
        let result = walker.walk_paint(child, self);
        self.transform = parent;
        result
    }

    fn composite(
        &mut self,
        backdrop: Paint<'a>,
        source: Paint<'a>,
        mode: CompositeMode,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()> {
        self.paint_composite(backdrop, source, mode, walker);
        ControlFlow::Continue(())
    }
}

impl Painter<'_> {
    fn paint_in_path(
        &mut self,
        path: Path,
        draw: impl FnOnce(&mut Self) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let nested = self.current_path.is_some();
        if let Some(parent) = self.current_path.replace(path) {
            self.outer_paths.push(parent);
        }
        let result = draw(self);
        self.current_path = if nested { self.outer_paths.pop() } else { None };
        result
    }

    fn paint_colr_v0_layer(
        &mut self,
        glyph_id: u16,
        palette_index: u16,
    ) {
        let Some(path) = self.extract_outline(glyph_id) else {
            return;
        };
        self.fill_solid(&path, palette_color(&self.palette, palette_index));
    }

    fn fill_solid(
        &mut self,
        path: &Path,
        rgba: [u8; 4],
    ) {
        let mut paint = SkiaPaint::default();
        let [r, g, b, a] = rgba;
        paint.set_color_rgba8(r, g, b, a);
        let mask = path_mask(&self.pixmap, self.outer_paths.iter());
        self.pixmap.fill_path(
            path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            mask.as_ref(),
        );
    }

    fn fill_current_solid(
        &mut self,
        rgba: [u8; 4],
    ) {
        // A composite can use an unbounded source and a glyph-shaped mask.
        let path = self.current_path.clone().unwrap_or_else(|| {
            PathBuilder::from_rect(
                Rect::from_xywh(
                    0.,
                    0.,
                    self.pixmap.width() as f32,
                    self.pixmap.height() as f32,
                )
                .expect("pixmap has positive dimensions"),
            )
        });
        self.fill_solid(&path, rgba);
    }

    fn fill_linear_gradient(
        &mut self,
        path: &Path,
        stops: Vec<ColrStop>,
        extend: Extend,
        points: [[f32; 2]; 3],
    ) {
        let [layout_x, layout_y] = self.layout_scale;
        let unstretch = if layout_x == layout_y {
            Transform::identity()
        } else {
            Transform::from_scale(layout_x.recip(), layout_y.recip())
        };
        // Project in device space before applying the terminal's stretch.
        let tfm = self.transform.post_concat(unstretch);
        let points = points.map(|[x, y]| {
            let point = map_point(tfm, Point::from_xy(x, y));
            [point.x, point.y]
        });
        if let Some(gradient) = Gradient::linear(points, true) {
            self.fill_gradient(path, &stops, extend, &gradient, unstretch);
        }
    }

    fn fill_gradient(
        &mut self,
        path: &Path,
        stops: &[ColrStop],
        extend: Extend,
        gradient: &Gradient,
        to_gradient: Transform,
    ) {
        let Some(first) = stops.first() else {
            return;
        };
        if matches!(extend, Extend::Repeat | Extend::Reflect)
            && (matches!(gradient, Gradient::Sweep { span: 0., .. })
                || stops.len() > 1 && stops.last().unwrap().position == first.position)
        {
            return;
        }
        let Some(mask) = path_mask(&self.pixmap, std::iter::once(path).chain(&self.outer_paths))
        else {
            return;
        };
        composite_gradient(
            self.pixmap.data_mut(),
            &mask,
            gradient,
            to_gradient,
            stops,
            extend,
        );
    }

    fn paint_composite<'a>(
        &mut self,
        backdrop: Paint<'a>,
        source: Paint<'a>,
        mode: CompositeMode,
        walker: &mut ColrWalker<'_, 'a>,
    ) {
        let Some(mut composed) = self.paint_to_layer(backdrop, walker) else {
            return;
        };
        let Some(source) = self.paint_to_layer(source, walker) else {
            return;
        };
        composed.draw_pixmap(
            0,
            0,
            source.as_ref(),
            &PixmapPaint {
                blend_mode: composite_blend_mode(mode),
                ..Default::default()
            },
            Transform::identity(),
            None,
        );

        let mask = path_mask(
            &self.pixmap,
            self.outer_paths.iter().chain(&self.current_path),
        );
        self.pixmap.draw_pixmap(
            0,
            0,
            composed.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            mask.as_ref(),
        );
    }

    fn paint_to_layer<'a>(
        &mut self,
        paint: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> Option<Pixmap> {
        let layer = Pixmap::new(self.pixmap.width(), self.pixmap.height())?;
        let parent = std::mem::replace(&mut self.pixmap, layer);
        let _ = walker.walk_paint(paint, self);
        Some(std::mem::replace(&mut self.pixmap, parent))
    }

    fn extract_outline(
        &self,
        glyph_id: u16,
    ) -> Option<Path> {
        let outline = self.outlines.collect_outline(glyph_id)?;
        outline_path(&outline, self.transform)
    }
}

fn path_mask<'a>(
    pixmap: &Pixmap,
    paths: impl IntoIterator<Item = &'a Path>,
) -> Option<Mask> {
    let mut paths = paths.into_iter();
    let first = paths.next()?;
    let mut mask = Mask::new(pixmap.width(), pixmap.height())?;
    mask.fill_path(first, FillRule::Winding, true, Transform::identity());
    for path in paths {
        mask.intersect_path(path, FillRule::Winding, true, Transform::identity());
    }
    Some(mask)
}

struct ColrPalette<'a> {
    entries: &'a [ColorRecord],
    foreground: [u8; 4],
}

fn palette_color(
    palette: &ColrPalette<'_>,
    index: u16,
) -> [u8; 4] {
    if index == 0xFFFF {
        return palette.foreground;
    }
    palette
        .entries
        .get(index as usize)
        .map_or([0, 0, 0, 0xFF], record_rgba)
}

fn convert_color_stops(
    line: &ColorLineKind<'_>,
    palette: &ColrPalette<'_>,
) -> Vec<ColrStop> {
    let mut stops = Vec::with_capacity(line.actual_stops());
    let _ = line.try_for_each_stop(|stop| {
        stops.push(ColrStop {
            position: stop.offset,
            rgba: apply_alpha(palette_color(palette, stop.palette_index), stop.alpha),
        });
        ControlFlow::Continue(())
    });
    // Equal positions form sharp transitions, so preserve their table order.
    stops.sort_by(|left, right| left.position.total_cmp(&right.position));
    stops
}

fn composite_blend_mode(mode: CompositeMode) -> BlendMode {
    match mode {
        CompositeMode::Clear => BlendMode::Clear,
        CompositeMode::Src => BlendMode::Source,
        CompositeMode::Dest => BlendMode::Destination,
        CompositeMode::SrcOver => BlendMode::SourceOver,
        CompositeMode::DestOver => BlendMode::DestinationOver,
        CompositeMode::SrcIn => BlendMode::SourceIn,
        CompositeMode::DestIn => BlendMode::DestinationIn,
        CompositeMode::SrcOut => BlendMode::SourceOut,
        CompositeMode::DestOut => BlendMode::DestinationOut,
        CompositeMode::SrcAtop => BlendMode::SourceAtop,
        CompositeMode::DestAtop => BlendMode::DestinationAtop,
        CompositeMode::Xor => BlendMode::Xor,
        CompositeMode::Plus => BlendMode::Plus,
        CompositeMode::Screen => BlendMode::Screen,
        CompositeMode::Overlay => BlendMode::Overlay,
        CompositeMode::Darken => BlendMode::Darken,
        CompositeMode::Lighten => BlendMode::Lighten,
        CompositeMode::ColorDodge => BlendMode::ColorDodge,
        CompositeMode::ColorBurn => BlendMode::ColorBurn,
        CompositeMode::HardLight => BlendMode::HardLight,
        CompositeMode::SoftLight => BlendMode::SoftLight,
        CompositeMode::Difference => BlendMode::Difference,
        CompositeMode::Exclusion => BlendMode::Exclusion,
        CompositeMode::Multiply => BlendMode::Multiply,
        CompositeMode::HslHue => BlendMode::Hue,
        CompositeMode::HslSaturation => BlendMode::Saturation,
        CompositeMode::HslColor => BlendMode::Color,
        CompositeMode::HslLuminosity => BlendMode::Luminosity,
        CompositeMode::Unknown => BlendMode::SourceOver,
    }
}

#[cfg(test)]
mod tests {
    use read_fonts::FontData;
    use read_fonts::FontRead;
    use read_fonts::tables::colr::ColorLine;
    use read_fonts::tables::colr::VarColorLine;

    use super::*;
    use crate::colr_walk::walk_colr_v1;

    fn color_record([red, green, blue, alpha]: [u8; 4]) -> ColorRecord {
        ColorRecord {
            red,
            green,
            blue,
            alpha,
        }
    }

    #[test]
    fn foreground_changes_only_the_foreground_palette_index() {
        let entries = [color_record([10, 20, 30, 255])];
        for foreground in [[25, 125, 225, 255], [225, 125, 25, 255]] {
            let palette = ColrPalette {
                entries: &entries,
                foreground,
            };
            assert_eq!(palette_color(&palette, 0xFFFF), foreground);
            assert_eq!(palette_color(&palette, 0), record_rgba(&entries[0]));
        }
    }

    #[test]
    fn nested_transforms_restore_the_parent_before_painting_siblings() {
        let font = FontRef::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")).unwrap();
        let colr = font.colr().unwrap();
        let mut painter = Painter {
            palette: ColrPalette {
                entries: &[[255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]].map(color_record),
                foreground: [0; 4],
            },
            outlines: OutlineSource::from_font_ref(&font).unwrap(),
            pixmap: Pixmap::new(64, 32).unwrap(),
            transform: Transform::from_scale(0.04, 0.04),
            layout_scale: [1.0; 2],
            current_path: None,
            outer_paths: Vec::new(),
        };
        let layered = [
            14, 0, 0, 8, 0x03, 0x20, 0, 0, // Translate by (800, 0).
            32, 0, 0, 31, 3, 0, 0, 8, // Composite source over backdrop.
            17, 0, 0, 12, 0x20, 0, 0x20, 0, 0xff, 0xff, 0xff, 0xff, // VarScale by 0.5.
            10, 0, 0, 6, 0, 3, // Backdrop: outline of glyph 3.
            2, 0, 0, 0x40, 0, // Opaque red.
            10, 0, 0, 6, 0, 3, // Source: same outline, without the nested scale.
            2, 0, 1, 0x40, 0, // Opaque blue.
        ];
        let untransformed = [
            10, 0, 0, 6, 0, 3, // Same outline, without either transform.
            2, 0, 2, 0x40, 0, // Opaque green.
        ];
        let _ = walk_colr_v1(
            &colr,
            Paint::read(FontData::new(&layered)).unwrap(),
            FONT_WALK_LIMITS,
            &mut painter,
        );
        let _ = walk_colr_v1(
            &colr,
            Paint::read(FontData::new(&untransformed)).unwrap(),
            FONT_WALK_LIMITS,
            &mut painter,
        );

        for (index, &pixel) in painter.pixmap.data().as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (index % 64, index / 64);
            let expected = if (38..60).contains(&x) && (8..30).contains(&y) {
                [0, 0, 255, 255]
            } else if (35..46).contains(&x) && (4..15).contains(&y) {
                [255, 0, 0, 255]
            } else if (6..28).contains(&x) && (8..30).contains(&y) {
                [0, 255, 0, 255]
            } else {
                [0; 4]
            };
            assert_eq!(pixel, expected, "pixel at ({x}, {y})");
        }
    }

    #[test]
    fn fixed_and_variable_gradient_stops_preserve_equal_offset_order() {
        let header = [0, 0, 3]; // Pad extend mode, three stops.
        let records = [
            [0x30, 0, 0xff, 0xff, 0x20, 0], // 0.75, foreground, half alpha.
            [0x10, 0, 0, 0, 0x40, 0],       // 0.25, palette entry 0, full alpha.
            [0x30, 0, 0, 1, 0x40, 0],       // 0.75, palette entry 1, full alpha.
        ];
        let mut fixed = header.to_vec();
        let mut variable = header.to_vec();
        for record in records {
            fixed.extend(record);
            variable.extend(record);
            variable.extend([0xff; 4]); // No variation for this stop.
        }
        let fixed = ColorLineKind::Fixed(ColorLine::read(FontData::new(&fixed)).unwrap());
        let variable = ColorLineKind::Var(VarColorLine::read(FontData::new(&variable)).unwrap());
        let palette = ColrPalette {
            entries: &[[255, 0, 0, 255], [0, 0, 255, 255]].map(color_record),
            foreground: [0, 255, 0, 200],
        };
        for stops in [
            convert_color_stops(&fixed, &palette),
            convert_color_stops(&variable, &palette),
        ] {
            let stops: Vec<_> = stops
                .iter()
                .map(|stop| (stop.position, stop.rgba))
                .collect();
            assert_eq!(
                stops,
                [
                    (0.25, [255, 0, 0, 255]),
                    (0.75, [0, 255, 0, 100]),
                    (0.75, [0, 0, 255, 255]),
                ]
            );
        }
    }

    #[test]
    fn degenerate_repeating_sweeps_leave_the_paint_layer_transparent() {
        let font = FontRef::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")).unwrap();
        let mut path = PathBuilder::new();
        path.push_rect(Rect::from_xywh(0.0, 0.0, 2.0, 2.0).unwrap());
        let path = path.finish().unwrap();
        for extend in [Extend::Pad, Extend::Repeat, Extend::Reflect] {
            for (end_angle, end_stop) in [(0.0, 1.0), (1.0, 0.0), (1.0, 1.0)] {
                let mut painter = Painter {
                    palette: ColrPalette {
                        entries: &[],
                        foreground: [0; 4],
                    },
                    outlines: OutlineSource::from_font_ref(&font).unwrap(),
                    pixmap: Pixmap::new(2, 2).unwrap(),
                    transform: Transform::identity(),
                    layout_scale: [1.0; 2],
                    current_path: None,
                    outer_paths: Vec::new(),
                };
                let stops = vec![
                    ColrStop {
                        position: 0.0,
                        rgba: [255, 0, 0, 255],
                    },
                    ColrStop {
                        position: end_stop,
                        rgba: [0, 0, 255, 255],
                    },
                ];
                let gradient = Gradient::sweep([1.0; 2], 0.0, end_angle);
                painter.fill_gradient(&path, &stops, extend, &gradient, Transform::identity());
                let transparent = painter
                    .pixmap
                    .data()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|&pixel| pixel == [0; 4]);
                let degenerate = end_angle == 0.0 || end_stop == 0.0;
                assert_eq!(transparent, extend != Extend::Pad && degenerate);
            }
        }
    }

    #[test]
    fn clip_box_alone_bounds_a_colr_solid_fill() {
        // Both glyphs use the same solid paint and rectangle in font units.
        // Glyph 1 defines the rectangle as a ClipBox; glyph 2 uses PaintGlyph.
        let font = FontRef::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")).unwrap();
        let clipped = rasterize_colr(&font, 1, 16, 16, 2, [0; 3], [1.0; 2], 0.0).unwrap();
        let outlined = rasterize_colr(&font, 2, 16, 16, 2, [0; 3], [1.0; 2], 0.0).unwrap();
        assert_eq!(clipped.bitmap, outlined.bitmap);
        let pixel = |x, y| {
            let offset = ((y * clipped.width + x) * 4) as usize;
            &clipped.bitmap[offset..offset + 4]
        };
        assert_eq!(pixel(0, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(10, 9), [255, 0, 0, 255]);
        assert_eq!(pixel(clipped.width - 1, clipped.height - 1), [0, 0, 0, 0]);
    }

    #[test]
    fn anisotropic_layout_stretches_linear_gradient_colors_with_the_glyph() {
        let font = FontRef::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")).unwrap();
        let render = |layout_scale: [f32; 2]| {
            let [sx, sy] = layout_scale;
            let width = (4.0 * sx) as i32;
            let height = (4.0 * sy) as i32;
            let mut painter = Painter {
                palette: ColrPalette {
                    entries: &[],
                    foreground: [0; 4],
                },
                outlines: OutlineSource::from_font_ref(&font).unwrap(),
                pixmap: Pixmap::new(width as u32, height as u32).unwrap(),
                transform: Transform::from_scale(sx, sy),
                layout_scale,
                current_path: None,
                outer_paths: Vec::new(),
            };
            let mut path = PathBuilder::new();
            path.push_rect(Rect::from_xywh(0.0, 0.0, width as f32, height as f32).unwrap());
            let stops = vec![
                ColrStop {
                    position: 0.0,
                    rgba: [255, 0, 0, 255],
                },
                ColrStop {
                    position: 1.0,
                    rgba: [0, 0, 255, 255],
                },
            ];
            painter.fill_linear_gradient(
                &path.finish().unwrap(),
                stops,
                Extend::Pad,
                [[0.0, 0.0], [4.0, 0.0], [-4.0, 4.0]],
            );
            painter.pixmap.take()
        };
        let base = render([1.0, 1.0]);
        let scaled = render([3.0, 1.0]);
        let base = base.as_chunks::<4>().0;
        let scaled = scaled.as_chunks::<4>().0;
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(base[y * 4 + x], scaled[y * 12 + x * 3 + 1]);
            }
        }
    }

    #[test]
    fn colr_scales_clips_and_outlines_at_target_resolution() {
        let font = FontRef::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")).unwrap();
        let native = colr_layout(&font, 16, 16, 1, [1.0; 2], 0.0).unwrap();
        let scaled = colr_layout(&font, 16, 16, 1, [1.25, 2.0], 0.0).unwrap();
        let point = Point::from_xy(250.0, 350.0);
        let base_point = map_point(native.base_transform, point);
        let scaled_point = map_point(scaled.base_transform, point);
        assert!((scaled_point.x - ((base_point.x - 2.0) * 1.25 + 3.0)).abs() < 0.0001);
        assert!((scaled_point.y - base_point.y * 2.0).abs() < 0.0001);

        let clipped = rasterize_colr(&font, 1, 16, 16, 2, [0; 3], [1.25, 2.0], 0.0).unwrap();
        let outlined = rasterize_colr(&font, 2, 16, 16, 2, [0; 3], [1.25, 2.0], 0.0).unwrap();
        assert_eq!((clipped.width, clipped.height), (26, 40));
        assert_eq!(clipped.bitmap, outlined.bitmap);
        let pixels = clipped.bitmap.as_chunks::<4>().0;
        assert_eq!(pixels[0], [0; 4]);
        assert_eq!(pixels[18 * 26 + 13], [255, 0, 0, 255]);
    }

    #[test]
    fn colr_v1_renders_with_cff_and_cff2_outlines() {
        use std::sync::Arc;

        use crate::color_tables::color_tables;
        use crate::loader::load_font;
        use crate::outline::tests::build_cff1_table;
        use crate::outline::tests::build_cff2_table;
        use crate::outline::tests::build_sfnt;
        use crate::outline::tests::encode_cff_int;

        let ttf_bytes = include_bytes!("../resources/fonts/colr-clip-test.ttf");
        let ttf = FontRef::new(ttf_bytes).unwrap();
        let expected = rasterize_colr(&ttf, 2, 16, 16, 2, [0; 3], [1.0; 2], 0.0).unwrap();
        let [x0, y0, x1, y1] = OutlineSource::from_font_ref(&ttf)
            .unwrap()
            .collect_outline(3)
            .unwrap()
            .bounds(1.0)
            .unwrap()
            .map(|v| v as i32);

        let rect_charstring = |cff2: bool| {
            let mut cs = Vec::new();
            encode_cff_int(&mut cs, x0);
            encode_cff_int(&mut cs, y0);
            cs.push(21); // rmoveto
            encode_cff_int(&mut cs, x1 - x0);
            cs.push(6); // hlineto
            encode_cff_int(&mut cs, y1 - y0);
            cs.push(7); // vlineto
            encode_cff_int(&mut cs, -(x1 - x0));
            cs.push(6); // hlineto
            if !cff2 {
                cs.push(14); // endchar
            }
            cs
        };

        let make_colr_otf = |outline_tag: [u8; 4], outline_table: Vec<u8>| {
            let mut tables = Vec::new();
            for record in ttf.table_directory.table_records() {
                let tag = record.tag.get().to_be_bytes();
                if &tag == b"glyf" || &tag == b"loca" {
                    continue;
                }
                let mut bytes = ttf
                    .table_data(record.tag.get())
                    .unwrap()
                    .as_bytes()
                    .to_vec();
                if &tag == b"maxp" {
                    // CFF/CFF2 fonts use maxp version 0.5 (6 bytes).
                    bytes.truncate(6);
                    bytes[..4].copy_from_slice(&0x0000_5000_u32.to_be_bytes());
                }
                tables.push((tag, bytes));
            }
            tables.push((outline_tag, outline_table));
            build_sfnt(*b"OTTO", tables)
        };

        let cff1_font = make_colr_otf(
            *b"CFF ",
            build_cff1_table(&[vec![14], vec![14], vec![14], rect_charstring(false)]),
        );
        let cff2_font = make_colr_otf(
            *b"CFF2",
            build_cff2_table(&[Vec::new(), Vec::new(), Vec::new(), rect_charstring(true)]),
        );

        for bytes in [cff1_font, cff2_font] {
            let font = FontRef::new(&bytes).unwrap();
            assert!(color_tables(&font).any());
            assert!(has_color_glyph(&font, GlyphId::new(2)));

            let loaded = load_font(Arc::new(bytes.clone()), 0, false, false).unwrap();
            assert!(loaded.has_outlines);
            assert!(loaded.is_color);
            assert!(loaded.foreground_color);

            let rendered = rasterize_colr_with_model(
                &font,
                Some(&loaded.shaping_font),
                2,
                16,
                16,
                2,
                [0; 3],
                [1.0; 2],
                0.0,
            )
            .unwrap();
            assert_eq!(rendered.bitmap, expected.bitmap);
        }
    }
}

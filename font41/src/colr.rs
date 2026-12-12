//! COLR paint-graph rasterisation on top of raqote.
//!
//! COLRv0 glyphs are simple ordered layer lists. COLRv1 glyphs are paint
//! graphs; we walk those graphs for a single base glyph, compose accumulated
//! transforms eagerly onto path and gradient coordinates, and fill into a
//! pixel-space [`raqote::DrawTarget`]. Variation paint nodes render their
//! default-instance values; this keeps variable COLR fonts visible even
//! though term41 does not thread variation coordinates through font41 yet.

#![allow(clippy::too_many_arguments)]

use std::collections::HashSet;

use raqote::BlendMode;
use raqote::DrawOptions;
use raqote::DrawTarget;
use raqote::Gradient;
use raqote::GradientStop;
use raqote::Image;
use raqote::Path;
use raqote::PathBuilder;
use raqote::SolidSource;
use raqote::Source;
use raqote::Spread;
use raqote::Transform;
use read_fonts::FontRef;
use read_fonts::ReadError;
use read_fonts::TableProvider;
use read_fonts::tables::colr::ColorLine;
use read_fonts::tables::colr::ColorStop;
use read_fonts::tables::colr::Colr;
use read_fonts::tables::colr::CompositeMode;
use read_fonts::tables::colr::Extend;
use read_fonts::tables::colr::Paint;
use read_fonts::tables::colr::VarColorLine;
use read_fonts::tables::cpal::ColorRecord;
use read_fonts::tables::loca::Loca;
use read_fonts::types::GlyphId;

use super::RasterizedGlyph;
use crate::rasterize::ColorRasterSize;
use crate::rasterize::color_raster_dimensions;

const MAX_COLR_PIXELS: u32 = 1024 * 1024;

pub(crate) fn has_color_glyph(
    font: &FontRef<'_>,
    glyph: GlyphId,
) -> bool {
    font.colr().is_ok_and(|colr| {
        (colr.v1_base_glyph(glyph).is_some() || colr.v0_base_glyph(glyph).is_some())
            && font.loca(None).is_ok()
            && font.glyf().is_ok()
            && palette_records(font).is_some()
    })
}

/// Rasterise a glyph via the font's COLR table. Returns `None` if the font
/// has no COLR table, no base-glyph record for this id, or the outline tables
/// needed for layer/`PaintGlyph` resolution are missing.
///
/// Scaling and baseline use the color font's own metrics so glyphs fit
/// the cell and align with surrounding text regardless of the primary font.
pub fn rasterize_colr(
    font: &FontRef<'_>,
    glyph_id: u16,
    cell_width: u32,
    cell_height: u32,
    supersample: u32,
    foreground: [u8; 3],
    layout_scale: [f32; 2],
) -> Option<RasterizedGlyph> {
    let colr = font.colr().ok()?;
    let loca = font.loca(None).ok()?;
    let glyf = font.glyf().ok()?;
    let [red, green, blue] = foreground;
    let palette = ColrPalette {
        entries: load_palette(font)?,
        foreground: [red, green, blue, 255],
    };
    let layout = colr_layout(font, cell_width, cell_height, supersample, layout_scale)?;

    rasterize_colr_v1(
        colr.clone(),
        palette.clone(),
        loca.clone(),
        glyf.clone(),
        glyph_id,
        &layout,
    )
    .or_else(|| rasterize_colr_v0(colr, palette, loca, glyf, glyph_id, &layout))
}

struct ColrLayout {
    size: ColorRasterSize,
    base_transform: Transform,
    layout_scale: [f32; 2],
}

fn colr_layout(
    font: &FontRef<'_>,
    cell_width: u32,
    cell_height: u32,
    supersample: u32,
    layout_scale: [f32; 2],
) -> Option<ColrLayout> {
    // Emoji font's own horizontal metrics. We fit the emoji's natural line
    // height (ascent + |descent|) to `cell_height`, and additionally cap the
    // scale so the rendered ink fits `cell_width`. `ascent_units` is the
    // closer proxy for visual ink extent than `line_height_units` - most
    // emoji occupy the above-baseline region and the descender area stays
    // empty - so width/height centering uses the ascent box rather than the
    // em box.
    let hhea = font.hhea().ok()?;
    let ascent_units = hhea.ascender().to_i16() as f32;
    let descent_units = -hhea.descender().to_i16() as f32;
    let line_height_units = (ascent_units + descent_units).max(1.0);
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
    )?;
    let (_, _, pad_x, pad_y) = color_raster_dimensions(cell_width, cell_height, layout_scale)?;

    // Base transform: font units (y-up) -> pixel coords (y-down). Center the
    // approximate ink box (ascent-sized, square) inside the cell. The em
    // box would leave an unused descender strip that biases the glyph
    // upward; the ascent box is a better fit for where the ink actually is.
    let ink_box = ascent_units * scale;
    let [layout_x, layout_y] = layout_scale;
    let x_center = ((cell_width as f32 - ink_box) * 0.5).max(0.0);
    let y_center = ((cell_height as f32 - ink_box) * 0.5).max(0.0);
    let x_origin = pad_x as f32 + x_center * layout_x;
    let y_origin = pad_y as f32 + y_center * layout_y + ink_box * layout_y;
    let samples = size.samples_per_axis as f32;
    let base_transform = Transform::scale(scale * layout_x * samples, -scale * layout_y * samples)
        .then_translate(raqote::Vector::new(x_origin * samples, y_origin * samples));
    Some(ColrLayout {
        size,
        base_transform,
        layout_scale,
    })
}

fn rasterize_colr_v1<'a>(
    colr: Colr<'a>,
    palette: ColrPalette,
    loca: Loca<'a>,
    glyf: read_fonts::tables::glyf::Glyf<'a>,
    glyph_id: u16,
    layout: &ColrLayout,
) -> Option<RasterizedGlyph> {
    let (root_paint, root_id) = colr.v1_base_glyph(GlyphId::new(glyph_id as u32))?;
    let clip = clip_box_path(&colr, GlyphId::new(glyph_id.into()), layout.base_transform);
    let width = layout.size.sample_width;
    let height = layout.size.sample_height;

    let mut painter = Painter {
        colr,
        palette,
        loca,
        glyf,
        dt: DrawTarget::new(width, height),
        width,
        height,
        transform: layout.base_transform,
        layout_scale: layout.layout_scale,
        current_path: clip,
        outer_paths: Vec::new(),
        visited: HashSet::new(),
        paint_depth: 0,
        paints_left: 1024,
    };
    painter.visited.insert(root_id);
    painter.paint(&root_paint);

    Some(finish_colr(&layout.size, painter.dt.get_data()))
}

fn clip_box_path(
    colr: &Colr<'_>,
    glyph: GlyphId,
    transform: Transform,
) -> Option<Path> {
    let bounds = colr.v1_clip_box(glyph)?;
    let left = bounds.x_min().to_i16() as f32;
    let right = bounds.x_max().to_i16() as f32;
    let bottom = bounds.y_min().to_i16() as f32;
    let top = bounds.y_max().to_i16() as f32;
    let points = [(left, bottom), (right, bottom), (right, top), (left, top)]
        .map(|(x, y)| transform.transform_point(raqote::Point::new(x, y)));
    let mut path = PathBuilder::new();
    path.move_to(points[0].x, points[0].y);
    for point in &points[1..] {
        path.line_to(point.x, point.y);
    }
    path.close();
    Some(path.finish())
}

fn rasterize_colr_v0<'a>(
    colr: Colr<'a>,
    palette: ColrPalette,
    loca: Loca<'a>,
    glyf: read_fonts::tables::glyf::Glyf<'a>,
    glyph_id: u16,
    layout: &ColrLayout,
) -> Option<RasterizedGlyph> {
    let layers = colr.v0_base_glyph(GlyphId::new(glyph_id as u32))?;
    let width = layout.size.sample_width;
    let height = layout.size.sample_height;
    let mut painter = Painter {
        colr: colr.clone(),
        palette,
        loca,
        glyf,
        dt: DrawTarget::new(width, height),
        width,
        height,
        transform: layout.base_transform,
        layout_scale: layout.layout_scale,
        current_path: None,
        outer_paths: Vec::new(),
        visited: HashSet::new(),
        paint_depth: 0,
        paints_left: 1024,
    };
    for layer_index in layers {
        let Some((layer_glyph, palette_index)) = colr.v0_layer(layer_index) else {
            continue;
        };
        painter.paint_colr_v0_layer(layer_glyph.to_u16(), palette_index);
    }

    Some(finish_colr(&layout.size, painter.dt.get_data()))
}

fn finish_colr(
    size: &ColorRasterSize,
    pixels: &[u32],
) -> RasterizedGlyph {
    size.finish(|index| {
        let [a, r, g, b] = pixels[index].to_be_bytes();
        [r, g, b, a]
    })
}

struct Painter<'a> {
    colr: Colr<'a>,
    palette: ColrPalette,
    loca: Loca<'a>,
    glyf: read_fonts::tables::glyf::Glyf<'a>,
    dt: DrawTarget,
    width: i32,
    height: i32,
    transform: Transform,
    layout_scale: [f32; 2],
    /// Base clip box or the current `PaintGlyph` outline.
    current_path: Option<Path>,
    outer_paths: Vec<Path>,
    /// Paint ids we've already walked - cycle guard for `PaintColrGlyph`.
    visited: HashSet<usize>,
    paint_depth: usize,
    paints_left: usize,
}

impl<'a> Painter<'a> {
    fn paint_transformed(
        &mut self,
        local: Transform,
        child: Result<Paint<'_>, ReadError>,
    ) {
        let Ok(child) = child else { return };
        let parent = self.transform;
        // Child coordinates pass through the local transform first.
        self.transform = local.then(&parent);
        self.paint(&child);
        self.transform = parent;
    }

    fn paint(
        &mut self,
        paint: &Paint<'_>,
    ) {
        if self.paint_depth >= 32 || self.paints_left == 0 {
            return;
        }
        self.paint_depth += 1;
        self.paints_left -= 1;
        self.paint_inner(paint);
        self.paint_depth -= 1;
    }

    fn paint_inner(
        &mut self,
        paint: &Paint<'_>,
    ) {
        match paint {
            Paint::ColrLayers(p) => {
                let first = p.first_layer_index() as usize;
                let count = p.num_layers() as usize;
                for i in 0..count {
                    let Some((sub, id)) = self.colr.v1_layer(first + i) else {
                        continue;
                    };
                    if !self.visited.insert(id) {
                        continue;
                    }
                    self.paint(&sub);
                    self.visited.remove(&id);
                }
            }
            Paint::Solid(p) => {
                let rgba = apply_alpha(
                    palette_color(&self.palette, p.palette_index()),
                    p.alpha().to_f32(),
                );
                self.fill_current_solid(rgba);
            }
            Paint::VarSolid(p) => {
                let rgba = apply_alpha(
                    palette_color(&self.palette, p.palette_index()),
                    p.alpha().to_f32(),
                );
                self.fill_current_solid(rgba);
            }
            Paint::LinearGradient(p) => {
                let path = match &self.current_path {
                    Some(p) => p.clone(),
                    None => return,
                };
                let Ok(line) = p.color_line() else { return };
                self.fill_linear_gradient(
                    &path,
                    color_line_stops(&line, &self.palette),
                    line.extend(),
                    [
                        [p.x0().to_i16() as f32, p.y0().to_i16() as f32],
                        [p.x1().to_i16() as f32, p.y1().to_i16() as f32],
                        [p.x2().to_i16() as f32, p.y2().to_i16() as f32],
                    ],
                );
            }
            Paint::VarLinearGradient(p) => {
                let path = match &self.current_path {
                    Some(p) => p.clone(),
                    None => return,
                };
                let Ok(line) = p.color_line() else { return };
                self.fill_linear_gradient(
                    &path,
                    var_color_line_stops(&line, &self.palette),
                    line.extend(),
                    [
                        [p.x0().to_i16() as f32, p.y0().to_i16() as f32],
                        [p.x1().to_i16() as f32, p.y1().to_i16() as f32],
                        [p.x2().to_i16() as f32, p.y2().to_i16() as f32],
                    ],
                );
            }
            Paint::RadialGradient(p) => {
                let path = match &self.current_path {
                    Some(p) => p.clone(),
                    None => return,
                };
                let Ok(line) = p.color_line() else { return };
                self.fill_radial_gradient(
                    &path,
                    color_line_stops(&line, &self.palette),
                    line.extend(),
                    p.x0().to_i16() as f32,
                    p.y0().to_i16() as f32,
                    p.radius0().to_u16() as f32,
                    p.x1().to_i16() as f32,
                    p.y1().to_i16() as f32,
                    p.radius1().to_u16() as f32,
                );
            }
            Paint::VarRadialGradient(p) => {
                let path = match &self.current_path {
                    Some(p) => p.clone(),
                    None => return,
                };
                let Ok(line) = p.color_line() else { return };
                self.fill_radial_gradient(
                    &path,
                    var_color_line_stops(&line, &self.palette),
                    line.extend(),
                    p.x0().to_i16() as f32,
                    p.y0().to_i16() as f32,
                    p.radius0().to_u16() as f32,
                    p.x1().to_i16() as f32,
                    p.y1().to_i16() as f32,
                    p.radius1().to_u16() as f32,
                );
            }
            Paint::SweepGradient(p) => {
                let path = match &self.current_path {
                    Some(p) => p.clone(),
                    None => return,
                };
                let Ok(line) = p.color_line() else { return };
                self.fill_sweep_gradient(
                    &path,
                    color_line_stops(&line, &self.palette),
                    line.extend(),
                    p.center_x().to_i16() as f32,
                    p.center_y().to_i16() as f32,
                    p.start_angle().to_f32(),
                    p.end_angle().to_f32(),
                );
            }
            Paint::VarSweepGradient(p) => {
                let path = match &self.current_path {
                    Some(p) => p.clone(),
                    None => return,
                };
                let Ok(line) = p.color_line() else { return };
                self.fill_sweep_gradient(
                    &path,
                    var_color_line_stops(&line, &self.palette),
                    line.extend(),
                    p.center_x().to_i16() as f32,
                    p.center_y().to_i16() as f32,
                    p.start_angle().to_f32(),
                    p.end_angle().to_f32(),
                );
            }
            Paint::Glyph(p) => {
                if let Ok(sub) = p.paint() {
                    self.paint_glyph(p.glyph_id().to_u16() as u32, &sub);
                }
            }
            Paint::Glyph2(p) => {
                if let Ok(sub) = p.paint() {
                    self.paint_glyph(p.glyph_id().to_u32(), &sub);
                }
            }
            Paint::ColrGlyph(p) => {
                let gid = GlyphId::new(p.glyph_id().to_u16() as u32);
                let Some((sub, id)) = self.colr.v1_base_glyph(gid) else {
                    return;
                };
                if !self.visited.insert(id) {
                    return;
                }
                if let Some(path) = clip_box_path(&self.colr, gid, self.transform) {
                    self.paint_in_path(path, &sub);
                } else {
                    self.paint(&sub);
                }
                self.visited.remove(&id);
            }
            Paint::Transform(p) => {
                let Ok(a) = p.transform() else { return };
                let t = affine_transform(
                    a.xx().to_f32(),
                    a.yx().to_f32(),
                    a.xy().to_f32(),
                    a.yy().to_f32(),
                    a.dx().to_f32(),
                    a.dy().to_f32(),
                );
                self.paint_transformed(t, p.paint());
            }
            Paint::VarTransform(p) => {
                let Ok(a) = p.transform() else { return };
                let t = affine_transform(
                    a.xx().to_f32(),
                    a.yx().to_f32(),
                    a.xy().to_f32(),
                    a.yy().to_f32(),
                    a.dx().to_f32(),
                    a.dy().to_f32(),
                );
                self.paint_transformed(t, p.paint());
            }
            Paint::Translate(p) => {
                let t = Transform::translation(p.dx().to_i16() as f32, p.dy().to_i16() as f32);
                self.paint_transformed(t, p.paint());
            }
            Paint::VarTranslate(p) => {
                let t = Transform::translation(p.dx().to_i16() as f32, p.dy().to_i16() as f32);
                self.paint_transformed(t, p.paint());
            }
            Paint::Scale(p) => {
                let t = Transform::scale(p.scale_x().to_f32(), p.scale_y().to_f32());
                self.paint_transformed(t, p.paint());
            }
            Paint::VarScale(p) => {
                let t = Transform::scale(p.scale_x().to_f32(), p.scale_y().to_f32());
                self.paint_transformed(t, p.paint());
            }
            Paint::ScaleAroundCenter(p) => {
                let cx = p.center_x().to_i16() as f32;
                let cy = p.center_y().to_i16() as f32;
                let t = Transform::translation(-cx, -cy)
                    .then_scale(p.scale_x().to_f32(), p.scale_y().to_f32())
                    .then_translate(raqote::Vector::new(cx, cy));
                self.paint_transformed(t, p.paint());
            }
            Paint::VarScaleAroundCenter(p) => {
                let cx = p.center_x().to_i16() as f32;
                let cy = p.center_y().to_i16() as f32;
                let t = Transform::translation(-cx, -cy)
                    .then_scale(p.scale_x().to_f32(), p.scale_y().to_f32())
                    .then_translate(raqote::Vector::new(cx, cy));
                self.paint_transformed(t, p.paint());
            }
            Paint::ScaleUniform(p) => {
                let s = p.scale().to_f32();
                let t = Transform::scale(s, s);
                self.paint_transformed(t, p.paint());
            }
            Paint::VarScaleUniform(p) => {
                let s = p.scale().to_f32();
                let t = Transform::scale(s, s);
                self.paint_transformed(t, p.paint());
            }
            Paint::ScaleUniformAroundCenter(p) => {
                let s = p.scale().to_f32();
                let cx = p.center_x().to_i16() as f32;
                let cy = p.center_y().to_i16() as f32;
                let t = Transform::translation(-cx, -cy)
                    .then_scale(s, s)
                    .then_translate(raqote::Vector::new(cx, cy));
                self.paint_transformed(t, p.paint());
            }
            Paint::VarScaleUniformAroundCenter(p) => {
                let s = p.scale().to_f32();
                let cx = p.center_x().to_i16() as f32;
                let cy = p.center_y().to_i16() as f32;
                let t = Transform::translation(-cx, -cy)
                    .then_scale(s, s)
                    .then_translate(raqote::Vector::new(cx, cy));
                self.paint_transformed(t, p.paint());
            }
            Paint::Rotate(p) => {
                // A COLR angle of 1.0 represents 180 degrees.
                let radians = p.angle().to_f32() * std::f32::consts::PI;
                self.paint_transformed(rotation(radians), p.paint());
            }
            Paint::VarRotate(p) => {
                let radians = p.angle().to_f32() * std::f32::consts::PI;
                self.paint_transformed(rotation(radians), p.paint());
            }
            Paint::RotateAroundCenter(p) => {
                let radians = p.angle().to_f32() * std::f32::consts::PI;
                let cx = p.center_x().to_i16() as f32;
                let cy = p.center_y().to_i16() as f32;
                let t = Transform::translation(-cx, -cy)
                    .then(&rotation(radians))
                    .then_translate(raqote::Vector::new(cx, cy));
                self.paint_transformed(t, p.paint());
            }
            Paint::VarRotateAroundCenter(p) => {
                let radians = p.angle().to_f32() * std::f32::consts::PI;
                let cx = p.center_x().to_i16() as f32;
                let cy = p.center_y().to_i16() as f32;
                let t = Transform::translation(-cx, -cy)
                    .then(&rotation(radians))
                    .then_translate(raqote::Vector::new(cx, cy));
                self.paint_transformed(t, p.paint());
            }
            Paint::Skew(p) => {
                let xk = p.x_skew_angle().to_f32() * std::f32::consts::PI;
                let yk = p.y_skew_angle().to_f32() * std::f32::consts::PI;
                let t = skew(xk, yk);
                self.paint_transformed(t, p.paint());
            }
            Paint::VarSkew(p) => {
                let xk = p.x_skew_angle().to_f32() * std::f32::consts::PI;
                let yk = p.y_skew_angle().to_f32() * std::f32::consts::PI;
                let t = skew(xk, yk);
                self.paint_transformed(t, p.paint());
            }
            Paint::SkewAroundCenter(p) => {
                let xk = p.x_skew_angle().to_f32() * std::f32::consts::PI;
                let yk = p.y_skew_angle().to_f32() * std::f32::consts::PI;
                let cx = p.center_x().to_i16() as f32;
                let cy = p.center_y().to_i16() as f32;
                let t = Transform::translation(-cx, -cy)
                    .then(&skew(xk, yk))
                    .then_translate(raqote::Vector::new(cx, cy));
                self.paint_transformed(t, p.paint());
            }
            Paint::VarSkewAroundCenter(p) => {
                let xk = p.x_skew_angle().to_f32() * std::f32::consts::PI;
                let yk = p.y_skew_angle().to_f32() * std::f32::consts::PI;
                let cx = p.center_x().to_i16() as f32;
                let cy = p.center_y().to_i16() as f32;
                let t = Transform::translation(-cx, -cy)
                    .then(&skew(xk, yk))
                    .then_translate(raqote::Vector::new(cx, cy));
                self.paint_transformed(t, p.paint());
            }
            Paint::Composite(p) => {
                let Ok(backdrop) = p.backdrop_paint() else {
                    return;
                };
                let Ok(source) = p.source_paint() else {
                    return;
                };
                self.paint_composite(&backdrop, &source, p.composite_mode());
            }
        }
    }

    fn paint_glyph(
        &mut self,
        glyph_id: u32,
        paint: &Paint<'_>,
    ) {
        // The outline renderer uses 16-bit glyph IDs. Skip larger IDs rather
        // than truncating them and drawing an unrelated glyph.
        let Ok(glyph_id) = u16::try_from(glyph_id) else {
            return;
        };
        let Some(path) = self.extract_outline(glyph_id) else {
            return;
        };
        self.paint_in_path(path, paint);
    }

    fn paint_in_path(
        &mut self,
        path: Path,
        paint: &Paint<'_>,
    ) {
        let nested = self.current_path.is_some();
        if let Some(parent) = self.current_path.replace(path) {
            self.outer_paths.push(parent);
        }
        self.paint(paint);
        self.current_path = if nested { self.outer_paths.pop() } else { None };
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
        let src = Source::Solid(SolidSource::from_unpremultiplied_argb(
            rgba[3], rgba[0], rgba[1], rgba[2],
        ));
        self.fill_clipped(path, &src);
    }

    fn fill_current_solid(
        &mut self,
        rgba: [u8; 4],
    ) {
        let path = self.current_path.clone().unwrap_or_else(|| {
            // A composite can use an unbounded source and a glyph-shaped mask.
            let mut path = PathBuilder::new();
            path.rect(0.0, 0.0, self.width as f32, self.height as f32);
            path.finish()
        });
        self.fill_solid(&path, rgba);
    }

    fn fill_clipped(
        &mut self,
        path: &Path,
        source: &Source<'_>,
    ) {
        for parent in &self.outer_paths {
            self.dt.push_clip(parent);
        }
        self.dt.fill(path, source, &DrawOptions::default());
        for _ in &self.outer_paths {
            self.dt.pop_clip();
        }
    }

    fn fill_linear_gradient(
        &mut self,
        path: &Path,
        stops: Vec<ColrStop>,
        extend: Extend,
        points: [[f32; 2]; 3],
    ) {
        if stops.is_empty() {
            return;
        }
        let [layout_x, layout_y] = self.layout_scale;
        let unstretch = if layout_x == layout_y {
            Transform::identity()
        } else {
            Transform::scale(layout_x.recip(), layout_y.recip())
        };
        let tfm = self.transform.then(&unstretch);
        let [p0, p1, p2] = points.map(|[x, y]| tfm.transform_point(raqote::Point::new(x, y)));
        // Project p1 onto the normal of the constant-color line p0–p2 in
        // unstretched device space.
        let normal = raqote::Point::new(p2.y - p0.y, p0.x - p2.x);
        let length_squared = normal.x * normal.x + normal.y * normal.y;
        let end = if length_squared == 0.0 {
            p1
        } else {
            let projection = ((p1.x - p0.x) * normal.x + (p1.y - p0.y) * normal.y) / length_squared;
            raqote::Point::new(p0.x + projection * normal.x, p0.y + projection * normal.y)
        };
        if end == p0 {
            return;
        }
        let (first, last) = gradient_domain(&stops, extend);
        if last <= first {
            return;
        }
        let grad = raqote_gradient(&stops, first, last);
        let spread = extend_spread(extend);
        let Source::LinearGradient(grad, spread, to_gradient) =
            Source::new_linear_gradient(grad, p0.lerp(end, first), p0.lerp(end, last), spread)
        else {
            unreachable!();
        };
        let src = Source::LinearGradient(grad, spread, unstretch.then(&to_gradient));
        self.fill_clipped(path, &src);
    }

    fn fill_radial_gradient(
        &mut self,
        path: &Path,
        stops: Vec<ColrStop>,
        extend: Extend,
        x0: f32,
        y0: f32,
        radius0: f32,
        x1: f32,
        y1: f32,
        radius1: f32,
    ) {
        if stops.is_empty() {
            return;
        }
        let Some(to_paint) = self.transform.inverse() else {
            return;
        };
        let (first, last) = gradient_domain(&stops, extend);
        if last <= first {
            return;
        }
        let grad = raqote_gradient(&stops, first, last);
        let c0 = raqote::Point::new(x0, y0);
        let c1 = raqote::Point::new(x1, y1);
        let src = Source::TwoCircleRadialGradient(
            grad,
            extend_spread(extend),
            c0.lerp(c1, first),
            lerp(radius0, radius1, first),
            c0.lerp(c1, last),
            lerp(radius0, radius1, last),
            to_paint,
        );
        self.fill_clipped(path, &src);
    }

    fn fill_sweep_gradient(
        &mut self,
        path: &Path,
        stops: Vec<ColrStop>,
        extend: Extend,
        center_x: f32,
        center_y: f32,
        start_angle: f32,
        end_angle: f32,
    ) {
        if stops.is_empty() {
            return;
        }
        let start = (start_angle + 1.0) * std::f32::consts::PI;
        let end = (end_angle + 1.0) * std::f32::consts::PI;
        let span = end - start;
        if matches!(extend, Extend::Repeat | Extend::Reflect) {
            let (first, last) = gradient_domain(&stops, extend);
            if span == 0.0 || first == last {
                return;
            }
        }
        let Some(to_paint) = self.transform.inverse() else {
            return;
        };
        let mut mask = DrawTarget::new(self.width, self.height);
        for parent in &self.outer_paths {
            mask.push_clip(parent);
        }
        mask.fill(
            path,
            &Source::Solid(SolidSource::from_unpremultiplied_argb(255, 255, 255, 255)),
            &DrawOptions {
                blend_mode: BlendMode::Src,
                ..DrawOptions::default()
            },
        );

        let mask_pixels = mask.get_data();
        let dst = self.dt.get_data_mut();
        for y in 0..self.height {
            for x in 0..self.width {
                let idx = (y * self.width + x) as usize;
                let coverage = ((mask_pixels[idx] >> 24) & 0xFF) as u8;
                if coverage == 0 {
                    continue;
                }
                let point =
                    to_paint.transform_point(raqote::Point::new(x as f32 + 0.5, y as f32 + 0.5));
                let px = point.x - center_x;
                let py = point.y - center_y;
                let angle = py.atan2(px).rem_euclid(std::f32::consts::TAU);
                let offset = if span.abs() < f32::EPSILON {
                    1.0
                } else {
                    (angle - start) / span
                };
                let rgba = sample_color_line(&stops, offset, extend);
                let src = premul_rgba_to_argb(apply_alpha(rgba, coverage as f32 / 255.0));
                dst[idx] = src_over(src, dst[idx]);
            }
        }
    }

    fn paint_composite(
        &mut self,
        backdrop: &Paint<'_>,
        source: &Paint<'_>,
        mode: CompositeMode,
    ) {
        let mut composed = self.paint_to_layer(backdrop);
        let source = self.paint_to_layer(source);
        let source_data = source.into_vec();
        let image = Image {
            width: self.width,
            height: self.height,
            data: &source_data,
        };
        composed.draw_image_at(
            0.0,
            0.0,
            &image,
            &DrawOptions {
                blend_mode: composite_blend_mode(mode),
                ..DrawOptions::default()
            },
        );

        let composed_data = composed.into_vec();
        let image = Image {
            width: self.width,
            height: self.height,
            data: &composed_data,
        };
        for path in self.outer_paths.iter().chain(&self.current_path) {
            self.dt.push_clip(path);
        }
        self.dt
            .draw_image_at(0.0, 0.0, &image, &DrawOptions::default());
        for _ in self.outer_paths.iter().chain(&self.current_path) {
            self.dt.pop_clip();
        }
    }

    fn paint_to_layer(
        &mut self,
        paint: &Paint<'_>,
    ) -> DrawTarget {
        let parent = std::mem::replace(&mut self.dt, DrawTarget::new(self.width, self.height));
        self.paint(paint);
        std::mem::replace(&mut self.dt, parent)
    }

    fn extract_outline(
        &self,
        glyph_id: u16,
    ) -> Option<Path> {
        let gid = GlyphId::new(glyph_id as u32);
        let glyph = self.loca.get_glyf(gid, &self.glyf).ok().flatten()?;
        let mut pb = PathBuilder::new();
        let outline = crate::outline::collect_outline(glyph, &self.loca, &self.glyf)?;
        for contour in outline.contours() {
            let points = contour
                .iter()
                .map(|p| (p.position.x, p.position.y, p.on_curve));
            crate::rasterize::append_contour(&mut pb, points, 0.0);
        }
        let raw = pb.finish();
        // Transform the raw outline (in font units, y-up) into the current
        // pixel-space coordinate system. raqote fills with the DrawTarget's
        // identity transform, so we bake our transform into the geometry.
        Some(raw.transform(&self.transform))
    }
}

fn load_palette(font: &FontRef) -> Option<Vec<[u8; 4]>> {
    Some(
        palette_records(font)?
            .iter()
            .map(|r| [r.red(), r.green(), r.blue(), r.alpha()])
            .collect(),
    )
}

fn palette_records<'a>(font: &FontRef<'a>) -> Option<&'a [ColorRecord]> {
    let cpal = font.cpal().ok()?;
    let records = cpal.color_records_array()?.ok()?;
    // Take the first palette (index 0). CPAL supports multiple palettes for
    // light/dark theme variants but we don't thread a theme choice through
    // yet.
    let num_entries = cpal.num_palette_entries() as usize;
    let palette_start = cpal
        .color_record_indices()
        .first()
        .map(|idx| idx.get() as usize)
        .unwrap_or(0);
    let end = (palette_start + num_entries).min(records.len());
    records.get(palette_start..end)
}

#[derive(Clone)]
struct ColrPalette {
    entries: Vec<[u8; 4]>,
    foreground: [u8; 4],
}

fn palette_color(
    palette: &ColrPalette,
    index: u16,
) -> [u8; 4] {
    if index == 0xFFFF {
        return palette.foreground;
    }
    palette
        .entries
        .get(index as usize)
        .copied()
        .unwrap_or([0, 0, 0, 0xFF])
}

#[test]
fn foreground_changes_only_the_foreground_palette_index() {
    let entries = vec![[10, 20, 30, 255]];
    for foreground in [[25, 125, 225, 255], [225, 125, 25, 255]] {
        let palette = ColrPalette {
            entries: entries.clone(),
            foreground,
        };
        assert_eq!(palette_color(&palette, 0xFFFF), foreground);
        assert_eq!(palette_color(&palette, 0), entries[0]);
    }
}

fn apply_alpha(
    mut rgba: [u8; 4],
    multiplier: f32,
) -> [u8; 4] {
    let a = (rgba[3] as f32 * multiplier).clamp(0.0, 255.0);
    rgba[3] = a as u8;
    rgba
}

#[derive(Clone, Copy)]
struct ColrStop {
    position: f32,
    rgba: [u8; 4],
}

fn color_line_stops(
    line: &ColorLine,
    palette: &ColrPalette,
) -> Vec<ColrStop> {
    convert_color_stops(line.color_stops().iter().copied(), palette)
}

fn var_color_line_stops(
    line: &VarColorLine,
    palette: &ColrPalette,
) -> Vec<ColrStop> {
    let default_stops = line.color_stops().iter().map(|stop| ColorStop {
        stop_offset: stop.stop_offset,
        palette_index: stop.palette_index,
        alpha: stop.alpha,
    });
    convert_color_stops(default_stops, palette)
}

fn convert_color_stops(
    stops: impl Iterator<Item = ColorStop>,
    palette: &ColrPalette,
) -> Vec<ColrStop> {
    let mut stops: Vec<_> = stops
        .map(|stop| ColrStop {
            position: stop.stop_offset().to_f32(),
            rgba: apply_alpha(
                palette_color(palette, stop.palette_index()),
                stop.alpha().to_f32(),
            ),
        })
        .collect();
    // Equal positions form sharp transitions, so preserve their table order.
    stops.sort_by(|left, right| left.position.total_cmp(&right.position));
    stops
}

fn gradient_domain(
    stops: &[ColrStop],
    extend: Extend,
) -> (f32, f32) {
    let first = stops[0].position;
    let last = stops[stops.len() - 1].position;
    if matches!(extend, Extend::Repeat | Extend::Reflect) && stops.len() > 1 {
        (first, last)
    } else {
        (first.min(0.0), last.max(1.0))
    }
}

fn raqote_gradient(
    stops: &[ColrStop],
    first: f32,
    last: f32,
) -> Gradient {
    let mut result = Vec::with_capacity(stops.len());
    let mut push = |position, [r, g, b, a]: [u8; 4]| {
        result.push(GradientStop {
            position: (position - first) / (last - first),
            color: raqote::Color::new(a, r, g, b),
        })
    };
    push(stops[0].position, stops[0].rgba);
    for pair in stops.windows(2) {
        let [left, right] = [pair[0], pair[1]];
        // Raqote uses an 8-bit gradient lookup table. Sample the linear-light
        // curve before handing it stops in the target's sRGB color space.
        let segments = (((right.position - left.position) / (last - first)) * 128.0)
            .ceil()
            .clamp(1.0, 128.0) as u32;
        for step in 1..segments {
            let t = step as f32 / segments as f32;
            push(
                lerp(left.position, right.position, t),
                lerp_rgba(left.rgba, right.rgba, t),
            );
        }
        push(right.position, right.rgba);
    }
    Gradient { stops: result }
}

fn extend_spread(extend: Extend) -> Spread {
    use Extend as E;
    match extend {
        E::Pad => Spread::Pad,
        E::Repeat => Spread::Repeat,
        E::Reflect => Spread::Reflect,
        _ => Spread::Pad,
    }
}

fn sample_color_line(
    stops: &[ColrStop],
    offset: f32,
    extend: Extend,
) -> [u8; 4] {
    let (Some(&first), Some(last)) = (stops.first(), stops.last()) else {
        return [0, 0, 0, 0];
    };
    let start = first.position;
    let span = last.position - start;
    let offset = if span > 0.0 {
        match extend {
            Extend::Repeat => start + (offset - start).rem_euclid(span),
            Extend::Reflect => {
                let reflected = (offset - start).rem_euclid(2.0 * span);
                start + reflected.min(2.0 * span - reflected)
            }
            _ => offset,
        }
    } else {
        offset
    };
    if offset <= first.position {
        return first.rgba;
    }
    let mut prev = first;
    for &next in &stops[1..] {
        if offset <= next.position {
            let span = (next.position - prev.position).max(f32::EPSILON);
            let t = ((offset - prev.position) / span).clamp(0.0, 1.0);
            return lerp_rgba(prev.rgba, next.rgba, t);
        }
        prev = next;
    }
    prev.rgba
}

#[cfg(test)]
#[test]
fn sweep_extensions_use_the_interval_between_the_color_stops() {
    for start in [0.0, 0.125] {
        let stops = [
            ColrStop {
                position: start,
                rgba: [0, 0, 0, 255],
            },
            ColrStop {
                position: start + 0.5,
                rgba: [200, 0, 0, 255],
            },
        ];
        let offset = start + 0.625;
        assert_eq!(
            sample_color_line(&stops, offset, Extend::Repeat),
            [106, 0, 0, 255]
        );
        assert_eq!(
            sample_color_line(&stops, offset, Extend::Reflect),
            [176, 0, 0, 255]
        );
    }
}

#[test]
#[cfg(test)]
fn transparent_stop_does_not_add_color_to_a_fade() {
    assert_eq!(
        lerp_rgba([255, 0, 0, 255], [0, 0, 255, 0], 0.5),
        [255, 0, 0, 128]
    );
    let stops = [
        ColrStop {
            position: 0.25,
            rgba: [255, 0, 0, 255],
        },
        ColrStop {
            position: 0.75,
            rgba: [0, 0, 255, 0],
        },
    ];
    let (first, last) = gradient_domain(&stops, Extend::Repeat);
    assert_eq!((first, last), (0.25, 0.75));
    let gradient = raqote_gradient(&stops, first, last);
    assert_eq!(gradient.stops.first().unwrap().position, 0.0);
    assert_eq!(gradient.stops.last().unwrap().position, 1.0);
}

fn lerp_rgba(
    a: [u8; 4],
    b: [u8; 4],
    t: f32,
) -> [u8; 4] {
    let a_alpha = f32::from(a[3]) / 255.0;
    let b_alpha = f32::from(b[3]) / 255.0;
    let alpha = lerp(a_alpha, b_alpha, t);
    if alpha <= 0.0 {
        return [0; 4];
    }
    let mut rgba = [0, 0, 0, (alpha * 255.0).round() as u8];
    for channel in 0..3 {
        let from = srgb_to_linear(a[channel]) * a_alpha;
        let to = srgb_to_linear(b[channel]) * b_alpha;
        rgba[channel] = linear_to_srgb(lerp(from, to, t) / alpha);
    }
    rgba
}

fn lerp(
    a: f32,
    b: f32,
    t: f32,
) -> f32 {
    a + (b - a) * t
}

fn srgb_to_linear(channel: u8) -> f32 {
    let value = f32::from(channel) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> u8 {
    let encoded = if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round() as u8
}

fn premul_rgba_to_argb(rgba: [u8; 4]) -> u32 {
    let a = rgba[3] as u32;
    let r = (rgba[0] as u32 * a + 127) / 255;
    let g = (rgba[1] as u32 * a + 127) / 255;
    let b = (rgba[2] as u32 * a + 127) / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

fn src_over(
    src: u32,
    dst: u32,
) -> u32 {
    let sa = (src >> 24) & 0xFF;
    let inv_sa = 255 - sa;
    let da = (dst >> 24) & 0xFF;
    let sr = (src >> 16) & 0xFF;
    let sg = (src >> 8) & 0xFF;
    let sb = src & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;
    let a = sa + (da * inv_sa + 127) / 255;
    let r = sr + (dr * inv_sa + 127) / 255;
    let g = sg + (dg * inv_sa + 127) / 255;
    let b = sb + (db * inv_sa + 127) / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

fn composite_blend_mode(mode: CompositeMode) -> BlendMode {
    match mode {
        CompositeMode::Clear => BlendMode::Clear,
        CompositeMode::Src => BlendMode::Src,
        CompositeMode::Dest => BlendMode::Dst,
        CompositeMode::SrcOver => BlendMode::SrcOver,
        CompositeMode::DestOver => BlendMode::DstOver,
        CompositeMode::SrcIn => BlendMode::SrcIn,
        CompositeMode::DestIn => BlendMode::DstIn,
        CompositeMode::SrcOut => BlendMode::SrcOut,
        CompositeMode::DestOut => BlendMode::DstOut,
        CompositeMode::SrcAtop => BlendMode::SrcAtop,
        CompositeMode::DestAtop => BlendMode::DstAtop,
        CompositeMode::Xor => BlendMode::Xor,
        CompositeMode::Plus => BlendMode::Add,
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
        CompositeMode::Unknown => BlendMode::SrcOver,
    }
}

fn affine_transform(
    xx: f32,
    yx: f32,
    xy: f32,
    yy: f32,
    dx: f32,
    dy: f32,
) -> Transform {
    Transform::new(xx, yx, xy, yy, dx, dy)
}

fn skew(
    xk: f32,
    yk: f32,
) -> Transform {
    // COLR Skew is `x' = x + tan(-xSkew)*y`, `y' = tan(ySkew)*x + y`. Our
    // angles came in as radians.
    Transform::new(1.0, yk.tan(), -xk.tan(), 1.0, 0.0, 0.0)
}

fn rotation(radians: f32) -> Transform {
    let (s, c) = radians.sin_cos();
    Transform::new(c, s, -s, c, 0.0, 0.0)
}

#[cfg(test)]
mod tests {
    use read_fonts::FontData;
    use read_fonts::FontRead;

    use super::*;

    #[test]
    fn nested_transforms_restore_the_parent_before_painting_siblings() {
        let font = FontRef::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")).unwrap();
        let mut painter = Painter {
            colr: font.colr().unwrap(),
            palette: ColrPalette {
                entries: vec![[255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]],
                foreground: [0; 4],
            },
            loca: font.loca(None).unwrap(),
            glyf: font.glyf().unwrap(),
            dt: DrawTarget::new(64, 32),
            width: 64,
            height: 32,
            transform: Transform::scale(0.04, 0.04),
            layout_scale: [1.0; 2],
            current_path: None,
            outer_paths: Vec::new(),
            visited: HashSet::new(),
            paint_depth: 0,
            paints_left: 1024,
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
        painter.paint(&Paint::read(FontData::new(&layered)).unwrap());
        painter.paint(&Paint::read(FontData::new(&untransformed)).unwrap());

        for (index, &pixel) in painter.dt.get_data().iter().enumerate() {
            let (x, y) = (index % 64, index / 64);
            let expected = if (38..60).contains(&x) && (8..30).contains(&y) {
                0xff00_00ff
            } else if (35..46).contains(&x) && (4..15).contains(&y) {
                0xffff_0000
            } else if (6..28).contains(&x) && (8..30).contains(&y) {
                0xff00_ff00
            } else {
                0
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
        let fixed = ColorLine::read(FontData::new(&fixed)).unwrap();
        let variable = VarColorLine::read(FontData::new(&variable)).unwrap();
        let palette = ColrPalette {
            entries: vec![[255, 0, 0, 255], [0, 0, 255, 255]],
            foreground: [0, 255, 0, 200],
        };
        for stops in [
            color_line_stops(&fixed, &palette),
            var_color_line_stops(&variable, &palette),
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
        path.rect(0.0, 0.0, 2.0, 2.0);
        let path = path.finish();
        for extend in [Extend::Pad, Extend::Repeat, Extend::Reflect] {
            for (end_angle, end_stop) in [(0.0, 1.0), (1.0, 0.0), (1.0, 1.0)] {
                let mut painter = Painter {
                    colr: font.colr().unwrap(),
                    palette: ColrPalette {
                        entries: Vec::new(),
                        foreground: [0; 4],
                    },
                    loca: font.loca(None).unwrap(),
                    glyf: font.glyf().unwrap(),
                    dt: DrawTarget::new(2, 2),
                    width: 2,
                    height: 2,
                    transform: Transform::identity(),
                    layout_scale: [1.0; 2],
                    current_path: None,
                    outer_paths: Vec::new(),
                    visited: HashSet::new(),
                    paint_depth: 0,
                    paints_left: 1024,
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
                painter.fill_sweep_gradient(&path, stops, extend, 1.0, 1.0, 0.0, end_angle);
                let transparent = painter.dt.get_data().iter().all(|&pixel| pixel == 0);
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
        let clipped = rasterize_colr(&font, 1, 16, 16, 2, [0; 3], [1.0; 2]).unwrap();
        let outlined = rasterize_colr(&font, 2, 16, 16, 2, [0; 3], [1.0; 2]).unwrap();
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
                colr: font.colr().unwrap(),
                palette: ColrPalette {
                    entries: Vec::new(),
                    foreground: [0; 4],
                },
                loca: font.loca(None).unwrap(),
                glyf: font.glyf().unwrap(),
                dt: DrawTarget::new(width, height),
                width,
                height,
                transform: Transform::scale(sx, sy),
                layout_scale,
                current_path: None,
                outer_paths: Vec::new(),
                visited: HashSet::new(),
                paint_depth: 0,
                paints_left: 1024,
            };
            let mut path = PathBuilder::new();
            path.rect(0.0, 0.0, width as f32, height as f32);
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
                &path.finish(),
                stops,
                Extend::Pad,
                [[0.0, 0.0], [4.0, 0.0], [-4.0, 4.0]],
            );
            painter.dt.into_vec()
        };
        let base = render([1.0, 1.0]);
        let scaled = render([3.0, 1.0]);
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(base[y * 4 + x], scaled[y * 12 + x * 3 + 1]);
            }
        }
    }

    #[test]
    fn colr_scales_clips_and_outlines_at_target_resolution() {
        let font = FontRef::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")).unwrap();
        let native = colr_layout(&font, 16, 16, 1, [1.0; 2]).unwrap();
        let scaled = colr_layout(&font, 16, 16, 1, [1.25, 2.0]).unwrap();
        let point = raqote::Point::new(250.0, 350.0);
        let base_point = native.base_transform.transform_point(point);
        let scaled_point = scaled.base_transform.transform_point(point);
        assert!((scaled_point.x - ((base_point.x - 2.0) * 1.25 + 3.0)).abs() < 0.0001);
        assert!((scaled_point.y - base_point.y * 2.0).abs() < 0.0001);

        let clipped = rasterize_colr(&font, 1, 16, 16, 2, [0; 3], [1.25, 2.0]).unwrap();
        let outlined = rasterize_colr(&font, 2, 16, 16, 2, [0; 3], [1.25, 2.0]).unwrap();
        assert_eq!((clipped.width, clipped.height), (26, 40));
        assert_eq!(clipped.bitmap, outlined.bitmap);
        let pixels = clipped.bitmap.as_chunks::<4>().0;
        assert_eq!(pixels[0], [0; 4]);
        assert_eq!(pixels[18 * 26 + 13], [255, 0, 0, 255]);
    }
}

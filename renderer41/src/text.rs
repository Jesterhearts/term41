use std::ops::Range;

use font41::FontSystem;
use font41::attrs::CellAttrs;
use palette::Srgb;
use palette::color_difference::Wcag21RelativeContrast;
use smol_str::SmolStr;
use terminal41::RowSnapshot;
use terminal41::TermSnapshot;
use terminal41::TextSize;
use unicode_segmentation::UnicodeSegmentation;
/// Blend two colors in sRGB byte space. `t = 0` returns `a`, and `t = 1`
/// returns `b`.
pub use utils41::blend_colors as blend;

use crate::layout::FrameLayout;
use crate::paint::blink_animation_enabled;
use crate::paint::bold_glyph_enabled;
use crate::paint::pixel_edge;
#[cfg(test)]
use crate::paint::resolve_painted_cell;
use crate::paint::resolve_painted_row_cell;
use crate::paint::row_paintable_cols;

pub(crate) fn wrap_sanitized_lines(
    feature: &str,
    width: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    for line in feature.lines() {
        let sanitized = terminal41::single_line_display_text(line, Some('?'));
        let mut cells = 0;
        let mut start = 0;
        for (offset, grapheme) in sanitized.grapheme_indices(true) {
            let grapheme_width = reserved_columns(grapheme);
            if cells != 0 && cells + grapheme_width > width {
                lines.push(sanitized[start..offset].to_owned());
                cells = 0;
                start = offset;
            }
            cells += grapheme_width;
        }
        lines.push(sanitized[start..].to_owned());
    }
    lines
}

pub(crate) fn has_text_contrast(
    foreground: Srgb<u8>,
    background: Srgb<u8>,
) -> bool {
    foreground
        .into_format::<f32>()
        .has_min_contrast_text(background.into_format())
}

/// Apply SGR reverse (swap fg/bg) and dim (halve fg brightness) to a cell's
/// stored colours, returning the effective (fg, bg) pair for rendering.
pub(crate) fn resolve_cell_colors(
    fg: &Srgb<u8>,
    bg: &Srgb<u8>,
    attrs: CellAttrs,
    screen_reverse: bool,
) -> (Srgb<u8>, Srgb<u8>) {
    let (mut fg, mut bg) = (*fg, *bg);
    // DECSCNM (screen reverse) XORs with per-cell SGR 7 (REVERSE):
    // both off or both on -> normal; one on -> swap.
    if attrs.contains(CellAttrs::REVERSE) != screen_reverse {
        std::mem::swap(&mut fg, &mut bg);
    }
    if attrs.contains(CellAttrs::DIM) {
        fg = Srgb::new(fg.red / 2, fg.green / 2, fg.blue / 2);
    }
    // SGR 8 - concealed text. Foreground matches background so the text
    // is invisible but still selectable / copyable.
    if attrs.contains(CellAttrs::HIDDEN) {
        fg = bg;
    }
    (fg, bg)
}

/// Shared row-layout result consumed by both the GPU renderer and the
/// startup software presenter. This keeps shaping, style synthesis, and
/// effective-foreground decisions in one place even though the two
/// backends rasterize/blit differently.
pub struct CollectedGlyph {
    pub font_id: font41::FontId,
    pub glyph_id: u16,
    pub cells_wide: u8,
    pub col: u16,
    pub x_scale: f32,
    pub x_offset: f32,
    pub y_offset: f32,
    pub fg: palette::Srgba<u8>,
    pub synth_bold: bool,
    pub synth_italic: bool,
    pub layout: GlyphLayout,
    pub fills_cell: bool,
}

impl CollectedGlyph {
    pub fn raster_y(
        &self,
        row_edges: (f32, f32),
        cell_h: f32,
        offset: f32,
        texture: Range<f32>,
        ink_rows: Option<(u32, u32)>,
        raster_scale: f32,
    ) -> Option<(Range<f32>, Range<f32>)> {
        let (row_top, row_bottom) = row_edges;
        if self.fills_cell && self.layout.columns.is_some() {
            let (top, scale) = self.layout.size.vertical_layout(self.layout.row_offset);
            let sample_scale = scale / (texture.end - texture.start);
            // Clip in cell units so adjacent row slices meet at the same texel.
            let (draw, samples) = glyph_axis(top, sample_scale, texture, 0.0..1.0)?;
            let edge = |position| {
                let y = if position == 1.0 {
                    row_bottom
                } else {
                    row_top + position * cell_h
                };
                pixel_edge(y) as f32
            };
            let draw = edge(draw.start)..edge(draw.end);
            return (draw.start < draw.end).then_some((draw, samples));
        }
        let (row_top, cell_h) = if self.fills_cell {
            let pixel_top = pixel_edge(row_top);
            (
                pixel_top as f32,
                (pixel_edge(row_bottom) - pixel_top) as f32,
            )
        } else {
            (row_top, cell_h)
        };
        raster_terminal_glyph_y(
            self.fills_cell,
            row_top,
            cell_h,
            self.layout,
            offset,
            texture,
            ink_rows,
            raster_scale,
        )
    }

    pub fn raster_request<'a>(
        &self,
        drcs: Option<font41::DrcsContext<'a>>,
    ) -> font41::GlyphRasterRequest<'a> {
        font41::GlyphRasterRequest {
            font_id: self.font_id,
            glyph_id: self.glyph_id,
            cells_wide: self.cells_wide,
            synthetic_bold: self.synth_bold,
            drcs,
            foreground: [self.fg.red, self.fg.green, self.fg.blue],
            x_scale: self.x_scale,
            raster_scale: self.raster_scale(),
        }
    }

    pub fn raster_scale(&self) -> [f32; 2] {
        if self.font_id == font41::FontId::Drcs {
            return [1.0; 2];
        }
        let (_, scale_x, _) = self.layout.horizontal_layout();
        let (_, scale_y) = self.layout.size.vertical_layout(self.layout.row_offset);
        [scale_x.max(1.0), scale_y.max(1.0)]
    }
}

/// Texture filter mode for sampling a rasterized glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlyphSampling {
    /// Point-sample texels to preserve hard pixel edges in grid-aligned shapes
    /// and downloaded bitmaps.
    Nearest,
    /// Bilinearly filter inside the glyph's valid texel bounds so scaled
    /// outlines and sloped edges do not drop or duplicate scanlines.
    Linear,
}

pub fn glyph_sampling(
    font_id: font41::FontId,
    glyph_id: u16,
) -> GlyphSampling {
    match font_id {
        font41::FontId::Drcs | font41::FontId::Missing => GlyphSampling::Nearest,
        font41::FontId::CellGraphic => {
            if font41::cell_graphic_has_diagonals(glyph_id) {
                GlyphSampling::Linear
            } else {
                GlyphSampling::Nearest
            }
        }
        font41::FontId::Face(_) | font41::FontId::EmbeddedFallback | font41::FontId::Glossary => {
            GlyphSampling::Linear
        }
    }
}

/// Bitmap-relative texel bounds `[min_x, min_y, max_x, max_y]` used to clamp
/// linear filtering. Restricts vertical filtering to the glyph's ink rows when
/// the sample range stays inside them so fitted full-height glyphs do not bleed
/// empty outline padding along row boundaries.
pub fn glyph_sample_bounds(
    [width, height]: [u32; 2],
    sample_y: &Range<f32>,
    ink_rows: Option<(u32, u32)>,
) -> [f32; 4] {
    // Allow float32 rounding when `glyph_axis` recovers integer ink boundaries
    // from large screen-space coordinates.
    const INK_BOUND_EPSILON: f32 = 1e-2;
    let (min_y, max_y) = match ink_rows {
        Some((first, end)) if first < end && end <= height => (
            if sample_y.start >= first as f32 - INK_BOUND_EPSILON {
                first as f32
            } else {
                0.0
            },
            if sample_y.end <= end as f32 + INK_BOUND_EPSILON {
                end as f32
            } else {
                height as f32
            },
        ),
        _ => (0.0, height as f32),
    };
    [0.0, min_y, width as f32, max_y]
}

/// Positioned glyph quad and atlas-space texel coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AtlasQuad {
    pub positions: [[f32; 2]; 4],
    pub samples: [f32; 4],
    pub bounds: [f32; 4],
    /// Optional screen-space horizontal clip `[left, right]` applied after
    /// shear so synthetic italic glyphs clip cleanly to vertical cell edges.
    pub clip_x: Option<[f32; 2]>,
}

/// Bitmap metrics in texels, relative to the bitmap's own origin.
pub struct GlyphRaster {
    pub size: [u32; 2],
    pub bearing: [i32; 2],
    pub ink_rows: Option<(u32, u32)>,
    pub is_color: bool,
}

#[derive(Debug, Clone)]
pub struct TerminalGlyphPlacement {
    /// Draw range in screen pixels and sample range in bitmap-relative texels.
    pub x: (Range<f32>, Range<f32>),
    pub y: (Range<f32>, Range<f32>),
    /// Bitmap-relative texel clamp bounds `[min_x, min_y, max_x, max_y]`.
    pub sample_bounds: [f32; 4],
    pub sampling: GlyphSampling,
    /// Shear coefficient and screen-space baseline.
    pub shear: (f32, f32),
    /// Optional screen-space horizontal clip applied after shear.
    pub clip_x: Option<Range<f32>>,
}

impl TerminalGlyphPlacement {
    /// Translate the sample ranges and clamp bounds to the bitmap's position
    /// in the atlas.
    pub fn atlas_quad(
        &self,
        [atlas_x, atlas_y]: [u32; 2],
    ) -> AtlasQuad {
        let (x, tex_x) = &self.x;
        let (y, tex_y) = &self.y;
        let top = shear_offset(self.shear, y.start);
        let bottom = shear_offset(self.shear, y.end);
        let atlas_x = atlas_x as f32;
        let atlas_y = atlas_y as f32;
        let [min_x, min_y, max_x, max_y] = self.sample_bounds;
        AtlasQuad {
            positions: [
                [x.start + top, y.start],
                [x.end + top, y.start],
                [x.start + bottom, y.end],
                [x.end + bottom, y.end],
            ],
            samples: [
                atlas_x + tex_x.start,
                atlas_y + tex_y.start,
                atlas_x + tex_x.end,
                atlas_y + tex_y.end,
            ],
            bounds: [
                atlas_x + min_x,
                atlas_y + min_y,
                atlas_x + max_x,
                atlas_y + max_y,
            ],
            clip_x: self.clip_x.as_ref().map(|clip| [clip.start, clip.end]),
        }
    }
}

/// Clip in bitmap-relative texels so atlas packing never affects placement.
pub fn place_terminal_glyph(
    glyph: &CollectedGlyph,
    raster: GlyphRaster,
    [scale_x, scale_y]: [f32; 2],
    row_edges: (f32, f32),
    pitch: f32,
    layout: &FrameLayout,
    font_cell_h: u32,
) -> Option<TerminalGlyphPlacement> {
    let [width, height] = raster.size;
    if width == 0 || height == 0 {
        return None;
    }
    let [bearing_x, bearing_y] = raster.bearing;
    let x = raster_terminal_glyph_x(
        glyph,
        layout.gutter_px,
        pitch,
        layout.cell_w,
        bearing_x as f32 / scale_x + glyph.x_offset,
        0.0..width as f32,
        scale_x,
    )?;
    let ink_rows = terminal_ink_rows(raster.ink_rows, raster.is_color, layout.cell_h, font_cell_h);
    let y = glyph.raster_y(
        row_edges,
        layout.cell_h,
        layout.baseline - bearing_y as f32 / scale_y - glyph.y_offset,
        0.0..height as f32,
        ink_rows,
        scale_y,
    )?;
    // Only single-row non-filling glyphs fit against `ink_rows`; full-cell and
    // multi-row slices use the full bitmap bounds so hardware and software
    // backends match regardless of cached ink metadata.
    let clamp_ink_rows =
        (!glyph.fills_cell && glyph.layout.columns.is_none() && glyph.layout.size.rows() == 1)
            .then_some(ink_rows)
            .flatten();
    let sample_bounds = glyph_sample_bounds(raster.size, &y.1, clamp_ink_rows);
    let sampling = glyph_sampling(glyph.font_id, glyph.glyph_id);
    let shear = (
        italic_shear(glyph.synth_italic, glyph.layout),
        glyph
            .layout
            .baseline_y(row_edges.0, layout.cell_h, layout.baseline),
    );
    Some(TerminalGlyphPlacement {
        x,
        y,
        sample_bounds,
        sampling,
        shear,
        clip_x: None,
    })
}

pub fn shear_offset(
    (shear, baseline_y): (f32, f32),
    y: f32,
) -> f32 {
    shear * (baseline_y - y)
}

#[test]
fn clipped_italic_glyph_has_identical_placement_at_different_atlas_origins() {
    let layout = FrameLayout {
        cell_w: 10.0,
        cell_h: 20.25,
        baseline: 14.0,
        gutter_px: 3.0,
        tab_bar_h: 0.0,
        block_y_offset: 0.0,
        sticky_prompt_at_top: false,
    };
    let glyph = CollectedGlyph {
        font_id: font41::FontId::EmbeddedFallback,
        glyph_id: 1,
        cells_wide: 1,
        col: 2,
        x_scale: 1.0,
        x_offset: 0.5,
        y_offset: 0.0,
        fg: palette::Srgba::new(255, 255, 255, 255),
        synth_bold: false,
        synth_italic: true,
        layout: GlyphLayout::line(terminal41::LineAttr::Normal),
        fills_cell: false,
    };
    let placement = place_terminal_glyph(
        &glyph,
        GlyphRaster {
            size: [14, 26],
            bearing: [-2, 17],
            ink_rows: None,
            is_color: false,
        },
        [1.0, 1.0],
        (20.25, 40.5),
        10.0,
        &layout,
        20,
    )
    .unwrap();
    assert_eq!(placement.x, (21.0..35.0, 0.0..14.0));
    assert_eq!(placement.y, (20.25..40.5, 3.25..23.5));
    assert_eq!(placement.shear, (0.2126, 34.25));
    let bitmap = placement.atlas_quad([0, 0]);
    let atlas = placement.atlas_quad([169, 321]);
    assert_eq!(bitmap.positions, atlas.positions);
    assert!(atlas.positions[0][0] > 21.0 && atlas.positions[2][0] < 21.0);
    assert_eq!(bitmap.samples, [0.0, 3.25, 14.0, 23.5]);
    assert_eq!(atlas.samples, [169.0, 324.25, 183.0, 344.5]);
    assert_eq!(bitmap.bounds, [0.0, 0.0, 14.0, 26.0]);
    assert_eq!(atlas.bounds, [169.0, 321.0, 183.0, 347.0]);
}

#[derive(Clone, Copy)]
pub struct GlyphLayout {
    pub size: TextSize,
    pub row_offset: u8,
    /// An explicit block width in physical cells; ordinary glyphs can overhang.
    pub columns: Option<usize>,
    // Column within the OSC 66 text before applying its scale and alignment.
    cell_offset: u16,
    horizontal_fit: Option<HorizontalFit>,
}

#[derive(Clone, Copy)]
struct HorizontalFit {
    scale: f32,
    shift_px: f32,
}

impl GlyphLayout {
    pub fn new(
        size: TextSize,
        row_offset: u8,
        columns: Option<usize>,
    ) -> Self {
        Self {
            size,
            row_offset,
            columns,
            cell_offset: 0,
            horizontal_fit: None,
        }
    }

    pub fn line(line_attr: terminal41::LineAttr) -> Self {
        let (size, row_offset) = line_attr.text_layout();
        Self::new(size, row_offset, None)
    }

    fn horizontal_layout(self) -> (f32, f32, f32) {
        let (left, base_scale) = self.size.horizontal_layout(self.columns.unwrap_or(0));
        let (scale, shift) = self.horizontal_fit.map_or((base_scale, 0.0), |fit| {
            (base_scale * fit.scale, fit.shift_px)
        });
        (left, scale, shift)
    }

    pub fn baseline_y(
        self,
        row_top: f32,
        cell_h: f32,
        baseline: f32,
    ) -> f32 {
        let (top, scale) = self.size.vertical_layout(self.row_offset);
        row_top + top * cell_h + baseline * scale
    }
}

fn glyph_axis(
    origin: f32,
    scale: f32,
    texture: Range<f32>,
    clip: Range<f32>,
) -> Option<(Range<f32>, Range<f32>)> {
    let start = origin.max(clip.start);
    let end = (origin + (texture.end - texture.start) * scale).min(clip.end);
    if end <= start {
        return None;
    }
    let sample = |position| texture.start + (position - origin) / scale;
    Some((start..end, sample(start)..sample(end)))
}

#[derive(Debug, Clone)]
pub struct GlyphPlacement {
    pub x: Range<f32>,
    pub y: Range<f32>,
    pub sample_x: Range<f32>,
    pub sample_y: Range<f32>,
    pub sample_bounds: [f32; 4],
    pub sampling: GlyphSampling,
}

impl GlyphPlacement {
    pub fn atlas_quad(
        &self,
        [atlas_x, atlas_y]: [u32; 2],
    ) -> AtlasQuad {
        let atlas_x = atlas_x as f32;
        let atlas_y = atlas_y as f32;
        let [min_x, min_y, max_x, max_y] = self.sample_bounds;
        AtlasQuad {
            positions: [
                [self.x.start, self.y.start],
                [self.x.end, self.y.start],
                [self.x.start, self.y.end],
                [self.x.end, self.y.end],
            ],
            samples: [
                atlas_x + self.sample_x.start,
                atlas_y + self.sample_y.start,
                atlas_x + self.sample_x.end,
                atlas_y + self.sample_y.end,
            ],
            bounds: [
                atlas_x + min_x,
                atlas_y + min_y,
                atlas_x + max_x,
                atlas_y + max_y,
            ],
            clip_x: None,
        }
    }
}

pub fn place_overlay_glyph(
    label: &crate::overlay::Label,
    glyph: &font41::ShapedGlyph,
    raster: GlyphRaster,
    layout: &FrameLayout,
    text_band: Option<(f32, f32)>,
    font_cell_h: f32,
) -> Option<GlyphPlacement> {
    let [width, height] = raster.size.map(|size| size as f32);
    if width == 0.0 || height == 0.0 {
        return None;
    }
    let [bearing_x, bearing_y] = raster.bearing;
    let x =
        (label.x + glyph.col as f32 * layout.cell_w + bearing_x as f32 + glyph.x_offset).floor();
    let offset = layout.baseline - bearing_y as f32 - glyph.y_offset;
    let (y, sample_y) = if let Some(band) = label.text_band.or(text_band) {
        overlay_glyph_y(offset, 0.0..height, band, font_cell_h)?
    } else {
        let y = label.y + offset;
        let y = if label.round_y_up {
            y.ceil()
        } else {
            y.floor()
        };
        (y..y + height, 0.0..height)
    };
    let sample_bounds = glyph_sample_bounds(raster.size, &sample_y, raster.ink_rows);
    let sampling = glyph_sampling(glyph.font_id, glyph.glyph_id);
    Some(GlyphPlacement {
        x: x..x + width,
        sample_x: 0.0..width,
        y,
        sample_y,
        sample_bounds,
        sampling,
    })
}

fn overlay_glyph_y(
    offset: f32,
    texture: Range<f32>,
    band: (f32, f32),
    font_cell_h: f32,
) -> Option<(Range<f32>, Range<f32>)> {
    let scale = ((band.1 - band.0) / font_cell_h.max(1.0)).min(1.0);
    if scale <= 0.0 {
        return None;
    }
    glyph_axis(band.0 + offset * scale, scale, texture, band.0..band.1)
}

pub fn glyph_y(
    row_top: f32,
    cell_h: f32,
    layout: GlyphLayout,
    offset: f32,
    texture: Range<f32>,
) -> Option<(Range<f32>, Range<f32>)> {
    terminal_glyph_y(false, row_top, cell_h, layout, offset, texture, None)
}

fn terminal_ink_rows(
    ink_rows: Option<(u32, u32)>,
    is_color: bool,
    cell_h: f32,
    font_cell_h: u32,
) -> Option<(u32, u32)> {
    ink_rows.filter(|_| !is_color || cell_h < font_cell_h as f32)
}

pub fn terminal_glyph_y(
    fills_cell: bool,
    row_top: f32,
    cell_h: f32,
    layout: GlyphLayout,
    offset: f32,
    texture: Range<f32>,
    ink_rows: Option<(u32, u32)>,
) -> Option<(Range<f32>, Range<f32>)> {
    raster_terminal_glyph_y(
        fills_cell, row_top, cell_h, layout, offset, texture, ink_rows, 1.0,
    )
}

pub fn raster_terminal_glyph_y(
    fills_cell: bool,
    row_top: f32,
    cell_h: f32,
    layout: GlyphLayout,
    offset: f32,
    texture: Range<f32>,
    ink_rows: Option<(u32, u32)>,
    raster_scale: f32,
) -> Option<(Range<f32>, Range<f32>)> {
    let (top, scale) = layout.size.vertical_layout(layout.row_offset);
    let origin = row_top + top * cell_h;
    let row = row_top..row_top + cell_h;
    if fills_cell && layout.columns.is_none() {
        let sample_scale = scale * cell_h / (texture.end - texture.start);
        return glyph_axis(origin, sample_scale, texture, row);
    }

    let y = origin + offset * scale;
    let y = if layout.columns.is_none() && scale == 1.0 {
        y.floor()
    } else {
        y
    };
    let scale = scale / raster_scale;
    let (y, scale) = if layout.columns.is_none()
        && layout.size.rows() == 1
        && let Some((first, end)) = ink_rows
    {
        let scale = (cell_h / (end - first) as f32).min(scale);
        let y = y.max(row.start - first as f32 * scale);
        (y.min(row.end - end as f32 * scale), scale)
    } else {
        (y, scale)
    };
    // The row cache paints each band independently.
    glyph_axis(y, scale, texture, row)
}

#[test]
fn find_text_fits_inside_its_band_without_covering_the_row_above() {
    let (position, texture) = overlay_glyph_y(-2.0, 0.0..18.0, (27.0, 37.0), 20.0).unwrap();
    assert_eq!(position, 27.0..35.0);
    assert_eq!(texture, 2.0..18.0);
}

#[test]
fn double_height_full_blocks_fill_each_row_at_a_fractional_pitch() {
    let top = terminal_glyph_y(
        true,
        0.0,
        16.5,
        GlyphLayout::line(terminal41::LineAttr::DoubleHeightTop),
        0.0,
        0.0..16.0,
        None,
    );
    let bottom = terminal_glyph_y(
        true,
        16.5,
        16.5,
        GlyphLayout::line(terminal41::LineAttr::DoubleHeightBottom),
        0.0,
        0.0..16.0,
        None,
    );
    assert_eq!(top, Some((0.0..16.5, 0.0..8.0)));
    assert_eq!(bottom, Some((16.5..33.0, 8.0..16.0)));
}

#[cfg(test)]
fn glyph_x(
    cell_left: f32,
    cell_w: f32,
    layout: GlyphLayout,
    offset: f32,
    texture: Range<f32>,
) -> Option<(Range<f32>, Range<f32>)> {
    raster_glyph_x(cell_left, cell_w, layout, offset, texture, 1.0)
}

/// Use the same pixel boundaries as the background for adjacent cell graphics.
fn raster_terminal_glyph_x(
    glyph: &CollectedGlyph,
    gutter: f32,
    pitch: f32,
    cell_w: f32,
    offset: f32,
    texture: Range<f32>,
    raster_scale: f32,
) -> Option<(Range<f32>, Range<f32>)> {
    let col = f32::from(glyph.col);
    let left = gutter + col * pitch;
    if glyph.fills_cell {
        let edge = |column| pixel_edge(gutter + column * pitch) as f32;
        let width = f32::from(glyph.cells_wide);
        if let Some(columns) = glyph.layout.columns {
            let (align, scale) = glyph.layout.size.horizontal_layout(columns);
            let index = f32::from(glyph.layout.cell_offset);
            let start = edge(col + align + index * scale);
            let end = edge(col + align + (index + width) * scale);
            let sample_scale = (end - start) / (texture.end - texture.start);
            return glyph_axis(
                start,
                sample_scale,
                texture,
                edge(col)..edge(col + columns as f32),
            );
        }
        let draw = edge(col)..edge(col + width);
        return (draw.start < draw.end).then_some((draw, texture));
    }
    let left = if glyph.layout.columns.is_none() {
        pixel_edge(left) as f32
    } else {
        left
    };
    raster_glyph_x(left, cell_w, glyph.layout, offset, texture, raster_scale)
}

pub fn raster_glyph_x(
    cell_left: f32,
    cell_w: f32,
    layout: GlyphLayout,
    offset: f32,
    texture: Range<f32>,
    raster_scale: f32,
) -> Option<(Range<f32>, Range<f32>)> {
    let (left, scale, shift) = layout.horizontal_layout();
    let x = cell_left + left * cell_w + offset * scale + shift;
    let (x, clip) = if let Some(columns) = layout.columns {
        (x, cell_left..cell_left + columns as f32 * cell_w)
    } else {
        (x.floor(), f32::NEG_INFINITY..f32::INFINITY)
    };
    glyph_axis(x, scale / raster_scale, texture, clip)
}

fn italic_shear(
    synth_italic: bool,
    layout: GlyphLayout,
) -> f32 {
    if synth_italic && layout.columns.is_none() {
        0.2126
    } else {
        0.0
    }
}

fn fit_kitty_grapheme(
    fonts: &FontSystem,
    glyphs: &[font41::ShapedGlyph],
    size: TextSize,
    columns: usize,
) -> Option<HorizontalFit> {
    let (left, scale) = size.horizontal_layout(columns);
    let cell_width = fonts.cell_width() as f32;
    let start = left * cell_width;
    let end = columns as f32 * cell_width;
    let mut bounds = glyphs.iter().map(|glyph| fonts.outline_x_bounds(glyph));
    let (mut ink_left, mut ink_right) = bounds.next()??;
    for bound in bounds {
        let (left, right) = bound?;
        ink_left = ink_left.min(left);
        ink_right = ink_right.max(right);
    }
    if start + ink_left * scale >= 0.0 && start + ink_right * scale <= end {
        return None;
    }

    // Keep the whole symbol inside the block without letting its ink overlap
    // the next character. Shift overhangs in first; only shrink oversized ink.
    let fit_scale = ((end - start) / ((ink_right - ink_left) * scale)).min(1.0);
    let min_shift = -start - ink_left * scale * fit_scale;
    let max_shift = end - start - ink_right * scale * fit_scale;
    let shift_px = 0.0_f32.max(min_shift).min(max_shift);
    Some(HorizontalFit {
        scale: fit_scale,
        shift_px,
    })
}

/// Shape a row's visible cells into positioned glyphs using non-cursor cell
/// colors. Block cursor recoloring happens later during glyph emission so
/// cursor movement and blinking never split ligature runs.
pub fn collect_row_glyphs(
    font_system: &mut FontSystem,
    snap: &TermSnapshot,
    snap_row: &RowSnapshot,
    visible_cols: u32,
    blink_off: bool,
    rapid_blink_off: bool,
) -> Vec<CollectedGlyph> {
    let drcs = Some(drcs_context(snap));
    let paintable_cols = row_paintable_cols(snap_row);
    let visible_cols = (visible_cols as usize).min(paintable_cols);
    let sized_text = valid_sized_text(snap_row, paintable_cols);
    let attrs = &snap_row.attrs[..paintable_cols];
    let cells = plain_row_cells(snap_row, attrs, sized_text.clone());
    let foregrounds = (0..cells.len())
        .map(|col| {
            let color = resolve_painted_row_cell(snap, snap_row, col as u32, None, false).fg;
            u32::from_be_bytes([color.alpha, color.red, color.green, color.blue])
        })
        .collect::<Vec<_>>();
    let bold_enabled = bold_glyph_enabled(snap);
    let shape_attrs;
    let attrs = if bold_enabled {
        attrs
    } else {
        shape_attrs = attrs
            .iter()
            .map(|&attr| attr - CellAttrs::BOLD)
            .collect::<Vec<_>>();
        &shape_attrs
    };
    let shaped = font_system.shape_styled_row(&cells, attrs, Some(&foregrounds), drcs);
    let mut collected = Vec::with_capacity(shaped.len());

    let mut collect =
        |font_system: &FontSystem, sg: font41::ShapedGlyph, col: u16, x: f32, layout| {
            let cell_attrs = snap_row.attrs[col as usize];
            if cell_attrs.contains(CellAttrs::HIDDEN) {
                return;
            }
            if blink_animation_enabled(snap, cell_attrs)
                && cell_attrs.contains(CellAttrs::BLINK)
                && blink_off
            {
                return;
            }
            if blink_animation_enabled(snap, cell_attrs)
                && cell_attrs.contains(CellAttrs::RAPID_BLINK)
                && rapid_blink_off
            {
                return;
            }

            let wants_bold = cell_attrs.contains(CellAttrs::BOLD) && bold_enabled;
            let wants_italic = cell_attrs.contains(CellAttrs::ITALIC);
            let synth_bold = wants_bold && font_system.needs_synthetic_bold(sg.font_id);
            let fills_cell = match sg.font_id {
                font41::FontId::CellGraphic | font41::FontId::Glossary => true,
                font41::FontId::Drcs => {
                    drcs.is_some_and(|context| font41::drcs_fills_cell(context, sg.glyph_id))
                }
                _ => false,
            };
            // Shear would shift cell graphics outside the cells they tile.
            let synth_italic =
                wants_italic && !fills_cell && !font_system.font_is_italic(sg.font_id);

            let [alpha, red, green, blue] = foregrounds[usize::from(col)].to_be_bytes();

            collected.push(CollectedGlyph {
                fills_cell,
                font_id: sg.font_id,
                glyph_id: sg.glyph_id,
                cells_wide: sg.cells_wide,
                col,
                x_scale: sg.x_scale,
                x_offset: x + sg.x_offset,
                y_offset: sg.y_offset,
                fg: palette::Srgba::new(red, green, blue, alpha),
                synth_bold,
                synth_italic,
                layout,
            });
        };

    let line_layout = GlyphLayout::line(snap_row.line_attr);
    for mut sg in shaped {
        if usize::from(sg.col) < visible_cols
            && !terminal41::is_kitty_unicode_placeholder_cell(&cells[sg.col as usize])
        {
            let col = sg.col;
            // Shaping sees spaces in place of hidden and explicitly sized
            // text. Those cells are still occupied.
            if sg.font_id == font41::FontId::Glossary && sg.cells_wide == 2 {
                let next = usize::from(col) + 1;
                if next >= visible_cols
                    || snap_row.sized_text_at(next).is_some()
                    || !matches!(snap_row.cells[next].as_str(), "" | " ")
                {
                    sg.cells_wide = 1;
                }
            }
            collect(font_system, sg, col, 0.0, line_layout);
        }
    }
    for slice in sized_text {
        if slice.col >= visible_cols
            || slice.text.as_str() == " "
            || snap_row.attrs[slice.col].contains(CellAttrs::HIDDEN)
        {
            continue;
        }
        let (shaped, layout, single_grapheme) =
            shape_sized_text(font_system, slice, attrs[slice.col], drcs);
        for mut sg in shaped {
            if sg.font_id == font41::FontId::Glossary {
                // OSC 66 owns the span. Its scale is applied by the layout.
                sg.cells_wide = if single_grapheme {
                    (slice.width / usize::from(slice.size.columns_per_cell())).clamp(1, 7) as u8
                } else {
                    1
                };
            }
            let x = f32::from(sg.col) * font_system.cell_width() as f32;
            let layout = GlyphLayout {
                cell_offset: sg.col,
                ..layout
            };
            collect(font_system, sg, slice.col as u16, x, layout);
        }
    }

    collected
}

fn valid_sized_text(
    row: &RowSnapshot,
    cols: usize,
) -> impl Iterator<Item = &terminal41::TextSlice> + Clone {
    row.sized_text.iter().filter(move |slice| {
        slice.width != 0
            && cols
                .checked_sub(slice.col)
                .is_some_and(|remaining| slice.width <= remaining)
    })
}

fn plain_row_cells<'a>(
    row: &'a RowSnapshot,
    attrs: &[CellAttrs],
    sized_text: impl Iterator<Item = &'a terminal41::TextSlice>,
) -> std::borrow::Cow<'a, [SmolStr]> {
    let cells = &row.cells[..attrs.len()];
    if row.sized_text.is_empty() && !attrs.iter().any(|attrs| attrs.contains(CellAttrs::HIDDEN)) {
        return std::borrow::Cow::Borrowed(cells);
    }
    let mut cells = cells.to_vec();
    for (cell, attrs) in cells.iter_mut().zip(attrs) {
        if attrs.contains(CellAttrs::HIDDEN) && !cell.is_empty() {
            *cell = SmolStr::new_inline(" ");
        }
    }
    for slice in sized_text {
        cells[slice.columns()].fill(SmolStr::new_inline(" "));
    }
    std::borrow::Cow::Owned(cells)
}

fn shape_sized_text(
    font_system: &mut FontSystem,
    slice: &terminal41::TextSlice,
    attrs: CellAttrs,
    drcs: Option<font41::DrcsContext<'_>>,
) -> (Vec<font41::ShapedGlyph>, GlyphLayout, bool) {
    let (_, scale_x) = slice.size.horizontal_layout(slice.width);
    let max_cells = (slice.width as f32 / scale_x).ceil() as usize;
    let mut cells = Vec::with_capacity(max_cells);
    let graphemes = slice.text.graphemes(true);
    let single_grapheme = graphemes.clone().take(2).count() == 1;
    for cluster in graphemes {
        let width = terminal41::sized_grapheme_width(cluster).max(1);
        if cells.len() >= max_cells {
            break;
        }
        cells.push(SmolStr::new(cluster));
        if width == 2 && cells.len() < max_cells {
            cells.push(SmolStr::default());
        }
    }
    let attrs = vec![attrs; cells.len()];
    let shaped = font_system.shape_row_with_drcs(&cells, &attrs, drcs);
    let horizontal_fit = if single_grapheme {
        fit_kitty_grapheme(font_system, &shaped, slice.size, slice.width)
    } else {
        None
    };
    let layout = GlyphLayout {
        horizontal_fit,
        ..GlyphLayout::new(slice.size, slice.row_offset, Some(slice.width))
    };
    (shaped, layout, single_grapheme)
}

pub fn drcs_context(snap: &TermSnapshot) -> font41::DrcsContext<'_> {
    font41::DrcsContext {
        geometry: drcs_geometry_class(snap),
        glyphs: &snap.drcs_glyphs,
    }
}

pub fn drcs_geometry_class(snap: &TermSnapshot) -> font41::DrcsGeometryClass {
    match (snap.viewport_cols, snap.total_rows) {
        (0..=80, 0..=24) => font41::DrcsGeometryClass::Col80Line24,
        (81.., 0..=24) => font41::DrcsGeometryClass::Col132Line24,
        (0..=80, 25..=36) => font41::DrcsGeometryClass::Col80Line36,
        (81.., 25..=36) => font41::DrcsGeometryClass::Col132Line36,
        (0..=80, 37..) => font41::DrcsGeometryClass::Col80Line48,
        (81.., 37..) => font41::DrcsGeometryClass::Col132Line48,
    }
}

/// Return the visible preedit cells and their starting byte offset in `text`.
/// Give the selected byte range priority over surrounding text.
pub(crate) fn preedit_window(
    text: &str,
    (start, end): (usize, usize),
    cols: usize,
    fonts: &mut FontSystem,
) -> (usize, Vec<SmolStr>) {
    let (start, end) = (start.min(end), start.max(end));
    let mut measure = |g: &str| label_columns(fonts, CellAttrs::empty(), g);
    let prefix = measured_cells(text, cols, &mut measure);
    let prefix_end: usize = prefix.iter().map(|cell| cell.len()).sum();
    if prefix_end == text.len() || cols == 0 {
        return (0, prefix);
    }

    if !prefix.is_empty() && end <= prefix_end {
        return (0, prefix);
    }

    let boundary = text
        .grapheme_indices(true)
        .find(|(byte, grapheme)| *byte >= start || (start < end && *byte + grapheme.len() > start))
        .map_or(text.len(), |(byte, _)| byte);

    // Reserve space for the selection before filling in preceding context.
    let mut remaining = cols;
    for (byte, grapheme) in text[boundary..].grapheme_indices(true) {
        if boundary + byte >= end {
            break;
        }
        let width = measure(grapheme);
        if width > remaining {
            break;
        }
        remaining -= width;
    }
    let mut offset = boundary;
    for (byte, grapheme) in text[..boundary].grapheme_indices(true).rev() {
        let width = measure(grapheme);
        if width > remaining {
            break;
        }
        offset = byte;
        remaining -= width;
    }
    let cells = measured_cells(&text[offset..], cols, &mut measure);
    if !cells.is_empty() {
        return (offset, cells);
    }

    let mut fits = |(_, grapheme): &(usize, &str)| measure(grapheme) <= cols;
    let nearby = text[boundary..]
        .grapheme_indices(true)
        .find(&mut fits)
        .map(|(byte, _)| boundary + byte)
        .or_else(|| {
            text[..boundary]
                .grapheme_indices(true)
                .rev()
                .find(fits)
                .map(|(byte, _)| byte)
        });
    nearby.map_or((0, prefix), |byte| {
        (byte, measured_cells(&text[byte..], cols, measure))
    })
}

pub fn chrome_cells(
    text: &str,
    limit: usize,
) -> Vec<SmolStr> {
    measured_cells(text, limit, chrome_grapheme_width)
}

pub(crate) fn measured_cells(
    text: &str,
    limit: usize,
    mut measure: impl FnMut(&str) -> usize,
) -> Vec<SmolStr> {
    let mut cells = Vec::new();
    for grapheme in text.graphemes(true) {
        let width = measure(grapheme);
        if width > limit - cells.len() {
            break;
        }
        cells.push(SmolStr::new(grapheme));
        cells.resize(cells.len() + width - 1, SmolStr::default());
    }
    cells
}

pub(crate) fn chrome_grapheme_width(grapheme: &str) -> usize {
    terminal41::chrome_grapheme_columns(grapheme, || 1).max(1)
}

/// Hit testing, consent pagination and history checkpoints also run without a
/// font context. Reserve enough space for either width of an ambiguous glyph.
pub(crate) fn reserved_columns(grapheme: &str) -> usize {
    terminal41::chrome_grapheme_columns(grapheme, || 2).max(1)
}

pub(crate) fn label_columns(
    fonts: &mut FontSystem,
    attrs: CellAttrs,
    grapheme: &str,
) -> usize {
    terminal41::chrome_grapheme_columns(grapheme, || fonts.ambiguous_columns(grapheme, attrs))
        .max(1)
}

/// Fit a single-line label to the same grid used to shape its glyphs.
pub fn truncate_label(
    fonts: &mut FontSystem,
    attrs: CellAttrs,
    label: &str,
    max_cells: usize,
) -> String {
    truncate_measured_label(label, max_cells, |g| label_columns(fonts, attrs, g))
}

fn truncate_measured_label(
    text: &str,
    max_cells: usize,
    mut measure: impl FnMut(&str) -> usize,
) -> String {
    let mut cells = 0;
    for (offset, grapheme) in text.grapheme_indices(true) {
        let width = measure(grapheme);
        if grapheme.contains(['\n', '\r']) || cells + width > max_cells {
            let Some(budget) = max_cells.checked_sub(measure("\u{2026}")) else {
                return String::new();
            };
            let mut end = offset;
            for (start, previous) in text[..offset].grapheme_indices(true).rev() {
                if cells <= budget {
                    break;
                }
                cells -= measure(previous);
                end = start;
            }
            return format!("{}\u{2026}", &text[..end]);
        }
        cells += width;
    }
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_preedit_keeps_the_grapheme_intersecting_the_start_of_selection() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let (offset, cells) = preedit_window("ae\u{301}x", (2, 4), 1, &mut fonts);
        assert_eq!(offset, 1);
        assert_eq!(cells.concat(), "e\u{301}");
    }

    #[test]
    fn drcs_geometry_class_buckets_to_nearest_compatible_size() {
        use font41::DrcsGeometryClass::*;
        use terminal41::terminal_snapshot_buffer;
        use terminal41::test_support::TestTerm;

        for (cols, rows, class) in [
            (80, 24, Col80Line24),
            (80, 30, Col80Line36),
            (80, 60, Col80Line48),
            (100, 30, Col132Line36),
        ] {
            let mut term = TestTerm::new(cols, rows, 0, 16, 8);
            let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
            assert_eq!(drcs_geometry_class(snapshots.read()), class);
        }
    }

    #[test]
    fn double_height_glyph_halves_meet_at_the_same_target_resolution_atlas_coordinate() {
        let top = raster_terminal_glyph_y(
            false,
            0.0,
            20.25,
            GlyphLayout::line(terminal41::LineAttr::DoubleHeightTop),
            1.125,
            64.0..104.0,
            None,
            2.0,
        )
        .expect("top half");
        let bottom = raster_terminal_glyph_y(
            false,
            20.25,
            20.25,
            GlyphLayout::line(terminal41::LineAttr::DoubleHeightBottom),
            1.125,
            64.0..104.0,
            None,
            2.0,
        )
        .expect("bottom half");

        assert_eq!(top, (2.25..20.25, 64.0..82.0));
        assert_eq!(bottom, (20.25..40.5, 82.0..102.25));
    }

    #[test]
    fn kitty_text_shares_row_clipping_and_has_a_horizontal_boundary() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b]66;s=2:n=1:d=2:v=2:h=1;A\x07");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let cursor = crate::layout::text_cursor(snap, 1, 1);
        assert_eq!(cursor.rows, 0..2);
        assert_eq!((cursor.col, cursor.width), (0, 2));
        let layouts = [&snap.rows[0].sized_text[0], &snap.rows[1].sized_text[0]]
            .map(|slice| GlyphLayout::new(slice.size, slice.row_offset, Some(slice.width)));

        assert_eq!(
            glyph_x(0.0, 8.0, layouts[0], 0.0, 32.0..44.0),
            Some((8.0..16.0, 32.0..40.0))
        );
        assert_eq!(
            glyph_y(0.0, 16.0, layouts[0], 3.0, 0.0..12.0),
            Some((11.0..16.0, 0.0..5.0))
        );
        assert_eq!(
            glyph_y(16.0, 16.0, layouts[1], 3.0, 0.0..12.0),
            Some((16.0..23.0, 5.0..12.0))
        );
    }

    #[test]
    fn sized_text_crossing_a_short_color_array_is_skipped() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"A\x1b]66;w=3:s=2;B\x07");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let mut row = (*snap.rows[0]).clone();
        assert_eq!(row.sized_text[0].columns(), 1..7);

        let full = collect_row_glyphs(&mut fonts, snap, &row, 80, false, false);
        assert!(full.iter().any(|glyph| glyph.layout.columns == Some(6)));
        row.fg.truncate(2);
        let truncated = collect_row_glyphs(&mut fonts, snap, &row, 80, false, false);
        assert!(truncated.iter().all(|glyph| glyph.layout.columns.is_none()));
        assert_eq!(truncated[0].glyph_id, full[0].glyph_id);
        assert_eq!(truncated[0].col, 0);
    }

    #[test]
    fn scaled_registration_is_rasterized_at_the_requested_size() {
        let mut fonts = FontSystem::embedded(16., 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b_25a1;r;cp=100000;AAEAAAAAAAAAAAADAAAxIREhA+j8GAPo\x1b\\");
        term.process("\x1b]66;w=3:s=2;\u{100000}\x07".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let glyphs = collect_row_glyphs(&mut fonts, snap, &snap.rows[0], 80, false, false);
        let glyph = glyphs
            .iter()
            .find(|g| g.font_id == font41::FontId::Glossary)
            .unwrap();
        let ctx = font41::DrcsContext {
            glyphs: &snap.drcs_glyphs,
            geometry: drcs_geometry_class(snap),
        };
        let raster = glyph.raster_request(Some(ctx)).rasterize(&fonts);
        assert_eq!(raster.width, 6 * fonts.cell_width());
        assert_eq!(raster.height, 2 * fonts.cell_height());
    }

    #[test]
    fn registered_glyphs_respect_explicit_spans_and_occupied_cells() {
        let mut fonts = FontSystem::embedded(16., 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b_25a1;r;cp=100000;width=2;AAEAAAAAAAAAAAADAAAxIREhA+j8GAPo\x1b\\");
        term.process("\x1b[3m\u{100000}\x1b]66;w=3;\u{100000}\x07\u{100000} ".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let mut glyphs = collect_row_glyphs(&mut fonts, snap, &snap.rows[0], 80, false, false);
        glyphs.retain(|g| g.font_id == font41::FontId::Glossary);
        glyphs.sort_by_key(|g| g.col);
        assert!(glyphs.iter().all(|g| !g.synth_italic));
        assert_eq!(
            glyphs
                .iter()
                .map(|g| (g.col, g.cells_wide))
                .collect::<Vec<_>>(),
            [(0, 1), (1, 3), (4, 2)]
        );
    }

    #[test]
    fn kitty_text_fits_a_wide_symbol_in_one_column_without_cropping_ink() {
        let mut fonts = FontSystem::embedded(20.0, 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process("\x1b]66;w=1;Ｍ\x07X".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let row = &snap.rows[0];
        assert_eq!(row.cells[1], "X");

        let glyphs = collect_row_glyphs(&mut fonts, snap, row, 2, false, false);
        let glyph = glyphs
            .iter()
            .find(|glyph| glyph.col == 0 && glyph.layout.columns.is_some())
            .unwrap();
        let raster = font41::GlyphRasterRequest {
            raster_scale: [1.0; 2],
            x_scale: 1.0,
            ..glyph.raster_request(None)
        }
        .rasterize(&fonts);
        let ink: Vec<_> = raster
            .bitmap
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel[3] != 0)
            .map(|(index, _)| (index as u32 % raster.width) as f32)
            .collect();
        let ink_left = ink.iter().copied().reduce(f32::min).unwrap();
        let ink_right = ink.iter().copied().reduce(f32::max).unwrap() + 1.0;
        let width = fonts.cell_width() as f32;
        assert!(ink_right - ink_left > width);

        let (draw, samples) = glyph_x(
            0.0,
            width,
            glyph.layout,
            raster.bearing_x as f32 + glyph.x_offset,
            0.0..raster.width as f32,
        )
        .unwrap();
        assert!(draw.start >= 0.0 && draw.end <= width);
        assert!(samples.start <= ink_left + 0.001 && samples.end >= ink_right - 0.001);
    }

    #[test]
    fn glyphs_keep_resolved_colors_at_their_origin_columns() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b[38;2;17;83;149mA \x1b[2mBC");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let row = &snap.rows[0];
        let glyphs = collect_row_glyphs(&mut fonts, snap, row, 4, false, false);
        assert!(glyphs.iter().any(|glyph| glyph.col == 3));
        for glyph in &glyphs {
            let expected = resolve_painted_cell(snap, row, 0, glyph.col.into(), None, false);
            assert_eq!(glyph.fg, expected.fg);
        }

        let cursor = Some((0, 3));
        let layout = FrameLayout::new(&fonts, 0, false, fonts.cell_height());
        let ctx = crate::paint::RowEmitContext::new(
            snap,
            row,
            &layout,
            (0.0, layout.cell_h),
            false,
            cursor,
        );
        let mut sink = crate::test_support::RecordingRowGlyphSink::default();
        crate::paint::emit_row_glyphs(&mut sink, &mut fonts, &ctx, &glyphs);
        let cursor_left = 3.0 * layout.cell_w;
        assert!(sink.glyphs.iter().any(|recorded| {
            recorded.placement.x.0.start >= cursor_left
                && recorded.fg == resolve_painted_cell(snap, row, 0, 3, cursor, false).fg
        }));
    }

    #[test]
    fn a_ligature_cannot_span_different_foreground_opacities() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        // The embedded Fairfax HD face has a ligature for U+E026 followed by
        // U+E041.
        term.process(
            "\x1b]21;1=red@0.5;2=red\x07\x1b[31m\u{e026}\u{e041}\r\n\u{e026}\x1b[32m\u{e041}"
                .as_bytes(),
        );
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let collect = |fonts: &mut FontSystem, row: u32| {
            collect_row_glyphs(fonts, snap, &snap.rows[row as usize], 2, false, false)
        };
        let joined = collect(&mut fonts, 0);
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].cells_wide, 2);

        let split = collect(&mut fonts, 1);
        let styles: Vec<_> = split.iter().map(|glyph| (glyph.col, glyph.fg)).collect();
        assert_eq!(
            styles,
            [
                (0, palette::Srgba::new(255, 0, 0, 128)),
                (1, palette::Srgba::new(255, 0, 0, 255)),
            ]
        );
    }

    #[test]
    fn bold_without_a_bold_face_thickens_outline_ink() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"H\x1b[1mH");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        // Before installing system fonts both glyphs use the embedded fallback.
        for supersample in [1, 4] {
            let mut fonts = FontSystem::embedded(16.0, supersample);
            let glyphs = collect_row_glyphs(&mut fonts, snap, &snap.rows[0], 2, false, false);
            let [regular, bold] = glyphs.as_slice() else {
                panic!("expected two glyphs");
            };
            assert_eq!(
                (regular.font_id, regular.glyph_id),
                (bold.font_id, bold.glyph_id)
            );
            assert!(!regular.synth_bold);
            assert!(bold.synth_bold);
            let coverage = |glyph: &CollectedGlyph| {
                let raster = glyph.raster_request(None).rasterize(&fonts);
                assert!(!raster.is_color);
                raster
                    .bitmap
                    .iter()
                    .skip(3)
                    .step_by(4)
                    .map(|&alpha| u32::from(alpha))
                    .sum::<u32>()
            };
            assert!(coverage(bold) > coverage(regular));
        }
    }

    #[test]
    fn kitty_scaled_outline_uses_native_pixels_across_row_slices() {
        let mut fonts = FontSystem::embedded(16.0, 4);
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b]66;s=3:n=1:d=2;O\x07");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        let cell_w = fonts.cell_width() as f32;
        let cell_h = fonts.cell_height() as f32;
        let mut previous = None;
        let mut visible_rows = 0;
        for row in 0..3 {
            let glyphs =
                collect_row_glyphs(&mut fonts, snap, &snap.rows[row as usize], 3, false, false);
            let [glyph] = glyphs.as_slice() else {
                panic!("expected one scaled glyph per slice");
            };
            let scale = glyph.raster_scale();
            assert_eq!(scale, [1.5; 2]);
            let request = glyph.raster_request(None);
            let raster = request.rasterize(&fonts);
            let base = font41::GlyphRasterRequest {
                raster_scale: [1.0; 2],
                x_scale: 1.0,
                synthetic_bold: false,
                ..request
            }
            .rasterize(&fonts);
            assert!(raster.width > base.width && raster.height > base.height);
            let (draw_x, tex_x) = raster_glyph_x(
                0.0,
                cell_w,
                glyph.layout,
                raster.bearing_x as f32 / scale[0] + glyph.x_offset,
                0.0..raster.width as f32,
                scale[0],
            )
            .unwrap();
            assert_eq!(draw_x.end - draw_x.start, tex_x.end - tex_x.start);
            assert!(draw_x.start >= 0.0 && draw_x.end <= 3.0 * cell_w);
            let row_top = row as f32 * cell_h;
            if let Some((draw_y, tex_y)) = raster_terminal_glyph_y(
                false,
                row_top,
                cell_h,
                glyph.layout,
                fonts.baseline_offset() - raster.bearing_y as f32 / scale[1] - glyph.y_offset,
                0.0..raster.height as f32,
                raster.ink_rows(),
                scale[1],
            ) {
                assert!((draw_y.end - draw_y.start - (tex_y.end - tex_y.start)).abs() < 0.001);
                assert!(draw_y.start >= row_top && draw_y.end <= row_top + cell_h);
                if let Some((draw_end, tex_end)) = previous {
                    assert_eq!(draw_y.start, draw_end);
                    assert_eq!(tex_y.start, tex_end);
                }
                previous = Some((draw_y.end, tex_y.end));
                visible_rows += 1;
            }
        }
        assert_eq!(visible_rows, 2);
    }

    #[test]
    fn fairfax_stacked_accent_fits_without_drawing_into_the_adjacent_row() {
        let row_top = 20.25;
        for supersample in [1, 4] {
            let mut fonts = FontSystem::embedded(16.0, supersample);
            let layout = GlyphLayout::line(terminal41::LineAttr::Normal);
            let cell_h = fonts.cell_height() as f32 + 0.25;
            for (text, should_fit) in [("O", false), ("\u{1e4c}", true)] {
                let glyph = fonts
                    .shape_row(&[text.into()], &[CellAttrs::empty()])
                    .remove(0);
                let raster = font41::GlyphRasterRequest::unscaled(&glyph, [0; 3]).rasterize(&fonts);
                let offset = fonts.baseline_offset() - raster.bearing_y as f32 - glyph.y_offset;
                let texture = 64.0..64.0 + raster.height as f32;
                let ink_rows = raster.ink_rows();
                let (first, end) = ink_rows.unwrap();
                let original = glyph_y(row_top, cell_h, layout, offset, texture.clone()).unwrap();
                assert_eq!(original.1.start > texture.start + first as f32, should_fit);
                let (draw, sample) = terminal_glyph_y(
                    false,
                    row_top,
                    cell_h,
                    layout,
                    offset,
                    texture.clone(),
                    ink_rows,
                )
                .unwrap();
                assert!(row_top <= draw.start && draw.end <= row_top + cell_h);
                assert!(sample.start <= texture.start + first as f32 + 0.0001);
                assert!(sample.end >= texture.start + end as f32 - 0.0001);
                if !should_fit {
                    assert_eq!((draw, sample), original);
                }
            }
        }
    }

    #[test]
    fn ink_fitting_shifts_before_shrinking_and_ignores_empty_padding() {
        let draw = |offset, ink_rows| {
            terminal_glyph_y(
                false,
                20.0,
                16.0,
                GlyphLayout::line(terminal41::LineAttr::DoubleWidth),
                offset,
                64.0..84.0,
                Some(ink_rows),
            )
        };
        assert_eq!(draw(-1.0, (1, 17)), Some((20.0..36.0, 65.0..81.0)));
        assert_eq!(draw(-3.0, (1, 15)), Some((20.0..36.0, 65.0..81.0)));
        assert_eq!(draw(3.0, (1, 15)), Some((21.0..36.0, 64.0..79.0)));
        assert_eq!(draw(-4.0, (1, 19)), Some((20.0..36.0, 65.0..83.0)));
    }

    #[test]
    fn color_ink_fits_compressed_find_rows_without_changing_uncompressed_placement() {
        let row_top = 20.25;
        let offset = -1.0;
        let layout = GlyphLayout::line(terminal41::LineAttr::Normal);
        let font_cell_h = 16;
        let cell_h = crate::layout::terminal_cell_pitch(49, font_cell_h, 3, true);
        for texture in [0.0..20.0, 64.0..84.0] {
            let draw = |cell_h| {
                terminal_glyph_y(
                    false,
                    row_top,
                    cell_h,
                    layout,
                    offset,
                    texture.clone(),
                    terminal_ink_rows(Some((2, 18)), true, cell_h, font_cell_h),
                )
            };
            let (position, sample) = draw(cell_h).unwrap();
            assert_eq!(position, row_top..row_top + cell_h);
            assert!((sample.start - texture.start - 2.0).abs() < 0.0001);
            assert!((sample.end - texture.start - 18.0).abs() < 0.0001);
            assert!(
                glyph_y(row_top, cell_h, layout, offset, texture.clone())
                    .unwrap()
                    .1
                    .end
                    < sample.end
            );
            for cell_h in [16.0, 16.5] {
                assert_eq!(
                    draw(cell_h),
                    glyph_y(row_top, cell_h, layout, offset, texture.clone())
                );
            }
        }
    }

    #[test]
    fn ink_fitting_does_not_change_double_height_texture_slices() {
        for (is_color, cell_h, expected) in [
            (
                false,
                20.25,
                [(0.0..20.25, 67.0..77.125), (20.25..34.0, 77.125..84.0)],
            ),
            (
                true,
                12.25,
                [(0.0..12.25, 67.0..73.125), (12.25..24.5, 73.125..79.25)],
            ),
        ] {
            for ((attr, row_top), expected) in [
                (terminal41::LineAttr::DoubleHeightTop, 0.0),
                (terminal41::LineAttr::DoubleHeightBottom, cell_h),
            ]
            .into_iter()
            .zip(expected)
            {
                assert_eq!(
                    terminal_glyph_y(
                        false,
                        row_top,
                        cell_h,
                        GlyphLayout::line(attr),
                        -3.0,
                        64.0..84.0,
                        terminal_ink_rows(Some((1, 19)), is_color, cell_h, 16),
                    ),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn a_cell_graphic_covers_the_fitted_row_band() {
        let mut fonts = FontSystem::embedded(16.0, 1);
        let glyph = fonts
            .shape_row(&["\u{2588}".into()], &[CellAttrs::empty()])
            .remove(0);
        let raster = font41::GlyphRasterRequest::unscaled(&glyph, [0; 3]).rasterize(&fonts);
        let texture = 0.0..raster.height as f32;
        let layout = GlyphLayout::line(terminal41::LineAttr::Normal);
        for top in [0.0, 17.0] {
            assert_eq!(
                terminal_glyph_y(
                    glyph.font_id == font41::FontId::CellGraphic,
                    top,
                    17.0,
                    layout,
                    0.0,
                    texture.clone(),
                    None,
                ),
                Some((top..top + 17.0, texture.clone()))
            );
        }
    }

    #[test]
    fn downloaded_full_cell_glyphs_fill_fractional_rows_but_partial_glyphs_do_not() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"xx");
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let mut snap = output.read().as_ref().clone();
        let row = std::sync::Arc::make_mut(&mut snap.rows[0]);
        let geometry = font41::DrcsGeometryClass::Col80Line24;
        let mut definitions = font41::DrcsGlyphMap::default();
        for (slot, full_cell) in [true, false].into_iter().enumerate() {
            let glyph_id = slot as u16;
            row.cells[slot] = font41::encode_drcs_cell(glyph_id).unwrap();
            std::sync::Arc::make_mut(&mut definitions).insert(
                (geometry, glyph_id),
                font41::DrcsGlyphDef {
                    glyph_id,
                    width: 3,
                    height: 4,
                    full_cell,
                    pixels: vec![1; 12],
                },
            );
        }
        snap.drcs_glyphs = definitions;
        let mut fonts = FontSystem::embedded(16.0, 1);
        let glyphs = collect_row_glyphs(&mut fonts, &snap, &snap.rows[0], 2, false, false);
        assert_eq!(glyphs.len(), 2);
        let fitted = fonts.cell_height() as f32 + 0.5;
        for (glyph, full_cell) in glyphs.iter().zip([true, false]) {
            assert_eq!(glyph.fills_cell, full_cell);
            let raster = glyph
                .raster_request(Some(font41::DrcsContext {
                    geometry,
                    glyphs: &snap.drcs_glyphs,
                }))
                .rasterize(&fonts);
            for top in [0.0, fitted] {
                let (y, _) = terminal_glyph_y(
                    glyph.fills_cell,
                    top,
                    fitted,
                    glyph.layout,
                    if full_cell { 0.0 } else { 2.0 },
                    0.0..raster.height as f32,
                    None,
                )
                .unwrap();
                if full_cell {
                    assert_eq!(y, top..top + fitted);
                } else {
                    assert_eq!(y.end - y.start, 4.0);
                }
            }
        }
    }

    #[test]
    fn concealed_text_emits_no_ink_in_shared_row_geometry() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process("A\x1b[8mB\u{1f600}\x1b[28mZ".as_bytes());
        let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut term.inner);
        let snap = output.read();
        assert_eq!(snap.rows[0].cells[1], "B");
        let mut fonts = FontSystem::embedded(16.0, 1);
        let glyphs = collect_row_glyphs(&mut fonts, snap, &snap.rows[0], 5, false, false);
        let columns: Vec<_> = glyphs.into_iter().map(|glyph| glyph.col).collect();
        assert_eq!(columns, [0, 4]);
    }

    #[test]
    fn glyph_sampling_uses_linear_for_outlines_and_sloped_cell_graphics_only() {
        assert_eq!(
            glyph_sampling(font41::FontId::Face(0), 42),
            GlyphSampling::Linear
        );
        assert_eq!(
            glyph_sampling(font41::FontId::EmbeddedFallback, 42),
            GlyphSampling::Linear
        );
        assert_eq!(
            glyph_sampling(font41::FontId::Glossary, 1),
            GlyphSampling::Linear
        );
        assert_eq!(
            glyph_sampling(font41::FontId::Drcs, 0),
            GlyphSampling::Nearest
        );
        assert_eq!(
            glyph_sampling(font41::FontId::Missing, 0),
            GlyphSampling::Nearest
        );
        assert_eq!(
            glyph_sampling(font41::FontId::CellGraphic, 0x2594),
            GlyphSampling::Nearest
        );
        assert_eq!(
            glyph_sampling(font41::FontId::CellGraphic, 0xFB3C),
            GlyphSampling::Linear
        );
    }

    #[test]
    fn fitted_oversized_outline_glyph_clamps_sampling_to_its_ink_rows() {
        let layout = FrameLayout {
            cell_w: 11.0,
            cell_h: 22.05,
            baseline: 17.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let glyph = CollectedGlyph {
            font_id: font41::FontId::Face(0),
            glyph_id: 1,
            cells_wide: 1,
            col: 0,
            x_scale: 1.0,
            x_offset: 0.0,
            y_offset: 0.0,
            fg: palette::Srgba::new(255, 255, 255, 255),
            synth_bold: false,
            synth_italic: false,
            layout: GlyphLayout::line(terminal41::LineAttr::Normal),
            fills_cell: false,
        };
        // 23 ink rows with 1px transparent outline padding at top and bottom,
        // tested at both near-origin and high-resolution screen coordinates.
        for row_top in [12.2_f32, 2100.2_f32] {
            let placement = place_terminal_glyph(
                &glyph,
                GlyphRaster {
                    size: [12, 25],
                    bearing: [0, 18],
                    ink_rows: Some((1, 24)),
                    is_color: false,
                },
                [1.0, 1.0],
                (row_top, row_top + layout.cell_h),
                11.0,
                &layout,
                22,
            )
            .unwrap();
            assert_eq!(placement.sampling, GlyphSampling::Linear);
            assert!((placement.y.1.start - 1.0).abs() < 1e-3);
            assert!((placement.y.1.end - 24.0).abs() < 1e-3);
            assert_eq!(placement.sample_bounds, [0.0, 1.0, 12.0, 24.0]);
        }

        // Unfitted glyphs with transparent border rows keep full bitmap bounds
        // so empty rows are not filled by clamping to ink rows.
        assert_eq!(
            glyph_sample_bounds([12, 16], &(0.0..16.0), Some((2, 14))),
            [0.0, 0.0, 12.0, 16.0]
        );

        // Full-cell and double-height glyphs bypass ink fitting and keep full
        // bitmap bounds regardless of whether cached ink rows are present.
        let glossary = CollectedGlyph {
            font_id: font41::FontId::Glossary,
            fills_cell: true,
            layout: GlyphLayout::line(terminal41::LineAttr::DoubleHeightTop),
            ..glyph
        };
        for ink_rows in [None, Some((0, 16))] {
            let placed = place_terminal_glyph(
                &glossary,
                GlyphRaster {
                    size: [12, 32],
                    bearing: [0, 24],
                    ink_rows,
                    is_color: false,
                },
                [1.0, 2.0],
                (0.0, 22.0),
                11.0,
                &layout,
                22,
            )
            .unwrap();
            assert_eq!(placed.sample_bounds, [0.0, 0.0, 12.0, 32.0]);
        }

        // Overlay labels fitted to a fractional text band also clamp to ink
        // rows so empty outline padding does not dim edge scanlines.
        let mut fonts = FontSystem::embedded(16.0, 4);
        let cell_h = crate::layout::terminal_cell_pitch(390, fonts.cell_height(), 24, true);
        let band = crate::overlay::search_bar_y(24, cell_h, 0.0);
        let overlay_layout = FrameLayout {
            cell_h,
            ..FrameLayout::new(&fonts, 0, false, 390)
        };
        let label = crate::overlay::Label {
            cells: vec!["\u{26a5}".into()],
            x: 12.0,
            y: band.start,
            color: palette::Srgb::new(255, 255, 255),
            round_y_up: false,
            text_band: None,
        };
        let shaped = fonts.shape_plain_row(&label.cells).remove(0);
        let raster = font41::GlyphRasterRequest::unscaled(&shaped, [255; 3]).rasterize(&fonts);
        let ink_rows = raster.ink_rows().unwrap();
        let placed = place_overlay_glyph(
            &label,
            &shaped,
            GlyphRaster {
                size: [raster.width, raster.height],
                bearing: [raster.bearing_x, raster.bearing_y],
                ink_rows: Some(ink_rows),
                is_color: raster.is_color,
            },
            &overlay_layout,
            Some((band.start, band.end)),
            fonts.cell_height() as f32,
        )
        .unwrap();
        assert_eq!(
            placed.sample_bounds,
            [
                0.0,
                ink_rows.0 as f32,
                raster.width as f32,
                ink_rows.1 as f32
            ]
        );
    }
}

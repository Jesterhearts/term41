//! Resolve the untrusted COLR graph once. The renderer only sees a bounded,
//! ordered list of source-over fills and their intersecting clips.
mod paint;
mod render;

use read_fonts::FontData;
use read_fonts::FontRead;
use read_fonts::tables::colr::Colr;
use read_fonts::tables::colr::Extend;
use read_fonts::tables::cpal::Cpal;
use read_fonts::types::GlyphId;
use resvg::tiny_skia::Point;
use resvg::tiny_skia::Rect;
use resvg::tiny_skia::Transform;

use super::Glyph;
use super::INVALID;
use super::MAX_POINTS;
use super::Placement;
use super::decode_outline;
use super::word;
use crate::colr_math::Gradient;
use crate::colr_math::clip_box_i16;
use crate::colr_math::palette_records;
use crate::colr_math::record_rgba;
use crate::colr_walk::DEFAULT_MAX_DEPTH;
use crate::colr_walk::DEFAULT_MAX_PAINTS;
use crate::colr_walk::WalkLimits;
use crate::colr_walk::walk_colr_v1_base;

const MAX_LAYERS: usize = 256;
const MAX_STOPS: usize = 1024;
const CUSTOM_GLYPH_WALK_LIMITS: WalkLimits = WalkLimits {
    max_depth: DEFAULT_MAX_DEPTH,
    max_paints: DEFAULT_MAX_PAINTS,
    allow_variations: false,
    allow_empty_layers: false,
    abort_on_invalid: true,
};

#[derive(Debug, PartialEq)]
pub(super) struct ColorGlyph {
    layers: Box<[Layer]>,
    pub(super) bounds: Option<Rect>,
    pub(super) uses_foreground: bool,
}

#[derive(Debug, PartialEq)]
struct Layer {
    clips: Box<[Clip]>,
    transform: Transform,
    brush: Brush,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Clip {
    shape: Shape,
    transform: Transform,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Outline(usize),
    Rect([i16; 4]),
}

fn rect([x0, y0, x1, y1]: [i16; 4]) -> Option<Rect> {
    Rect::from_ltrb(x0.into(), y0.into(), x1.into(), y1.into())
}

impl Clip {
    fn bounds(
        &self,
        outlines: &[Box<[super::Point]>],
    ) -> Option<Rect> {
        match self.shape {
            Shape::Rect(bounds) => rect(bounds)?.transform(self.transform),
            Shape::Outline(id) => {
                let mut min = Point::from_xy(f32::INFINITY, f32::INFINITY);
                let mut max = Point::from_xy(f32::NEG_INFINITY, f32::NEG_INFINITY);
                for p in &outlines[id] {
                    let mut point = Point::from_xy(p.x.into(), p.y.into());
                    self.transform.map_point(&mut point);
                    min.x = min.x.min(point.x);
                    min.y = min.y.min(point.y);
                    max.x = max.x.max(point.x);
                    max.y = max.y.max(point.y);
                }
                Rect::from_ltrb(min.x, min.y, max.x, max.y)
            }
        }
    }
}

impl Layer {
    fn bounds(
        &self,
        outlines: &[Box<[super::Point]>],
    ) -> Option<Rect> {
        let (first, rest) = self.clips.split_first()?;
        rest.iter().try_fold(first.bounds(outlines)?, |area, clip| {
            area.intersect(&clip.bounds(outlines)?)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Color {
    // None is the foreground sentinel, resolved at draw time.
    rgba: Option<[u8; 4]>,
    alpha: f32,
}

#[derive(Debug, PartialEq)]
enum Brush {
    Solid(Color),
    Gradient(Gradient, Extend, Box<[(f32, Color)]>),
}

impl ColorGlyph {
    pub(super) fn storage_bytes(&self) -> usize {
        let mut total = 128;
        for layer in &self.layers {
            total += size_of::<Layer>() + size_of_val(&*layer.clips) + 32;
            if let Brush::Gradient(_, _, stops) = &layer.brush {
                total += size_of_val(&**stops) + 32;
            }
        }
        total
    }
}

fn section<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], &'static str> {
    let len = usize::from(word(input)?);
    input.split_off(..len).ok_or(INVALID)
}

fn palette(data: &[u8]) -> Option<Vec<[u8; 4]>> {
    let table = Cpal::read(FontData::new(data)).ok()?;
    let entries = usize::from(table.num_palette_entries());
    let indices = table.color_record_indices();
    let records = table.color_records_array()?.ok()?;
    let header_bytes = 12 + 2 * indices.len() + if table.version() == 1 { 12 } else { 0 };
    if table.version() > 1
        || (table.color_records_array_offset().offset().to_u32() as usize) < header_bytes
        || entries == 0
        || indices.len() != usize::from(table.num_palettes())
        || records.len() != usize::from(table.num_color_records())
        || indices
            .iter()
            .any(|i| usize::from(i.get()) + entries > records.len())
    {
        return None;
    }
    indices.first()?;
    Some(palette_records(&table)?.iter().map(record_rgba).collect())
}

pub(super) fn decode(
    mut input: &[u8],
    placement: Placement,
    version: u16,
) -> Result<Glyph, &'static str> {
    let count = usize::from(word(&mut input)?);
    if !(1..=1024).contains(&count) {
        return Err(INVALID);
    }
    let mut remaining = MAX_POINTS;
    let mut outlines = Vec::with_capacity(count);
    for _ in 0..count {
        let record = section(&mut input)?;
        // Empty loca ranges represent blank outlines in OpenType fonts.
        outlines.push(if record.is_empty() {
            Box::default()
        } else {
            decode_outline(record, &mut remaining)?
        });
    }
    let data = section(&mut input)?;
    let cpal = section(&mut input)?;
    if !input.is_empty() || data.len() < if version == 1 { 34 } else { 14 } {
        return Err(INVALID);
    }
    let table = Colr::read(FontData::new(data)).map_err(|_| INVALID)?;
    if table.version() != version {
        return Err(INVALID);
    }
    let palette = if cpal.is_empty() && version == 1 {
        Vec::new()
    } else {
        palette(cpal).ok_or(INVALID)?
    };
    let mut builder = Builder {
        palette,
        layers: Vec::new(),
        clips: Vec::new(),
        transform: Transform::identity(),
        uses_foreground: false,
        stops_left: MAX_STOPS,
        points_left: 65536,
        outlines: &outlines,
    };
    let bounds = if version == 0 {
        builder.v0(&table).ok_or(INVALID)?;
        None
    } else {
        paint::validate_lists(&table, &outlines).ok_or(INVALID)?;
        if walk_colr_v1_base(
            &table,
            GlyphId::new(0),
            CUSTOM_GLYPH_WALK_LIMITS,
            &mut builder,
        )
        .is_break()
        {
            return Err(INVALID);
        }
        clip_box_i16(&table, GlyphId::new(0)).and_then(rect)
    };
    if builder.layers.is_empty() {
        return Err(INVALID);
    }
    // Color-only fonts often leave glyph zero blank. Use the transformed
    // layer bounds so ink outside the em square is still visible.
    let bounds = if bounds.is_none() && outlines[0].is_empty() {
        builder
            .layers
            .iter()
            .filter_map(|layer| layer.bounds(&outlines))
            .reduce(|area, next| area.join(&next).unwrap_or(area))
    } else {
        bounds
    };
    let color = ColorGlyph {
        layers: builder.layers.into_boxed_slice(),
        bounds,
        uses_foreground: builder.uses_foreground,
    };
    Ok(Glyph {
        outlines: outlines.into_boxed_slice(),
        color: Some(Box::new(color)),
        placement,
    })
}

struct Builder<'a> {
    outlines: &'a [Box<[super::Point]>],
    palette: Vec<[u8; 4]>,
    clips: Vec<Clip>,
    layers: Vec<Layer>,
    transform: Transform,
    uses_foreground: bool,
    stops_left: usize,
    points_left: usize,
}

impl Builder<'_> {
    fn color(
        &mut self,
        index: u16,
        alpha: f32,
    ) -> Option<Color> {
        if !(0.0..=1.0).contains(&alpha) {
            return None;
        }
        let rgba = if index == u16::MAX {
            self.uses_foreground = true;
            None
        } else {
            Some(*self.palette.get(usize::from(index))?)
        };
        Some(Color { rgba, alpha })
    }

    fn fill(
        &mut self,
        transform: Transform,
        brush: Brush,
    ) -> Option<()> {
        if self.layers.len() >= MAX_LAYERS {
            return None;
        }
        for clip in &self.clips {
            let cost = match clip.shape {
                Shape::Outline(id) => self.outlines.get(id)?.len(),
                Shape::Rect(_) => 4,
            };
            self.points_left = self.points_left.checked_sub(cost)?;
        }
        self.layers.push(Layer {
            clips: self.clips.clone().into_boxed_slice(),
            transform,
            brush,
        });
        Some(())
    }

    fn v0(
        &mut self,
        table: &Colr<'_>,
    ) -> Option<()> {
        let bases = table.base_glyph_records()?.ok()?;
        let records = table.layer_records()?.ok()?;
        let base_start = table.base_glyph_records_offset().offset().to_u32() as usize;
        let layer_start = table.layer_records_offset().offset().to_u32() as usize;
        if base_start < 14
            || layer_start < 14
            || (base_start < layer_start + size_of_val(records)
                && layer_start < base_start + size_of_val(bases))
            || !bases
                .windows(2)
                .all(|pair| pair[0].glyph_id() < pair[1].glyph_id())
            || bases.iter().any(|base| {
                usize::from(base.glyph_id().to_u16()) >= self.outlines.len()
                    || usize::from(base.first_layer_index()) + usize::from(base.num_layers())
                        > records.len()
            })
            || records.iter().any(|layer| {
                usize::from(layer.glyph_id().to_u16()) >= self.outlines.len()
                    || layer.palette_index() != u16::MAX
                        && usize::from(layer.palette_index()) >= self.palette.len()
            })
        {
            return None;
        }
        let layers = table.v0_base_glyph(GlyphId::new(0))?;
        if layers.len() > MAX_LAYERS {
            return None;
        }
        for index in layers {
            let (id, entry) = table.v0_layer(index)?;
            let color = self.color(entry, 1.)?;
            let transform = Transform::identity();
            self.clips.push(Clip {
                shape: Shape::Outline(usize::from(id.to_u16())),
                transform,
            });
            self.fill(transform, Brush::Solid(color))?;
            self.clips.pop();
        }
        Some(())
    }
}

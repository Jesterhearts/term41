use read_fonts::tables::colr::ColorLine;
use read_fonts::tables::colr::CompositeMode;
use read_fonts::tables::colr::Extend;
use read_fonts::tables::colr::Paint;
use read_fonts::types::GlyphId;
use resvg::tiny_skia::Transform;

use super::Brush;
use super::Builder;
use super::Clip;
use super::Gradient;
use super::MAX_DEPTH;
use super::Shape;
use crate::colr_math::paint_affine;

impl<'a> Builder<'a> {
    pub(super) fn validate_lists(&self) -> Option<()> {
        for offset in [
            self.table.base_glyph_list_offset()?,
            self.table.layer_list_offset()?,
            self.table.clip_list_offset()?,
        ] {
            if !offset.is_null() && offset.offset().to_u32() < 34 {
                return None;
            }
        }
        let list = self.table.base_glyph_list()?.ok()?;
        let bases = list.base_glyph_paint_records();
        if bases.len() != list.num_base_glyph_paint_records() as usize
            || !bases
                .windows(2)
                .all(|pair| pair[0].glyph_id() < pair[1].glyph_id())
            || bases.iter().any(|b| {
                usize::from(b.glyph_id().to_u16()) >= self.outlines.len()
                    || !(4 + size_of_val(bases)..list.offset_data().len())
                        .contains(&(b.paint_offset().to_u32() as usize))
            })
        {
            return None;
        }
        if let Some(list) = self.table.layer_list() {
            let list = list.ok()?;
            if list.paint_offsets().len() != list.num_layers() as usize
                || list.paint_offsets().iter().any(|o| {
                    !(4 + size_of_val(list.paint_offsets())..list.offset_data().len())
                        .contains(&(o.get().to_u32() as usize))
                })
            {
                return None;
            }
        }
        if let Some(list) = self.table.clip_list() {
            let list = list.ok()?;
            if list.format() != 1 || list.clips().len() != list.num_clips() as usize {
                return None;
            }
            let mut previous = None;
            for clip in list.clips() {
                let start = clip.start_glyph_id();
                let end = clip.end_glyph_id();
                let rect = clip.clip_box(list.offset_data()).ok()?;
                if start > end
                    || (clip.clip_box_offset().to_u32() as usize) < 5 + size_of_val(list.clips())
                    || previous.is_some_and(|id| id >= start)
                    || usize::from(end.to_u16()) >= self.outlines.len()
                    || rect.format() != 1
                    || rect.x_min() >= rect.x_max()
                    || rect.y_min() >= rect.y_max()
                {
                    return None;
                }
                previous = Some(end);
            }
        }
        Some(())
    }

    pub(super) fn bounds(
        &self,
        id: u16,
    ) -> Option<[i16; 4]> {
        let rect = self.table.v1_clip_box(GlyphId::new(id.into()))?;
        Some([
            rect.x_min().to_i16(),
            rect.y_min().to_i16(),
            rect.x_max().to_i16(),
            rect.y_max().to_i16(),
        ])
    }

    pub(super) fn base(
        &mut self,
        id: u16,
        transform: Transform,
    ) -> Option<()> {
        let (paint, _) = self.table.v1_base_glyph(GlyphId::new(id.into()))?;
        let depth = self.clips.len();
        if let Some(bounds) = self.bounds(id) {
            self.clips.push(Clip {
                shape: Shape::Rect(bounds),
                transform,
            });
        }
        self.walk(paint, transform)?;
        self.clips.truncate(depth);
        Some(())
    }

    fn gradient(
        &mut self,
        transform: Transform,
        gradient: Gradient,
        line: ColorLine<'_>,
    ) -> Option<()> {
        let count = usize::from(line.num_stops());
        if !(1..=64).contains(&count)
            || line.color_stops().len() != count
            || line.extend() == Extend::Unknown
        {
            return None;
        }
        self.stops_left = self.stops_left.checked_sub(count)?;
        let mut stops = Vec::with_capacity(count);
        for stop in line.color_stops() {
            let color = self.color(stop.palette_index(), stop.alpha().to_f32())?;
            stops.push((stop.stop_offset().to_f32(), color));
        }
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        self.fill(
            transform,
            Brush::Gradient(gradient, line.extend(), stops.into_boxed_slice()),
        )
    }

    // Track the active path, allowing shared subgraphs. Charge every visit,
    // including repeated references, to bound expansion of acyclic graphs.
    fn walk(
        &mut self,
        paint: Paint<'a>,
        transform: Transform,
    ) -> Option<()> {
        let address = paint.offset_data().as_bytes().as_ptr() as usize;
        if self.visiting.len() >= MAX_DEPTH || self.visiting.contains(&address) {
            return None;
        }
        self.paints_left = self.paints_left.checked_sub(1)?;
        self.visiting.push(address);
        self.node(paint, transform)?;
        self.visiting.pop();
        Some(())
    }

    fn node(
        &mut self,
        paint: Paint<'a>,
        transform: Transform,
    ) -> Option<()> {
        match paint {
            Paint::ColrLayers(p) => {
                let first = p.first_layer_index() as usize;
                let end = first.checked_add(usize::from(p.num_layers()))?;
                if first == end {
                    return None;
                }
                for i in first..end {
                    let (child, _) = self.table.v1_layer(i)?;
                    self.walk(child, transform)?;
                }
                Some(())
            }
            Paint::Glyph(p) => self.mask(
                usize::from(p.glyph_id().to_u16()),
                p.paint().ok()?,
                transform,
            ),
            Paint::Glyph2(p) => {
                self.mask(p.glyph_id().to_u32() as usize, p.paint().ok()?, transform)
            }
            Paint::ColrGlyph(p) => self.base(p.glyph_id().to_u16(), transform),
            Paint::Solid(p) => {
                let color = self.color(p.palette_index(), p.alpha().to_f32())?;
                self.fill(transform, Brush::Solid(color))
            }
            Paint::LinearGradient(p) => {
                let points = [
                    [p.x0().to_i16().into(), p.y0().to_i16().into()],
                    [p.x1().to_i16().into(), p.y1().to_i16().into()],
                    [p.x2().to_i16().into(), p.y2().to_i16().into()],
                ];
                self.gradient(
                    transform,
                    Gradient::linear(points, false)?,
                    p.color_line().ok()?,
                )
            }
            Paint::RadialGradient(p) => {
                let start = [
                    p.x0().to_i16().into(),
                    p.y0().to_i16().into(),
                    p.radius0().to_u16().into(),
                ];
                let end = [
                    p.x1().to_i16().into(),
                    p.y1().to_i16().into(),
                    p.radius1().to_u16().into(),
                ];
                if start == end {
                    return None;
                }
                self.gradient(
                    transform,
                    Gradient::Radial { start, end },
                    p.color_line().ok()?,
                )
            }
            Paint::SweepGradient(p) => {
                let center = [p.center_x().to_i16().into(), p.center_y().to_i16().into()];
                let gradient =
                    Gradient::sweep(center, p.start_angle().to_f32(), p.end_angle().to_f32());
                if matches!(gradient, Gradient::Sweep { span: 0., .. }) {
                    return None;
                }
                self.gradient(transform, gradient, p.color_line().ok()?)
            }
            Paint::Composite(p) if p.composite_mode() == CompositeMode::SrcOver => {
                self.walk(p.backdrop_paint().ok()?, transform)?;
                self.walk(p.source_paint().ok()?, transform)
            }
            _ => {
                if matches!(
                    paint,
                    Paint::VarTransform(_)
                        | Paint::VarTranslate(_)
                        | Paint::VarScale(_)
                        | Paint::VarScaleAroundCenter(_)
                        | Paint::VarScaleUniform(_)
                        | Paint::VarScaleUniformAroundCenter(_)
                        | Paint::VarRotate(_)
                        | Paint::VarRotateAroundCenter(_)
                        | Paint::VarSkew(_)
                        | Paint::VarSkewAroundCenter(_)
                ) {
                    return None;
                }
                let ([xx, yx, xy, yy, dx, dy], child) = paint_affine(&paint)?;
                let local = Transform::from_row(xx, yx, xy, yy, dx, dy);
                let next = transform.pre_concat(local);
                let inverse = next.invert()?;
                for t in [next, inverse] {
                    if ![t.sx, t.sy, t.kx, t.ky, t.tx, t.ty]
                        .iter()
                        .all(|v| v.abs() <= 1_048_576.)
                    {
                        return None;
                    }
                }
                self.walk(child, next)
            }
        }
    }

    fn mask(
        &mut self,
        id: usize,
        child: Paint<'a>,
        transform: Transform,
    ) -> Option<()> {
        self.outlines.get(id)?;
        self.clips.push(Clip {
            shape: Shape::Outline(id),
            transform,
        });
        self.walk(child, transform)?;
        self.clips.pop();
        Some(())
    }
}

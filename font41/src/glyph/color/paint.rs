use std::ops::ControlFlow;

use read_fonts::tables::colr::Colr;
use read_fonts::tables::colr::CompositeMode;
use read_fonts::tables::colr::Extend;
use read_fonts::tables::colr::Paint;
use resvg::tiny_skia::Transform;

use super::Brush;
use super::Builder;
use super::Clip;
use super::Gradient;
use super::Shape;
use crate::colr_walk::ColorLineKind;
use crate::colr_walk::ColrPaintSink;
use crate::colr_walk::ColrWalker;

pub(super) fn validate_lists(
    table: &Colr<'_>,
    outlines: &[Box<[crate::glyph::Point]>],
) -> Option<()> {
    for offset in [
        table.base_glyph_list_offset()?,
        table.layer_list_offset()?,
        table.clip_list_offset()?,
    ] {
        if !offset.is_null() && offset.offset().to_u32() < 34 {
            return None;
        }
    }
    let list = table.base_glyph_list()?.ok()?;
    let bases = list.base_glyph_paint_records();
    if bases.len() != list.num_base_glyph_paint_records() as usize
        || !bases
            .windows(2)
            .all(|pair| pair[0].glyph_id() < pair[1].glyph_id())
        || bases.iter().any(|b| {
            usize::from(b.glyph_id().to_u16()) >= outlines.len()
                || !(4 + size_of_val(bases)..list.offset_data().len())
                    .contains(&(b.paint_offset().to_u32() as usize))
        })
    {
        return None;
    }
    if let Some(list) = table.layer_list() {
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
    if let Some(list) = table.clip_list() {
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
                || usize::from(end.to_u16()) >= outlines.len()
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

fn flow(value: Option<()>) -> ControlFlow<()> {
    match value {
        Some(()) => ControlFlow::Continue(()),
        None => ControlFlow::Break(()),
    }
}

impl Builder<'_> {
    fn gradient(
        &mut self,
        gradient: Gradient,
        line: ColorLineKind<'_>,
    ) -> ControlFlow<()> {
        let count = line.declared_stops();
        if !(1..=64).contains(&count)
            || line.actual_stops() != count
            || line.extend() == Extend::Unknown
        {
            return ControlFlow::Break(());
        }
        let Some(remaining) = self.stops_left.checked_sub(count) else {
            return ControlFlow::Break(());
        };
        self.stops_left = remaining;
        let mut stops = Vec::with_capacity(count);
        line.try_for_each_stop(|stop| {
            let Some(color) = self.color(stop.palette_index, stop.alpha) else {
                return ControlFlow::Break(());
            };
            stops.push((stop.offset, color));
            ControlFlow::Continue(())
        })?;
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        flow(self.fill(
            self.transform,
            Brush::Gradient(gradient, line.extend(), stops.into_boxed_slice()),
        ))
    }
}

impl<'a> ColrPaintSink<'a> for Builder<'_> {
    fn solid(
        &mut self,
        palette_index: u16,
        alpha: f32,
    ) -> ControlFlow<()> {
        let Some(color) = self.color(palette_index, alpha) else {
            return ControlFlow::Break(());
        };
        flow(self.fill(self.transform, Brush::Solid(color)))
    }

    fn linear_gradient(
        &mut self,
        points: [[f32; 2]; 3],
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()> {
        let Some(gradient) = Gradient::linear(points, false) else {
            return ControlFlow::Break(());
        };
        self.gradient(gradient, line)
    }

    fn radial_gradient(
        &mut self,
        start: [f32; 3],
        end: [f32; 3],
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()> {
        if start == end {
            return ControlFlow::Break(());
        }
        self.gradient(Gradient::Radial { start, end }, line)
    }

    fn sweep_gradient(
        &mut self,
        gradient: Gradient,
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()> {
        if matches!(gradient, Gradient::Sweep { span: 0., .. }) {
            return ControlFlow::Break(());
        }
        self.gradient(gradient, line)
    }

    fn glyph(
        &mut self,
        glyph_id: u32,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()> {
        let Ok(id) = usize::try_from(glyph_id) else {
            return ControlFlow::Break(());
        };
        if self.outlines.get(id).is_none() {
            return ControlFlow::Break(());
        }
        self.clips.push(Clip {
            shape: Shape::Outline(id),
            transform: self.transform,
        });
        let result = walker.walk_paint(child, self);
        self.clips.pop();
        result
    }

    fn colr_glyph(
        &mut self,
        clip_box: Option<[i16; 4]>,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()> {
        let depth = self.clips.len();
        if let Some(bounds) = clip_box {
            self.clips.push(Clip {
                shape: Shape::Rect(bounds),
                transform: self.transform,
            });
        }
        let result = walker.walk_paint(child, self);
        self.clips.truncate(depth);
        result
    }

    fn transform(
        &mut self,
        local: Transform,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()> {
        let parent = self.transform;
        let next = parent.pre_concat(local);
        let Some(inverse) = next.invert() else {
            return ControlFlow::Break(());
        };
        for t in [next, inverse] {
            if ![t.sx, t.sy, t.kx, t.ky, t.tx, t.ty]
                .iter()
                .all(|v| v.abs() <= 1_048_576.)
            {
                return ControlFlow::Break(());
            }
        }
        self.transform = next;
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
        if mode != CompositeMode::SrcOver {
            return ControlFlow::Break(());
        }
        walker.walk_paint(backdrop, self)?;
        walker.walk_paint(source, self)
    }
}

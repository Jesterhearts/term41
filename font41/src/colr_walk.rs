//! Shared COLRv1 paint-graph traversal with explicit cycle and budget limits.
//!
//! Both loaded font rasterization (`colr`) and untrusted custom-glyph decoding
//! (`glyph::color`) walk OpenType COLRv1 paint graphs. Keeping the graph walk,
//! active-path cycle guard, recursion depth bound, paint budget, and node
//! decoding in one place avoids drift while letting each sink choose its own
//! validation policy, transform checks, and compositing model.

use std::ops::ControlFlow;

use read_fonts::tables::colr::ColorLine;
use read_fonts::tables::colr::Colr;
use read_fonts::tables::colr::CompositeMode;
use read_fonts::tables::colr::Extend;
use read_fonts::tables::colr::Paint;
use read_fonts::tables::colr::VarColorLine;
use read_fonts::types::GlyphId;
use resvg::tiny_skia::Transform;

use crate::colr_math::Gradient;
use crate::colr_math::clip_box_i16;
use crate::colr_math::match_paint;
use crate::colr_math::paint_affine;

pub(crate) const DEFAULT_MAX_DEPTH: usize = 32;
pub(crate) const DEFAULT_MAX_PAINTS: usize = 1024;

#[derive(Clone, Copy)]
pub(crate) struct WalkLimits {
    pub(crate) max_depth: usize,
    pub(crate) max_paints: usize,
    pub(crate) allow_variations: bool,
    pub(crate) allow_empty_layers: bool,
    pub(crate) abort_on_invalid: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct RawColorStop {
    pub(crate) offset: f32,
    pub(crate) palette_index: u16,
    pub(crate) alpha: f32,
}

pub(crate) enum ColorLineKind<'a> {
    Fixed(ColorLine<'a>),
    Var(VarColorLine<'a>),
}

impl<'a> From<ColorLine<'a>> for ColorLineKind<'a> {
    fn from(line: ColorLine<'a>) -> Self {
        Self::Fixed(line)
    }
}

impl<'a> From<VarColorLine<'a>> for ColorLineKind<'a> {
    fn from(line: VarColorLine<'a>) -> Self {
        Self::Var(line)
    }
}

impl ColorLineKind<'_> {
    pub(crate) fn extend(&self) -> Extend {
        match self {
            Self::Fixed(line) => line.extend(),
            Self::Var(line) => line.extend(),
        }
    }

    pub(crate) fn declared_stops(&self) -> usize {
        match self {
            Self::Fixed(line) => usize::from(line.num_stops()),
            Self::Var(line) => usize::from(line.num_stops()),
        }
    }

    pub(crate) fn actual_stops(&self) -> usize {
        match self {
            Self::Fixed(line) => line.color_stops().len(),
            Self::Var(line) => line.color_stops().len(),
        }
    }

    pub(crate) fn try_for_each_stop(
        &self,
        mut visit: impl FnMut(RawColorStop) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        match self {
            Self::Fixed(line) => {
                for stop in line.color_stops() {
                    visit(RawColorStop {
                        offset: stop.stop_offset().to_f32(),
                        palette_index: stop.palette_index(),
                        alpha: stop.alpha().to_f32(),
                    })?;
                }
            }
            Self::Var(line) => {
                for stop in line.color_stops() {
                    visit(RawColorStop {
                        offset: stop.stop_offset().to_f32(),
                        palette_index: stop.palette_index(),
                        alpha: stop.alpha().to_f32(),
                    })?;
                }
            }
        }
        ControlFlow::Continue(())
    }
}

pub(crate) trait ColrPaintSink<'a>: Sized {
    fn solid(
        &mut self,
        palette_index: u16,
        alpha: f32,
    ) -> ControlFlow<()>;

    fn linear_gradient(
        &mut self,
        points: [[f32; 2]; 3],
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()>;

    fn radial_gradient(
        &mut self,
        start: [f32; 3],
        end: [f32; 3],
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()>;

    fn sweep_gradient(
        &mut self,
        gradient: Gradient,
        line: ColorLineKind<'a>,
    ) -> ControlFlow<()>;

    fn glyph(
        &mut self,
        glyph_id: u32,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()>;

    fn colr_glyph(
        &mut self,
        clip_box: Option<[i16; 4]>,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()>;

    fn transform(
        &mut self,
        local: Transform,
        child: Paint<'a>,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()>;

    fn composite(
        &mut self,
        backdrop: Paint<'a>,
        source: Paint<'a>,
        mode: CompositeMode,
        walker: &mut ColrWalker<'_, 'a>,
    ) -> ControlFlow<()>;
}

pub(crate) struct ColrWalker<'c, 'a> {
    colr: &'c Colr<'a>,
    limits: WalkLimits,
    // Track the active path rather than all seen nodes so acyclic DAGs can
    // share subgraphs while cyclic graphs are rejected.
    visiting: Vec<usize>,
    paints_left: usize,
}

impl<'c, 'a> ColrWalker<'c, 'a> {
    fn new(
        colr: &'c Colr<'a>,
        limits: WalkLimits,
    ) -> Self {
        Self {
            colr,
            limits,
            visiting: Vec::new(),
            paints_left: limits.max_paints,
        }
    }

    fn invalid(&self) -> ControlFlow<()> {
        if self.limits.abort_on_invalid {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    pub(crate) fn walk_base(
        &mut self,
        glyph: GlyphId,
        sink: &mut impl ColrPaintSink<'a>,
    ) -> ControlFlow<()> {
        let Some((child, _)) = self.colr.v1_base_glyph(glyph) else {
            return self.invalid();
        };
        let clip_box = clip_box_i16(self.colr, glyph);
        sink.colr_glyph(clip_box, child, self)
    }

    pub(crate) fn walk_paint(
        &mut self,
        paint: Paint<'a>,
        sink: &mut impl ColrPaintSink<'a>,
    ) -> ControlFlow<()> {
        let address = paint.offset_data().as_bytes().as_ptr() as usize;
        if self.visiting.len() >= self.limits.max_depth || self.visiting.contains(&address) {
            return self.invalid();
        }
        let Some(remaining) = self.paints_left.checked_sub(1) else {
            return self.invalid();
        };
        self.paints_left = remaining;
        self.visiting.push(address);
        let result = self.dispatch(paint, sink);
        self.visiting.pop();
        result
    }

    fn dispatch(
        &mut self,
        paint: Paint<'a>,
        sink: &mut impl ColrPaintSink<'a>,
    ) -> ControlFlow<()> {
        if !self.limits.allow_variations && is_var_paint(&paint) {
            return self.invalid();
        }
        match_paint! {
            paint, self.dispatch_affine(paint, sink);
            ColrLayers => |p| {
                let first = p.first_layer_index() as usize;
                let Some(end) = first.checked_add(usize::from(p.num_layers())) else {
                    return self.invalid();
                };
                if first == end && !self.limits.allow_empty_layers {
                    return self.invalid();
                }
                for index in first..end {
                    let Some((child, _)) = self.colr.v1_layer(index) else {
                        self.invalid()?;
                        continue;
                    };
                    self.walk_paint(child, sink)?;
                }
                ControlFlow::Continue(())
            }
            Solid | VarSolid => |p| {
                sink.solid(p.palette_index(), p.alpha().to_f32())
            }
            LinearGradient | VarLinearGradient => |p| {
                let Ok(line) = p.color_line() else {
                    return self.invalid();
                };
                sink.linear_gradient(
                    [
                        [p.x0().to_i16().into(), p.y0().to_i16().into()],
                        [p.x1().to_i16().into(), p.y1().to_i16().into()],
                        [p.x2().to_i16().into(), p.y2().to_i16().into()],
                    ],
                    line.into(),
                )
            }
            RadialGradient | VarRadialGradient => |p| {
                let Ok(line) = p.color_line() else {
                    return self.invalid();
                };
                sink.radial_gradient(
                    [
                        p.x0().to_i16().into(),
                        p.y0().to_i16().into(),
                        p.radius0().to_u16().into(),
                    ],
                    [
                        p.x1().to_i16().into(),
                        p.y1().to_i16().into(),
                        p.radius1().to_u16().into(),
                    ],
                    line.into(),
                )
            }
            SweepGradient | VarSweepGradient => |p| {
                let Ok(line) = p.color_line() else {
                    return self.invalid();
                };
                let gradient = Gradient::sweep(
                    [p.center_x().to_i16().into(), p.center_y().to_i16().into()],
                    p.start_angle().to_f32(),
                    p.end_angle().to_f32(),
                );
                sink.sweep_gradient(gradient, line.into())
            }
            Glyph => |p| {
                let Ok(child) = p.paint() else {
                    return self.invalid();
                };
                sink.glyph(u32::from(p.glyph_id().to_u16()), child, self)
            }
            Glyph2 => |p| {
                let Ok(child) = p.paint() else {
                    return self.invalid();
                };
                sink.glyph(p.glyph_id().to_u32(), child, self)
            }
            ColrGlyph => |p| {
                self.walk_base(GlyphId::new(u32::from(p.glyph_id().to_u16())), sink)
            }
            Composite => |p| {
                let (Ok(backdrop), Ok(source)) = (p.backdrop_paint(), p.source_paint()) else {
                    return self.invalid();
                };
                sink.composite(backdrop, source, p.composite_mode(), self)
            }
        }
    }

    fn dispatch_affine(
        &mut self,
        paint: Paint<'a>,
        sink: &mut impl ColrPaintSink<'a>,
    ) -> ControlFlow<()> {
        let Some(([xx, yx, xy, yy, dx, dy], child)) = paint_affine(&paint) else {
            return self.invalid();
        };
        let local = Transform::from_row(xx, yx, xy, yy, dx, dy);
        sink.transform(local, child, self)
    }
}

#[cfg(test)]
pub(crate) fn walk_colr_v1<'a>(
    colr: &Colr<'a>,
    root: Paint<'a>,
    limits: WalkLimits,
    sink: &mut impl ColrPaintSink<'a>,
) -> ControlFlow<()> {
    let mut walker = ColrWalker::new(colr, limits);
    walker.walk_paint(root, sink)
}

pub(crate) fn walk_colr_v1_base<'a>(
    colr: &Colr<'a>,
    glyph: GlyphId,
    limits: WalkLimits,
    sink: &mut impl ColrPaintSink<'a>,
) -> ControlFlow<()> {
    let mut walker = ColrWalker::new(colr, limits);
    walker.walk_base(glyph, sink)
}

fn is_var_paint(paint: &Paint<'_>) -> bool {
    matches!(
        paint,
        Paint::VarSolid(_)
            | Paint::VarLinearGradient(_)
            | Paint::VarRadialGradient(_)
            | Paint::VarSweepGradient(_)
            | Paint::VarTransform(_)
            | Paint::VarTranslate(_)
            | Paint::VarScale(_)
            | Paint::VarScaleAroundCenter(_)
            | Paint::VarScaleUniform(_)
            | Paint::VarScaleUniformAroundCenter(_)
            | Paint::VarRotate(_)
            | Paint::VarRotateAroundCenter(_)
            | Paint::VarSkew(_)
            | Paint::VarSkewAroundCenter(_)
    )
}

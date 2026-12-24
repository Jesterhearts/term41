//! Rasterize a sampled COLR color line through a tiny-skia coverage mask.

use read_fonts::tables::colr::Extend;
use resvg::tiny_skia::Mask;
use resvg::tiny_skia::Point;
use resvg::tiny_skia::Transform;

use crate::color_math::ColrStop;
use crate::color_math::apply_alpha;
use crate::color_math::premul_rgba;
use crate::color_math::sample_color_line;
use crate::color_math::src_over_rgba;
use crate::colr_math::Gradient;
use crate::outline::map_point;

pub(crate) fn composite_gradient(
    bitmap: &mut [u8],
    mask: &Mask,
    kind: &Gradient,
    to_gradient: Transform,
    stops: &[ColrStop],
    extend: Extend,
) {
    let width = mask.width() as usize;
    for (i, (&coverage, pixel)) in mask
        .data()
        .iter()
        .zip(bitmap.as_chunks_mut::<4>().0)
        .enumerate()
    {
        if coverage == 0 {
            continue;
        }
        let point = Point::from_xy((i % width) as f32 + 0.5, (i / width) as f32 + 0.5);
        let point = map_point(to_gradient, point);
        let Some(offset) = kind.offset([point.x, point.y]) else {
            continue;
        };
        let rgba = sample_color_line(stops, offset, extend);
        *pixel = src_over_rgba(
            premul_rgba(apply_alpha(rgba, f32::from(coverage) / 255.)),
            *pixel,
        );
    }
}

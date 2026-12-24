use read_fonts::tables::colr::Extend;
use resvg::tiny_skia::FillRule;
use resvg::tiny_skia::Mask;
use resvg::tiny_skia::Transform;

use super::Brush;
use super::Color;
use super::ColorGlyph;
use super::Gradient;
use super::Shape;
use crate::color_math::ColrStop;
use crate::color_math::apply_alpha;
use crate::color_math::premul_rgba;
use crate::color_math::src_over_rgba;
use crate::color_raster::composite_gradient;
use crate::glyph::Point as OutlinePoint;
use crate::glyph::raster::outline_path;

impl Color {
    fn resolve(
        self,
        [r, g, b]: [u8; 3],
    ) -> [u8; 4] {
        apply_alpha(self.rgba.unwrap_or([r, g, b, 255]), self.alpha)
    }
}

enum ResolvedBrush<'a> {
    Solid([u8; 4]),
    Gradient {
        kind: &'a Gradient,
        extend: Extend,
        stops: Vec<ColrStop>,
        inverse: Transform,
    },
}

impl Brush {
    fn resolve(
        &self,
        foreground: [u8; 3],
        transform: Transform,
    ) -> Option<ResolvedBrush<'_>> {
        Some(match self {
            Self::Solid(color) => ResolvedBrush::Solid(color.resolve(foreground)),
            Self::Gradient(kind, extend, stops) => ResolvedBrush::Gradient {
                kind,
                extend: *extend,
                stops: stops
                    .iter()
                    .map(|&(position, color)| ColrStop {
                        position,
                        rgba: color.resolve(foreground),
                    })
                    .collect(),
                inverse: transform.invert()?,
            },
        })
    }
}

impl ResolvedBrush<'_> {
    fn composite(
        &self,
        bitmap: &mut [u8],
        mask: &Mask,
    ) {
        match self {
            Self::Solid(rgba) => {
                for (&coverage, pixel) in mask.data().iter().zip(bitmap.as_chunks_mut::<4>().0) {
                    if coverage != 0 {
                        let src = premul_rgba(apply_alpha(*rgba, f32::from(coverage) / 255.));
                        *pixel = src_over_rgba(src, *pixel);
                    }
                }
            }
            Self::Gradient {
                kind,
                extend,
                stops,
                inverse,
            } => {
                composite_gradient(bitmap, mask, kind, *inverse, stops, *extend);
            }
        }
    }
}

fn rectangle([x0, y0, x1, y1]: [i16; 4]) -> [OutlinePoint; 4] {
    [
        (x0, y0, false),
        (x1, y0, false),
        (x1, y1, false),
        (x0, y1, true),
    ]
    .map(|(x, y, end)| OutlinePoint {
        x,
        y,
        flags: 1,
        end,
    })
}

impl ColorGlyph {
    pub(in crate::glyph) fn render(
        &self,
        outlines: &[Box<[OutlinePoint]>],
        transform: Transform,
        width: u32,
        height: u32,
        foreground: [u8; 3],
    ) -> Option<Vec<u8>> {
        // Limit overdraw as well as the size of each individual mask.
        let pixels = width as usize * height as usize;
        let passes = self.layers.iter().map(|l| 1 + l.clips.len()).sum::<usize>();
        if passes > 4_194_304 / pixels {
            return None;
        }
        let mut bitmap = vec![0u8; pixels * 4];
        let mut mask = Mask::new(width, height)?;
        'layers: for layer in &self.layers {
            // A zero-length color line has no period to repeat or reflect.
            if let Brush::Gradient(_, Extend::Repeat | Extend::Reflect, stops) = &layer.brush
                && stops.first()?.0 == stops.last()?.0
            {
                continue;
            }
            mask.data_mut()
                .fill(if layer.clips.is_empty() { 255 } else { 0 });
            for (index, clip) in layer.clips.iter().enumerate() {
                let rect;
                let points = match clip.shape {
                    Shape::Rect(bounds) => {
                        rect = rectangle(bounds);
                        &rect[..]
                    }
                    Shape::Outline(id) => &outlines[id][..],
                };
                if points.is_empty() {
                    continue 'layers;
                }
                let path = outline_path(points, transform.pre_concat(clip.transform), height)?;
                if index == 0 {
                    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
                } else {
                    mask.intersect_path(&path, FillRule::Winding, true, Transform::identity());
                }
            }
            let brush = layer
                .brush
                .resolve(foreground, transform.pre_concat(layer.transform))?;
            brush.composite(&mut bitmap, &mask);
        }
        Some(bitmap)
    }
}

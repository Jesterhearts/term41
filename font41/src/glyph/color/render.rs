use read_fonts::tables::colr::Extend;
use resvg::tiny_skia::FillRule;
use resvg::tiny_skia::Mask;
use resvg::tiny_skia::Point;
use resvg::tiny_skia::Transform;

use super::Brush;
use super::Color;
use super::ColorGlyph;
use super::Gradient;
use super::Shape;
use crate::colr::ColrStop;
use crate::colr::apply_alpha;
use crate::colr::premul_rgba_to_argb;
use crate::colr::sample_color_line;
use crate::colr::src_over;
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
            let rgba = match self {
                Self::Solid(rgba) => *rgba,
                Self::Gradient {
                    kind,
                    extend,
                    stops,
                    inverse,
                } => {
                    let mut point =
                        Point::from_xy((i % width) as f32 + 0.5, (i / width) as f32 + 0.5);
                    inverse.map_point(&mut point);
                    let Some(offset) = kind.offset(point) else {
                        continue;
                    };
                    sample_color_line(stops, offset, *extend)
                }
            };
            let src = premul_rgba_to_argb(apply_alpha(rgba, f32::from(coverage) / 255.));
            let [r, g, b, a] = *pixel;
            let [a, r, g, b] = src_over(src, u32::from_be_bytes([a, r, g, b])).to_be_bytes();
            *pixel = [r, g, b, a];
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

impl Gradient {
    fn offset(
        &self,
        p: Point,
    ) -> Option<f32> {
        let t = match *self {
            Self::Linear {
                origin: [x, y],
                normal: [nx, ny],
            } => (p.x - x) * nx + (p.y - y) * ny,
            Self::Sweep {
                center: [x, y],
                start,
                span,
            } => ((p.y - y).atan2(p.x - x).rem_euclid(std::f32::consts::TAU) - start) / span,
            Self::Radial { start, end } => radial(p, start, end)?,
        };
        t.is_finite().then_some(t)
    }
}

// Solve |p - center(t)| = radius(t). The last positive-radius circle
// through this pixel wins. Outside the cone the paint is transparent.
fn radial(
    p: Point,
    start: [f32; 3],
    end: [f32; 3],
) -> Option<f32> {
    let [x, y, r] = start.map(f64::from);
    let [x1, y1, r1] = end.map(f64::from);
    let (dx, dy, dr) = (x1 - x, y1 - y, r1 - r);
    let (px, py) = (f64::from(p.x) - x, f64::from(p.y) - y);
    let a = dx * dx + dy * dy - dr * dr;
    let b = px * dx + py * dy + r * dr;
    let c = px * px + py * py - r * r;
    let valid = |t: f64| (r + t * dr >= 0. && t.is_finite()).then_some(t as f32);
    if a == 0. {
        return valid(c / (2. * b));
    }
    let root = (b * b - a * c).sqrt();
    let (s, t) = ((b - root) / a, (b + root) / a);
    valid(s.max(t)).or_else(|| valid(s.min(t)))
}

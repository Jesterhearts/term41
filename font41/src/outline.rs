use read_fonts::tables::glyf::Anchor;
use read_fonts::tables::glyf::CompositeGlyphFlags;
use read_fonts::tables::glyf::Glyf;
use read_fonts::tables::glyf::Glyph;
use read_fonts::tables::loca::Loca;
use resvg::tiny_skia::Path;
use resvg::tiny_skia::PathBuilder;
use resvg::tiny_skia::Point;
use resvg::tiny_skia::Transform;

#[derive(Clone, Copy)]
pub(crate) struct OutlinePoint {
    pub(crate) position: Point,
    pub(crate) on_curve: bool,
}

#[derive(Default)]
pub(crate) struct Outline {
    points: Vec<OutlinePoint>,
    ends: Vec<usize>,
}

/// Reject an invalid component tree because point anchors refer to the
/// complete sequence of points, including those contributed by other
/// components.
pub(crate) fn collect_outline(
    glyph: Glyph<'_>,
    loca: &Loca,
    glyf: &Glyf,
) -> Option<Outline> {
    let mut outline = Outline::default();
    outline.append(glyph, loca, glyf, 0, &mut 1024)?;
    Some(outline)
}

impl Outline {
    pub(crate) fn contours(&self) -> impl Iterator<Item = &[OutlinePoint]> {
        std::iter::once(0)
            .chain(self.ends.iter().copied())
            .zip(self.ends.iter().copied())
            .map(|(first, end)| &self.points[first..end])
    }

    pub(crate) fn bounds(
        &self,
        scale: f32,
    ) -> Option<[f32; 4]> {
        let first = self.points.first()?.position;
        let mut bounds = [first.x, first.y, first.x, first.y];
        for point in &self.points[1..] {
            let Point { x, y, .. } = point.position;
            bounds[0] = bounds[0].min(x);
            bounds[1] = bounds[1].min(y);
            bounds[2] = bounds[2].max(x);
            bounds[3] = bounds[3].max(y);
        }
        Some(bounds.map(|value| value * scale))
    }

    fn append(
        &mut self,
        glyph: Glyph<'_>,
        loca: &Loca,
        glyf: &Glyf,
        depth: usize,
        work: &mut usize,
    ) -> Option<()> {
        const MAX_POINTS: usize = 131_072;
        if depth >= 16 {
            return None;
        }
        *work = work.checked_sub(1)?;
        let base = self.points.len();
        match glyph {
            Glyph::Simple(simple) => {
                let mut previous = base;
                for end in simple.end_pts_of_contours() {
                    let end = base + usize::from(end.get()) + 1;
                    if end <= previous || end > MAX_POINTS {
                        return None;
                    }
                    self.ends.push(end);
                    previous = end;
                }
                self.points
                    .extend(
                        simple
                            .points()
                            .take(previous - base)
                            .map(|point| OutlinePoint {
                                position: Point::from_xy(point.x as f32, point.y as f32),
                                on_curve: point.on_curve,
                            }),
                    );
                (self.points.len() == previous).then_some(())
            }
            Glyph::Composite(composite) => {
                for component in composite.components() {
                    let start = self.points.len();
                    let Some(child) = loca.get_glyf(component.glyph, glyf).ok()? else {
                        *work = work.checked_sub(1)?;
                        continue;
                    };
                    self.append(child, loca, glyf, depth + 1, work)?;
                    let matrix = component.transform;
                    let transform = Transform::from_row(
                        matrix.xx.to_f32(),
                        matrix.yx.to_f32(),
                        matrix.xy.to_f32(),
                        matrix.yy.to_f32(),
                        0.0,
                        0.0,
                    );
                    let offset = match component.anchor {
                        Anchor::Offset { x, y } => {
                            let offset = Point::from_xy(x as f32, y as f32);
                            if component
                                .flags
                                .contains(CompositeGlyphFlags::SCALED_COMPONENT_OFFSET)
                            {
                                map_point(transform, offset)
                            } else {
                                offset
                            }
                        }
                        Anchor::Point {
                            base: parent,
                            component: child,
                        } => {
                            let target =
                                self.points[base..start].get(usize::from(parent))?.position;
                            let source = self.points[start..].get(usize::from(child))?.position;
                            target - map_point(transform, source)
                        }
                    };
                    for point in &mut self.points[start..] {
                        point.position = map_point(transform, point.position) + offset;
                    }
                }
                Some(())
            }
        }
    }
}

pub(crate) fn map_point(
    transform: Transform,
    mut point: Point,
) -> Point {
    transform.map_point(&mut point);
    point
}

pub(crate) fn outline_path(
    outline: &Outline,
    transform: Transform,
) -> Option<Path> {
    let mut path = PathBuilder::new();
    for contour in outline.contours() {
        append_contour(
            &mut path,
            contour.iter().map(|point| {
                let Point { x, y } = map_point(transform, point.position);
                (x, y, point.on_curve)
            }),
            0.,
        );
    }
    path.finish()
}

pub(crate) fn append_contour(
    pb: &mut PathBuilder,
    points: impl IntoIterator<Item = (f32, f32, bool)>,
    embolden: f32,
) {
    let mut expanded: Vec<(f32, f32, bool)> = Vec::new();
    for (px, py, on_curve) in points {
        if !on_curve && let Some(&(lx, ly, false)) = expanded.last() {
            expanded.push(((lx + px) / 2.0, (ly + py) / 2.0, true));
        }
        expanded.push((px, py, on_curve));
    }

    if expanded.is_empty() {
        return;
    }

    let (fx, fy, first_on) = expanded[0];
    let (lx, ly, last_on) = *expanded.last().unwrap();
    if !last_on && !first_on {
        expanded.push(((lx + fx) / 2.0, (ly + fy) / 2.0, true));
    }

    embolden_contour(&mut expanded, embolden);

    let start_idx = expanded.iter().position(|p| p.2).unwrap_or(0);
    let n = expanded.len();
    let (sx, sy, _) = expanded[start_idx];
    pb.move_to(sx, sy);

    let mut i = 1;
    while i < n {
        let idx = (start_idx + i) % n;
        let (px, py, on_curve) = expanded[idx];
        if on_curve {
            pb.line_to(px, py);
            i += 1;
        } else {
            let next_idx = (start_idx + i + 1) % n;
            let (nx, ny, _) = expanded[next_idx];
            pb.quad_to(px, py, nx, ny);
            i += 2;
        }
    }
    pb.close();
}

/// Move each point in a closed contour outward along its vertex normal by
/// `amount` pixels. Outer contours expand; inner contours (holes) shrink --
/// both actions increase the filled area, thickening stems uniformly.
///
/// The vertex normal at each point is the average of the two adjacent edge
/// normals, normalised. At sharp corners (where the averaged normal is very
/// short), the offset is capped at `2 * amount` to prevent miter spikes.
fn embolden_contour(
    points: &mut [(f32, f32, bool)],
    amount: f32,
) {
    let n = points.len();
    if n < 3 || amount <= 0.0 {
        return;
    }

    let max_offset = 2.0 * amount;

    let offsets: Vec<(f32, f32)> = (0..n)
        .map(|i| {
            let prev = if i == 0 { n - 1 } else { i - 1 };
            let next = (i + 1) % n;

            let (px, py, _) = points[prev];
            let (cx, cy, _) = points[i];
            let (nx, ny, _) = points[next];

            let (e1x, e1y) = (cx - px, cy - py);
            let (e2x, e2y) = (nx - cx, ny - cy);

            let len1 = (e1x * e1x + e1y * e1y).sqrt().max(1e-6);
            let len2 = (e2x * e2x + e2y * e2y).sqrt().max(1e-6);
            // The rasterizer flips the Y axis before constructing the path.
            // This puts the unfilled side on the right of each outline edge.
            let (n1x, n1y) = (e1y / len1, -e1x / len1);
            let (n2x, n2y) = (e2y / len2, -e2x / len2);

            let (ax, ay) = (n1x + n2x, n1y + n2y);
            let alen = (ax * ax + ay * ay).sqrt().max(1e-6);
            // TrueType outer and inner contours wind in opposite directions.
            // The same directed normal expands the fill on both boundaries.
            let offset = (amount / alen).min(max_offset);
            (ax * offset, ay * offset)
        })
        .collect();

    for (i, &(dx, dy)) in offsets.iter().enumerate() {
        points[i].0 += dx;
        points[i].1 += dy;
    }
}

#[cfg(test)]
#[test]
fn emboldening_grows_outer_outline_and_shrinks_hole() {
    let mut outer = [
        (0., 0., true),
        (10., 0., true),
        (10., 10., true),
        (0., 10., true),
    ];
    let mut hole = [
        (3., 3., true),
        (3., 7., true),
        (7., 7., true),
        (7., 3., true),
    ];
    embolden_contour(&mut outer, 0.4);
    embolden_contour(&mut hole, 0.4);
    assert!(outer[0].0 < 0. && outer[0].1 < 0.);
    assert!(outer[2].0 > 10. && outer[2].1 > 10.);
    assert!(hole[0].0 > 3. && hole[0].1 > 3.);
    assert!(hole[2].0 < 7. && hole[2].1 < 7.);
}

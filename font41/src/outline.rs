use read_fonts::tables::glyf::Anchor;
use read_fonts::tables::glyf::CompositeGlyphFlags;
use read_fonts::tables::glyf::Glyf;
use read_fonts::tables::glyf::Glyph;
use read_fonts::tables::loca::Loca;
use resvg::tiny_skia::Path;
use resvg::tiny_skia::PathBuilder;
use resvg::tiny_skia::Point;
use resvg::tiny_skia::Transform;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointKind {
    OnCurve,
    QuadControl,
    #[cfg_attr(not(test), expect(dead_code))]
    CubicControl,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct OutlinePoint {
    pub(crate) position: Point,
    pub(crate) kind: PointKind,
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
                                kind: if point.on_curve {
                                    PointKind::OnCurve
                                } else {
                                    PointKind::QuadControl
                                },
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
            contour.iter().map(|point| OutlinePoint {
                position: map_point(transform, point.position),
                kind: point.kind,
            }),
        );
    }
    path.finish()
}

/// Build a supersampled raster path from an outline, flipping Y into screen
/// space and expanding contours outward by `embolden` supersampled pixels.
pub(crate) fn outline_raster_path(
    outline: &Outline,
    scale_x: f32,
    scale_y: f32,
    x_origin: f32,
    y_origin: f32,
    embolden: f32,
) -> Option<Path> {
    let mut contours: Vec<Vec<OutlinePoint>> = outline
        .contours()
        .map(|contour| {
            expand_contour(contour.iter().map(|point| OutlinePoint {
                position: Point::from_xy(
                    point.position.x * scale_x - x_origin,
                    y_origin - point.position.y * scale_y,
                ),
                kind: point.kind,
            }))
        })
        .filter(|contour| !contour.is_empty())
        .collect();

    if embolden > 0.0 {
        embolden_contours(&mut contours, embolden);
    }

    let mut path = PathBuilder::new();
    for contour in &contours {
        emit_contour(&mut path, contour);
    }
    path.finish()
}

pub(crate) fn append_contour(
    pb: &mut PathBuilder,
    points: impl IntoIterator<Item = OutlinePoint>,
) {
    let expanded = expand_contour(points);
    emit_contour(pb, &expanded);
}

fn expand_contour(points: impl IntoIterator<Item = OutlinePoint>) -> Vec<OutlinePoint> {
    let mut expanded: Vec<OutlinePoint> = Vec::new();
    for point in points {
        if point.kind == PointKind::QuadControl
            && let Some(&last) = expanded.last()
            && last.kind == PointKind::QuadControl
        {
            expanded.push(OutlinePoint {
                position: Point::from_xy(
                    (last.position.x + point.position.x) * 0.5,
                    (last.position.y + point.position.y) * 0.5,
                ),
                kind: PointKind::OnCurve,
            });
        }
        expanded.push(point);
    }

    if expanded.len() >= 2 {
        let first = expanded[0];
        let last = *expanded.last().unwrap();
        if last.kind == PointKind::QuadControl && first.kind == PointKind::QuadControl {
            expanded.push(OutlinePoint {
                position: Point::from_xy(
                    (last.position.x + first.position.x) * 0.5,
                    (last.position.y + first.position.y) * 0.5,
                ),
                kind: PointKind::OnCurve,
            });
        } else if last.kind == PointKind::OnCurve
            && first.kind == PointKind::OnCurve
            && last.position == first.position
        {
            // Omit a closing point that repeats the contour start so the ring
            // has no zero-length wrap-around edge.
            expanded.pop();
        }
    }

    expanded
}

#[derive(Clone, Copy)]
enum ContourSegment {
    Line(Point, Point),
    Quad(Point, Point, Point),
    Cubic(Point, Point, Point, Point),
}

fn visit_contour_segments(
    contour: &[OutlinePoint],
    mut visit: impl FnMut(ContourSegment),
) -> Option<Point> {
    let start_idx = contour
        .iter()
        .position(|point| point.kind == PointKind::OnCurve)?;
    let n = contour.len();
    let start = contour[start_idx].position;
    let mut prev = start;
    let mut i = 1;
    while i < n {
        let current = contour[(start_idx + i) % n];
        match current.kind {
            PointKind::OnCurve => {
                visit(ContourSegment::Line(prev, current.position));
                prev = current.position;
                i += 1;
            }
            PointKind::QuadControl => {
                let end = contour[(start_idx + i + 1) % n].position;
                visit(ContourSegment::Quad(prev, current.position, end));
                prev = end;
                i += 2;
            }
            PointKind::CubicControl => {
                let second = contour[(start_idx + i + 1) % n];
                if i + 1 < n && second.kind == PointKind::CubicControl {
                    let end = contour[(start_idx + i + 2) % n].position;
                    visit(ContourSegment::Cubic(
                        prev,
                        current.position,
                        second.position,
                        end,
                    ));
                    prev = end;
                    i += 3;
                } else {
                    visit(ContourSegment::Quad(
                        prev,
                        current.position,
                        second.position,
                    ));
                    prev = second.position;
                    i += 2;
                }
            }
        }
    }
    if prev != start {
        visit(ContourSegment::Line(prev, start));
    }
    Some(start)
}

fn emit_contour(
    pb: &mut PathBuilder,
    contour: &[OutlinePoint],
) {
    let Some(start_idx) = contour
        .iter()
        .position(|point| point.kind == PointKind::OnCurve)
    else {
        return;
    };
    let start = contour[start_idx].position;
    pb.move_to(start.x, start.y);
    visit_contour_segments(contour, |segment| match segment {
        ContourSegment::Line(_, end) => pb.line_to(end.x, end.y),
        ContourSegment::Quad(_, ctrl, end) => pb.quad_to(ctrl.x, ctrl.y, end.x, end.y),
        ContourSegment::Cubic(_, c1, c2, end) => pb.cubic_to(c1.x, c1.y, c2.x, c2.y, end.x, end.y),
    });
    pb.close();
}

/// Move each point in a glyph's closed contours outward along its vertex
/// normal by `amount` pixels. Outer contours expand; inner contours (holes)
/// shrink -- both actions increase the filled area, thickening stems
/// uniformly.
///
/// Glyph orientation is inferred from the exact signed area summed across all
/// contours, so both TrueType (clockwise outer in Y-up) and PostScript
/// (counter-clockwise outer in Y-up) glyphs expand outward.
fn embolden_contours(
    contours: &mut [Vec<OutlinePoint>],
    amount: f32,
) {
    if amount <= 0.0 {
        return;
    }
    // In screen space (Y-down), TrueType outer contours have positive signed
    // area and PostScript outer contours have negative signed area.
    let total_area2: f64 = contours
        .iter()
        .map(|contour| contour_signed_area_twice(contour))
        .sum();
    let orientation = if total_area2 < 0.0 { -1.0 } else { 1.0 };

    for contour in contours {
        embolden_contour(contour, amount, orientation);
    }
}

fn det_relative(
    origin: Point,
    a: Point,
    b: Point,
) -> f64 {
    let ax = f64::from(a.x) - f64::from(origin.x);
    let ay = f64::from(a.y) - f64::from(origin.y);
    let bx = f64::from(b.x) - f64::from(origin.x);
    let by = f64::from(b.y) - f64::from(origin.y);
    ax * by - bx * ay
}

/// Exact twice-signed area of a closed contour using Green's theorem on its
/// line, quadratic Bezier, and cubic Bezier segments.
fn contour_signed_area_twice(points: &[OutlinePoint]) -> f64 {
    let Some(origin) = points
        .iter()
        .find(|point| point.kind == PointKind::OnCurve)
        .map(|point| point.position)
    else {
        return 0.0;
    };
    let mut area2 = 0.0_f64;
    visit_contour_segments(points, |segment| {
        area2 += match segment {
            ContourSegment::Line(p0, p1) => det_relative(origin, p0, p1),
            ContourSegment::Quad(p0, p1, p2) => {
                (2.0 * det_relative(origin, p0, p1)
                    + 2.0 * det_relative(origin, p1, p2)
                    + det_relative(origin, p0, p2))
                    / 3.0
            }
            ContourSegment::Cubic(p0, p1, p2, p3) => {
                (6.0 * det_relative(origin, p0, p1)
                    + 3.0 * det_relative(origin, p0, p2)
                    + det_relative(origin, p0, p3)
                    + 3.0 * det_relative(origin, p1, p2)
                    + 3.0 * det_relative(origin, p1, p3)
                    + 6.0 * det_relative(origin, p2, p3))
                    / 10.0
            }
        };
    });
    area2
}

const MIN_EDGE_LEN_SQ: f32 = 1e-12;

fn distinct_edge(
    a: Point,
    b: Point,
) -> bool {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    dx * dx + dy * dy > MIN_EDGE_LEN_SQ
}

/// Find the nearest distinct predecessor and successor for every point in a
/// closed contour in linear time so zero-length handles (such as a cubic
/// control point placed on an endpoint) inherit the real tangent direction.
fn distinct_neighbors(points: &[OutlinePoint]) -> Option<(Vec<Point>, Vec<Point>)> {
    let n = points.len();
    let start = (0..n).find(|&i| {
        let prev = if i == 0 { n - 1 } else { i - 1 };
        distinct_edge(points[prev].position, points[i].position)
    })?;

    let mut prev_positions = vec![Point::zero(); n];
    let mut last = points[(start + n - 1) % n].position;
    for step in 0..n {
        let i = (start + step) % n;
        let prev = if i == 0 { n - 1 } else { i - 1 };
        if distinct_edge(points[prev].position, points[i].position) {
            last = points[prev].position;
        }
        prev_positions[i] = last;
    }

    let mut next_positions = vec![Point::zero(); n];
    let end = (start + n - 1) % n;
    let mut next_distinct = points[start].position;
    for step in 0..n {
        let i = (end + n - step) % n;
        let next = (i + 1) % n;
        if distinct_edge(points[i].position, points[next].position) {
            next_distinct = points[next].position;
        }
        next_positions[i] = next_distinct;
    }

    Some((prev_positions, next_positions))
}

fn edge_normal(
    from: Point,
    to: Point,
    orientation: f32,
) -> Option<(f32, f32)> {
    let ex = to.x - from.x;
    let ey = to.y - from.y;
    let len_sq = ex * ex + ey * ey;
    if len_sq <= MIN_EDGE_LEN_SQ {
        return None;
    }
    let inv_len = orientation / len_sq.sqrt();
    // In screen space (Y-down), `(ey, -ex)` points outward for TrueType
    // contours (`orientation = 1.0`) and `(-ey, ex)` for PostScript contours
    // (`orientation = -1.0`).
    Some((ey * inv_len, -ex * inv_len))
}

/// Move each point in a closed contour outward along its mitered vertex normal
/// by `amount` pixels. At sharp corners, the displacement magnitude is capped
/// at `2 * amount` to prevent miter spikes.
fn embolden_contour(
    points: &mut [OutlinePoint],
    amount: f32,
    orientation: f32,
) {
    let n = points.len();
    if n < 3 || amount <= 0.0 {
        return;
    }
    let Some((prev_positions, next_positions)) = distinct_neighbors(points) else {
        return;
    };

    let max_offset = 2.0 * amount;
    let offsets: Vec<(f32, f32)> = (0..n)
        .map(|i| {
            let cur = points[i].position;
            let n1 = edge_normal(prev_positions[i], cur, orientation);
            let n2 = edge_normal(cur, next_positions[i], orientation);
            let (ax, ay) = match (n1, n2) {
                (Some((x1, y1)), Some((x2, y2))) => (x1 + x2, y1 + y2),
                (Some(normal), None) | (None, Some(normal)) => (normal.0 * 2.0, normal.1 * 2.0),
                (None, None) => return (0.0, 0.0),
            };
            let alen = (ax * ax + ay * ay).sqrt();
            if alen <= 1e-6 {
                return (0.0, 0.0);
            }
            // Projecting `v` onto both unit normals equals `amount` when
            // `|v| = 2 * amount / |n1 + n2|`.
            let dist = (2.0 * amount / alen).min(max_offset);
            let scale = dist / alen;
            (ax * scale, ay * scale)
        })
        .collect();

    for (point, (dx, dy)) in points.iter_mut().zip(offsets) {
        point.position.x += dx;
        point.position.y += dy;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(
        x: f32,
        y: f32,
    ) -> OutlinePoint {
        OutlinePoint {
            position: Point::from_xy(x, y),
            kind: PointKind::OnCurve,
        }
    }

    fn quad(
        x: f32,
        y: f32,
    ) -> OutlinePoint {
        OutlinePoint {
            position: Point::from_xy(x, y),
            kind: PointKind::QuadControl,
        }
    }

    fn cubic(
        x: f32,
        y: f32,
    ) -> OutlinePoint {
        OutlinePoint {
            position: Point::from_xy(x, y),
            kind: PointKind::CubicControl,
        }
    }

    #[test]
    fn emboldening_grows_outer_outline_and_shrinks_hole_for_both_windings() {
        let truetype = vec![
            vec![on(0., 0.), on(10., 0.), on(10., 10.), on(0., 10.)],
            vec![on(3., 3.), on(3., 7.), on(7., 7.), on(7., 3.)],
        ];
        let postscript = vec![
            vec![on(0., 0.), on(0., 10.), on(10., 10.), on(10., 0.)],
            vec![on(3., 3.), on(7., 3.), on(7., 7.), on(3., 7.)],
        ];

        for mut glyph in [truetype, postscript] {
            embolden_contours(&mut glyph, 0.4);
            let outer = &glyph[0];
            let hole = &glyph[1];
            // Every perpendicular edge shifts by the full 0.4 px amount.
            assert!((outer[0].position.x - (-0.4)).abs() < 1e-5);
            assert!((outer[0].position.y - (-0.4)).abs() < 1e-5);
            assert!((outer[2].position.x - 10.4).abs() < 1e-5);
            assert!((outer[2].position.y - 10.4).abs() < 1e-5);
            assert!((hole[0].position.x - 3.4).abs() < 1e-5);
            assert!((hole[0].position.y - 3.4).abs() < 1e-5);
            assert!((hole[2].position.x - 6.6).abs() < 1e-5);
            assert!((hole[2].position.y - 6.6).abs() < 1e-5);
        }
    }

    #[test]
    fn cubic_contour_with_degenerate_handles_emboldens_outward_and_emits_cubics() {
        // PostScript winding (CCW in Y-down): outer rounded shape where the
        // first cubic handle coincides with its start point.
        let mut glyph = vec![vec![
            on(0., 0.),
            cubic(0., 0.),
            cubic(0., 6.),
            on(0., 10.),
            on(10., 10.),
            on(10., 0.),
        ]];
        embolden_contours(&mut glyph, 0.5);
        // Coincident start point and handle move together outward.
        assert_eq!(glyph[0][0].position, glyph[0][1].position);
        assert!(glyph[0][0].position.x < 0.0 && glyph[0][0].position.y < 0.0);
        // Vertical cubic handle shifts left (outward) by the full 0.5 px.
        assert!((glyph[0][2].position.x - (-0.5)).abs() < 1e-5);

        let mut pb = PathBuilder::new();
        emit_contour(&mut pb, &glyph[0]);
        let path = pb.finish().unwrap();
        assert!(
            path.segments()
                .any(|segment| matches!(segment, resvg::tiny_skia::PathSegment::CubicTo(..)))
        );
    }

    #[test]
    fn sharp_corner_offset_is_capped_at_twice_amount() {
        let mut spike = vec![vec![on(0., 0.), on(100., 1.), on(0., 2.)]];
        let amount = 0.5;
        embolden_contours(&mut spike, amount);
        let dx = spike[0][1].position.x - 100.0;
        let dy = spike[0][1].position.y - 1.0;
        let len = (dx * dx + dy * dy).sqrt();
        assert!((len - 2.0 * amount).abs() < 1e-5);
        assert!(dx > 0.0);
    }

    #[test]
    fn curved_hole_with_larger_control_polygon_preserves_outer_winding() {
        // Chamfered 100x100 square (area = 9550) in TrueType Y-down winding.
        let outer = vec![
            on(15., 0.),
            on(85., 0.),
            on(100., 15.),
            on(100., 85.),
            on(85., 100.),
            on(15., 100.),
            on(0., 85.),
            on(0., 15.),
        ];
        // Quadratic hole whose 98x98 control polygon (area = 9604) exceeds the
        // chamfered outer square, while its actual curve area (~8003) is
        // smaller.
        let quad_hole = vec![
            on(50., 1.),
            quad(1., 1.),
            on(1., 50.),
            quad(1., 99.),
            on(50., 99.),
            quad(99., 99.),
            on(99., 50.),
            quad(99., 1.),
        ];
        let mut glyph = vec![outer, quad_hole];
        embolden_contours(&mut glyph, 0.5);
        // Outer top edge moves up (y < 0); hole top moves down (y > 1).
        assert!(glyph[0][0].position.y < 0.0);
        assert!(glyph[1][0].position.y > 1.0);
    }

    #[test]
    fn cubic_signed_area_matches_analytic_parabola() {
        // Degree-elevated parabola y = 2t(1-t), x = 2t has exact area 2/3.
        let contour = vec![
            on(0., 0.),
            cubic(2. / 3., 2. / 3.),
            cubic(4. / 3., 2. / 3.),
            on(2., 0.),
        ];
        let twice_area = contour_signed_area_twice(&contour);
        assert!((twice_area - (-4.0 / 3.0)).abs() < 1e-5);
    }
}

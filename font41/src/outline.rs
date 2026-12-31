use read_fonts::FontRef;
use read_fonts::TableProvider;
use read_fonts::model::glyph::GlyphSource;
use read_fonts::model::glyph::GlyphSourceOrder;
use read_fonts::model::glyph::outline::DrawMemory;
use read_fonts::model::glyph::outline::DrawOptions;
use read_fonts::model::glyph::outline::OutlineGlyphs;
use read_fonts::model::glyph::outline::PathSink;
use read_fonts::ps::cff::CffFontRef;
use read_fonts::tables::glyf::Anchor;
use read_fonts::tables::glyf::CompositeGlyphFlags;
use read_fonts::tables::glyf::Glyf;
use read_fonts::tables::glyf::Glyph;
use read_fonts::tables::loca::Loca;
use read_fonts::types::GlyphId;
use resvg::tiny_skia::Path;
use resvg::tiny_skia::PathBuilder;
use resvg::tiny_skia::Point;
use resvg::tiny_skia::Transform;

const MAX_POINTS: usize = 131_072;
const CFF_OUTLINE_ORDER: GlyphSourceOrder =
    GlyphSourceOrder::new(&[GlyphSource::Cff2, GlyphSource::Cff]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointKind {
    OnCurve,
    QuadControl,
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

/// Glyph outline tables resolved once per font reference.
///
/// Prefers `glyf` + `loca` over `CFF2` and `CFF`, matching `read-fonts`'s
/// default outline source order.
pub(crate) enum OutlineSource<'a> {
    Glyf { loca: Loca<'a>, glyf: Glyf<'a> },
    CffCached(OutlineGlyphs<'a>),
    Cff(CffFontRef<'a>),
}

impl<'a> OutlineSource<'a> {
    /// Resolve outlines using `model`'s cached CFF/CFF2 subfonts when the font
    /// does not provide `glyf` + `loca`.
    pub(crate) fn from_loaded(
        model: &'a harfrust::Font,
        font: &FontRef<'a>,
    ) -> Option<Self> {
        if let (Ok(loca), Ok(glyf)) = (font.loca(None), font.glyf()) {
            return Some(Self::Glyf { loca, glyf });
        }
        let outlines = model.outline_glyphs_with(CFF_OUTLINE_ORDER);
        (!outlines.is_empty()).then_some(Self::CffCached(outlines))
    }

    /// Resolve outlines directly from a `FontRef` without constructing a
    /// cached `harfrust::Font`.
    pub(crate) fn from_font_ref(font: &FontRef<'a>) -> Option<Self> {
        if let (Ok(loca), Ok(glyf)) = (font.loca(None), font.glyf()) {
            return Some(Self::Glyf { loca, glyf });
        }
        let upem = font
            .head()
            .ok()
            .map(|head| head.units_per_em())
            .filter(|&units| units > 0)
            .map(i32::from);
        if let Ok(cff2) = font.cff2()
            && cff2.header().major_version() == 2
            && let Ok(cff) = CffFontRef::new_cff2(cff2.offset_data().as_bytes(), upem)
            && cff.num_glyphs() > 0
        {
            return Some(Self::Cff(cff));
        }
        if let Ok(cff1) = font.cff()
            && cff1.header().major() == 1
            && let Ok(cff) = CffFontRef::new_cff(cff1.offset_data().as_bytes(), 0, upem)
            && cff.num_glyphs() > 0
        {
            return Some(Self::Cff(cff));
        }
        None
    }

    pub(crate) fn collect_outline(
        &self,
        glyph_id: u16,
    ) -> Option<Outline> {
        let gid = GlyphId::new(u32::from(glyph_id));
        match self {
            Self::Glyf { loca, glyf } => {
                let glyph = loca.get_glyf(gid, glyf).ok()??;
                collect_outline(glyph, loca, glyf)
            }
            Self::CffCached(outlines) => {
                let glyph = outlines.get(gid)?;
                let mut collector = PathOutlineCollector::default();
                glyph
                    .draw(&DrawOptions::default(), DrawMemory::Scratch, &mut collector)
                    .ok()?;
                collector.finish()
            }
            Self::Cff(cff) => {
                let subfont_index = cff.subfont_index(gid)?;
                let subfont = cff.subfont(subfont_index, &[]).ok()?;
                let mut collector = PathOutlineCollector::default();
                cff.draw(&subfont, gid, &[], None, &mut collector).ok()?;
                collector.finish()
            }
        }
    }
}

pub(crate) fn has_outlines(font: &FontRef<'_>) -> bool {
    OutlineSource::from_font_ref(font).is_some()
}

#[derive(Default)]
struct PathOutlineCollector {
    outline: Outline,
    contour_start: Option<usize>,
    emitted_points: usize,
    failed: bool,
}

impl PathOutlineCollector {
    fn push_point(
        &mut self,
        x: f32,
        y: f32,
        kind: PointKind,
    ) {
        if self.failed {
            return;
        }
        if !x.is_finite() || !y.is_finite() || self.emitted_points >= MAX_POINTS {
            self.failed = true;
            return;
        }
        self.emitted_points += 1;
        self.outline.points.push(OutlinePoint {
            position: Point::from_xy(x, y),
            kind,
        });
    }

    fn finish_contour(&mut self) {
        let Some(start) = self.contour_start.take() else {
            return;
        };
        if self.failed {
            return;
        }
        if self.outline.points.len() >= start + 2 {
            let first = self.outline.points[start];
            let last = *self.outline.points.last().unwrap();
            if first.kind == PointKind::OnCurve
                && last.kind == PointKind::OnCurve
                && first.position == last.position
            {
                self.outline.points.pop();
            }
        }
        if self.outline.points.len() >= start + 2 {
            self.outline.ends.push(self.outline.points.len());
        } else {
            self.outline.points.truncate(start);
        }
    }

    fn finish(mut self) -> Option<Outline> {
        self.finish_contour();
        (!self.failed && !self.outline.points.is_empty()).then_some(self.outline)
    }
}

impl PathSink for PathOutlineCollector {
    fn move_to(
        &mut self,
        x: f32,
        y: f32,
    ) {
        self.finish_contour();
        if self.failed {
            return;
        }
        self.contour_start = Some(self.outline.points.len());
        self.push_point(x, y, PointKind::OnCurve);
    }

    fn line_to(
        &mut self,
        x: f32,
        y: f32,
    ) {
        if self.contour_start.is_none() {
            self.failed = true;
            return;
        }
        self.push_point(x, y, PointKind::OnCurve);
    }

    fn quad_to(
        &mut self,
        cx0: f32,
        cy0: f32,
        x: f32,
        y: f32,
    ) {
        if self.contour_start.is_none() {
            self.failed = true;
            return;
        }
        self.push_point(cx0, cy0, PointKind::QuadControl);
        self.push_point(x, y, PointKind::OnCurve);
    }

    fn curve_to(
        &mut self,
        cx0: f32,
        cy0: f32,
        cx1: f32,
        cy1: f32,
        x: f32,
        y: f32,
    ) {
        if self.contour_start.is_none() {
            self.failed = true;
            return;
        }
        self.push_point(cx0, cy0, PointKind::CubicControl);
        self.push_point(cx1, cy1, PointKind::CubicControl);
        self.push_point(x, y, PointKind::OnCurve);
    }

    fn close(&mut self) {
        self.finish_contour();
    }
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
pub(crate) mod tests {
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

    #[test]
    fn path_collector_rejects_outlines_past_point_limit() {
        let mut collector = PathOutlineCollector::default();
        collector.move_to(0.0, 0.0);
        for i in 0..MAX_POINTS {
            collector.line_to(i as f32, 1.0);
        }
        collector.close();
        assert!(collector.finish().is_none());
    }

    #[test]
    fn corrupt_cff_table_is_rejected_by_outline_source() {
        let mut data = include_bytes!("../resources/fonts/mixed-cff-svg-test.otf").to_vec();
        let font = FontRef::new(&data).unwrap();
        let cff_offset =
            font.cff().unwrap().offset_data().as_bytes().as_ptr() as usize - data.as_ptr() as usize;
        // Corrupt the CFF major version so CffFontRef rejects it.
        data[cff_offset] = 9;
        let broken = FontRef::new(&data).unwrap();
        assert!(!has_outlines(&broken));
        assert!(OutlineSource::from_font_ref(&broken).is_none());
    }

    pub(crate) fn encode_cff_int(
        out: &mut Vec<u8>,
        value: i32,
    ) {
        if (-107..=107).contains(&value) {
            out.push((value + 139) as u8);
        } else if let Ok(v) = i16::try_from(value) {
            out.push(28);
            out.extend_from_slice(&v.to_be_bytes());
        } else {
            out.push(29);
            out.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn encode_cff_index(
        items: &[&[u8]],
        cff2: bool,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        if cff2 {
            out.extend_from_slice(&(items.len() as u32).to_be_bytes());
        } else {
            out.extend_from_slice(&(items.len() as u16).to_be_bytes());
        }
        if items.is_empty() {
            return out;
        }
        let total_data: usize = items.iter().map(|item| item.len()).sum();
        let off_size: u8 = if total_data < u8::MAX as usize { 1 } else { 2 };
        out.push(off_size);
        let mut offset = 1usize;
        for item in items {
            if off_size == 1 {
                out.push(offset as u8);
            } else {
                out.extend_from_slice(&(offset as u16).to_be_bytes());
            }
            offset += item.len();
        }
        if off_size == 1 {
            out.push(offset as u8);
        } else {
            out.extend_from_slice(&(offset as u16).to_be_bytes());
        }
        for item in items {
            out.extend_from_slice(item);
        }
        out
    }

    /// Build a minimal SFNT container from sorted `(tag, data)` tables.
    pub(crate) fn build_sfnt(
        sfnt_tag: [u8; 4],
        mut tables: Vec<([u8; 4], Vec<u8>)>,
    ) -> Vec<u8> {
        tables.sort_by_key(|(tag, _)| *tag);
        let num_tables = tables.len() as u16;
        let header_len = 12 + tables.len() * 16;
        let mut out = Vec::new();
        out.extend_from_slice(&sfnt_tag);
        out.extend_from_slice(&num_tables.to_be_bytes());
        out.extend_from_slice(&[0; 6]);
        let mut offset = header_len;
        for (tag, data) in &tables {
            out.extend_from_slice(tag);
            out.extend_from_slice(&0_u32.to_be_bytes());
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += (data.len() + 3) & !3;
        }
        for (_, data) in tables {
            out.extend_from_slice(&data);
            while !out.len().is_multiple_of(4) {
                out.push(0);
            }
        }
        out
    }

    /// Build a valid CFF v1 table with the given Type 2 charstrings.
    pub(crate) fn build_cff1_table(charstrings: &[Vec<u8>]) -> Vec<u8> {
        let cs_slices: Vec<&[u8]> = charstrings.iter().map(Vec::as_slice).collect();
        let cs_index = encode_cff_index(&cs_slices, false);
        let name_index = encode_cff_index(&[b"TestCFF"], false);
        let string_index = encode_cff_index(&[], false);
        let gsubr_index = encode_cff_index(&[], false);

        // Encode the Top DICT with a 3-byte i16 CharStrings offset so its
        // byte length stays constant once the final offset is patched in.
        let mut top_dict = vec![28, 0, 0, 17]; // CharStrings offset placeholder
        encode_cff_int(&mut top_dict, 0);
        encode_cff_int(&mut top_dict, 0);
        top_dict.push(18); // Private size=0 offset=0

        let top_dict_index = encode_cff_index(&[&top_dict], false);
        let cs_offset =
            4 + name_index.len() + top_dict_index.len() + string_index.len() + gsubr_index.len();
        top_dict[1..3].copy_from_slice(&(cs_offset as i16).to_be_bytes());
        let top_dict_index = encode_cff_index(&[&top_dict], false);

        let mut table = vec![1, 0, 4, 1];
        table.extend_from_slice(&name_index);
        table.extend_from_slice(&top_dict_index);
        table.extend_from_slice(&string_index);
        table.extend_from_slice(&gsubr_index);
        table.extend_from_slice(&cs_index);
        table
    }

    /// Build a valid CFF2 table (including an ItemVariationStore with one
    /// region so charstrings can execute `blend` at default coordinates).
    pub(crate) fn build_cff2_table(charstrings: &[Vec<u8>]) -> Vec<u8> {
        let cs_slices: Vec<&[u8]> = charstrings.iter().map(Vec::as_slice).collect();
        let cs_index = encode_cff_index(&cs_slices, true);
        let gsubr_index = encode_cff_index(&[], true);
        let mut font_dict = Vec::new();
        encode_cff_int(&mut font_dict, 0);
        encode_cff_int(&mut font_dict, 0);
        font_dict.push(18); // Private size=0 offset=0
        let fd_array = encode_cff_index(&[&font_dict], true);

        // Minimal ItemVariationStore (1 axis, 1 region, 1 data subtable).
        let mut ivs = Vec::new();
        ivs.extend_from_slice(&1_u16.to_be_bytes()); // format
        ivs.extend_from_slice(&12_u32.to_be_bytes()); // variationRegionListOffset
        ivs.extend_from_slice(&1_u16.to_be_bytes()); // itemVariationDataCount
        ivs.extend_from_slice(&22_u32.to_be_bytes()); // itemVariationDataOffsets[0]
        // VariationRegionList (10 bytes)
        ivs.extend_from_slice(&1_u16.to_be_bytes()); // axisCount
        ivs.extend_from_slice(&1_u16.to_be_bytes()); // regionCount
        ivs.extend_from_slice(&0_i16.to_be_bytes()); // startCoord = 0.0
        ivs.extend_from_slice(&0x4000_i16.to_be_bytes()); // peakCoord = 1.0
        ivs.extend_from_slice(&0x4000_i16.to_be_bytes()); // endCoord = 1.0
        // ItemVariationData (8 bytes)
        ivs.extend_from_slice(&0_u16.to_be_bytes()); // itemCount
        ivs.extend_from_slice(&0_u16.to_be_bytes()); // wordDeltaCount
        ivs.extend_from_slice(&1_u16.to_be_bytes()); // regionIndexCount
        ivs.extend_from_slice(&0_u16.to_be_bytes()); // regionIndexes[0] = 0
        let mut vstore = (ivs.len() as u16).to_be_bytes().to_vec();
        vstore.extend_from_slice(&ivs);

        // Top DICT with fixed 3-byte i16 offsets for CharStrings (17),
        // FDArray (12 36), and vstore (24).
        let mut top_dict = vec![
            28, 0, 0, 17, // CharStrings
            28, 0, 0, 12, 36, // FDArray
            28, 0, 0, 24, // VariationStore
        ];
        let cs_offset = 5 + top_dict.len() + gsubr_index.len();
        let fd_offset = cs_offset + cs_index.len();
        let vs_offset = fd_offset + fd_array.len();
        top_dict[1..3].copy_from_slice(&(cs_offset as i16).to_be_bytes());
        top_dict[5..7].copy_from_slice(&(fd_offset as i16).to_be_bytes());
        top_dict[10..12].copy_from_slice(&(vs_offset as i16).to_be_bytes());

        let mut table = vec![2, 0, 5];
        table.extend_from_slice(&(top_dict.len() as u16).to_be_bytes());
        table.extend_from_slice(&top_dict);
        table.extend_from_slice(&gsubr_index);
        table.extend_from_slice(&cs_index);
        table.extend_from_slice(&fd_array);
        table.extend_from_slice(&vstore);
        table
    }

    /// Type 2 charstring for a CCW outer square with a CW inner hole (Y-up).
    pub(crate) fn cff_square_with_hole_charstring(cff2: bool) -> Vec<u8> {
        let mut cs = Vec::new();
        // Outer CCW square: (100, 100) -> (700, 100) -> (700, 700) -> (100,
        // 700)
        encode_cff_int(&mut cs, 100);
        encode_cff_int(&mut cs, 100);
        cs.push(21); // rmoveto
        encode_cff_int(&mut cs, 600);
        cs.push(6); // hlineto
        encode_cff_int(&mut cs, 600);
        cs.push(7); // vlineto
        encode_cff_int(&mut cs, -600);
        cs.push(6); // hlineto
        // Inner CW hole: (250, 250) -> (250, 550) -> (550, 550) -> (550, 250)
        encode_cff_int(&mut cs, 150);
        encode_cff_int(&mut cs, -450);
        cs.push(21); // rmoveto
        encode_cff_int(&mut cs, 300);
        cs.push(7); // vlineto
        encode_cff_int(&mut cs, 300);
        cs.push(6); // hlineto
        encode_cff_int(&mut cs, -300);
        cs.push(7); // vlineto
        if !cff2 {
            cs.push(14); // endchar
        }
        cs
    }

    /// CFF2 charstring exercising cubic curves (`rrcurveto`) and `blend`.
    pub(crate) fn cff2_cubic_blend_charstring() -> Vec<u8> {
        let mut cs = Vec::new();
        // Default x=100 (with variation delta +80), y=100 via `blend` +
        // `rmoveto`.
        encode_cff_int(&mut cs, 100);
        encode_cff_int(&mut cs, 80);
        encode_cff_int(&mut cs, 1);
        cs.push(16); // blend (1 default value, 1 region delta)
        encode_cff_int(&mut cs, 100);
        cs.push(21); // rmoveto
        encode_cff_int(&mut cs, 450);
        cs.push(6); // hlineto -> (550, 100)
        // Cubic arc corner from (550, 100) to (700, 250)
        for delta in [100, 0, 50, 50, 0, 100] {
            encode_cff_int(&mut cs, delta);
        }
        cs.push(8); // rrcurveto
        encode_cff_int(&mut cs, 450);
        cs.push(7); // vlineto -> (700, 700)
        encode_cff_int(&mut cs, -600);
        cs.push(6); // hlineto -> (100, 700)
        cs
    }

    /// Clone `mixed-cff-svg-test.otf` without `SVG ` and replace its outline
    /// table with `outline_tag` (`b"CFF "` or `b"CFF2"`).
    pub(crate) fn sfnt_from_mixed_with_outline(
        outline_tag: [u8; 4],
        outline_table: Vec<u8>,
    ) -> Vec<u8> {
        let base = include_bytes!("../resources/fonts/mixed-cff-svg-test.otf");
        let font = FontRef::new(base).unwrap();
        let mut tables = Vec::new();
        for record in font.table_directory.table_records() {
            let tag = record.tag.get().to_be_bytes();
            if &tag == b"SVG " || &tag == b"CFF " || &tag == b"CFF2" {
                continue;
            }
            let bytes = font
                .table_data(record.tag.get())
                .unwrap()
                .as_bytes()
                .to_vec();
            tables.push((tag, bytes));
        }
        tables.push((outline_tag, outline_table));
        build_sfnt(*b"OTTO", tables)
    }

    #[test]
    fn cff2_variable_cubic_outline_extracts_cubic_points_and_bounds() {
        let cff2 = build_cff2_table(&[
            Vec::new(),
            Vec::new(),
            cff2_cubic_blend_charstring(),
            Vec::new(),
        ]);
        let sfnt = sfnt_from_mixed_with_outline(*b"CFF2", cff2);
        let font = FontRef::new(&sfnt).unwrap();
        assert!(has_outlines(&font));
        let source = OutlineSource::from_font_ref(&font).unwrap();
        let outline = source.collect_outline(2).unwrap();
        assert!(
            outline
                .contours()
                .flatten()
                .any(|pt| pt.kind == PointKind::CubicControl)
        );
        assert_eq!(outline.bounds(1.0), Some([100.0, 100.0, 700.0, 700.0]));
    }
}

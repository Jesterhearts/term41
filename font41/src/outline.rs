use raqote::Point;
use raqote::Transform;
use raqote::Vector;
use read_fonts::tables::glyf::Anchor;
use read_fonts::tables::glyf::CompositeGlyphFlags;
use read_fonts::tables::glyf::Glyf;
use read_fonts::tables::glyf::Glyph;
use read_fonts::tables::loca::Loca;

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
                                position: Point::new(point.x as f32, point.y as f32),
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
                    let transform = Transform::new(
                        matrix.xx.to_f32(),
                        matrix.yx.to_f32(),
                        matrix.xy.to_f32(),
                        matrix.yy.to_f32(),
                        0.0,
                        0.0,
                    );
                    let offset = match component.anchor {
                        Anchor::Offset { x, y } => {
                            let offset = Vector::new(x as f32, y as f32);
                            if component
                                .flags
                                .contains(CompositeGlyphFlags::SCALED_COMPONENT_OFFSET)
                            {
                                transform.transform_vector(offset)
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
                            target - transform.transform_point(source)
                        }
                    };
                    for point in &mut self.points[start..] {
                        point.position = transform.transform_point(point.position) + offset;
                    }
                }
                Some(())
            }
        }
    }
}

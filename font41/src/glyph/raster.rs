use resvg::tiny_skia::FillRule;
use resvg::tiny_skia::Paint;
use resvg::tiny_skia::Path;
use resvg::tiny_skia::PathBuilder;
use resvg::tiny_skia::Pixmap;
use resvg::tiny_skia::Point;
use resvg::tiny_skia::Transform;

use super::Glyph;
use super::Size;
use crate::RasterizedGlyph;

const MAX_SIDE: u32 = 1024;
const MAX_COORDINATE: f32 = 8192.;
const MAX_LENGTH: f32 = 131072.;

// The scan converter sorts active edges. Thousands of short, crossing
// edges in one row can be costly even when the total path is short.
struct PathBudget {
    length: f32,
    edge_changes: Vec<i32>,
}

impl PathBudget {
    fn edge(
        &mut self,
        a: Point,
        b: Point,
    ) -> Option<()> {
        self.length += (a.x - b.x).abs() + (a.y - b.y).abs();
        if !(b.x.abs() <= MAX_COORDINATE
            && b.y.abs() <= MAX_COORDINATE
            && self.length <= MAX_LENGTH)
        {
            return None;
        }
        let height = self.edge_changes.len() - 1;
        let top = (a.y.min(b.y).floor() as usize).min(height);
        let bottom = (a.y.max(b.y).ceil() as usize).min(height);
        self.edge_changes[top] += 1;
        self.edge_changes[bottom] -= 1;
        Some(())
    }

    fn within_row_limit(self) -> bool {
        let mut active = 0;
        self.edge_changes.into_iter().all(|change| {
            active += change;
            active <= 512
        })
    }
}

impl Glyph {
    fn transform(
        &self,
        width: f32,
        height: f32,
        ascent: f32,
    ) -> Transform {
        let p = self.placement;
        let [top, right, bottom, left] = p.pad;
        let w = width * (1. - (left + right));
        let h = height * (1. - (top + bottom));
        let declared = p.aw.is_some() || p.lh.is_some() || p.ymin.is_some();
        let (x, y, aw, lh) = if declared {
            (
                0.,
                f32::from(p.ymin.unwrap_or(0)),
                f32::from(p.aw.unwrap_or(p.upm)),
                f32::from(p.lh.unwrap_or(p.upm)),
            )
        } else if let Some(bounds) = self.color.as_ref().and_then(|color| color.bounds) {
            (
                bounds.left(),
                bounds.top(),
                bounds.width().max(f32::EPSILON),
                bounds.height().max(f32::EPSILON),
            )
        } else if let Some(&first) = self.outlines[0].first() {
            let (mut x0, mut y0, mut x1, mut y1) = (first.x, first.y, first.x, first.y);
            for pt in &self.outlines[0] {
                x0 = x0.min(pt.x);
                y0 = y0.min(pt.y);
                x1 = x1.max(pt.x);
                y1 = y1.max(pt.y);
            }
            (
                f32::from(x0),
                f32::from(y0),
                f32::from(x1.abs_diff(x0).max(1)),
                f32::from(y1.abs_diff(y0).max(1)),
            )
        } else {
            (0., 0., p.upm.into(), p.upm.into())
        };
        let (sx, sy) = (w / aw, h / lh);
        let (sx, sy) = match p.size {
            Size::Stretch => (sx, sy),
            Size::Height => (sy, sy),
            Size::Advance => (sx, sx),
            Size::Cover => (sx.max(sy), sx.max(sy)),
            Size::Contain => {
                let mut scale = sx.min(sy);
                if !declared {
                    scale = scale.min(w.min(h) / f32::from(p.upm));
                }
                (scale, scale)
            }
        };
        let tx = width * left + (w - aw * sx) * p.horizontal - x * sx;
        let ty = p.vertical.map_or(ascent, |v| {
            height * (1. - bottom) - (h - lh * sy) * v + y * sy
        });
        Transform::from_row(sx, 0., 0., -sy, tx, ty)
    }

    #[cfg(test)]
    pub(super) fn rasterize(
        &self,
        width: u32,
        height: u32,
        ascent: f32,
    ) -> Option<RasterizedGlyph> {
        self.rasterize_with_foreground(width, height, ascent, [0; 3])
    }

    /// Keep both allocation and curve subdivision bounded even for extreme
    /// authored metrics. The pixmap itself clips all ink to the text span.
    pub(crate) fn rasterize_with_foreground(
        &self,
        width: u32,
        height: u32,
        ascent: f32,
        foreground: [u8; 3],
    ) -> Option<RasterizedGlyph> {
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        let transform = self.transform(width as f32, height as f32, ascent);
        let bitmap = if let Some(color) = &self.color {
            color.render(&self.outlines, transform, width, height, foreground)?
        } else {
            let path = outline_path(&self.outlines[0], transform, height)?;
            let mut pixmap = Pixmap::new(width, height)?;
            pixmap.fill_path(
                &path,
                &Paint::default(),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
            pixmap.take()
        };
        Some(RasterizedGlyph {
            bitmap,
            width,
            height,
            bearing_x: 0,
            bearing_y: ascent.floor() as i32,
            is_color: self.color.is_some(),
        })
    }
}

pub(super) fn outline_path(
    points: &[super::Point],
    transform: Transform,
    height: u32,
) -> Option<Path> {
    let mut path = PathBuilder::new();
    let mut budget = PathBudget {
        length: 0.,
        edge_changes: vec![0; height as usize + 1],
    };
    for contour in points.split_inclusive(|point| point.end) {
        let map = |pt: &super::Point| {
            let mut pos = Point::from_xy(pt.x.into(), pt.y.into());
            transform.map_point(&mut pos);
            pos
        };
        let first = contour.first()?;
        let last = contour.last()?;
        let start = if first.flags != 0 {
            map(first)
        } else if last.flags != 0 {
            map(last)
        } else {
            midpoint(map(first), map(last))
        };
        path.move_to(start.x, start.y);
        let mut previous = start;
        let mut control = None;
        for pt in contour {
            let pos = map(pt);
            budget.edge(previous, pos)?;
            previous = pos;
            if pt.flags == 0 {
                if let Some(c) = control.replace(pos) {
                    let mid = midpoint(c, pos);
                    path.quad_to(c.x, c.y, mid.x, mid.y);
                }
            } else if let Some(c) = control.take() {
                path.quad_to(c.x, c.y, pos.x, pos.y);
            } else {
                path.line_to(pos.x, pos.y);
            }
        }
        budget.edge(previous, start)?;
        if let Some(c) = control {
            path.quad_to(c.x, c.y, start.x, start.y);
        }
        path.close();
    }
    if !budget.within_row_limit() {
        return None;
    }
    path.finish()
}

fn midpoint(
    a: Point,
    b: Point,
) -> Point {
    Point::from_xy((a.x + b.x) * 0.5, (a.y + b.y) * 0.5)
}

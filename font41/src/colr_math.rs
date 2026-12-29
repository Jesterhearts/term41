//! Shared COLR palette, affine, and gradient calculations.

use std::f32::consts::PI;
use std::f32::consts::TAU;

use read_fonts::tables::colr::Colr;
use read_fonts::tables::colr::Paint;
use read_fonts::tables::cpal::ColorRecord;
use read_fonts::tables::cpal::Cpal;
use read_fonts::types::GlyphId;

pub(crate) fn clip_box_i16(
    colr: &Colr<'_>,
    glyph: GlyphId,
) -> Option<[i16; 4]> {
    let bounds = colr.v1_clip_box(glyph)?;
    Some([
        bounds.x_min().to_i16(),
        bounds.y_min().to_i16(),
        bounds.x_max().to_i16(),
        bounds.y_max().to_i16(),
    ])
}

/// The terminal uses palette zero. A truncated palette leaves missing entries
/// to the standalone renderer's fallback; glossary decoding validates its
/// input.
pub(crate) fn palette_records<'a>(cpal: &Cpal<'a>) -> Option<&'a [ColorRecord]> {
    let records = cpal.color_records_array()?.ok()?;
    let start = cpal
        .color_record_indices()
        .first()
        .map_or(0, |index| usize::from(index.get()));
    let end = (start + usize::from(cpal.num_palette_entries())).min(records.len());
    records.get(start..end)
}

pub(crate) fn record_rgba(record: &ColorRecord) -> [u8; 4] {
    [record.red(), record.green(), record.blue(), record.alpha()]
}

// The fixed and variable paint records expose the same default coordinates.
macro_rules! match_paint {
    ($paint:expr, $other:expr; $($($kind:ident)|+ => |$p:ident| $body:block)*) => {
        match $paint {
            $($(Paint::$kind($p) => $body,)+)*
            _ => $other,
        }
    };
}
pub(crate) use match_paint;

/// Returns the child-to-parent matrix in [xx, yx, xy, yy, dx, dy] order.
/// Variation paints use their default coordinates.
pub(crate) fn paint_affine<'a>(paint: &Paint<'a>) -> Option<([f32; 6], Paint<'a>)> {
    match_paint! {
        paint, None;
        Transform | VarTransform => |p| {
            let a = p.transform().ok()?;
            Some(([a.xx().to_f32(), a.yx().to_f32(), a.xy().to_f32(), a.yy().to_f32(), a.dx().to_f32(), a.dy().to_f32()], p.paint().ok()?))
        }
        Translate | VarTranslate => |p| {
            Some(([1., 0., 0., 1., p.dx().to_i16().into(), p.dy().to_i16().into()], p.paint().ok()?))
        }
        Scale | VarScale => |p| {
            Some((scale(p.scale_x().to_f32(), p.scale_y().to_f32()), p.paint().ok()?))
        }
        ScaleAroundCenter | VarScaleAroundCenter => |p| {
            Some((around(scale(p.scale_x().to_f32(), p.scale_y().to_f32()), p.center_x().to_i16(), p.center_y().to_i16()), p.paint().ok()?))
        }
        ScaleUniform | VarScaleUniform => |p| {
            let s = p.scale().to_f32();
            Some((scale(s, s), p.paint().ok()?))
        }
        ScaleUniformAroundCenter | VarScaleUniformAroundCenter => |p| {
            let s = p.scale().to_f32();
            Some((around(scale(s, s), p.center_x().to_i16(), p.center_y().to_i16()), p.paint().ok()?))
        }
        Rotate | VarRotate => |p| {
            Some((rotate(p.angle().to_f32()), p.paint().ok()?))
        }
        RotateAroundCenter | VarRotateAroundCenter => |p| {
            Some((around(rotate(p.angle().to_f32()), p.center_x().to_i16(), p.center_y().to_i16()), p.paint().ok()?))
        }
        Skew | VarSkew => |p| {
            Some((skew(p.x_skew_angle().to_f32(), p.y_skew_angle().to_f32()), p.paint().ok()?))
        }
        SkewAroundCenter | VarSkewAroundCenter => |p| {
            Some((around(skew(p.x_skew_angle().to_f32(), p.y_skew_angle().to_f32()), p.center_x().to_i16(), p.center_y().to_i16()), p.paint().ok()?))
        }
    }
}

fn scale(
    x: f32,
    y: f32,
) -> [f32; 6] {
    [x, 0., 0., y, 0., 0.]
}

fn rotate(angle: f32) -> [f32; 6] {
    let (sin, cos) = (angle * PI).sin_cos();
    [cos, sin, -sin, cos, 0., 0.]
}

fn skew(
    x: f32,
    y: f32,
) -> [f32; 6] {
    [1., (y * PI).tan(), -(x * PI).tan(), 1., 0., 0.]
}

fn around(
    [xx, yx, xy, yy, dx, dy]: [f32; 6],
    x: i16,
    y: i16,
) -> [f32; 6] {
    let (x, y) = (f32::from(x), f32::from(y));
    [
        xx,
        yx,
        xy,
        yy,
        x + dx - (xx * x + xy * y),
        y + dy - (yx * x + yy * y),
    ]
}

#[derive(Debug, PartialEq)]
pub(crate) enum Gradient {
    Linear {
        origin: [f32; 2],
        normal: [f32; 2],
    },
    Radial {
        start: [f32; 3],
        end: [f32; 3],
    },
    Sweep {
        center: [f32; 2],
        start: f32,
        span: f32,
    },
}

impl Gradient {
    /// Project onto the normal of the constant-color line from p0 to p2.
    pub(crate) fn linear(
        [[x, y], [x1, y1], [x2, y2]]: [[f32; 2]; 3],
        allow_coincident: bool,
    ) -> Option<Self> {
        let dx = x1 - x;
        let dy = y1 - y;
        let (mut nx, mut ny) = (y2 - y, x - x2);
        if nx == 0. && ny == 0. && allow_coincident {
            (nx, ny) = (dx, dy);
        }
        let span = nx * dx + ny * dy;
        (span != 0.).then(|| Self::Linear {
            origin: [x, y],
            normal: [nx / span, ny / span],
        })
    }

    pub(crate) fn sweep(
        center: [f32; 2],
        start_angle: f32,
        end_angle: f32,
    ) -> Self {
        let start = (start_angle + 1.) * PI;
        let span = (end_angle + 1.) * PI - start;
        Self::Sweep {
            center,
            start,
            span,
        }
    }

    pub(crate) fn offset(
        &self,
        [px, py]: [f32; 2],
    ) -> Option<f32> {
        let t = match *self {
            Self::Linear {
                origin: [x, y],
                normal: [nx, ny],
            } => (px - x) * nx + (py - y) * ny,
            Self::Sweep { span, .. } if span.abs() < f32::EPSILON => 1.,
            Self::Sweep {
                center: [x, y],
                start,
                span,
            } => ((py - y).atan2(px - x).rem_euclid(TAU) - start) / span,
            Self::Radial { start, end } => radial_offset([px, py], start, end)?,
        };
        t.is_finite().then_some(t)
    }
}

// Solve |p - center(t)| = radius(t). The last positive-radius circle
// through this pixel wins. Outside the cone the paint is transparent.
fn radial_offset(
    [px, py]: [f32; 2],
    start: [f32; 3],
    end: [f32; 3],
) -> Option<f32> {
    let [x, y, r] = start.map(f64::from);
    let [x1, y1, r1] = end.map(f64::from);
    let (dx, dy, dr) = (x1 - x, y1 - y, r1 - r);
    let (px, py) = (f64::from(px) - x, f64::from(py) - y);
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

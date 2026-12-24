//! Color operations on RGBA bytes, independent of the raster backend.

use read_fonts::tables::colr::Extend;

pub(crate) fn apply_alpha(
    mut rgba: [u8; 4],
    multiplier: f32,
) -> [u8; 4] {
    let a = (rgba[3] as f32 * multiplier).clamp(0.0, 255.0);
    rgba[3] = a as u8;
    rgba
}

#[derive(Clone, Copy)]
pub(crate) struct ColrStop {
    pub(crate) position: f32,
    pub(crate) rgba: [u8; 4],
}

pub(crate) fn sample_color_line(
    stops: &[ColrStop],
    offset: f32,
    extend: Extend,
) -> [u8; 4] {
    let (Some(&first), Some(last)) = (stops.first(), stops.last()) else {
        return [0, 0, 0, 0];
    };
    let start = first.position;
    let span = last.position - start;
    let offset = if span > 0.0 {
        match extend {
            Extend::Repeat => start + (offset - start).rem_euclid(span),
            Extend::Reflect => {
                let reflected = (offset - start).rem_euclid(2.0 * span);
                start + reflected.min(2.0 * span - reflected)
            }
            _ => offset,
        }
    } else {
        offset
    };
    if offset.is_nan() {
        return last.rgba;
    }
    if offset <= first.position {
        return first.rgba;
    }
    let next_index = stops.partition_point(|stop| stop.position < offset);
    let Some(next) = stops.get(next_index) else {
        return last.rgba;
    };
    let prev = stops[next_index - 1];
    let span = (next.position - prev.position).max(f32::EPSILON);
    let t = ((offset - prev.position) / span).clamp(0.0, 1.0);
    lerp_rgba(prev.rgba, next.rgba, t)
}

#[cfg(test)]
#[test]
fn sweep_extensions_use_the_interval_between_the_color_stops() {
    for start in [0.0, 0.125] {
        let stops = [
            ColrStop {
                position: start,
                rgba: [0, 0, 0, 255],
            },
            ColrStop {
                position: start + 0.5,
                rgba: [200, 0, 0, 255],
            },
        ];
        let offset = start + 0.625;
        assert_eq!(
            sample_color_line(&stops, offset, Extend::Repeat),
            [106, 0, 0, 255]
        );
        assert_eq!(
            sample_color_line(&stops, offset, Extend::Reflect),
            [176, 0, 0, 255]
        );
    }
}

fn lerp_rgba(
    a: [u8; 4],
    b: [u8; 4],
    t: f32,
) -> [u8; 4] {
    let a_alpha = f32::from(a[3]) / 255.0;
    let b_alpha = f32::from(b[3]) / 255.0;
    let alpha = lerp(a_alpha, b_alpha, t);
    if alpha <= 0.0 {
        return [0; 4];
    }
    let mut rgba = [0, 0, 0, (alpha * 255.0).round() as u8];
    for channel in 0..3 {
        let from = srgb_to_linear(a[channel]) * a_alpha;
        let to = srgb_to_linear(b[channel]) * b_alpha;
        rgba[channel] = linear_to_srgb(lerp(from, to, t) / alpha);
    }
    rgba
}

fn lerp(
    a: f32,
    b: f32,
    t: f32,
) -> f32 {
    a + (b - a) * t
}

fn srgb_to_linear(channel: u8) -> f32 {
    let value = f32::from(channel) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> u8 {
    let encoded = if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round() as u8
}

pub(crate) fn premul_rgba([r, g, b, a]: [u8; 4]) -> [u8; 4] {
    let multiply = |channel| ((u16::from(channel) * u16::from(a) + 127) / 255) as u8;
    [multiply(r), multiply(g), multiply(b), a]
}

/// Composite one premultiplied RGBA pixel over another.
pub(crate) fn src_over_rgba(
    src: [u8; 4],
    dst: [u8; 4],
) -> [u8; 4] {
    let inverse = 255 - u16::from(src[3]);
    std::array::from_fn(|i| src[i] + ((u16::from(dst[i]) * inverse + 127) / 255) as u8)
}

#[test]
fn transparent_stop_does_not_add_color_to_a_fade() {
    assert_eq!(
        lerp_rgba([255, 0, 0, 255], [0, 0, 255, 0], 0.5),
        [255, 0, 0, 128]
    );
}

//! Shared filtering for straight-alpha RGBA image data.

pub fn needs_area_filter(
    source: usize,
    display: f32,
) -> bool {
    // Bilinear filtering uses at most two source pixels along each axis.
    source as f64 > f64::from(display) * 2.0
}

/// Map a destination pixel's edges to a source axis, relative to the crop.
/// `start` is relative to the destination origin and `display` must be
/// positive.
pub fn source_span(
    start: f64,
    source: usize,
    display: f64,
) -> [f64; 2] {
    let source = source as f64;
    [start, start + 1.0].map(|edge| (edge * source / display).clamp(0.0, source))
}

pub struct AreaSample {
    weighted_rgb: [f64; 3],
    weighted_alpha: f64,
    area: f64,
}

impl AreaSample {
    /// Straight RGBA for blending over the software framebuffer.
    pub fn straight_rgba(self) -> [u8; 4] {
        self.rgba(self.weighted_alpha)
    }

    /// Premultiplied RGBA for a texture that is sampled again by the GPU.
    pub fn premultiplied_rgba(self) -> [u8; 4] {
        self.rgba(self.area * 255.0)
    }

    fn rgba(
        &self,
        rgb_divisor: f64,
    ) -> [u8; 4] {
        if self.weighted_alpha == 0.0 {
            return [0; 4];
        }
        let [r, g, b] = self
            .weighted_rgb
            .map(|sum| (sum / rgb_divisor).round() as u8);
        [r, g, b, (self.weighted_alpha / self.area).round() as u8]
    }
}

/// Average the area covered by the spans, weighting each color by its alpha.
///
/// `pixels` starts at the crop origin and `stride` is the number of pixels per
/// row in the full image. Each span must be ordered and within the crop.
pub fn sample_area(
    pixels: &[[u8; 4]],
    stride: usize,
    [left, right]: [f64; 2],
    [top, bottom]: [f64; 2],
) -> AreaSample {
    let mut weighted_rgb = [0.0; 3];
    let mut weighted_alpha = 0.0;
    let first_x = left.floor() as usize;
    let end_x = right.ceil() as usize;
    for y in top.floor() as usize..bottom.ceil() as usize {
        let dy = bottom.min(y as f64 + 1.0) - top.max(y as f64);
        let row = &pixels[y * stride + first_x..y * stride + end_x];
        for (x, &[r, g, b, alpha]) in (first_x..end_x).zip(row) {
            let dx = right.min(x as f64 + 1.0) - left.max(x as f64);
            let alpha = f64::from(alpha) * dx * dy;
            weighted_rgb[0] += f64::from(r) * alpha;
            weighted_rgb[1] += f64::from(g) * alpha;
            weighted_rgb[2] += f64::from(b) * alpha;
            weighted_alpha += alpha;
        }
    }
    AreaSample {
        weighted_rgb,
        weighted_alpha,
        area: (right - left) * (bottom - top),
    }
}

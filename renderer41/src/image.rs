//! Shared filtering for straight-alpha RGBA image data.

/// Source identity within one tab. Kitty placements of the same revision
/// share pixels even if their crops or placement ids differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageSourceId {
    Inline(u64),
    Kitty { id: u32, revision: u64 },
}

impl From<&terminal41::VisibleImage> for ImageSourceId {
    fn from(image: &terminal41::VisibleImage) -> Self {
        match image.kitty_image_id.zip(image.kitty_pixel_revision) {
            Some((id, revision)) => Self::Kitty { id, revision },
            None => Self::Inline(image.id),
        }
    }
}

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

#[derive(Clone, Copy)]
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

/// Combine two adjacent unit-width bands along the other axis. The bands must
/// cover the same span along the filtered axis. When rounding could depend on
/// summation order, the caller must sample the full footprint instead.
pub fn mix_area_bands(
    [first, second]: [AreaSample; 2],
    weights: [f64; 2],
    [start, end]: [f64; 2],
) -> Option<[u8; 4]> {
    let [first_weight, second_weight] = weights;
    let mix = |a, b| a * first_weight + b * second_weight;
    let alpha = mix(first.weighted_alpha, second.weighted_alpha);
    if alpha == 0.0 {
        return Some([0; 4]);
    }
    let area = first.area * (first_weight + second_weight);
    let [r, g, b] =
        std::array::from_fn(|i| mix(first.weighted_rgb[i], second.weighted_rgb[i]) / alpha);
    let channels = [r, g, b, alpha / area];

    // All terms are nonnegative. Allow for rounding in both accumulation
    // orders and in the final divisions, with channels at most 255.
    let pixels_per_band = end.ceil() - start.floor();
    let tolerance = 4096.0 * f64::EPSILON * (pixels_per_band + 1.0);
    if channels
        .iter()
        .any(|channel| (channel.fract() - 0.5).abs() <= tolerance)
        && !(start == start.floor()
            && end == end.floor()
            && integral_band_mix_is_exact(pixels_per_band, weights))
    {
        return None;
    }
    Some(channels.map(|channel| channel.round() as u8))
}

fn integral_band_mix_is_exact(
    pixels_per_band: f64,
    weights: [f64; 2],
) -> bool {
    // Full pixels contribute integers no larger than 255 * 255. If both
    // weights fit on a common power-of-two grid and the largest possible sum
    // fits in the f64 significand on that grid, neither summation order can
    // introduce rounding before the channel divisions.
    let max_sum = (pixels_per_band * 65_025.0) as u64;
    let bits = u64::BITS - max_sum.leading_zeros();
    let Some(grid_bits) = f64::MANTISSA_DIGITS.checked_sub(bits) else {
        return false;
    };
    let [first, second] = weights;
    let grid = (1u64 << grid_bits) as f64;
    let [first, second] = [first * grid, second * grid];
    first + second == grid && first.fract() == 0.0 && second.fract() == 0.0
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

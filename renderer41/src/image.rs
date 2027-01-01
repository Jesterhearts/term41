//! Shared image identity and screen-space axis planning for both renderers.

use image41::resample::ResampleAxis;
use image41::resample::needs_lanczos_downscale;

use crate::paint::pixel_edge;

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

/// How one axis of an atlas texture is sampled relative to the source crop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AxisSampling {
    /// Source pixels are kept at their original resolution (1:1 or upscaled).
    Source { len: u32 },
    /// Source pixels are downscaled with Lanczos3 onto the exact screen pixel
    /// centers covered by the quad, avoiding a second linear pass on the GPU.
    Downscale {
        /// Number of covered screen pixels (`end_px - first_px`).
        len: u32,
        /// `f32::to_bits` of the positive display extent (`< source`).
        display_bits: u32,
        /// `f32::to_bits` of `first_px - origin`, canonicalized to avoid
        /// `-0.0`.
        phase_bits: u32,
    },
}

impl AxisSampling {
    pub fn texels(self) -> u32 {
        match self {
            Self::Source { len } | Self::Downscale { len, .. } => len,
        }
    }

    pub fn is_downscaled(self) -> bool {
        matches!(self, Self::Downscale { .. })
    }

    pub fn resample_axis(
        self,
        start: u32,
        count: u32,
    ) -> ResampleAxis {
        match self {
            Self::Source { .. } => ResampleAxis::Direct {
                start: start as usize,
                count: count as usize,
            },
            Self::Downscale {
                display_bits,
                phase_bits,
                ..
            } => ResampleAxis::Lanczos3 {
                display: f64::from(f32::from_bits(display_bits)),
                first_offset: f64::from(f32::from_bits(phase_bits)) + f64::from(start),
                count: count as usize,
            },
        }
    }
}

/// Sampling and screen-space quad geometry for one axis of a GPU image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxisPlan {
    pub sampling: AxisSampling,
    /// Quad origin in screen pixels (exact integer when downscaled).
    pub quad_origin: f32,
    /// Quad extent in screen pixels (equals `sampling.texels() as f32` when
    /// downscaled).
    pub quad_extent: f32,
}

impl AxisPlan {
    pub fn new(
        source: u32,
        origin: f32,
        display: f32,
    ) -> Option<Self> {
        if source == 0 || !origin.is_finite() || !display.is_finite() || display <= 0.0 {
            return None;
        }
        if !needs_lanczos_downscale(source as usize, display) {
            return Some(Self {
                sampling: AxisSampling::Source { len: source },
                quad_origin: origin,
                quad_extent: display,
            });
        }
        let end_edge = origin + display;
        let min_safe = (i32::MIN / 2) as f32;
        let max_safe = (i32::MAX / 2) as f32;
        if !end_edge.is_finite() || origin < min_safe || end_edge > max_safe {
            return None;
        }
        let first_px = pixel_edge(origin);
        let end_px = pixel_edge(end_edge);
        let len = u32::try_from(i64::from(end_px) - i64::from(first_px))
            .ok()
            .filter(|&n| n > 0)?;
        let phase = (f64::from(first_px) - f64::from(origin)) as f32;
        let phase = if phase == 0.0 { 0.0 } else { phase };
        Some(Self {
            sampling: AxisSampling::Downscale {
                len,
                display_bits: display.to_bits(),
                phase_bits: phase.to_bits(),
            },
            quad_origin: first_px as f32,
            quad_extent: len as f32,
        })
    }

    pub fn target(
        self,
        coord: u32,
    ) -> f32 {
        match self.sampling {
            AxisSampling::Downscale { .. } => self.quad_origin + coord as f32,
            AxisSampling::Source { len } => {
                self.quad_origin + coord as f32 * (self.quad_extent / len as f32)
            }
        }
    }

    /// Snap clip bounds to integer pixel edges on a downscaled axis so vertex
    /// UVs stay on exact texel boundaries without changing covered pixel
    /// centers.
    pub fn clip_span(
        self,
        lo: f32,
        hi: f32,
    ) -> (f32, f32) {
        if self.sampling.is_downscaled() {
            (pixel_edge(lo) as f32, pixel_edge(hi) as f32)
        } else {
            (lo, hi)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis_plan_downscales_any_shrink_and_keeps_source_for_one_to_one_or_upscale() {
        assert_eq!(
            AxisPlan::new(100, 0.0, 100.0).unwrap().sampling,
            AxisSampling::Source { len: 100 }
        );
        assert_eq!(
            AxisPlan::new(100, 0.25, 150.0).unwrap().sampling,
            AxisSampling::Source { len: 100 }
        );

        let shrunk = AxisPlan::new(100, 12.85, 99.5).unwrap();
        assert!(shrunk.sampling.is_downscaled());
        assert_eq!(shrunk.quad_origin, 13.0);
        assert_eq!(shrunk.quad_extent, 99.0);
        assert_eq!(shrunk.sampling.texels(), 99);
    }

    #[test]
    fn axis_plan_phase_is_translation_invariant_for_integer_shifts() {
        let a = AxisPlan::new(200, 10.25, 80.5).unwrap();
        let b = AxisPlan::new(200, 90.25, 80.5).unwrap();
        let c = AxisPlan::new(200, -19.75, 80.5).unwrap();
        assert_eq!(a.sampling, b.sampling);
        assert_eq!(a.sampling, c.sampling);

        let zero_pos = AxisPlan::new(200, 0.0, 80.0).unwrap();
        let zero_neg = AxisPlan::new(200, -0.0, 80.0).unwrap();
        assert_eq!(zero_pos.sampling, zero_neg.sampling);
    }
}

use super::BackgroundFrame;
use crate::DEFAULT_MEDIA_BUDGET_BYTES;
use crate::rgba_bytes;

pub struct BackgroundUpload {
    source: (u32, u32),
    size: (u32, u32),
    source_bytes: usize,
    upload_bytes: usize,
    scratch: Vec<u8>,
}

impl BackgroundUpload {
    pub fn new(
        source: (u32, u32),
        max_dimension: u32,
    ) -> Option<Self> {
        let (width, height) = source;
        if width == 0 || height == 0 || max_dimension == 0 {
            return None;
        }
        let source_bytes =
            rgba_bytes(width, height).filter(|&len| len <= DEFAULT_MEDIA_BUDGET_BYTES)?;
        let largest = width.max(height);
        let fit = |side| {
            let scaled = u64::from(side) * u64::from(max_dimension);
            ((scaled + u64::from(largest / 2)) / u64::from(largest)).max(1) as u32
        };
        let size = if largest > max_dimension {
            (fit(width), fit(height))
        } else {
            source
        };
        Some(Self {
            source,
            size,
            source_bytes,
            upload_bytes: rgba_bytes(size.0, size.1)?,
            scratch: Vec::new(),
        })
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn accepts_frame(
        &self,
        frame: &BackgroundFrame,
    ) -> bool {
        (frame.width, frame.height) == self.source && frame.pixels.len() == self.source_bytes
    }

    pub fn premultiplied_pixels<'a>(
        &'a mut self,
        frame: &'a BackgroundFrame,
    ) -> Option<&'a [u8]> {
        if !self.accepts_frame(frame) {
            return None;
        }
        let pixels = frame.pixels.as_chunks::<4>().0;
        self.scratch.clear();
        if self.size == self.source {
            if frame.known_opaque {
                return Some(&frame.pixels);
            }
            let Some(first_translucent) = pixels.iter().position(|pixel| pixel[3] != 255) else {
                return Some(&frame.pixels);
            };
            self.scratch.try_reserve_exact(self.upload_bytes).ok()?;
            self.scratch
                .extend_from_slice(&frame.pixels[..first_translucent * 4]);
            for &[r, g, b, a] in &pixels[first_translucent..] {
                let multiply = |value| ((u16::from(value) * u16::from(a) + 127) / 255) as u8;
                self.scratch
                    .extend_from_slice(&[multiply(r), multiply(g), multiply(b), a]);
            }
        } else {
            self.scratch.try_reserve_exact(self.upload_bytes).ok()?;
            downsample(pixels, self.source, self.size, &mut self.scratch);
        }
        Some(&self.scratch)
    }

    pub fn release_scratch(&mut self) {
        self.scratch = Vec::new();
    }
}

fn downsample(
    pixels: &[[u8; 4]],
    source: (u32, u32),
    size: (u32, u32),
    output: &mut Vec<u8>,
) {
    let (width, height) = (u64::from(source.0), u64::from(source.1));
    let (out_w, out_h) = (u64::from(size.0), u64::from(size.1));
    let area = width * height;
    let rgb_area = area * 255;
    for y in 0..out_h {
        let top = y * height;
        let bottom = top + height;
        for x in 0..out_w {
            let left = x * width;
            let right = left + width;
            let mut sum = [0; 4];
            for src_y in top / out_h..bottom.div_ceil(out_h) {
                let row = (src_y * width) as usize;
                let y_weight = bottom.min((src_y + 1) * out_h) - top.max(src_y * out_h);
                for src_x in left / out_w..right.div_ceil(out_w) {
                    let x_weight = right.min((src_x + 1) * out_w) - left.max(src_x * out_w);
                    let [r, g, b, a] = pixels[row + src_x as usize];
                    let alpha_weight = u64::from(a) * x_weight * y_weight;
                    sum[0] += u64::from(r) * alpha_weight;
                    sum[1] += u64::from(g) * alpha_weight;
                    sum[2] += u64::from(b) * alpha_weight;
                    sum[3] += alpha_weight;
                }
            }
            output.extend_from_slice(&[
                ((sum[0] + rgb_area / 2) / rgb_area) as u8,
                ((sum[1] + rgb_area / 2) / rgb_area) as u8,
                ((sum[2] + rgb_area / 2) / rgb_area) as u8,
                ((sum[3] + area / 2) / area) as u8,
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallpaper_upload_fits_the_device_without_upscaling() {
        for (source, limit, expected) in [
            ((8000, 3), 8192, (8000, 3)),
            ((12000, 2000), 8192, (8192, 1365)),
            ((2000, 12000), 8192, (1365, 8192)),
            ((10000, 1), 8192, (8192, 1)),
            ((1, 10000), 8192, (1, 8192)),
        ] {
            assert_eq!(
                BackgroundUpload::new(source, limit).unwrap().size(),
                expected
            );
        }
    }

    #[test]
    fn wallpaper_upload_rejects_invalid_dimensions_and_frame_data() {
        for (source, limit) in [
            ((0, 1), 4096),
            ((1, 1), 0),
            ((u32::MAX, u32::MAX), 4096),
            ((8192, 4097), 4096),
        ] {
            assert!(BackgroundUpload::new(source, limit).is_none());
        }
        let mut upload = BackgroundUpload::new((4, 1), 2).unwrap();
        assert!(
            upload
                .premultiplied_pixels(&frame(4, 1, vec![255; 15]))
                .is_none()
        );
        assert!(
            upload
                .premultiplied_pixels(&frame(1, 4, vec![255; 16]))
                .is_none()
        );
        assert!(upload.scratch.is_empty());
    }

    #[test]
    fn wallpaper_upload_borrows_opaque_pixels_and_preserves_the_source() {
        let mut upload = BackgroundUpload::new((2, 1), 2).unwrap();
        for known_opaque in [false, true] {
            let mut opaque = frame(2, 1, vec![255; 8]);
            opaque.known_opaque = known_opaque;
            assert_eq!(
                upload.premultiplied_pixels(&opaque).unwrap().as_ptr(),
                opaque.pixels.as_ptr()
            );
        }
        let translucent = frame(2, 1, vec![255, 128, 0, 128, 0, 255, 0, 0]);
        assert_eq!(
            upload.premultiplied_pixels(&translucent).unwrap(),
            [128, 64, 0, 128, 0, 0, 0, 0]
        );
        assert_eq!(translucent.pixels, [255, 128, 0, 128, 0, 255, 0, 0]);
    }

    #[test]
    fn wallpaper_downsampling_filters_premultiplied_pixels_and_reuses_storage() {
        for source in [(3, 1), (1, 3)] {
            let mut upload = BackgroundUpload::new(source, 2).unwrap();
            let first = frame(
                source.0,
                source.1,
                vec![255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 255],
            );
            let pixels = upload.premultiplied_pixels(&first).unwrap();
            assert_eq!(pixels, [170, 0, 0, 170, 0, 0, 170, 170]);
            let buffer = pixels.as_ptr();
            let second = frame(source.0, source.1, [0, 255, 0, 64].repeat(3));
            let pixels = upload.premultiplied_pixels(&second).unwrap();
            assert_eq!(pixels, [0, 64, 0, 64, 0, 64, 0, 64]);
            assert_eq!(pixels.as_ptr(), buffer);
        }
    }

    fn frame(
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    ) -> BackgroundFrame {
        BackgroundFrame {
            known_opaque: false,
            pixels,
            width,
            height,
            delay: None,
        }
    }
}

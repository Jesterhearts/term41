use std::ops::Range;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Region {
    pub(crate) x: Range<usize>,
    pub(crate) y: Range<usize>,
}

impl Region {
    fn scanlines(
        &self,
        stride: usize,
    ) -> impl Iterator<Item = Range<usize>> + '_ {
        self.y
            .clone()
            .map(move |y| y * stride + self.x.start..y * stride + self.x.end)
    }
}

#[derive(Default)]
pub(crate) struct CanvasPixels {
    dimensions: Option<(u32, u32)>,
    pixels: Vec<u32>,
    rgba: Vec<u8>,
}

impl CanvasPixels {
    pub(crate) fn invalidate(&mut self) {
        self.dimensions = None;
    }

    pub(crate) fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    pub(crate) fn prepare(
        &mut self,
        pixels: &[u32],
        width: u32,
        height: u32,
    ) -> Option<Region> {
        let stride = width as usize;
        let region = if self.dimensions == Some((width, height)) {
            changed_region(&self.pixels, pixels, stride)?
        } else {
            Region {
                x: 0..stride,
                y: 0..height as usize,
            }
        };
        self.rgba.clear();
        self.rgba.reserve(region.x.len() * region.y.len() * 4);
        for line in region.scanlines(stride) {
            for &pixel in &pixels[line] {
                let [_, r, g, b] = pixel.to_be_bytes();
                self.rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        Some(region)
    }

    // Keep changes pending until the browser accepts the upload.
    pub(crate) fn presented(
        &mut self,
        pixels: &[u32],
        width: u32,
        height: u32,
        region: Region,
    ) {
        if self.dimensions == Some((width, height)) {
            for line in region.scanlines(width as usize) {
                self.pixels[line.clone()].copy_from_slice(&pixels[line]);
            }
        } else {
            self.pixels.clear();
            self.pixels.extend_from_slice(pixels);
            self.dimensions = Some((width, height));
        }
    }
}

fn changed_region(
    previous: &[u32],
    pixels: &[u32],
    stride: usize,
) -> Option<Region> {
    let mut left = stride;
    let mut right = 0;
    let mut top = None;
    let mut bottom = 0;
    for (y, (old, new)) in previous
        .chunks_exact(stride)
        .zip(pixels.chunks_exact(stride))
        .enumerate()
    {
        // Compare identical scanlines in bulk before looking for changed
        // pixels.
        if old == new {
            continue;
        }
        let pairs = old.iter().zip(new);
        let Some(first) = pairs.clone().position(|(a, b)| a != b) else {
            continue;
        };
        let last = pairs.rev().position(|(a, b)| a != b).unwrap();
        left = left.min(first);
        right = right.max(stride - last);
        top.get_or_insert(y);
        bottom = y + 1;
    }
    Some(Region {
        x: left..right,
        y: top?..bottom,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_upload_packs_rgb_rows_and_retries_unpresented_changes() {
        let mut canvas = CanvasPixels::default();
        let mut pixels = [0; 20];
        let full = canvas.prepare(&pixels, 5, 4).unwrap();
        assert_eq!(full, Region { x: 0..5, y: 0..4 });
        canvas.presented(&pixels, 5, 4, full);
        assert_eq!(canvas.prepare(&pixels, 5, 4), None);

        // One cell in a surface with two pixels per cell edge.
        pixels[7..9].copy_from_slice(&[0x123456, 0xabcdef]);
        pixels[12..14].copy_from_slice(&[0x102030, 0x405060]);
        for _ in 0..2 {
            let partial = canvas.prepare(&pixels, 5, 4).unwrap();
            assert_eq!(partial, Region { x: 2..4, y: 1..3 });
            assert_eq!(
                canvas.rgba(),
                [
                    0x12, 0x34, 0x56, 255, 0xab, 0xcd, 0xef, 255, 0x10, 0x20, 0x30, 255, 0x40,
                    0x50, 0x60, 255,
                ]
            );
        }
        let partial = canvas.prepare(&pixels, 5, 4).unwrap();
        canvas.presented(&pixels, 5, 4, partial);
        assert_eq!(canvas.prepare(&pixels, 5, 4), None);
    }

    #[test]
    fn resize_or_canvas_reset_forces_full_upload() {
        let mut canvas = CanvasPixels::default();
        let pixels = [0; 12];
        let full = canvas.prepare(&pixels, 3, 4).unwrap();
        canvas.presented(&pixels, 3, 4, full);
        let resized = canvas.prepare(&pixels, 4, 3).unwrap();
        assert_eq!(resized, Region { x: 0..4, y: 0..3 });
        assert_eq!(canvas.rgba().len(), 48);
        canvas.presented(&pixels, 4, 3, resized);
        canvas.invalidate();
        assert_eq!(
            canvas.prepare(&pixels, 4, 3),
            Some(Region { x: 0..4, y: 0..3 })
        );
    }
}

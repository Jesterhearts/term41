use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Weak;

use image41::Frame;
#[cfg(any(feature = "window", all(test, not(target_arch = "wasm32"))))]
use image41::background::BackgroundFrame;
use lru::LruCache;
use renderer41::image::AreaSample;
use renderer41::image::ImageSourceId;
use renderer41::image::mix_area_bands;
use renderer41::image::needs_area_filter;
use renderer41::image::sample_area;
use renderer41::image::source_span;
use renderer41::layout::ClipRect;
use renderer41::layout::FrameLayout;
use terminal41::VisibleImage;
use view41::ViewId;

use super::alpha::SurfaceAlpha;
#[cfg(test)]
use super::raster::blend_rgba_over;

#[derive(Clone, Copy)]
enum BlitBlend {
    SourceOver(SurfaceAlpha),
    #[cfg(any(test, feature = "window"))]
    Wallpaper(SurfaceAlpha),
}

impl BlitBlend {
    fn blend(
        self,
        dst: u32,
        r: u8,
        g: u8,
        b: u8,
        a: u8,
    ) -> u32 {
        match self {
            Self::SourceOver(surface_alpha) => surface_alpha.blend_rgba_over(dst, r, g, b, a),
            #[cfg(any(test, feature = "window"))]
            Self::Wallpaper(surface_alpha) => surface_alpha.blend_wallpaper_over(dst, r, g, b, a),
        }
    }
}

/// Sample the held startup frame once per output pixel. Full filtering can
/// otherwise delay the first window configuration, especially for 4K video.
#[cfg(feature = "window")]
pub(super) fn paint_startup_preview(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    frame: &BackgroundFrame,
    dim: f32,
    surface_alpha: SurfaceAlpha,
) -> bool {
    paint_startup_preview_rect(
        buffer,
        (width, height),
        (0, 0, width, height),
        frame,
        dim,
        surface_alpha,
    )
}

#[cfg(feature = "window")]
pub(super) fn paint_startup_preview_rect(
    buffer: &mut [u32],
    (surface_w, surface_h): (usize, usize),
    (pane_x, pane_y, pane_w, pane_h): (usize, usize, usize, usize),
    frame: &BackgroundFrame,
    dim: f32,
    surface_alpha: SurfaceAlpha,
) -> bool {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let pixels = frame.pixels.as_chunks::<4>().0;
    if surface_w == 0
        || surface_h == 0
        || pane_w == 0
        || pane_h == 0
        || w == 0
        || h == 0
        || w.checked_mul(h) != Some(pixels.len())
    {
        return false;
    }
    let [left, top, span_x, span_y] = renderer41::layout::wallpaper_cover_rect(
        [surface_w as f32, surface_h as f32],
        [w as f32, h as f32],
    );
    let scale_x = w as f32 / span_x;
    let scale_y = h as f32 / span_y;
    let columns: Vec<_> = (0..pane_w)
        .map(|x| ((((pane_x + x) as f32 + 0.5 - left) * scale_x) as usize).min(w - 1))
        .collect();
    let channels: [u8; 256] = std::array::from_fn(|value| (value as f32 * dim).round() as u8);
    for (y, row) in buffer.chunks_exact_mut(pane_w).take(pane_h).enumerate() {
        let source_y = ((((pane_y + y) as f32 + 0.5 - top) * scale_y) as usize).min(h - 1);
        let source = &pixels[source_y * w..][..w];
        for (dst, &x) in row.iter_mut().zip(&columns) {
            let [r, g, b, a] = source[x];
            *dst = surface_alpha.blend_wallpaper_over(
                *dst,
                channels[r as usize],
                channels[g as usize],
                channels[b as usize],
                a,
            );
        }
    }
    true
}

#[cfg(any(feature = "window", all(test, not(target_arch = "wasm32"))))]
pub(super) fn paint_scaled_wallpaper(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    frame: &BackgroundFrame,
    dim: f32,
    surface_alpha: SurfaceAlpha,
) -> bool {
    paint_scaled_wallpaper_rect(
        buffer,
        (width, height),
        (0, 0, width, height),
        frame,
        dim,
        surface_alpha,
    )
}

#[cfg(any(feature = "window", all(test, not(target_arch = "wasm32"))))]
pub(super) fn paint_scaled_wallpaper_rect(
    buffer: &mut [u32],
    (surface_w, surface_h): (usize, usize),
    (pane_x, pane_y, pane_w, pane_h): (usize, usize, usize, usize),
    frame: &BackgroundFrame,
    dim: f32,
    surface_alpha: SurfaceAlpha,
) -> bool {
    if dim == 0.0 || surface_w == 0 || surface_h == 0 || pane_w == 0 || pane_h == 0 {
        return false;
    }
    let [dst_x, dst_y, dst_w, dst_h] = renderer41::layout::wallpaper_cover_rect(
        [surface_w as f32, surface_h as f32],
        [frame.width as f32, frame.height as f32],
    );
    blit_scaled_rgba_with_blend(
        buffer,
        pane_w,
        pane_h,
        [0.0, 0.0, pane_w as f32, pane_h as f32],
        dst_x - pane_x as f32,
        dst_y - pane_y as f32,
        dst_w,
        dst_h,
        frame.width as usize,
        frame.height as usize,
        [0, 0, frame.width as usize, frame.height as usize],
        &frame.pixels,
        dim,
        BlitBlend::Wallpaper(surface_alpha),
    )
    .is_some()
}

const IMAGE_CACHE_BYTES: usize = 16 * 1024 * 1024;
// Limit metadata as well as RGBA storage, even for one-pixel crops.
const IMAGE_CACHE_ENTRIES: NonZeroUsize = NonZeroUsize::new(256).unwrap();

#[derive(PartialEq, Eq, Hash)]
struct SampleKey {
    source_id: ImageSourceId,
    frame_index: usize,
    source_size: [u32; 2],
    crop: [u32; 4],
    axes: [SampleAxisKey; 2],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SampleAxisKey {
    display_bits: u32,
    phase_bits: u32,
    first_offset_bits: u64,
    len: usize,
}

struct ImageSamples {
    pixels: Box<[[u8; 4]]>,
    // Prevent address reuse while the entry is cached. Once the last strong
    // reference goes away, the frames' pixel buffers are still dropped.
    _frames: Weak<[Frame]>,
    bytes: usize,
}

pub(super) struct ImageCache {
    view: Option<ViewId>,
    samples: LruCache<(usize, SampleKey), ImageSamples>,
    bytes: usize,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self {
            view: None,
            samples: LruCache::new(IMAGE_CACHE_ENTRIES),
            bytes: 0,
        }
    }
}

impl ImageCache {
    pub(super) fn set_view(
        &mut self,
        view: ViewId,
    ) {
        if self.view.replace(view) != Some(view) {
            self.samples.clear();
            self.bytes = 0;
        }
    }

    fn sample(
        &mut self,
        key: SampleKey,
        frames: &Arc<[Frame]>,
        image: &ScaledRgba<'_>,
    ) -> Option<&[[u8; 4]]> {
        let [left, top, right, bottom] = image.bounds;
        let columns = right - left;
        let len = columns.checked_mul(bottom - top)?;
        let pixel_bytes = len.checked_mul(size_of::<[u8; 4]>())?;
        // Arc stores the Frame slice in the allocation held by Weak.
        let bytes = pixel_bytes.checked_add(size_of_val(frames.as_ref()))?;
        if bytes > IMAGE_CACHE_BYTES {
            return None;
        }
        // A reset can reuse protocol ids and revisions within the same tab.
        let key = (Arc::as_ptr(frames).cast::<Frame>().addr(), key);
        if !self.samples.promote(&key) {
            while self.bytes + bytes > IMAGE_CACHE_BYTES
                || self.samples.len() == IMAGE_CACHE_ENTRIES.get()
            {
                let (_, oldest) = self.samples.pop_lru().unwrap();
                self.bytes -= oldest.bytes;
            }
            let mut sampled = vec![[0; 4]; len].into_boxed_slice();
            image.sample(|[x, y], rgba| sampled[(y - top) * columns + (x - left)] = rgba);
            self.samples.put(
                key,
                ImageSamples {
                    pixels: sampled,
                    _frames: Arc::downgrade(frames),
                    bytes,
                },
            );
            self.bytes += bytes;
        }
        self.samples
            .peek_mru()
            .map(|(_, sampled)| sampled.pixels.as_ref())
    }
}

#[cfg(test)]
pub(super) fn paint_visible_images(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    visible_images: &[VisibleImage],
    layout: &FrameLayout,
    content_clip: ClipRect,
) {
    paint_images(
        &mut ImageCache::default(),
        buffer,
        width,
        height,
        visible_images,
        layout,
        content_clip,
        None,
        SurfaceAlpha::Opaque,
    );
}

pub(super) fn paint_images(
    cache: &mut ImageCache,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    visible_images: &[impl std::borrow::Borrow<VisibleImage>],
    layout: &FrameLayout,
    content_clip: ClipRect,
    mut coverage: Option<&mut Vec<ClipRect>>,
    surface_alpha: SurfaceAlpha,
) {
    for image in visible_images {
        let image = image.borrow();
        let Some(frame) = image.image.frames.get(image.frame_index) else {
            continue;
        };
        if image.image.width == 0
            || image.image.height == 0
            || image.display_width == 0
            || image.display_height == 0
        {
            continue;
        }

        let (dst_x, dst_y, dst_w, dst_h) = layout.image_rect(image);
        let clip = content_clip.for_image(image, layout);
        let crop = image.source_bounds();
        let destination = [dst_x, dst_y, dst_w, dst_h];
        let Some(scaled) = ScaledRgba::new(
            [width, height],
            [clip.left, clip.top, clip.right, clip.bottom],
            destination,
            image.image.width as usize,
            image.image.height as usize,
            crop.map(|edge| edge as usize),
            &frame.pixels,
        ) else {
            continue;
        };
        let key = SampleKey {
            source_id: image.into(),
            frame_index: image.frame_index,
            source_size: [image.image.width, image.image.height],
            crop,
            axes: scaled.sample_axis_keys(),
        };
        if let Some(samples) = cache.sample(key, &image.image.frames, &scaled) {
            // Every frame blends over its own background, text and cursor.
            let [left, top, right, bottom] = scaled.bounds;
            for (y, samples) in (top..bottom).zip(samples.chunks_exact(right - left)) {
                let row = &mut buffer[y * width + left..y * width + right];
                for (dst, &[r, g, b, a]) in row.iter_mut().zip(samples) {
                    *dst = surface_alpha.blend_rgba_over(*dst, r, g, b, a);
                }
            }
        } else {
            scaled.paint(buffer, width, 1.0, BlitBlend::SourceOver(surface_alpha));
        }
        if let Some(coverage) = coverage.as_deref_mut() {
            coverage.push(scaled.coverage());
        }
    }
}

#[cfg(test)]
fn blit_scaled_rgba(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: [f32; 4],
    dst_x: f32,
    dst_y: f32,
    dst_w: f32,
    dst_h: f32,
    stride: usize,
    rows: usize,
    crop: [usize; 4],
    pixels: &[u8],
    dim: f32,
) -> Option<ClipRect> {
    blit_scaled_rgba_with_blend(
        buffer,
        width,
        height,
        clip,
        dst_x,
        dst_y,
        dst_w,
        dst_h,
        stride,
        rows,
        crop,
        pixels,
        dim,
        BlitBlend::SourceOver(SurfaceAlpha::Opaque),
    )
}

#[cfg(any(test, feature = "window"))]
fn blit_scaled_rgba_with_blend(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: [f32; 4],
    dst_x: f32,
    dst_y: f32,
    dst_w: f32,
    dst_h: f32,
    stride: usize,
    rows: usize,
    crop: [usize; 4],
    pixels: &[u8],
    dim: f32,
    blend: BlitBlend,
) -> Option<ClipRect> {
    let scaled = ScaledRgba::new(
        [width, height],
        clip,
        [dst_x, dst_y, dst_w, dst_h],
        stride,
        rows,
        crop,
        pixels,
    )?;
    scaled.paint(buffer, width, dim, blend);
    Some(scaled.coverage())
}

struct ScaledRgba<'a> {
    pixels: &'a [u8],
    stride: usize,
    axes: [SamplingAxis; 2],
    bounds: [usize; 4],
}

impl<'a> ScaledRgba<'a> {
    fn new(
        [width, height]: [usize; 2],
        [clip_left, clip_top, clip_right, clip_bottom]: [f32; 4],
        [dst_x, dst_y, dst_w, dst_h]: [f32; 4],
        stride: usize,
        rows: usize,
        [source_x, source_y, src_w, src_h]: [usize; 4],
        pixels: &'a [u8],
    ) -> Option<Self> {
        let expected = stride.checked_mul(rows)?.checked_mul(4)?;
        if dst_w <= 0.0
            || dst_h <= 0.0
            || src_w == 0
            || src_h == 0
            || pixels.len() < expected
            || source_x.saturating_add(src_w) > stride
            || source_y.saturating_add(src_h) > rows
        {
            return None;
        }

        // A pixel belongs to the quad when its center is within both bounds.
        let first_pixel = |edge: f32| (edge - 0.5).ceil() as usize;
        let min_x = first_pixel(dst_x.max(clip_left));
        let min_y = first_pixel(dst_y.max(clip_top));
        let max_x = first_pixel((dst_x + dst_w).min(clip_right)).min(width);
        let max_y = first_pixel((dst_y + dst_h).min(clip_bottom)).min(height);
        if min_x >= max_x || min_y >= max_y {
            return None;
        }
        Some(Self {
            pixels: &pixels[(source_y * stride + source_x) * 4..],
            stride,
            axes: [
                SamplingAxis::new(dst_x, dst_w, src_w),
                SamplingAxis::new(dst_y, dst_h, src_h),
            ],
            bounds: [min_x, min_y, max_x, max_y],
        })
    }

    fn coverage(&self) -> ClipRect {
        let [left, top, right, bottom] = self.bounds.map(|edge| edge as f32);
        ClipRect {
            left,
            top,
            right,
            bottom,
        }
    }

    fn sample_axis_keys(&self) -> [SampleAxisKey; 2] {
        let [left, top, right, bottom] = self.bounds;
        let [x, y] = self.axes;
        [x.sample_key(left, right), y.sample_key(top, bottom)]
    }

    fn paint(
        &self,
        buffer: &mut [u32],
        width: usize,
        dim: f32,
        blend: BlitBlend,
    ) {
        self.sample(|[x, y], [r, g, b, alpha]| {
            let idx = y * width + x;
            let dim_channel = |channel| (f32::from(channel) * dim).round() as u8;
            buffer[idx] = blend.blend(
                buffer[idx],
                dim_channel(r),
                dim_channel(g),
                dim_channel(b),
                alpha,
            );
        });
    }

    fn sample(
        &self,
        mut paint: impl FnMut([usize; 2], [u8; 4]),
    ) {
        let [min_x, min_y, max_x, max_y] = self.bounds;
        let [x, y] = self.axes;
        let Self { pixels, stride, .. } = *self;
        let area_pixels = pixels.as_chunks::<4>().0;
        if (x.area && y.enlarges()) || (y.area && x.enlarges()) {
            let shrinks_y = y.area;
            let [shrinking, enlarging] = orient([x, y], shrinks_y);
            let [outer, inner] = orient([min_x..max_x, min_y..max_y], shrinks_y);
            for dst in outer {
                let span = shrinking.span(dst);
                let sample = |other| {
                    let [x, y] = orient([span, other], shrinks_y);
                    #[cfg(test)]
                    MIXED_SOURCE_READS.with(|reads| {
                        let columns = (x[1].ceil() - x[0].floor()) as usize;
                        let rows = (y[1].ceil() - y[0].floor()) as usize;
                        reads.set(reads.get() + columns * rows);
                    });
                    sample_area(area_pixels, stride, x, y)
                };
                let mut bands = [None; 2];
                for across in inner.clone() {
                    let rgba =
                        sample_enlarged_band(enlarging.span(across), span, &mut bands, &sample);
                    paint(orient([dst, across], shrinks_y), rgba);
                }
            }
        } else {
            for dst_y in min_y..max_y {
                let src_y = y.center(dst_y);
                let y_span = y.span(dst_y);
                for dst_x in min_x..max_x {
                    let rgba = if x.area || y.area {
                        sample_area(area_pixels, stride, x.span(dst_x), y_span).straight_rgba()
                    } else {
                        sample_bilinear_rgba(
                            pixels,
                            stride,
                            x.source,
                            y.source,
                            x.center(dst_x),
                            src_y,
                        )
                    };
                    paint([dst_x, dst_y], rgba);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct SamplingAxis {
    origin: f32,
    display: f32,
    source: usize,
    scale: f32,
    area: bool,
}

impl SamplingAxis {
    fn new(
        origin: f32,
        display: f32,
        source: usize,
    ) -> Self {
        Self {
            origin,
            display,
            source,
            scale: source as f32 / display,
            area: needs_area_filter(source, display),
        }
    }

    fn enlarges(self) -> bool {
        self.display > self.source as f32
    }

    fn sample_key(
        self,
        first: usize,
        end: usize,
    ) -> SampleAxisKey {
        // Split before subtracting from the bounds so even a tiny fraction
        // survives clipping. Use the same half-pixel tie on both sides of zero.
        let integral = self.origin.round();
        let phase = self.origin - integral;
        let (integral, phase) = if phase == 0.5 {
            (integral + 1.0, -0.5)
        } else {
            (integral, phase)
        };
        SampleAxisKey {
            display_bits: self.display.to_bits(),
            phase_bits: phase.to_bits(),
            first_offset_bits: (first as f64 - f64::from(integral)).to_bits(),
            len: end - first,
        }
    }

    fn center(
        self,
        pixel: usize,
    ) -> f32 {
        // Round the offset only after subtracting the origin. Otherwise the
        // absolute screen position can change the precision of the center.
        let offset = (pixel as f64 + 0.5 - f64::from(self.origin)) as f32;
        (offset * self.scale - 0.5).clamp(0.0, (self.source - 1) as f32)
    }

    fn span(
        self,
        pixel: usize,
    ) -> [f64; 2] {
        if self.area {
            source_span(
                pixel as f64 - f64::from(self.origin),
                self.source,
                f64::from(self.display),
            )
        } else {
            let center = f64::from(self.center(pixel));
            [center, center + 1.0]
        }
    }
}

fn orient<T>(
    [first, second]: [T; 2],
    swap: bool,
) -> [T; 2] {
    if swap {
        [second, first]
    } else {
        [first, second]
    }
}

fn sample_enlarged_band(
    [start, end]: [f64; 2],
    shrink_span: [f64; 2],
    bands: &mut [Option<(usize, AreaSample)>; 2],
    sample: &impl Fn([f64; 2]) -> AreaSample,
) -> [u8; 4] {
    let mut band = |index: usize| {
        // Consecutive source bands occupy different slots. The coordinates
        // only move forward, so older bands cannot be needed again.
        let slot = &mut bands[index % 2];
        if let Some((cached, value)) = *slot
            && cached == index
        {
            return value;
        }
        let edge = index as f64;
        let value = sample([edge, edge + 1.0]);
        *slot = Some((index, value));
        value
    };
    let first = start.floor() as usize;
    let split = first as f64 + 1.0;
    if end <= split {
        if start == first as f64 {
            return band(first).straight_rgba();
        }
        return sample([start, end]).straight_rgba();
    }
    let weights = [split - start, end - split];
    mix_area_bands([band(first), band(first + 1)], weights, shrink_span)
        .unwrap_or_else(|| sample([start, end]).straight_rgba())
}

#[cfg(test)]
thread_local! {
    pub(super) static MIXED_SOURCE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn sample_bilinear_rgba(
    pixels: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    x: f32,
    y: f32,
) -> [u8; 4] {
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let tx = x - x0 as f32;
    let ty = y - y0 as f32;
    let c00 = rgba_at(pixels, stride, x0, y0);
    let c10 = rgba_at(pixels, stride, x1, y0);
    let c01 = rgba_at(pixels, stride, x0, y1);
    let c11 = rgba_at(pixels, stride, x1, y1);
    let samples = [c00, c10, c01, c11];
    let weights = [
        (1.0 - tx) * (1.0 - ty),
        tx * (1.0 - ty),
        (1.0 - tx) * ty,
        tx * ty,
    ];
    let weighted_alpha = std::array::from_fn::<_, 4, _>(|i| f32::from(samples[i][3]) * weights[i]);
    let alpha = weighted_alpha.iter().sum::<f32>();
    if alpha == 0.0 {
        return [0; 4];
    }
    std::array::from_fn(|channel| {
        if channel == 3 {
            alpha.round() as u8
        } else {
            let premultiplied = (0..4)
                .map(|i| f32::from(samples[i][channel]) * weighted_alpha[i])
                .sum::<f32>();
            (premultiplied / alpha).round() as u8
        }
    })
}

fn rgba_at(
    pixels: &[u8],
    width: usize,
    x: usize,
    y: usize,
) -> [u8; 4] {
    let idx = (y * width + x) * 4;
    [
        pixels[idx],
        pixels[idx + 1],
        pixels[idx + 2],
        pixels[idx + 3],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn wallpaper_cover_keeps_fractional_crops_centered() {
        for (window_w, window_h, image_w, image_h) in [(2, 3, 3, 2), (3, 2, 2, 3)] {
            let pixels = (0..image_h)
                .flat_map(|y| {
                    (0..image_w).flat_map(move |x| {
                        let center = (image_w == 3 && x == 1) || (image_h == 3 && y == 1);
                        [if center { 240 } else { 0 }, 0, 0, 255]
                    })
                })
                .collect();
            let frame = BackgroundFrame {
                known_opaque: false,
                width: image_w,
                height: image_h,
                pixels,
                delay: None,
            };
            let mut buffer = [0; 6];
            paint_scaled_wallpaper(
                &mut buffer,
                window_w,
                window_h,
                &frame,
                1.0,
                SurfaceAlpha::Opaque,
            );
            assert_eq!(buffer, [0xa00000; 6]);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zero_opacity_hides_wallpaper_without_changing_nonzero_dimming() {
        let frame = BackgroundFrame {
            known_opaque: false,
            width: 3,
            height: 1,
            pixels: vec![255, 0, 0, 255, 255, 0, 0, 128, 255, 0, 0, 0],
            delay: None,
        };
        for (dim, expected) in [
            (0.0, [0x0000ff; 3]),
            (0.5, [0x800000, 0x40007f, 0x0000ff]),
            (1.0, [0xff0000, 0x80007f, 0x0000ff]),
        ] {
            let mut buffer = [0x0000ff; 3];
            assert_eq!(
                paint_scaled_wallpaper(&mut buffer, 3, 1, &frame, dim, SurfaceAlpha::Opaque),
                dim != 0.0
            );
            assert_eq!(buffer, expected, "dim {dim}");
        }
    }

    #[test]
    fn scaled_rgba_blit_clips_negative_destination() {
        let mut buffer = [0; 4];
        let pixels = [255, 0, 0, 255];
        blit_scaled_rgba(
            &mut buffer,
            2,
            2,
            [0.0, 0.0, 2.0, 2.0],
            -1.0,
            -1.0,
            2.0,
            2.0,
            1,
            1,
            [0, 0, 1, 1],
            &pixels,
            1.0,
        );
        assert_eq!(buffer, [0xff0000, 0, 0, 0]);
    }

    #[test]
    fn scaled_rgba_blit_respects_content_clip() {
        let mut buffer = [0; 4];
        let pixels = [255, 0, 0, 255];
        blit_scaled_rgba(
            &mut buffer,
            2,
            2,
            [0.0, 1.0, 2.0, 2.0],
            0.0,
            0.0,
            2.0,
            2.0,
            1,
            1,
            [0, 0, 1, 1],
            &pixels,
            1.0,
        );
        assert_eq!(buffer, [0, 0, 0xff0000, 0xff0000]);
    }

    #[test]
    fn scaled_rgba_blit_samples_from_a_fractional_origin() {
        let pixels = [255, 0, 0, 255, 0, 0, 255, 255];
        for left in [0.0, 0.75] {
            let mut buffer = [0; 4];
            blit_scaled_rgba(
                &mut buffer,
                4,
                1,
                [left, 0.0, 4.0, 1.0],
                0.25,
                0.0,
                4.0,
                1.0,
                2,
                1,
                [0, 0, 2, 1],
                &pixels,
                1.0,
            );
            assert_eq!(buffer[0], if left == 0.0 { 0xff0000 } else { 0 });
            assert_eq!(buffer[1..], [0xdf0020, 0x60009f, 0x0000ff]);
        }
    }

    #[test]
    fn scaled_rgba_blit_averages_stripes_when_minifying() {
        let mut pixels = vec![255; 400 * 400 * 4];
        for row in pixels.as_chunks_mut::<{ 400 * 4 }>().0 {
            for stripe in row.as_chunks_mut::<{ 4 * 4 }>().0 {
                stripe[..3].fill(0);
            }
        }
        let mut buffer = vec![0; 100 * 100];
        blit_scaled_rgba(
            &mut buffer,
            100,
            100,
            [0.0, 0.0, 100.0, 100.0],
            0.0,
            0.0,
            100.0,
            100.0,
            400,
            400,
            [0, 0, 400, 400],
            &pixels,
            1.0,
        );
        assert!(buffer.iter().all(|&pixel| pixel == 0xbfbfbf));
    }

    #[test]
    fn eight_to_three_minification_uses_destination_pixel_coverage() {
        let mut stripe = [[0, 0, 0, 255]; 8];
        stripe[2] = [255; 4];
        let mut crop = [[0, 255, 0, 0]; 10];
        crop[0] = [0, 0, 255, 255];
        crop[3] = [255, 0, 0, 255];
        crop[9] = [0, 0, 255, 255];

        for (pixels, source_x, expected) in [
            (stripe.as_slice(), 0, [0x404040, 0x202020, 0]),
            (crop.as_slice(), 1, [0x4000bf, 0x2000df, 0x0000ff]),
        ] {
            for vertical in [false, true] {
                let (width, height, stride, rows, source) = if vertical {
                    (1, 3, 1, pixels.len(), [0, source_x, 1, 8])
                } else {
                    (3, 1, pixels.len(), 1, [source_x, 0, 8, 1])
                };
                let mut buffer = [0x0000ff; 3];
                blit_scaled_rgba(
                    &mut buffer,
                    width,
                    height,
                    [0.0, 0.0, width as f32, height as f32],
                    0.0,
                    0.0,
                    width as f32,
                    height as f32,
                    stride,
                    rows,
                    source,
                    pixels.as_flattened(),
                    1.0,
                );
                assert_eq!(buffer, expected);
            }
        }
    }

    #[test]
    fn scaled_rgba_blit_weights_fractional_minification_by_alpha() {
        let pixels = [
            [255, 255, 255, 255],
            [0, 255, 0, 0],
            [0, 255, 0, 0],
            [0, 255, 0, 0],
            [255, 0, 0, 255],
            [255, 255, 255, 255],
        ];
        let mut buffer = [0x0000ff];
        blit_scaled_rgba(
            &mut buffer,
            1,
            1,
            [0.0, 0.0, 1.0, 1.0],
            0.125,
            0.0,
            1.0,
            1.0,
            6,
            1,
            [1, 0, 4, 1],
            pixels.as_flattened(),
            1.0,
        );
        assert_eq!(buffer[0], 0x2400db);
    }

    #[test]
    fn scaled_rgba_blit_enlarges_thin_images_after_minifying() {
        let pixels = [255, 0, 0, 255, 0, 255, 0, 0].repeat(4096);
        for vertical in [false, true] {
            let [width, height] = orient([1, 2160], vertical);
            let [source_width, source_height] = orient([8192, 1], vertical);
            let mut buffer = vec![0x0000ff; width * height];
            blit_scaled_rgba(
                &mut buffer,
                width,
                height,
                [0.0, 0.0, width as f32, height as f32],
                0.0,
                0.0,
                width as f32,
                height as f32,
                source_width,
                source_height,
                [0, 0, source_width, source_height],
                &pixels,
                1.0,
            );
            assert!(buffer.iter().all(|&pixel| pixel == 0x80007f));
        }
    }

    #[test]
    fn mixed_scaling_matches_area_filter_on_fractional_spans() {
        for vertical in [false, true] {
            let [width, height] = orient([2, 8], vertical);
            let [source_width, source_height] = orient([9, 3], vertical);
            let mut pixels = Vec::new();
            for y in 0..source_height {
                for x in 0..source_width {
                    let [along, across] = orient([x as u8, y as u8], vertical);
                    pixels.push([
                        along * 28,
                        across * 127,
                        255 - along * 28,
                        across * along * 15,
                    ]);
                }
            }
            let [dst_x, dst_y] = orient([-0.125, 0.375], vertical);
            let [dst_w, dst_h] = orient([2.25, 9.5], vertical);
            let mut buffer = [0x0000ff; 16];
            blit_scaled_rgba(
                &mut buffer,
                width,
                height,
                [0.0, 0.0, width as f32, height as f32],
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                source_width,
                source_height,
                [0, 0, source_width, source_height],
                pixels.as_flattened(),
                1.0,
            );
            for (i, &pixel) in buffer.iter().enumerate() {
                let [along, across] = orient([i % width, i / width], vertical);
                let shrink = source_span(along as f64 + 0.125, 9, 2.25);
                let center = ((across as f32 + 0.125) * (3.0 / 9.5) - 0.5).clamp(0.0, 2.0);
                let grow = [f64::from(center), f64::from(center) + 1.0];
                let [x, y] = orient([shrink, grow], vertical);
                let [r, g, b, a] = sample_area(&pixels, source_width, x, y).straight_rgba();
                assert_eq!(
                    pixel,
                    blend_rgba_over(0x0000ff, r, g, b, a),
                    "{vertical} at {i}"
                );
            }
        }
    }

    #[test]
    fn mixed_scaling_reuses_integral_bands_at_exact_rounding_ties() {
        for vertical in [false, true] {
            let [width, height] = orient([8, 1024], vertical);
            let [source_width, source_height] = orient([8192, 2], vertical);
            let pixels: Vec<_> = (0..source_width * source_height)
                .map(|index| {
                    let [along, _] = orient([index % source_width, index / source_width], vertical);
                    if along % 2 == 0 {
                        [0, 0, 0, 255]
                    } else {
                        [255; 4]
                    }
                })
                .collect();
            let mut buffer = vec![0; width * height];
            MIXED_SOURCE_READS.with(|reads| reads.set(0));
            blit_scaled_rgba(
                &mut buffer,
                width,
                height,
                [0.0, 0.0, width as f32, height as f32],
                0.0,
                0.0,
                width as f32,
                height as f32,
                source_width,
                source_height,
                [0, 0, source_width, source_height],
                pixels.as_flattened(),
                1.0,
            );
            assert_eq!(MIXED_SOURCE_READS.with(|reads| reads.get()), pixels.len());

            for (index, &pixel) in buffer.iter().enumerate() {
                let [along, across] = orient([index % width, index / width], vertical);
                let shrink = source_span(along as f64, 8192, 8.0);
                let center = ((across as f64 + 0.5) * (2.0 / 1024.0) - 0.5).clamp(0.0, 1.0);
                let [x, y] = orient([shrink, [center, center + 1.0]], vertical);
                let [r, g, b, a] = sample_area(&pixels, source_width, x, y).straight_rgba();
                assert_eq!(
                    pixel,
                    blend_rgba_over(0, r, g, b, a),
                    "{vertical} at {index}"
                );
            }
            assert!(buffer.iter().all(|&pixel| pixel == 0x808080));
        }
    }

    #[test]
    fn scaled_rgba_blit_alpha_blends_over_existing_pixel() {
        let mut buffer = [0x0000ff];
        let pixels = [255, 0, 0, 128];
        blit_scaled_rgba(
            &mut buffer,
            1,
            1,
            [0.0, 0.0, 1.0, 1.0],
            0.0,
            0.0,
            1.0,
            1.0,
            1,
            1,
            [0, 0, 1, 1],
            &pixels,
            1.0,
        );
        assert_eq!(buffer[0], 0x80007f);
    }

    #[test]
    fn bilinear_image_sampling_uses_the_pixel_center_and_premultiplied_alpha() {
        let pair = [255, 0, 0, 255, 0, 0, 255, 255];
        assert_eq!(
            sample_bilinear_rgba(&pair, 2, 2, 1, 0.5, 0.0),
            [128, 0, 128, 255]
        );
        let edge = [255, 0, 0, 255, 0, 0, 0, 0];
        assert_eq!(
            sample_bilinear_rgba(&edge, 2, 2, 1, 0.5, 0.0),
            [255, 0, 0, 128]
        );
    }

    fn kitty_image(
        image: image41::DecodedImage,
        source_rect: [u32; 4],
        [display_width, display_height]: [u32; 2],
    ) -> VisibleImage {
        VisibleImage {
            name: None,
            source_rect: Some(source_rect),
            image,
            id: 1,
            placement_order: 1,
            kitty_image_id: Some(1),
            kitty_pixel_revision: Some(1),
            screen_row: 0,
            screen_col: 0,
            clip_cell: None,
            clip_bottom_row: None,
            cell_fit: None,
            cell_x_offset: 0,
            cell_y_offset: 0,
            clipped_top_px: 0,
            display_width,
            display_height,
            frame_index: 0,
            next_frame_in: None,
            z_index: 0,
        }
    }

    #[test]
    fn kitty_translations_share_samples_across_two_frames() {
        const PLACEMENTS: usize = 257;
        const COLUMNS: usize = 17;
        const WIDTH: usize = COLUMNS * 5;
        const HEIGHT: usize = PLACEMENTS.div_ceil(COLUMNS) * 6;

        let pixels: Vec<_> = (0..3)
            .flat_map(|y| (0..10).flat_map(move |x| [x * 25, y * 95, 255 - x * 25, 64 + 80 * y]))
            .collect();
        let crop = [1, 1, 8, 2];
        let mut thumbnail = kitty_image(
            image41::DecodedImage::single_frame(10, 3, pixels.clone()),
            crop,
            [3, 3],
        );
        thumbnail.clipped_top_px = 1;
        let images: Vec<_> = (0..PLACEMENTS)
            .map(|index| {
                let mut placement = thumbnail.clone();
                placement.id = index as u64;
                placement.placement_order = index as u64;
                placement.screen_col = (index % COLUMNS) as i32;
                placement.screen_row = (index / COLUMNS) as i32;
                placement
            })
            .collect();
        let layout = FrameLayout {
            cell_w: 5.0,
            cell_h: 6.0,
            baseline: 0.0,
            gutter_px: 0.25,
            tab_bar_h: 0.375,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let clip = ClipRect {
            left: 0.0,
            top: 0.0,
            right: WIDTH as f32,
            bottom: HEIGHT as f32,
        };
        let mut cache = ImageCache::default();

        for (pass, background) in [0x0000ff, 0x00ff00].into_iter().enumerate() {
            let mut expected = vec![background; WIDTH * HEIGHT];
            MIXED_SOURCE_READS.with(|reads| reads.set(0));
            for placement in &images {
                let (x, y, w, h) = layout.image_rect(placement);
                let bounds = clip.for_image(placement, &layout);
                blit_scaled_rgba(
                    &mut expected,
                    WIDTH,
                    HEIGHT,
                    [bounds.left, bounds.top, bounds.right, bounds.bottom],
                    x,
                    y,
                    w,
                    h,
                    10,
                    3,
                    crop.map(|edge| edge as usize),
                    &pixels,
                    1.0,
                );
            }
            let uncached_reads = MIXED_SOURCE_READS.with(|reads| reads.replace(0));
            assert!(uncached_reads >= PLACEMENTS);
            assert_eq!(uncached_reads % PLACEMENTS, 0);

            let mut buffer = vec![background; WIDTH * HEIGHT];
            paint_images(
                &mut cache,
                &mut buffer,
                WIDTH,
                HEIGHT,
                &images,
                &layout,
                clip,
                None,
                SurfaceAlpha::Opaque,
            );
            assert_eq!(buffer, expected);
            assert_eq!(cache.samples.len(), 1);
            let expected_reads = if pass == 0 {
                uncached_reads / PLACEMENTS
            } else {
                0
            };
            assert_eq!(MIXED_SOURCE_READS.with(|reads| reads.get()), expected_reads);
        }
    }

    #[test]
    fn kitty_samples_distinguish_fractional_origins_and_relative_clips() {
        let image = kitty_image(
            image41::DecodedImage::single_frame(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]),
            [0, 0, 2, 1],
            [4, 1],
        );
        let mut cache = ImageCache::default();
        for (origin, left, expected) in [
            (0.25, 0.75, [0, 0xdf0020, 0, 0]),
            (0.375, 0.75, [0, 0xef0010, 0, 0]),
            (0.25, 1.75, [0, 0, 0x60009f, 0]),
        ] {
            let layout = FrameLayout {
                cell_w: 8.0,
                cell_h: 16.0,
                baseline: 0.0,
                gutter_px: origin,
                tab_bar_h: 0.0,
                block_y_offset: 0.0,
                sticky_prompt_at_top: false,
            };
            let clip = ClipRect {
                left,
                top: 0.0,
                right: left + 1.0,
                bottom: 1.0,
            };
            let mut buffer = [0; 4];
            paint_images(
                &mut cache,
                &mut buffer,
                4,
                1,
                std::slice::from_ref(&image),
                &layout,
                clip,
                None,
                SurfaceAlpha::Opaque,
            );
            assert_eq!(buffer, expected);
        }
        assert_eq!(cache.samples.len(), 3);
    }

    #[test]
    fn kitty_sample_reuse_respects_crop_size_and_reused_ids_and_revisions() {
        let mut image = kitty_image(
            image41::DecodedImage::single_frame(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]),
            [1, 0, 1, 1],
            [2, 1],
        );
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let snap = crate::startup::tests::test_snapshot(1, 1, &[]);
        let clip = layout.terminal_image_clip(&snap, 3.0, 1.0);
        let mut cache = ImageCache::default();
        cache.set_view(ViewId(1));
        let paint = |cache: &mut ImageCache, image: &VisibleImage| {
            let mut buffer = [0; 3];
            paint_images(
                cache,
                &mut buffer,
                3,
                1,
                std::slice::from_ref(image),
                &layout,
                clip,
                None,
                SurfaceAlpha::Opaque,
            );
            buffer
        };
        assert_eq!(paint(&mut cache, &image), [0x0000ff, 0x0000ff, 0]);

        image.source_rect = Some([0, 0, 1, 1]);
        assert_eq!(paint(&mut cache, &image), [0xff0000, 0xff0000, 0]);
        image.display_width = 3;
        assert_eq!(paint(&mut cache, &image), [0xff0000; 3]);

        let old_frames = Arc::downgrade(&image.image.frames);
        image.kitty_pixel_revision = Some(2);
        image.image = image41::DecodedImage::single_frame(2, 1, vec![0, 255, 0, 255, 0, 0, 0, 0]);
        assert!(old_frames.upgrade().is_none());
        assert_eq!(paint(&mut cache, &image), [0x00ff00; 3]);
        // A reset can create the same id and revision in the same tab.
        image.kitty_pixel_revision = Some(1);
        image.image = image41::DecodedImage::single_frame(2, 1, vec![0, 255, 255, 255, 0, 0, 0, 0]);
        assert_eq!(paint(&mut cache, &image), [0x00ffff; 3]);

        // A writer can also edit the current frames through Arc::make_mut.
        Arc::make_mut(&mut image.image.frames)[0].pixels[0] = 255;
        assert_eq!(paint(&mut cache, &image), [0xffffff; 3]);

        cache.set_view(ViewId(2));
        assert!(cache.samples.is_empty());
        image.image = image41::DecodedImage::single_frame(2, 1, vec![255, 255, 0, 255, 0, 0, 0, 0]);
        assert_eq!(paint(&mut cache, &image), [0xffff00; 3]);
    }

    #[test]
    fn image_cache_limits_entry_count_and_skips_oversized_samples() {
        let frames = image41::DecodedImage::single_frame(1, 1, vec![255; 4]).frames;
        let allocated_bytes = IMAGE_CACHE_ENTRIES.get() * (4 + size_of::<Frame>());
        let key = |id, image: &ScaledRgba<'_>| SampleKey {
            source_id: ImageSourceId::Inline(id),
            frame_index: 0,
            source_size: [1, 1],
            crop: [0, 0, 1, 1],
            axes: image.sample_axis_keys(),
        };
        let mut image = ScaledRgba {
            pixels: &[255; 4],
            stride: 1,
            axes: [SamplingAxis::new(0.0, 1.0, 1); 2],
            bounds: [0, 0, 1, 1],
        };
        let mut cache = ImageCache::default();
        for id in 0..=IMAGE_CACHE_ENTRIES.get() as u64 {
            assert_eq!(
                cache.sample(key(id, &image), &frames, &image).unwrap(),
                &[[255; 4]]
            );
        }
        assert_eq!(cache.samples.len(), IMAGE_CACHE_ENTRIES.get());
        assert_eq!(cache.bytes, allocated_bytes);
        let allocation = Arc::as_ptr(&frames).cast::<Frame>().addr();
        assert!(!cache.samples.contains(&(allocation, key(0, &image))));

        image.bounds[2] = IMAGE_CACHE_BYTES / 4 + 1;
        assert!(cache.sample(key(0, &image), &frames, &image).is_none());
        assert_eq!(cache.bytes, allocated_bytes);
    }
}

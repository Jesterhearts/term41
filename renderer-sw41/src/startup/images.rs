use image41::background::BackgroundFrame;
use renderer41::image::needs_area_filter;
use renderer41::image::sample_area;
use renderer41::image::source_span;
use renderer41::layout::ClipRect;
use renderer41::layout::FrameLayout;
use terminal41::VisibleImage;

use super::raster::blend_rgba_over;

/// Sample the held startup frame once per output pixel. Full filtering can
/// otherwise delay the first window configuration, especially for 4K video.
pub(super) fn paint_startup_preview(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    frame: &BackgroundFrame,
    dim: f32,
) -> bool {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let pixels = frame.pixels.as_chunks::<4>().0;
    if width == 0 || height == 0 || w == 0 || h == 0 || w.checked_mul(h) != Some(pixels.len()) {
        return false;
    }
    let [left, top, span_x, span_y] = renderer41::layout::wallpaper_cover_rect(
        [width as f32, height as f32],
        [w as f32, h as f32],
    );
    let scale_x = w as f32 / span_x;
    let scale_y = h as f32 / span_y;
    let columns: Vec<_> = (0..width)
        .map(|x| (((x as f32 + 0.5 - left) * scale_x) as usize).min(w - 1))
        .collect();
    let channels: [u8; 256] = std::array::from_fn(|value| (value as f32 * dim).round() as u8);
    for (y, row) in buffer.chunks_exact_mut(width).enumerate() {
        let source_y = (((y as f32 + 0.5 - top) * scale_y) as usize).min(h - 1);
        let source = &pixels[source_y * w..][..w];
        for (dst, &x) in row.iter_mut().zip(&columns) {
            let [r, g, b, a] = source[x];
            *dst = blend_rgba_over(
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

pub(super) fn paint_scaled_wallpaper(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    frame: &BackgroundFrame,
    dim: f32,
) -> bool {
    if dim == 0.0 {
        return false;
    }
    let window = [width as f32, height as f32];
    let [dst_x, dst_y, dst_w, dst_h] =
        renderer41::layout::wallpaper_cover_rect(window, [frame.width as f32, frame.height as f32]);
    blit_scaled_rgba(
        buffer,
        width,
        height,
        [0.0, 0.0, window[0], window[1]],
        dst_x,
        dst_y,
        dst_w,
        dst_h,
        frame.width as usize,
        frame.height as usize,
        [0, 0, frame.width as usize, frame.height as usize],
        &frame.pixels,
        dim,
    );
    true
}

pub(super) fn paint_visible_images(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    visible_images: &[VisibleImage],
    layout: &FrameLayout,
    content_clip: ClipRect,
) {
    paint_images(
        buffer,
        width,
        height,
        visible_images,
        layout,
        content_clip,
        None,
    );
}

pub(super) fn paint_images(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    visible_images: &[VisibleImage],
    layout: &FrameLayout,
    content_clip: ClipRect,
    mut coverage: Option<&mut Vec<ClipRect>>,
) {
    for image in visible_images {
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
        let painted = blit_scaled_rgba(
            buffer,
            width,
            height,
            [clip.left, clip.top, clip.right, clip.bottom],
            dst_x,
            dst_y,
            dst_w,
            dst_h,
            image.image.width as usize,
            image.image.height as usize,
            image.source_bounds().map(|edge| edge as usize),
            &frame.pixels,
            1.0,
        );
        if let (Some(rect), Some(coverage)) = (painted, coverage.as_deref_mut()) {
            coverage.push(rect);
        }
    }
}

fn blit_scaled_rgba(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    [clip_left, clip_top, clip_right, clip_bottom]: [f32; 4],
    dst_x: f32,
    dst_y: f32,
    dst_w: f32,
    dst_h: f32,
    stride: usize,
    rows: usize,
    [source_x, source_y, src_w, src_h]: [usize; 4],
    pixels: &[u8],
    dim: f32,
) -> Option<ClipRect> {
    if dst_w <= 0.0 || dst_h <= 0.0 {
        return None;
    }
    let expected = stride.saturating_mul(rows).saturating_mul(4);
    if src_w == 0
        || src_h == 0
        || pixels.len() < expected
        || source_x.saturating_add(src_w) > stride
        || source_y.saturating_add(src_h) > rows
    {
        return None;
    }
    let pixels = &pixels[(source_y * stride + source_x) * 4..];

    // A pixel belongs to the quad when its center is within both bounds.
    let first_pixel = |edge: f32| (edge - 0.5).ceil() as usize;
    let min_x = first_pixel(dst_x.max(clip_left));
    let min_y = first_pixel(dst_y.max(clip_top));
    let max_x = first_pixel((dst_x + dst_w).min(clip_right)).min(width);
    let max_y = first_pixel((dst_y + dst_h).min(clip_bottom)).min(height);
    if min_x >= max_x || min_y >= max_y {
        return None;
    }

    let scale_x = src_w as f32 / dst_w;
    let scale_y = src_h as f32 / dst_h;
    let area_x = needs_area_filter(src_w, dst_w);
    let area_y = needs_area_filter(src_h, dst_h);
    let area_pixels = pixels.as_chunks::<4>().0;
    for y in min_y..max_y {
        let src_y = ((y as f32 + 0.5 - dst_y) * scale_y - 0.5).clamp(0.0, (src_h - 1) as f32);
        let y_span = if area_y {
            source_span(y as f64 - f64::from(dst_y), src_h, f64::from(dst_h))
        } else {
            [f64::from(src_y), f64::from(src_y) + 1.0]
        };
        for x in min_x..max_x {
            let src_x = ((x as f32 + 0.5 - dst_x) * scale_x - 0.5).clamp(0.0, (src_w - 1) as f32);
            let [r, g, b, alpha] = if area_x || area_y {
                let x_span = if area_x {
                    source_span(x as f64 - f64::from(dst_x), src_w, f64::from(dst_w))
                } else {
                    [f64::from(src_x), f64::from(src_x) + 1.0]
                };
                sample_area(area_pixels, stride, x_span, y_span).straight_rgba()
            } else {
                sample_bilinear_rgba(pixels, stride, src_w, src_h, src_x, src_y)
            };
            let idx = y * width + x;
            let dim_channel = |channel| (f32::from(channel) * dim).round() as u8;
            buffer[idx] = blend_rgba_over(
                buffer[idx],
                dim_channel(r),
                dim_channel(g),
                dim_channel(b),
                alpha,
            );
        }
    }
    Some(ClipRect {
        left: min_x as f32,
        top: min_y as f32,
        right: max_x as f32,
        bottom: max_y as f32,
    })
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
            paint_scaled_wallpaper(&mut buffer, window_w, window_h, &frame, 1.0);
            assert_eq!(buffer, [0xa00000; 6]);
        }
    }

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
                paint_scaled_wallpaper(&mut buffer, 3, 1, &frame, dim),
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

    #[test]
    fn kitty_crop_uses_the_selected_pixel_in_the_software_painter() {
        let image = VisibleImage {
            name: None,
            source_rect: Some([1, 0, 1, 1]),
            image: image41::DecodedImage::single_frame(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]),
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
            display_width: 2,
            display_height: 1,
            frame_index: 0,
            next_frame_in: None,
            z_index: 0,
        };
        let layout = FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 0.0,
            gutter_px: 0.0,
            tab_bar_h: 0.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let mut buffer = [0; 2];
        let snap = crate::startup::tests::test_snapshot(1, 1, &[]);
        let clip = layout.terminal_image_clip(&snap, 2.0, 1.0);
        paint_visible_images(&mut buffer, 2, 1, &[image], &layout, clip);
        assert_eq!(buffer, [0x0000ff; 2]);
    }
}

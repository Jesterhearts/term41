use image41::background::BackgroundFrame;
use renderer41::layout::ClipRect;
use renderer41::layout::FrameLayout;
use terminal41::VisibleImage;

use super::blend_rgba_over;

#[cfg(test)]
mod tests;

pub(super) fn paint_cached_background(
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
        blit_scaled_rgba(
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
) {
    if dst_w <= 0.0 || dst_h <= 0.0 {
        return;
    }
    let expected = stride.saturating_mul(rows).saturating_mul(4);
    if src_w == 0
        || src_h == 0
        || pixels.len() < expected
        || source_x.saturating_add(src_w) > stride
        || source_y.saturating_add(src_h) > rows
    {
        return;
    }
    let pixels = &pixels[(source_y * stride + source_x) * 4..];

    // A pixel belongs to the quad when its center is within both bounds.
    let first_pixel = |edge: f32| (edge - 0.5).ceil() as usize;
    let min_x = first_pixel(dst_x.max(clip_left));
    let min_y = first_pixel(dst_y.max(clip_top));
    let max_x = first_pixel((dst_x + dst_w).min(clip_right)).min(width);
    let max_y = first_pixel((dst_y + dst_h).min(clip_bottom)).min(height);
    if min_x >= max_x || min_y >= max_y {
        return;
    }

    let scale_x = src_w as f32 / dst_w;
    let scale_y = src_h as f32 / dst_h;
    let area_x = scale_x > 2.0;
    let area_y = scale_y > 2.0;
    for y in min_y..max_y {
        let src_y = ((y as f32 + 0.5 - dst_y) * scale_y - 0.5).clamp(0.0, (src_h - 1) as f32);
        let y_span = if area_y {
            [
                (y as f32 - dst_y) * scale_y,
                (y as f32 + 1.0 - dst_y) * scale_y,
            ]
            .map(|edge| edge.clamp(0.0, src_h as f32))
        } else {
            [src_y, src_y + 1.0]
        };
        for x in min_x..max_x {
            let src_x = ((x as f32 + 0.5 - dst_x) * scale_x - 0.5).clamp(0.0, (src_w - 1) as f32);
            let [r, g, b, alpha] = if area_x || area_y {
                let x_span = if area_x {
                    [
                        (x as f32 - dst_x) * scale_x,
                        (x as f32 + 1.0 - dst_x) * scale_x,
                    ]
                    .map(|edge| edge.clamp(0.0, src_w as f32))
                } else {
                    [src_x, src_x + 1.0]
                };
                sample_area_rgba(pixels, stride, x_span, y_span)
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
}

fn sample_area_rgba(
    pixels: &[u8],
    stride: usize,
    [left, right]: [f32; 2],
    [top, bottom]: [f32; 2],
) -> [u8; 4] {
    let mut alpha = 0.0;
    let mut rgb = [0.0; 3];
    for y in top.floor() as usize..bottom.ceil() as usize {
        let dy = bottom.min(y as f32 + 1.0) - top.max(y as f32);
        for x in left.floor() as usize..right.ceil() as usize {
            let dx = right.min(x as f32 + 1.0) - left.max(x as f32);
            let [r, g, b, a] = rgba_at(pixels, stride, x, y);
            let weighted_alpha = f64::from(a) * f64::from(dx) * f64::from(dy);
            alpha += weighted_alpha;
            for (sum, channel) in rgb.iter_mut().zip([r, g, b]) {
                *sum += f64::from(channel) * weighted_alpha;
            }
        }
    }
    if alpha == 0.0 {
        return [0; 4];
    }
    let [r, g, b] = rgb.map(|sum| (sum / alpha).round() as u8);
    let area = f64::from(right - left) * f64::from(bottom - top);
    [r, g, b, (alpha / area).round() as u8]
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

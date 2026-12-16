use std::ops::Range;

use font41::RasterizedGlyph;
use palette::Srgb;

/// Match the GPU's coverage rule: a pixel belongs to the span containing its
/// center.
pub(super) fn pixel_span(
    start: f32,
    end: f32,
) -> (i32, i32) {
    let first = pixel_edge(start);
    let limit = pixel_edge(end);
    (first, limit - first)
}

pub(super) fn pixel_edge(position: f32) -> i32 {
    (position - 0.5).ceil() as i32
}

pub(super) fn blend_rgba_over(
    dst: u32,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) -> u32 {
    if a == 255 {
        return pack_rgb(Srgb::new(r, g, b));
    }
    if a == 0 {
        return dst;
    }
    let alpha = a as u32;
    let inv = 255 - alpha;
    let dr = (dst >> 16) & 0xff;
    let dg = (dst >> 8) & 0xff;
    let db = dst & 0xff;
    let out_r = (r as u32 * alpha + dr * inv + 127) / 255;
    let out_g = (g as u32 * alpha + dg * inv + 127) / 255;
    let out_b = (b as u32 * alpha + db * inv + 127) / 255;
    (out_r << 16) | (out_g << 8) | out_b
}

fn blend_premultiplied_rgba_over(
    dst: u32,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) -> u32 {
    let inv = 255 - a as u32;
    let out_r = r as u32 + ((dst >> 16) & 0xff) * inv / 255;
    let out_g = g as u32 + ((dst >> 8) & 0xff) * inv / 255;
    let out_b = b as u32 + (dst & 0xff) * inv / 255;
    (out_r << 16) | (out_g << 8) | out_b
}

pub(super) fn blit_glyph(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    dst_x: i32,
    dst_y: i32,
    glyph: &RasterizedGlyph,
    fg: Srgb<u8>,
) {
    let glyph_w = glyph.width as f32;
    let glyph_h = glyph.height as f32;
    blit_glyph_region(
        buffer,
        width,
        height,
        (dst_x as f32..dst_x as f32 + glyph_w, 0.0..glyph_w),
        (dst_y as f32..dst_y as f32 + glyph_h, 0.0..glyph_h),
        glyph,
        fg,
        (0.0, 0.0),
    );
}

pub(super) fn blit_glyph_region(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    x: (Range<f32>, Range<f32>),
    y: (Range<f32>, Range<f32>),
    glyph: &RasterizedGlyph,
    fg: Srgb<u8>,
    transform: (f32, f32),
) {
    blit_tinted_glyph_region(
        buffer,
        width,
        height,
        x,
        y,
        glyph,
        palette::Srgba::new(fg.red, fg.green, fg.blue, 255),
        transform,
    );
}

pub(super) fn blit_tinted_glyph_region(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    (x, tex_x): (Range<f32>, Range<f32>),
    (y, tex_y): (Range<f32>, Range<f32>),
    glyph: &RasterizedGlyph,
    fg: palette::Srgba<u8>,
    (shear, baseline_y): (f32, f32),
) {
    let glyph_w = glyph.width as usize;
    let glyph_h = glyph.height as usize;
    let sample_x = (tex_x.end - tex_x.start) / (x.end - x.start);
    let sample_y = (tex_y.end - tex_y.start) / (y.end - y.start);
    let pixel_start = |edge: f32| (edge - 0.5).ceil().max(0.0) as usize;
    for py in pixel_start(y.start)..pixel_start(y.end).min(height) {
        let gy = (tex_y.start + (py as f32 + 0.5 - y.start) * sample_y) as usize;
        let shift = shear * (baseline_y - (py as f32 + 0.5));
        let left = x.start + shift;
        let right = x.end + shift;
        for px in pixel_start(left)..pixel_start(right).min(width) {
            let gx = (tex_x.start + (px as f32 + 0.5 - left) * sample_x) as usize;
            let src = (gy.min(glyph_h - 1) * glyph_w + gx.min(glyph_w - 1)) * 4;
            use renderer41::paint::scale_alpha;
            let opacity = fg.alpha;
            let alpha = scale_alpha(glyph.bitmap[src + 3], opacity);
            if alpha == 0 {
                continue;
            }
            let dst = &mut buffer[py * width + px];
            *dst = if glyph.is_color {
                blend_premultiplied_rgba_over(
                    *dst,
                    scale_alpha(glyph.bitmap[src], opacity),
                    scale_alpha(glyph.bitmap[src + 1], opacity),
                    scale_alpha(glyph.bitmap[src + 2], opacity),
                    alpha,
                )
            } else {
                blend_rgba_over(*dst, fg.red, fg.green, fg.blue, alpha)
            };
        }
    }
}

pub(super) struct PixelRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

pub(super) fn rect_i32(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> PixelRect {
    rect_from_edges(x, y, x + w, y + h)
}

pub(super) fn rect_from_edges(
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
) -> PixelRect {
    let (x, w) = pixel_span(left, right);
    let (y, h) = pixel_span(top, bottom);
    PixelRect { x, y, w, h }
}

pub(super) fn fill_rect_rgba(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    rect: PixelRect,
    color: Srgb<u8>,
    alpha: u8,
) {
    if alpha == 255 {
        fill_rect(
            buffer,
            width,
            height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            pack_rgb(color),
        );
        return;
    }

    let left = rect.x.clamp(0, width as i32);
    let top = rect.y.clamp(0, height as i32);
    let right = (rect.x + rect.w).clamp(0, width as i32);
    let bottom = (rect.y + rect.h).clamp(0, height as i32);
    if left >= right || top >= bottom {
        return;
    }
    for row in top as usize..bottom as usize {
        let start = row * width + left as usize;
        let end = row * width + right as usize;
        for pixel in &mut buffer[start..end] {
            *pixel = blend_rgba_over(*pixel, color.red, color.green, color.blue, alpha);
        }
    }
}

pub(super) fn fill_rect(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: u32,
) {
    let left = x.clamp(0, width as i32);
    let top = y.clamp(0, height as i32);
    let right = (x + w).clamp(0, width as i32);
    let bottom = (y + h).clamp(0, height as i32);
    if left >= right || top >= bottom {
        return;
    }
    for row in top as usize..bottom as usize {
        let start = row * width + left as usize;
        let end = row * width + right as usize;
        buffer[start..end].fill(color);
    }
}

pub(super) fn pack_rgb(color: Srgb<u8>) -> u32 {
    ((color.red as u32) << 16) | ((color.green as u32) << 8) | color.blue as u32
}

#[cfg(test)]
mod tests {
    use font41::FontSystem;
    use font41::GlyphRasterRequest;
    use font41::attrs::CellAttrs;
    use renderer41::text::GlyphLayout;
    use renderer41::text::raster_glyph_x;
    use renderer41::text::raster_terminal_glyph_y;
    use renderer41::text::terminal_glyph_y;
    use terminal41::LineAttr;

    use super::super::glyph_cache::GlyphCache;
    use super::*;

    #[test]
    fn monochrome_glyph_rounds_partial_coverage_once() {
        let glyph = RasterizedGlyph {
            bitmap: [0, 128, 128, 255]
                .into_iter()
                .flat_map(|a| [0, 0, 0, a])
                .collect(),
            width: 4,
            height: 1,
            bearing_x: 0,
            bearing_y: 0,
            is_color: false,
        };
        let mut pixels = [0, 0x808080, 0x0000ff, 0];
        blit_glyph(&mut pixels, 4, 1, 0, 0, &glyph, Srgb::new(128, 128, 128));
        assert_eq!(pixels, [0, 0x808080, 0x4040bf, 0x808080]);
    }

    #[test]
    fn software_blit_keeps_the_fairfax_accent_inside_its_row() {
        let mut fonts = FontSystem::new(None, 16.0, 4);
        let glyph = fonts
            .shape_row(&["\u{1e4c}".into()], &[CellAttrs::empty()])
            .remove(0);
        let raster = GlyphCache::new()
            .get_or_rasterize(&fonts, GlyphRasterRequest::unscaled(&glyph, [0; 3]));
        let layout = GlyphLayout::line(LineAttr::Normal);
        let row_height = fonts.cell_height as usize;
        let y = terminal_glyph_y(
            false,
            1.0,
            row_height as f32,
            layout,
            fonts.baseline_offset() - raster.bearing_y as f32 - glyph.y_offset,
            0.0..raster.height as f32,
            raster.ink_rows,
        )
        .unwrap();
        let width = raster.width as usize;
        let height = row_height + 2;
        let mut buffer = vec![0; width * height];
        let x = 0.0..width as f32;
        blit_glyph_region(
            &mut buffer,
            width,
            height,
            (x.clone(), x),
            y,
            &raster,
            Srgb::new(255, 255, 255),
            (0.0, 0.0),
        );
        assert!(buffer[..width].iter().all(|&pixel| pixel == 0));
        assert!(buffer[width..2 * width].iter().any(|&pixel| pixel != 0));
        assert!(
            buffer[(row_height + 1) * width..]
                .iter()
                .all(|&pixel| pixel == 0)
        );
    }

    #[test]
    fn target_resolution_blit_samples_each_physical_pixel_across_row_halves() {
        let raster = RasterizedGlyph {
            bitmap: (1..=16).flat_map(|red| [red, 0, 0, 255]).collect(),
            width: 4,
            height: 4,
            bearing_x: 0,
            bearing_y: 0,
            is_color: true,
        };
        let mut buffer = [0; 16];
        for (row_top, attr) in [
            (0.0, LineAttr::DoubleHeightTop),
            (2.0, LineAttr::DoubleHeightBottom),
        ] {
            let layout = GlyphLayout::line(attr);
            let x = raster_glyph_x(0.0, 2.0, layout, 0.0, 0.0..4.0, 2.0).unwrap();
            let y = raster_terminal_glyph_y(false, row_top, 2.0, layout, 0.0, 0.0..4.0, None, 2.0)
                .unwrap();
            assert_eq!(x, (0.0..4.0, 0.0..4.0));
            assert_eq!(y, (row_top..row_top + 2.0, row_top..row_top + 2.0));
            blit_glyph_region(
                &mut buffer,
                4,
                4,
                x,
                y,
                &raster,
                Srgb::new(255, 255, 255),
                (0.0, 0.0),
            );
        }
        assert_eq!(
            buffer,
            std::array::from_fn(|index| ((index + 1) as u32) << 16)
        );
    }
}

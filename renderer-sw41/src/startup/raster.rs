use std::ops::Range;

use font41::RasterizedGlyph;
use palette::Srgb;
use renderer41::paint::pixel_edge;
use renderer41::text::GlyphSampling;

use super::alpha::SurfaceAlpha;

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

#[cfg(test)]
pub(super) fn blend_rgba_over(
    dst: u32,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) -> u32 {
    SurfaceAlpha::Opaque.blend_rgba_over(dst, r, g, b, a)
}

pub(super) struct GlyphBlit {
    pub(super) x: (Range<f32>, Range<f32>),
    pub(super) y: (Range<f32>, Range<f32>),
    pub(super) sample_bounds: [f32; 4],
    pub(super) sampling: GlyphSampling,
    pub(super) shear: (f32, f32),
    pub(super) clip_x: Option<Range<f32>>,
}

#[cfg(test)]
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
    blit_glyph_region_with_alpha(
        buffer,
        width,
        height,
        GlyphBlit {
            x: (dst_x as f32..dst_x as f32 + glyph_w, 0.0..glyph_w),
            y: (dst_y as f32..dst_y as f32 + glyph_h, 0.0..glyph_h),
            sample_bounds: [0.0, 0.0, glyph_w, glyph_h],
            sampling: GlyphSampling::Linear,
            shear: (0.0, 0.0),
            clip_x: None,
        },
        glyph,
        fg,
        SurfaceAlpha::Opaque,
    );
}

#[cfg(test)]
pub(super) fn blit_glyph_region(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    blit: GlyphBlit,
    glyph: &RasterizedGlyph,
    fg: Srgb<u8>,
) {
    blit_glyph_region_with_alpha(buffer, width, height, blit, glyph, fg, SurfaceAlpha::Opaque);
}

pub(super) fn blit_glyph_region_with_alpha(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    blit: GlyphBlit,
    glyph: &RasterizedGlyph,
    fg: Srgb<u8>,
    surface_alpha: SurfaceAlpha,
) {
    blit_tinted_glyph_region(
        buffer,
        width,
        height,
        blit,
        glyph,
        palette::Srgba::new(fg.red, fg.green, fg.blue, 255),
        surface_alpha,
    );
}

fn texel_clamp_range(
    min: f32,
    max: f32,
) -> (f32, f32) {
    let mid = 0.5 * (min + max);
    let lo = (min + 0.5).min(mid);
    let hi = (max - 0.5).max(lo);
    (lo, hi)
}

#[inline]
fn blend_sampled_pixel(
    dst: &mut u32,
    [r, g, b, a]: [u8; 4],
    fg: palette::Srgba<u8>,
    is_color: bool,
    surface_alpha: SurfaceAlpha,
) {
    use renderer41::paint::scale_alpha;
    let opacity = fg.alpha;
    let alpha = scale_alpha(a, opacity);
    if alpha == 0 {
        return;
    }
    *dst = if is_color {
        surface_alpha.blend_premultiplied_over(
            *dst,
            scale_alpha(r, opacity),
            scale_alpha(g, opacity),
            scale_alpha(b, opacity),
            alpha,
        )
    } else {
        surface_alpha.blend_rgba_over(*dst, fg.red, fg.green, fg.blue, alpha)
    };
}

fn direct_texel_offset(
    screen_start: f32,
    tex_start: f32,
    first_pixel: usize,
    end_pixel: usize,
    (lo, hi): (f32, f32),
    limit: usize,
) -> Option<isize> {
    if first_pixel >= end_pixel {
        return None;
    }
    let delta = tex_start - screen_start;
    if !delta.is_finite() || delta.fract() != 0.0 {
        return None;
    }
    let first_u = first_pixel as f32 + 0.5 + delta;
    let last_u = (end_pixel - 1) as f32 + 0.5 + delta;
    if first_u < lo || last_u > hi || first_u < 0.5 || last_u > limit as f32 - 0.5 {
        return None;
    }
    Some(delta as isize)
}

pub(super) fn blit_tinted_glyph_region(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    blit: GlyphBlit,
    glyph: &RasterizedGlyph,
    fg: palette::Srgba<u8>,
    surface_alpha: SurfaceAlpha,
) {
    let GlyphBlit {
        x: (x, tex_x),
        y: (y, tex_y),
        sample_bounds,
        sampling,
        shear,
        clip_x,
    } = blit;
    let glyph_w = glyph.width as usize;
    let glyph_h = glyph.height as usize;
    if glyph_w == 0 || glyph_h == 0 {
        return;
    }
    let sample_x = (tex_x.end - tex_x.start) / (x.end - x.start);
    let sample_y = (tex_y.end - tex_y.start) / (y.end - y.start);
    let pixel_start = |edge: f32| (edge - 0.5).ceil().max(0.0) as usize;
    let y_start = pixel_start(y.start);
    let y_end = pixel_start(y.end).min(height);
    if y_start >= y_end {
        return;
    }
    let (clip_start, clip_end) = clip_x.as_ref().map_or((0, width), |clip| {
        (pixel_start(clip.start), pixel_start(clip.end).min(width))
    });
    if clip_start >= clip_end {
        return;
    }
    let x_clamp = texel_clamp_range(sample_bounds[0], sample_bounds[2]);
    let y_clamp = texel_clamp_range(sample_bounds[1], sample_bounds[3]);

    // Unscaled, unsheared, pixel-aligned glyphs land on exact texel centers,
    // so both nearest and clamped linear filtering reduce to direct indexing.
    if shear.0 == 0.0 && sample_x == 1.0 && sample_y == 1.0 {
        let x_start = pixel_start(x.start).max(clip_start);
        let x_end = pixel_start(x.end).min(clip_end);
        if let (Some(dx), Some(dy)) = (
            direct_texel_offset(x.start, tex_x.start, x_start, x_end, x_clamp, glyph_w),
            direct_texel_offset(y.start, tex_y.start, y_start, y_end, y_clamp, glyph_h),
        ) {
            for py in y_start..y_end {
                let gy = (py as isize + dy) as usize;
                let src_row = gy * glyph_w;
                let dst_row = py * width;
                for px in x_start..x_end {
                    let gx = (px as isize + dx) as usize;
                    let src = (src_row + gx) * 4;
                    let texel = [
                        glyph.bitmap[src],
                        glyph.bitmap[src + 1],
                        glyph.bitmap[src + 2],
                        glyph.bitmap[src + 3],
                    ];
                    blend_sampled_pixel(
                        &mut buffer[dst_row + px],
                        texel,
                        fg,
                        glyph.is_color,
                        surface_alpha,
                    );
                }
            }
            return;
        }
    }

    match sampling {
        GlyphSampling::Nearest => {
            for py in y_start..y_end {
                let v = (tex_y.start + (py as f32 + 0.5 - y.start) * sample_y).floor() + 0.5;
                let gy = (v.clamp(y_clamp.0, y_clamp.1).floor().max(0.0) as usize).min(glyph_h - 1);
                let src_row = gy * glyph_w;
                let dst_row = py * width;
                let shift = renderer41::text::shear_offset(shear, py as f32 + 0.5);
                let left = x.start + shift;
                let right = x.end + shift;
                for px in pixel_start(left).max(clip_start)..pixel_start(right).min(clip_end) {
                    let u = (tex_x.start + (px as f32 + 0.5 - left) * sample_x).floor() + 0.5;
                    let gx =
                        (u.clamp(x_clamp.0, x_clamp.1).floor().max(0.0) as usize).min(glyph_w - 1);
                    let src = (src_row + gx) * 4;
                    let texel = [
                        glyph.bitmap[src],
                        glyph.bitmap[src + 1],
                        glyph.bitmap[src + 2],
                        glyph.bitmap[src + 3],
                    ];
                    blend_sampled_pixel(
                        &mut buffer[dst_row + px],
                        texel,
                        fg,
                        glyph.is_color,
                        surface_alpha,
                    );
                }
            }
        }
        GlyphSampling::Linear => {
            for py in y_start..y_end {
                let v = (tex_y.start + (py as f32 + 0.5 - y.start) * sample_y)
                    .clamp(y_clamp.0, y_clamp.1);
                let fy = (v - 0.5).max(0.0);
                let y0 = (fy.floor() as usize).min(glyph_h - 1);
                let y1 = (y0 + 1).min(glyph_h - 1);
                let ty = (fy - y0 as f32).clamp(0.0, 1.0);
                let wy0 = 1.0 - ty;
                let wy1 = ty;
                let row0 = y0 * glyph_w;
                let row1 = y1 * glyph_w;
                let dst_row = py * width;
                let shift = renderer41::text::shear_offset(shear, py as f32 + 0.5);
                let left = x.start + shift;
                let right = x.end + shift;
                for px in pixel_start(left).max(clip_start)..pixel_start(right).min(clip_end) {
                    let u = (tex_x.start + (px as f32 + 0.5 - left) * sample_x)
                        .clamp(x_clamp.0, x_clamp.1);
                    let fx = (u - 0.5).max(0.0);
                    let x0 = (fx.floor() as usize).min(glyph_w - 1);
                    let x1 = (x0 + 1).min(glyph_w - 1);
                    let tx = (fx - x0 as f32).clamp(0.0, 1.0);
                    let w00 = (1.0 - tx) * wy0;
                    let w10 = tx * wy0;
                    let w01 = (1.0 - tx) * wy1;
                    let w11 = tx * wy1;
                    let i00 = (row0 + x0) * 4;
                    let i10 = (row0 + x1) * 4;
                    let i01 = (row1 + x0) * 4;
                    let i11 = (row1 + x1) * 4;
                    let sample_channel = |offset: usize| {
                        (f32::from(glyph.bitmap[i00 + offset]) * w00
                            + f32::from(glyph.bitmap[i10 + offset]) * w10
                            + f32::from(glyph.bitmap[i01 + offset]) * w01
                            + f32::from(glyph.bitmap[i11 + offset]) * w11)
                            .round() as u8
                    };
                    let texel = if glyph.is_color {
                        [
                            sample_channel(0),
                            sample_channel(1),
                            sample_channel(2),
                            sample_channel(3),
                        ]
                    } else {
                        [0, 0, 0, sample_channel(3)]
                    };
                    blend_sampled_pixel(
                        &mut buffer[dst_row + px],
                        texel,
                        fg,
                        glyph.is_color,
                        surface_alpha,
                    );
                }
            }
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
    surface_alpha: SurfaceAlpha,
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
            surface_alpha.pack_opaque(color),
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
            *pixel =
                surface_alpha.blend_rgba_over(*pixel, color.red, color.green, color.blue, alpha);
        }
    }
}

pub(super) fn fill_rect_replace_rgba(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    rect: PixelRect,
    color: Srgb<u8>,
    alpha: u8,
    surface_alpha: SurfaceAlpha,
) {
    if surface_alpha.is_translucent() {
        fill_rect(
            buffer,
            width,
            height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            surface_alpha.pack_premultiplied(color, alpha),
        );
    } else {
        fill_rect_rgba(buffer, width, height, rect, color, alpha, surface_alpha);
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
        let mut fonts = FontSystem::embedded(16.0, 4);
        let glyph = fonts
            .shape_row(&["\u{1e4c}".into()], &[CellAttrs::empty()])
            .remove(0);
        let raster = GlyphCache::new()
            .get_or_rasterize(&fonts, GlyphRasterRequest::unscaled(&glyph, [0; 3]));
        let layout = GlyphLayout::line(LineAttr::Normal);
        let row_height = fonts.cell_height() as usize;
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
        let bounds = renderer41::text::glyph_sample_bounds(
            [raster.width, raster.height],
            &y.1,
            raster.ink_rows,
        );
        blit_glyph_region(
            &mut buffer,
            width,
            height,
            GlyphBlit {
                x: (x.clone(), x),
                y,
                sample_bounds: bounds,
                sampling: GlyphSampling::Linear,
                shear: (0.0, 0.0),
                clip_x: None,
            },
            &raster,
            Srgb::new(255, 255, 255),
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
                GlyphBlit {
                    x,
                    y,
                    sample_bounds: [0.0, 0.0, 4.0, 4.0],
                    sampling: GlyphSampling::Linear,
                    shear: (0.0, 0.0),
                    clip_x: None,
                },
                &raster,
                Srgb::new(255, 255, 255),
            );
        }
        assert_eq!(
            buffer,
            std::array::from_fn(|index| ((index + 1) as u32) << 16)
        );
    }

    #[test]
    fn linear_sampling_smooths_scaled_diagonals_without_padding_bleed() {
        let glyph_w = 12usize;
        let glyph_h = 25usize;
        let mut bitmap = vec![0u8; glyph_w * glyph_h * 4];
        // Rows 1..24 hold a right-pointing triangle; rows 0 and 24 stay empty
        // to model outline rasterization padding.
        for ink_row in 0..23usize {
            let y = ink_row + 1;
            let reach = if ink_row <= 11 {
                ink_row + 1
            } else {
                23 - ink_row
            };
            for x in 0..reach.min(glyph_w) {
                bitmap[(y * glyph_w + x) * 4 + 3] = 255;
            }
        }
        let glyph = RasterizedGlyph {
            bitmap,
            width: glyph_w as u32,
            height: glyph_h as u32,
            bearing_x: 0,
            bearing_y: 18,
            is_color: false,
        };
        let row_top = 0.2_f32;
        let cell_h = 22.05_f32;
        let y = terminal_glyph_y(
            false,
            row_top,
            cell_h,
            GlyphLayout::line(LineAttr::Normal),
            -1.0,
            0.0..glyph_h as f32,
            glyph.ink_rows(),
        )
        .unwrap();
        let bounds = renderer41::text::glyph_sample_bounds(
            [glyph.width, glyph.height],
            &y.1,
            glyph.ink_rows(),
        );
        let mut buffer = vec![0u32; glyph_w * 22];
        blit_glyph_region(
            &mut buffer,
            glyph_w,
            22,
            GlyphBlit {
                x: (0.0..glyph_w as f32, 0.0..glyph_w as f32),
                y,
                sample_bounds: bounds,
                sampling: GlyphSampling::Linear,
                shear: (0.0, 0.0),
                clip_x: None,
            },
            &glyph,
            Srgb::new(255, 255, 255),
        );

        // Top and bottom left-edge pixels stay fully opaque without bleeding
        // the empty rows 0 and 24.
        assert_eq!(buffer[0], 0xFFFFFF);
        assert_eq!(buffer[21 * glyph_w], 0xFFFFFF);

        // Row brightness sums advance smoothly with no dropped-scanline jump.
        let row_sums: Vec<i32> = (0..22)
            .map(|row| {
                buffer[row * glyph_w..(row + 1) * glyph_w]
                    .iter()
                    .map(|pixel| (pixel & 0xFF) as i32)
                    .sum()
            })
            .collect();
        for pair in row_sums[..10].windows(2) {
            let step = pair[1] - pair[0];
            assert!(
                (200..=320).contains(&step),
                "unexpected upper diagonal step {step} in {row_sums:?}"
            );
        }
        for pair in row_sums[11..].windows(2) {
            let step = pair[0] - pair[1];
            assert!(
                (200..=320).contains(&step),
                "unexpected lower diagonal step {step} in {row_sums:?}"
            );
        }
    }

    #[test]
    fn nearest_sampling_preserves_crisp_stretched_block_edges() {
        let mut bitmap = vec![0u8; 4 * 16 * 4];
        for y in 0..2 {
            for x in 0..4 {
                bitmap[(y * 4 + x) * 4 + 3] = 255;
            }
        }
        let glyph = RasterizedGlyph {
            bitmap,
            width: 4,
            height: 16,
            bearing_x: 0,
            bearing_y: 12,
            is_color: false,
        };
        let mut buffer = vec![0u32; 4 * 17];
        blit_glyph_region(
            &mut buffer,
            4,
            17,
            GlyphBlit {
                x: (0.0..4.0, 0.0..4.0),
                y: (0.0..17.0, 0.0..16.0),
                sample_bounds: [0.0, 0.0, 4.0, 16.0],
                sampling: GlyphSampling::Nearest,
                shear: (0.0, 0.0),
                clip_x: None,
            },
            &glyph,
            Srgb::new(255, 255, 255),
        );
        for y in 0..17 {
            let expected = if y < 2 { 0xFFFFFF } else { 0 };
            assert_eq!(&buffer[y * 4..(y + 1) * 4], &[expected; 4], "row {y}");
        }
    }
}

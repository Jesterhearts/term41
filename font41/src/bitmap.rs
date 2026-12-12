//! Rasterise emoji from PNG-backed glyph bitmap tables.
//!
//! Covers two OpenType bitmap tables:
//!
//! - `sbix` (Apple Color Emoji and anything else that follows the Apple
//!   convention - one or more strikes, each keyed by pixels-per-em, with the
//!   glyph payload stored as a standalone PNG).
//! - `CBDT`/`CBLC` (Noto Color Emoji's older revisions, Windows emoji - a
//!   location table points into a data table, with PNG payloads living in
//!   `BitmapDataFormat::Png` records).
//!
//! Monochrome EBDT/EBLC is intentionally unsupported - legacy Windows-style
//! embedded bitmaps almost never show up in fonts a terminal would load, and
//! the outline fallback already renders those glyphs from `glyf`.

use png::Transformations;
use read_fonts::FontRef;
use read_fonts::TableProvider;
use read_fonts::tables::bitmap::BitmapContent;
use read_fonts::tables::bitmap::BitmapDataFormat;
use read_fonts::tables::sbix::Strike;
use read_fonts::types::GlyphId;
use resvg::tiny_skia::FilterQuality;
use resvg::tiny_skia::Pixmap;
use resvg::tiny_skia::PixmapPaint;
use resvg::tiny_skia::Transform;

use super::RasterizedGlyph;
use crate::rasterize::MAX_GLYPH_PIXELS;
use crate::rasterize::color_raster_dimensions;

pub(crate) fn has_png_bitmap(
    font: &FontRef<'_>,
    glyph: GlyphId,
) -> bool {
    if let Ok(sbix) = font.sbix()
        && sbix
            .strikes()
            .iter()
            .filter_map(Result::ok)
            .any(|strike| sbix_png(&strike, glyph).is_some())
    {
        return true;
    }
    if let (Ok(cblc), Ok(cbdt)) = (font.cblc(), font.cbdt()) {
        return cblc.bitmap_sizes().iter().any(|size| {
            size.location(cblc.offset_data(), glyph)
                .ok()
                .is_some_and(|location| {
                    !location.is_empty()
                        && cbdt.data(&location).is_ok_and(|data| {
                            matches!(data.content, BitmapContent::Data(BitmapDataFormat::Png, _))
                        })
                })
        });
    }
    false
}

fn sbix_png<'a>(
    strike: &Strike<'a>,
    mut glyph: GlyphId,
) -> Option<&'a [u8]> {
    let mut seen = std::collections::HashSet::new();
    loop {
        let data = strike.glyph_data(glyph).ok()??;
        match data.graphic_type().to_be_bytes() {
            [b'p', b'n', b'g', b' '] => return Some(data.data()),
            [b'd', b'u', b'p', b'e'] if seen.insert(glyph) => {
                let target = u16::from_be_bytes(data.data().try_into().ok()?);
                glyph = GlyphId::new(u32::from(target));
            }
            _ => return None,
        }
    }
}

/// Rasterise a glyph via the font's `sbix` table. Returns `None` when the
/// font lacks `sbix`, the glyph has no entry, or the payload is not in a
/// format we decode (we accept PNG only - JPEG/TIFF are spec-legal but vanish
/// in practice, and no widely distributed emoji font ships them).
pub fn rasterize_sbix(
    font: &FontRef<'_>,
    glyph_id: u16,
    cell_width: u32,
    cell_height: u32,
    layout_scale: [f32; 2],
) -> Option<RasterizedGlyph> {
    let sbix = font.sbix().ok()?;
    let strikes = sbix.strikes();
    let mut ranked: Vec<_> = (0..strikes.len())
        .filter_map(|i| strikes.get(i).ok())
        .collect();
    let target_height = (cell_height as f32 * layout_scale[1]).ceil() as u32;
    ranked.sort_by_key(|strike| strike_rank(strike.ppem().into(), target_height));
    let pixmap = ranked
        .iter()
        .find_map(|strike| decode_png(sbix_png(strike, GlyphId::new(glyph_id.into()))?))?;
    place_emoji(font, pixmap, cell_width, cell_height, layout_scale)
}

/// Rasterise a glyph via the font's `CBDT`/`CBLC` tables. Falls through to
/// `None` on any unsupported format - only PNG payloads are decoded, which
/// covers every real-world color emoji font with CBDT.
pub fn rasterize_cbdt(
    font: &FontRef<'_>,
    glyph_id: u16,
    cell_width: u32,
    cell_height: u32,
    layout_scale: [f32; 2],
) -> Option<RasterizedGlyph> {
    let cblc = font.cblc().ok()?;
    let cbdt = font.cbdt().ok()?;
    let mut ranked: Vec<_> = cblc.bitmap_sizes().iter().collect();
    let target_height = (cell_height as f32 * layout_scale[1]).ceil() as u32;
    ranked.sort_by_key(|size| strike_rank(size.ppem_y().into(), target_height));
    let pixmap = ranked.into_iter().find_map(|size| {
        let location = size
            .location(cblc.offset_data(), GlyphId::new(glyph_id.into()))
            .ok()?;
        if location.is_empty() {
            return None;
        }
        match cbdt.data(&location).ok()?.content {
            BitmapContent::Data(BitmapDataFormat::Png, bytes) => decode_png(bytes),
            _ => None,
        }
    })?;
    place_emoji(font, pixmap, cell_width, cell_height, layout_scale)
}

// Prefer downscaling to upscaling, then the nearest strike on that side.
fn strike_rank(
    ppem: u32,
    target_height: u32,
) -> (bool, u32) {
    (ppem < target_height, ppem.abs_diff(target_height))
}

/// Decode PNG bytes into a `tiny_skia::Pixmap`. We route through the `png`
/// crate rather than tiny_skia's own `decode_png` because we want to drive
/// the 8-bit + RGBA transformation explicitly - real-world emoji PNGs show up
/// in every flavor (RGB, palette, 16-bit) and `Transformations::ALPHA |
/// EXPAND | STRIP_16` normalises them all into 8-bit RGBA in one pass.
fn decode_png(bytes: &[u8]) -> Option<Pixmap> {
    // png::Decoder wants Read + Seek; a slice is only Read, so we wrap it.
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let header = decoder.read_header_info().ok()?;
    if header.width.checked_mul(header.height)? > MAX_GLYPH_PIXELS {
        return None;
    }
    decoder.set_transformations(
        Transformations::ALPHA | Transformations::EXPAND | Transformations::STRIP_16,
    );
    let mut reader = decoder.read_info().ok()?;

    let mut decoded = vec![0u8; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut decoded).ok()?;
    let width = frame.width;
    let height = frame.height;
    decoded.truncate(frame.buffer_size());
    let mut rgba = match frame.color_type {
        png::ColorType::Rgba => decoded,
        png::ColorType::Rgb => decoded
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        png::ColorType::Grayscale => decoded.into_iter().flat_map(|g| [g, g, g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => decoded
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        png::ColorType::Indexed => return None,
    };

    // png gives us straight (non-premultiplied) RGBA. The atlas (and shader)
    // expect premultiplied RGBA on the color path - matches what raqote
    // produces for the COLR path - so multiply the color channels by alpha
    // before handing the buffer to tiny_skia.
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        px[0] = ((px[0] as u32 * a + 127) / 255) as u8;
        px[1] = ((px[1] as u32 * a + 127) / 255) as u8;
        px[2] = ((px[2] as u32 * a + 127) / 255) as u8;
    }

    Pixmap::from_vec(rgba, resvg::tiny_skia::IntSize::from_wh(width, height)?)
}

/// Place the decoded emoji pixmap inside a cell-sized bitmap. Scale is
/// derived from the emoji font's own `hhea` metrics so the bitmap lands at
/// the same visual size as COLR-rasterised emoji - see the parallel block in
/// `colr::rasterize_colr_v1`.
fn place_emoji(
    font: &FontRef<'_>,
    src: Pixmap,
    cell_width: u32,
    cell_height: u32,
    layout_scale: [f32; 2],
) -> Option<RasterizedGlyph> {
    let (out_w, out_h, pad_x, pad_y) =
        color_raster_dimensions(cell_width, cell_height, layout_scale)?;
    if out_w.checked_mul(out_h)? > MAX_GLYPH_PIXELS {
        return None;
    }

    // Pick the source -> pixel scale. Start from the font-metric ratio that
    // fits the emoji's natural line height into `cell_height`, then cap it
    // by both cell dimensions so the glyph fits. The height fallback (no
    // `hhea`) keeps the emoji at
    // cell height - better than collapsing.
    let scale = match font.hhea() {
        Ok(hhea) => {
            let ascent_units = hhea.ascender().to_i16() as f32;
            let descent_units = -hhea.descender().to_i16() as f32;
            let line_h = (ascent_units + descent_units).max(1.0);
            let upem = font
                .head()
                .ok()
                .map(|head| head.units_per_em())
                .unwrap_or(cell_width as u16) as f32;
            let font_scale = (cell_height as f32 / line_h).min(cell_width as f32 / upem);
            font_scale * (upem / src.width() as f32).max(line_h / src.height() as f32)
        }
        Err(_) => cell_height as f32 / src.height() as f32,
    };
    let scale = scale
        .min(cell_width as f32 / src.width() as f32)
        .min(cell_height as f32 / src.height() as f32);

    let scaled_w = src.width() as f32 * scale;
    let scaled_h = src.height() as f32 * scale;

    let [layout_x, layout_y] = layout_scale;
    let x_center = ((cell_width as f32 - scaled_w) * 0.5).max(0.0);
    let y_center = ((cell_height as f32 - scaled_h) * 0.5).max(0.0);
    let x_off = pad_x as f32 + x_center * layout_x;
    let y_off = pad_y as f32 + y_center * layout_y;
    let scale_x = scale * layout_x;
    let scale_y = scale * layout_y;
    let mut dst = Pixmap::new(out_w, out_h)?;

    if scale_x > 0.0
        && scale_y > 0.0
        && scale_x <= 1.0
        && scale_y <= 1.0
        && (scale_x < 1.0 || scale_y < 1.0)
    {
        downscale_bitmap(&src, &mut dst, [scale_x, scale_y], x_off, y_off);
    } else if scale_x > 0.0 && scale_y > 0.0 {
        dst.draw_pixmap(
            0,
            0,
            src.as_ref(),
            &PixmapPaint {
                quality: FilterQuality::Bilinear,
                ..Default::default()
            },
            Transform::from_translate(x_off, y_off).pre_scale(scale_x, scale_y),
            None,
        );
    }

    Some(RasterizedGlyph {
        bitmap: dst.take(),
        width: out_w,
        height: out_h,
        bearing_x: -(pad_x as i32),
        bearing_y: 0,
        is_color: true,
    })
}

fn downscale_bitmap(
    src: &Pixmap,
    dst: &mut Pixmap,
    scale: [f32; 2],
    x_off: f32,
    y_off: f32,
) {
    let [scale_x, scale_y] = scale.map(f64::from);
    let (x_off, y_off) = (f64::from(x_off), f64::from(y_off));
    let src_width = src.width() as usize;
    let src_height = src.height() as usize;
    let dst_width = dst.width() as usize;
    let dst_height = dst.height() as usize;
    let x_end = x_off + src_width as f64 * scale_x;
    let y_end = y_off + src_height as f64 * scale_y;
    let source = src.data().as_chunks::<4>().0;
    let target = dst.data_mut().as_chunks_mut::<4>().0;

    // Integrate the source pixels under each destination pixel. Keep the
    // uncovered part of the footprint transparent, including at fractional
    // image boundaries, by averaging over the full destination pixel.
    for y in y_off.floor() as usize..(y_end.ceil() as usize).min(dst_height) {
        let top = ((y as f64 - y_off) / scale_y).max(0.0);
        let bottom = (((y + 1) as f64 - y_off) / scale_y).min(src_height as f64);
        for x in x_off.floor() as usize..(x_end.ceil() as usize).min(dst_width) {
            let left = ((x as f64 - x_off) / scale_x).max(0.0);
            let right = (((x + 1) as f64 - x_off) / scale_x).min(src_width as f64);
            let mut sums = [0.0; 4];
            for sy in top.floor() as usize..bottom.ceil() as usize {
                let height = bottom.min((sy + 1) as f64) - top.max(sy as f64);
                for sx in left.floor() as usize..right.ceil() as usize {
                    let width = right.min((sx + 1) as f64) - left.max(sx as f64);
                    let area = width * height;
                    for (sum, channel) in sums.iter_mut().zip(source[sy * src_width + sx]) {
                        *sum += f64::from(channel) * area;
                    }
                }
            }
            target[y * dst_width + x] = sums.map(|sum| (sum * scale_x * scale_y).round() as u8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_bitmap_uses_base_fit_and_averages_axes_independently() {
        let font = FontRef::new(include_bytes!("../resources/fonts/colr-clip-test.ttf")).unwrap();
        let mut source = Pixmap::new(8, 8).unwrap();
        for row in source.data_mut().as_chunks_mut::<32>().0 {
            row[..4].copy_from_slice(&[255, 0, 0, 255]);
        }
        let glyph = place_emoji(&font, source, 4, 4, [2.0, 1.0]).unwrap();
        assert_eq!((glyph.width, glyph.height, glyph.bearing_x), (16, 8, -4));
        let pixel = |x: usize, y: usize| glyph.bitmap.as_chunks::<4>().0[y * 16 + x];
        assert_eq!(pixel(3, 2), [0; 4]);
        assert_eq!(pixel(4, 2), [255, 0, 0, 255]);
        assert_eq!(pixel(5, 2), [0; 4]);
        assert_eq!(pixel(4, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(4, 6), [0; 4]);
    }

    #[test]
    fn downscale_averages_interior_pixels_and_fractional_edges() {
        let mut source = Pixmap::new(4, 4).unwrap();
        for row in source.data_mut().as_chunks_mut::<16>().0 {
            row[..4].copy_from_slice(&[255, 0, 0, 255]);
            row[4..8].copy_from_slice(&[0, 255, 0, 255]);
            row[12..].copy_from_slice(&[0, 0, 128, 128]);
        }
        let mut target = Pixmap::new(5, 4).unwrap();
        downscale_bitmap(&source, &mut target, [0.25; 2], 1.5, 2.0);
        let pixels = target.data().as_chunks::<4>().0;
        assert_eq!(
            &pixels[10..15],
            &[
                [0, 0, 0, 0],
                [64, 64, 0, 128],
                [0, 0, 32, 32],
                [0, 0, 0, 0],
                [0, 0, 0, 0],
            ]
        );
    }
}

//! Sixel rasterizer.

use std::borrow::Cow;

use atoi::FromRadix10Checked;
use palette::Srgb;
use palette::Srgba;
use utils41::dec_hls_to_rgb;
use utils41::dec_rgb_component;
use vtepp::Params;

use crate::DecodedImage;

// Bound the source raster as well as the final RGBA buffer.
const MAX_AXIS: usize = 32_768;

fn checked_size(
    width: usize,
    height: usize,
    max_bytes: usize,
) -> Option<usize> {
    let bytes = width.checked_mul(height)?.checked_mul(4)?;
    (width <= MAX_AXIS && height <= MAX_AXIS && bytes <= max_bytes).then_some(bytes)
}

#[derive(Default)]
struct RasterExtent {
    width: usize,
    declared_height: usize,
    painted_height: usize,
    band: usize,
    written_bands: usize,
    column: usize,
    pixel_aspect: Option<(usize, usize)>,
}

impl RasterExtent {
    fn height(
        &self,
        opaque: bool,
    ) -> usize {
        if opaque && self.declared_height == 0 {
            self.written_bands * 6
        } else {
            self.painted_height.max(self.declared_height)
        }
    }
}

/// Validated raster dimensions and the payload that produced them.
///
/// Borrowed rasters (`SixelRaster<'a>`) avoid copying for synchronous callers,
/// while owned rasters (`SixelRaster<'static>`) can be sent to a worker thread.
#[derive(Clone)]
pub struct SixelRaster<'a> {
    string: Cow<'a, [u8]>,
    background: Srgba<u8>,
    width: usize,
    height: usize,
    display_width: usize,
    display_height: usize,
    bytes: usize,
    max_bytes: usize,
}

/// Check dimensions and paint work without allocating pixel storage, retaining
/// ownership of `string` so rendering can run on another thread.
pub fn measure_sixel_owned(
    params: Params,
    string: Vec<u8>,
    max_bytes: usize,
    background: Srgb<u8>,
) -> Option<SixelRaster<'static>> {
    let SixelRaster {
        background,
        width,
        height,
        display_width,
        display_height,
        bytes,
        max_bytes,
        ..
    } = measure_sixel(params, &string, max_bytes, background)?;
    Some(SixelRaster {
        string: Cow::Owned(string),
        background,
        width,
        height,
        display_width,
        display_height,
        bytes,
        max_bytes,
    })
}

/// Parse DCS sixel parameters and payload bytes into a static RGBA image.
pub fn parse_sixel(
    params: Params,
    string: &[u8],
    max_bytes: usize,
) -> Option<DecodedImage> {
    let color = default_palette()[0];
    parse_sixel_with_background(
        params,
        string,
        max_bytes,
        Srgb::new(color.red, color.green, color.blue),
    )
}

pub fn parse_sixel_with_background(
    params: Params,
    string: &[u8],
    max_bytes: usize,
    background: Srgb<u8>,
) -> Option<DecodedImage> {
    measure_sixel(params, string, max_bytes, background)?.render()
}

/// Check dimensions and paint work without allocating pixel storage.
pub fn measure_sixel(
    params: Params,
    string: &[u8],
    max_bytes: usize,
    background: Srgb<u8>,
) -> Option<SixelRaster<'_>> {
    let transparent = transparent_background(&params);
    let background = if transparent {
        Srgba::new(0, 0, 0, 0)
    } else {
        Srgba::new(background.red, background.green, background.blue, 255)
    };

    let preset = params.iter().next().and_then(|p| p.first()).copied();
    let pixel_aspect = match preset {
        Some(2) => (5, 1),
        Some(3 | 4) => (3, 1),
        Some(7..=9) => (1, 1),
        _ => (2, 1),
    };
    let extent = scan(string, !transparent, max_bytes, Some(pixel_aspect), None)?;
    let width = extent.width;
    let height = extent.height(!transparent);
    if width == 0 || height == 0 {
        return None;
    }
    let (pan, pad) = extent
        .pixel_aspect
        .filter(|(pan, pad)| pan != pad)
        .unwrap_or((1, 1));
    let short = pan.min(pad);
    let display_width = width.checked_mul(pad)?.div_ceil(short);
    let display_height = height.checked_mul(pan)?.div_ceil(short);
    let bytes = checked_size(display_width, display_height, max_bytes)?;
    Some(SixelRaster {
        string: Cow::Borrowed(string),
        background,
        width,
        height,
        display_width,
        display_height,
        bytes,
        max_bytes,
    })
}

impl SixelRaster<'_> {
    pub fn size(&self) -> (u32, u32) {
        (self.display_width as u32, self.display_height as u32)
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn transparent(&self) -> bool {
        self.background.alpha == 0
    }

    /// Paint into one RGBA buffer after the caller approves its byte cost.
    pub fn render(&self) -> Option<DecodedImage> {
        let size = self.size();
        self.render_padded(size)
    }

    /// Paint at the top left of a single RGBA buffer with transparent padding.
    /// Reject a canvas smaller than the raster or beyond the measured limits.
    pub fn render_padded(
        &self,
        (width, height): (u32, u32),
    ) -> Option<DecodedImage> {
        let stride = width as usize;
        if stride < self.display_width || (height as usize) < self.display_height {
            return None;
        }
        let bytes = checked_size(stride, height as usize, self.max_bytes)?;
        let mut pixels = vec![0u8; bytes];
        let output = palette::cast::from_component_slice_mut::<Srgba<u8>>(&mut pixels);
        let source = &mut output[..self.width * self.height];
        source.fill(self.background);
        scan(
            &self.string,
            self.background.alpha != 0,
            self.max_bytes,
            None,
            Some((source, self.width)),
        )?;

        // Aspect correction only expands one axis. Walk backwards so unread
        // source pixels survive, and scale once even for repeated overdraw.
        if self.display_width != self.width {
            for y in (0..self.height).rev() {
                for x in (0..self.display_width).rev() {
                    output[y * stride + x] =
                        output[y * self.width + x * self.width / self.display_width];
                }
            }
        } else if self.display_height != self.height || stride != self.width {
            for y in (0..self.display_height).rev() {
                let start = (y * self.height / self.display_height) * self.width;
                output.copy_within(start..start + self.width, y * stride);
            }
        }
        // The packed source may have occupied part of the right padding.
        if stride > self.display_width {
            for row in output.chunks_exact_mut(stride).take(self.display_height) {
                row[self.display_width..].fill(Srgba::new(0, 0, 0, 0));
            }
        }
        Some(DecodedImage::single_frame(width, height, pixels))
    }
}

pub fn transparent_background(params: &Params) -> bool {
    params.iter().nth(1).and_then(|p| p.first()) == Some(&1)
}

fn scan(
    string: &[u8],
    opaque: bool,
    max_bytes: usize,
    pixel_aspect: Option<(usize, usize)>,
    mut canvas: Option<(&mut [Srgba<u8>], usize)>,
) -> Option<RasterExtent> {
    let mut palette = default_palette();
    let mut palette_entry = 0;
    let mut extent = RasterExtent {
        pixel_aspect,
        ..RasterExtent::default()
    };
    // Overdrawing the same pixels costs work without growing the output.
    let mut paint_remaining = max_bytes.max(256 * 1024);
    let mut cursor = 0;
    while cursor < string.len() {
        let string = &string[cursor..];
        cursor += match string[0] {
            0x3F..=0x7E | b'!' => {
                let (byte, count, consumed) = if string[0] == b'!' {
                    let (count, digits) = usize::from_radix_10_checked(&string[1..]);
                    let Some(&byte @ 0x3F..=0x7E) = string.get(1 + digits) else {
                        cursor += 1 + digits;
                        continue;
                    };
                    (byte, if digits == 0 { 1 } else { count? }, 2 + digits)
                } else {
                    (string[0], 1, 1)
                };
                if count == 0 {
                    cursor += consumed;
                    continue;
                }
                let start = extent.column;
                let end = start.checked_add(count)?;
                if end > MAX_AXIS || extent.band > (MAX_AXIS - 1) / 6 {
                    return None;
                }
                extent.written_bands = extent.band + 1;
                let mask = byte - 0x3F;
                if mask != 0 {
                    let last_pixel = extent.band * 6 + (u8::BITS - mask.leading_zeros()) as usize;
                    extent.painted_height = extent.painted_height.max(last_pixel);
                }
                if mask != 0 || opaque {
                    let width = extent.width.max(end);
                    checked_size(width, extent.height(opaque), max_bytes)?;
                    extent.width = width;
                }
                if mask != 0 {
                    paint_remaining = paint_remaining
                        .checked_sub(count.checked_mul(mask.count_ones() as usize)?)?;
                    if let Some((pixels, stride)) = &mut canvas {
                        paint_run(
                            pixels,
                            *stride,
                            extent.band,
                            start..end,
                            mask,
                            palette[palette_entry],
                        );
                    }
                }
                extent.column = end;
                consumed
            }
            b'"' => 1 + process_raster(&mut extent, opaque, &string[1..], max_bytes)?,
            b'#' => 1 + process_color(&mut palette, &mut palette_entry, &string[1..]),
            b'$' => {
                extent.column = 0;
                1
            }
            b'-' => {
                extent.band += 1;
                extent.column = 0;
                1
            }
            _ => 1,
        };
    }
    Some(extent)
}

fn paint_run(
    pixels: &mut [Srgba<u8>],
    stride: usize,
    band: usize,
    columns: std::ops::Range<usize>,
    mask: u8,
    color: Srgba<u8>,
) {
    for bit in 0..6 {
        if mask & (1 << bit) != 0 {
            let offset = (band * 6 + bit) * stride;
            pixels[offset + columns.start..offset + columns.end].fill(color);
        }
    }
}

fn process_raster(
    extent: &mut RasterExtent,
    opaque: bool,
    string: &[u8],
    max_bytes: usize,
) -> Option<usize> {
    let processed = string
        .iter()
        .take_while(|byte| byte.is_ascii_digit() || **byte == b';')
        .count();
    let mut values = string[..processed].split(|&byte| byte == b';');
    let mut next = |default| {
        let value = values.next().unwrap_or_default();
        if value.is_empty() {
            Some(default)
        } else {
            usize::from_radix_10_checked(value).0
        }
    };
    let aspect = next(1)
        .zip(next(1))
        .map(|(pan, pad)| (pan.max(1), pad.max(1)));
    extent.width = extent.width.max(next(0)?);
    extent.declared_height = extent.declared_height.max(next(0)?);
    checked_size(extent.width, extent.height(opaque), max_bytes)?;
    // An unrepresentable aspect ratio does not invalidate the raster size.
    extent.pixel_aspect = aspect;
    Some(processed)
}

fn process_color(
    palette: &mut [Srgba<u8>; 256],
    palette_entry: &mut usize,
    string: &[u8],
) -> usize {
    let mut processed = 0;
    let (pc, end) = usize::from_radix_10_checked(string);
    let string = &string[end..];
    processed += end;

    if end == 0 {
        return processed;
    }

    *palette_entry = pc.unwrap_or(255).min(255);
    if string.is_empty() || string[0] != b';' {
        return processed;
    }

    let string = &string[1..];
    processed += 1;
    let (pu, end) = usize::from_radix_10_checked(string);
    let string = &string[end..];
    processed += end;

    if end == 0 || string.is_empty() || string[0] != b';' {
        return processed;
    }

    let string = &string[1..];
    processed += 1;
    let (px, end) = usize::from_radix_10_checked(string);
    let string = &string[end..];
    processed += end;

    if end == 0 || string.is_empty() || string[0] != b';' {
        return processed;
    }

    let string = &string[1..];
    processed += 1;
    let (py, end) = usize::from_radix_10_checked(string);
    let string = &string[end..];
    processed += end;

    if end == 0 || string.is_empty() || string[0] != b';' {
        return processed;
    }

    let string = &string[1..];
    processed += 1;
    let (pz, end) = usize::from_radix_10_checked(string);
    processed += end;

    let (Some(pu), Some(px), Some(py), Some(pz)) = (pu, px, py, pz) else {
        return processed;
    };
    let rgb = match pu {
        2 => Srgba::new(
            dec_rgb_component(px.min(100) as u16),
            dec_rgb_component(py.min(100) as u16),
            dec_rgb_component(pz.min(100) as u16),
            255,
        ),
        1 => {
            let rgb = dec_hls_to_rgb((px % 360) as u16, py.min(100) as u16, pz.min(100) as u16);
            Srgba::new(rgb.red, rgb.green, rgb.blue, 255)
        }
        _ => Srgba::default(),
    };

    palette[*palette_entry] = rgb;

    processed
}

/// Initialize the default VT340 16-color palette.
const fn default_palette() -> [Srgba<u8>; 256] {
    let defaults: [Srgba<u8>; 16] = [
        Srgba::new(0, 0, 0, 255),       // 0: black
        Srgba::new(51, 51, 204, 255),   // 1: blue
        Srgba::new(204, 33, 33, 255),   // 2: red
        Srgba::new(51, 204, 51, 255),   // 3: green
        Srgba::new(204, 51, 204, 255),  // 4: magenta
        Srgba::new(51, 204, 204, 255),  // 5: cyan
        Srgba::new(204, 204, 51, 255),  // 6: yellow
        Srgba::new(135, 135, 135, 255), // 7: gray 50%
        Srgba::new(38, 38, 38, 255),    // 8: dark gray
        Srgba::new(84, 84, 255, 255),   // 9: light blue
        Srgba::new(255, 84, 84, 255),   // 10: light red
        Srgba::new(84, 255, 84, 255),   // 11: light green
        Srgba::new(255, 84, 255, 255),  // 12: light magenta
        Srgba::new(84, 255, 255, 255),  // 13: light cyan
        Srgba::new(255, 255, 84, 255),  // 14: light yellow
        Srgba::new(255, 255, 255, 255), // 15: white
    ];

    let mut palette = [Srgba::new(0, 0, 0, 0); 256];
    let mut i = 0;
    while i < defaults.len() {
        palette[i] = defaults[i];
        i += 1;
    }

    palette
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measurement_checks_scaled_declarations_and_paint_beyond_them() {
        let measure = |payload, limit| {
            measure_sixel(default_sixel_params(), payload, limit, Srgb::new(0, 0, 0))
        };
        assert!(measure(&b"\"3;2;4;3"[..], 79).is_none());
        let raster = measure(b"\"3;2;4;3", 80).unwrap();
        assert_eq!(raster.size(), (4, 5));
        assert_eq!(raster.bytes(), 80);
        assert!(measure(b"\"3;2;4;3!5@", 80).is_none());
        assert!(measure(b"\"3;2;4;3~", 80).is_none());
    }

    #[test]
    fn short_unpainted_background_fits_the_declared_byte_budget() {
        let raster = b"\"1;1;8;1";
        let background = Srgb::new(5, 10, 15);
        let decode =
            |limit| parse_sixel_with_background(default_sixel_params(), raster, limit, background);
        let exact = decode(32).unwrap();
        let roomy = decode(192).unwrap();
        assert_eq!((exact.width, exact.height), (8, 1));
        assert_eq!(exact.frames[0].pixels, roomy.frames[0].pixels);
        assert!(decode(31).is_none());
    }

    #[test]
    fn register_zero_does_not_recolor_unpainted_pixels() {
        let raster = b"\"1;1;1;12#0;2;100;0;0?-#0;2;0;100;0?";
        let bg = Srgb::new(0, 0, 255);
        let opaque = parse_sixel_with_background(default_sixel_params(), raster, 48, bg).unwrap();
        assert_eq!(opaque.frames[0].pixels, [0, 0, 255, 255].repeat(12));
        let transparent = sixel_params(b"\x1bP7;1q");
        let image = parse_sixel_with_background(transparent, raster, 48, bg).unwrap();
        assert_eq!(image.frames[0].pixels, [0; 48]);
    }

    #[test]
    fn leading_blank_band_keeps_the_first_pixel_on_row_six() {
        let image = parse_sixel(default_sixel_params(), b"-#1;2;100;0;0@", 1024).unwrap();
        assert_eq!(image.height, 12);
        let pixels = &image.frames[0].pixels;
        assert_ne!(&pixels[..4], &[255, 0, 0, 255]);
        assert_eq!(&pixels[6 * 4..7 * 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn trailing_newlines_do_not_add_opaque_bands_or_consume_pixel_budget() {
        let background = Srgb::new(0, 0, 255);
        let decode = |raster, budget| {
            parse_sixel_with_background(default_sixel_params(), raster, budget, background).unwrap()
        };
        let single = decode(b"~", 24);
        for data in [b"~-".as_slice(), b"~---#3$\"1;1", b"~-!0~"] {
            let image = decode(data, 24);
            assert_eq!((image.width, image.height), (1, 6));
            assert_eq!(image.frames[0].pixels, single.frames[0].pixels);
        }

        let sparse = decode(b"~--~---", 72);
        assert_eq!(sparse.height, 18);
        assert_eq!(
            &sparse.frames[0].pixels[24..48],
            &[0, 0, 255, 255].repeat(6)
        );
        let declared = decode(b"\"1;1;1;12~---", 48);
        assert_eq!(declared.height, 12);

        let mut beyond_canvas = b"~".to_vec();
        beyond_canvas.extend(std::iter::repeat_n(b'-', MAX_AXIS.div_ceil(6)));
        assert_eq!(decode(&beyond_canvas, 24).height, 6);
        beyond_canvas.push(b'~');
        assert!(parse_sixel(default_sixel_params(), &beyond_canvas, 24).is_none());
    }

    fn default_sixel_params() -> Params {
        sixel_params(b"\x1bP7q")
    }

    #[test]
    fn declared_partial_band_does_not_round_height_up() {
        for header in [b"\x1bP7q".as_slice(), b"\x1bP7;1q"] {
            let image = parse_sixel(sixel_params(header), b"\"1;1;1;16~-~-N", 64).unwrap();
            assert_eq!((image.width, image.height), (1, 16));
            assert_eq!(image.frames[0].pixels.len(), 64);
        }
    }

    fn sixel_params(header: &[u8]) -> Params {
        let mut parser = vtepp::Parser::new();
        let mut actions = parser.parse(header);
        let Some(vtepp::Action::Hook { params, .. }) = actions.next_action() else {
            panic!("expected a sixel hook");
        };
        *params
    }

    #[test]
    fn header_aspect_is_used_until_overridden() {
        for (header, height) in [
            (b"\x1bPq".as_slice(), 12),
            (b"\x1bP2q", 30),
            (b"\x1bP7q", 6),
        ] {
            let params = sixel_params(header);
            assert_eq!(parse_sixel(params, b"~", 120).unwrap().height, height);
            assert_eq!(parse_sixel(params, b"\"1;1~", 24).unwrap().height, 6);
        }
    }

    #[test]
    fn sixel_rgb_and_hls_midpoints_use_the_same_byte() {
        let raster = b"#1;2;50;50;50@#2;1;0;50;0@";
        let image = parse_sixel(default_sixel_params(), raster, 1024).unwrap();
        assert_eq!(
            image.frames[0].pixels[..8],
            [128, 128, 128, 255, 128, 128, 128, 255]
        );
    }

    #[test]
    fn opaque_sixels_keep_unpainted_columns() {
        for (raster, first) in [(&b"#1;2;100;0;0@!3?"[..], true), (&b"!4?"[..], false)] {
            let image = parse_sixel(default_sixel_params(), raster, 1024).unwrap();
            assert_eq!((image.width, image.height), (4, 6));
            assert_eq!(image.frames[0].pixels[3], 255);
            assert_eq!(image.frames[0].pixels[15], 255);
            assert_eq!(
                image.frames[0].pixels[..4] != image.frames[0].pixels[12..16],
                first,
            );
        }
    }

    #[test]
    fn repeat_with_no_count_draws_a_single_sixel() {
        let plain = parse_sixel(default_sixel_params(), b"~", 24).unwrap();
        let repeated = parse_sixel(default_sixel_params(), b"!~", 24).unwrap();
        assert_eq!((repeated.width, repeated.height), (1, 6));
        assert_eq!(repeated.frames[0].pixels, plain.frames[0].pixels);
    }

    #[test]
    fn raster_aspect_scales_pixels_and_counts_toward_the_byte_limit() {
        let square = parse_sixel(default_sixel_params(), b"\"1;1~", 48).unwrap();
        let tall = parse_sixel(default_sixel_params(), b"\"2;1~", 48).unwrap();
        assert_eq!((square.width, square.height), (1, 6));
        assert_eq!((tall.width, tall.height), (1, 12));
        assert_eq!(tall.frames[0].pixels, square.frames[0].pixels.repeat(2));
        assert!(parse_sixel(default_sixel_params(), b"\"2;1~", 47).is_none());
    }

    #[test]
    fn padded_rasters_preserve_scaled_rows_and_clear_source_pixels_in_padding() {
        let params = sixel_params(b"\x1bP7;1q");
        for payload in [b"\"1;1;3;3@BA", b"\"2;3;3;3@BA", b"\"3;2;3;3@BA"] {
            let raster = measure_sixel(params, payload, 6 * 6 * 4, Srgb::new(0, 0, 0)).unwrap();
            assert!(raster.clone().render_padded((2, 6)).is_none());
            assert!(raster.clone().render_padded((6, 7)).is_none());
            let packed = raster.clone().render().unwrap();
            let padded = raster.render_padded((6, 6)).unwrap();
            let mut expected = vec![0; 6 * 6 * 4];
            for (row, pixels) in expected.as_chunks_mut::<24>().0.iter_mut().zip(
                packed.frames[0]
                    .pixels
                    .chunks_exact(packed.width as usize * 4),
            ) {
                row[..pixels.len()].copy_from_slice(pixels);
            }
            assert_eq!(padded.frames[0].pixels, expected);
        }
    }

    #[test]
    fn fractional_aspects_preserve_sparse_rows_and_columns() {
        let params = sixel_params(b"\x1bP7;1q");
        let square = parse_sixel(params, b"\"1;1;3;8?@", 96).unwrap();
        let source = square.frames[0].pixels.as_chunks::<4>().0;
        assert_eq!(source[1][3], 255);
        for (raster, width, height) in [(b"\"2;3;3;8?@", 5, 8), (b"\"3;2;3;8?@", 3, 12)] {
            let scaled = parse_sixel(params, raster, width * height * 4).unwrap();
            assert_eq!((scaled.width, scaled.height), (width as u32, height as u32));
            let pixels = scaled.frames[0].pixels.as_chunks::<4>().0;
            for (y, row) in pixels.chunks_exact(width).enumerate() {
                for (x, pixel) in row.iter().enumerate() {
                    assert_eq!(*pixel, source[(y * 8 / height) * 3 + x * 3 / width]);
                }
            }
        }
    }

    #[test]
    fn an_out_of_range_aspect_value_keeps_the_raster_at_square_pixels() {
        let square = parse_sixel(default_sixel_params(), b"\"1;1;2;6~", 48).unwrap();
        let overflow = parse_sixel(
            default_sixel_params(),
            b"\"999999999999999999999999999999999999999999;2;2;6~",
            48,
        )
        .unwrap();
        assert_eq!((overflow.width, overflow.height), (2, 6));
        assert_eq!(overflow.frames[0].pixels, square.frames[0].pixels);
    }

    #[test]
    fn repainting_the_same_canvas_counts_toward_raster_work() {
        let paints = b"!64~$";
        let canvas_bytes = 64 * 6 * 4;
        assert!(parse_sixel(default_sixel_params(), &paints.repeat(2), canvas_bytes).is_some());
        assert!(parse_sixel(default_sixel_params(), &paints.repeat(700), canvas_bytes).is_none());
    }
}

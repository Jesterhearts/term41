//! Sixel rasterizer.

use atoi::FromRadix10Checked;
use palette::Hsla;
use palette::IntoColor;
use palette::Srgb;
use palette::Srgba;
use vtepp::Params;

use crate::DecodedImage;

// Bound sparse images as well as the final RGBA buffer.
const MAX_AXIS: usize = 32_768;

fn checked_size(
    width: usize,
    height: usize,
    max_bytes: usize,
) -> Option<usize> {
    let bytes = width.checked_mul(height)?.checked_mul(4)?;
    (width <= MAX_AXIS && height <= MAX_AXIS && bytes <= max_bytes).then_some(bytes)
}

struct SixelRow {
    default_color: Srgba<u8>,
    cursor: usize,
    pixels: [Vec<Srgba<u8>>; 6],
}

#[derive(Default)]
struct RasterExtent {
    width: usize,
    declared_height: usize,
    painted_height: usize,
    band: usize,
    pixel_aspect: Option<(usize, usize)>,
}

impl RasterExtent {
    fn height(
        &self,
        opaque: bool,
        written_bands: usize,
    ) -> usize {
        if opaque && self.declared_height == 0 {
            written_bands * 6
        } else {
            self.painted_height.max(self.declared_height)
        }
    }
}

impl SixelRow {
    fn new(color: Srgba<u8>) -> Self {
        Self {
            default_color: color,
            cursor: 0,
            pixels: [vec![], vec![], vec![], vec![], vec![], vec![]],
        }
    }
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
    let mut palette = default_palette();
    let mut palette_entry = 0;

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
    let mut extent = RasterExtent {
        pixel_aspect: Some(pixel_aspect),
        ..RasterExtent::default()
    };
    let mut rows = vec![];
    // Overdrawing the same pixels does not grow the output, but still costs
    // work. Allow several full passes over a canvas that fills the byte budget.
    let mut paint_remaining = max_bytes.max(256 * 1024);

    let mut cursor = 0;
    while cursor < string.len() {
        cursor += process_data(
            &mut palette,
            &mut palette_entry,
            &mut rows,
            &mut extent,
            &string[cursor..],
            background,
            max_bytes,
            &mut paint_remaining,
        )?;
    }

    let width = extent.width;
    let height = extent.height(!transparent, rows.len());
    if width == 0 || height == 0 {
        return None;
    }
    if let Some((pan, pad)) = extent.pixel_aspect.filter(|(pan, pad)| pan != pad) {
        let short = pan.min(pad);
        let display_width = width.checked_mul(pad)?.div_ceil(short);
        let display_height = height.checked_mul(pan)?.div_ceil(short);
        let bytes = checked_size(display_width, display_height, max_bytes)?;
        let mut pixels = Vec::with_capacity(bytes);
        for y in 0..display_height {
            let source_y = y * height / display_height;
            let band = rows.get(source_y / 6);
            for x in 0..display_width {
                let source_x = x * width / display_width;
                let pixel = band.map_or(background, |row| {
                    row.pixels[source_y % 6]
                        .get(source_x)
                        .copied()
                        .unwrap_or(row.default_color)
                });
                pixels.extend_from_slice(&[pixel.red, pixel.green, pixel.blue, pixel.alpha]);
            }
        }
        return Some(DecodedImage::single_frame(
            display_width as u32,
            display_height as u32,
            pixels,
        ));
    }
    let mut pixels = vec![0u8; checked_size(width, height, max_bytes)?];
    if !transparent {
        for pixel in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .skip(rows.len() * 6 * width)
        {
            pixel.copy_from_slice(&[
                background.red,
                background.green,
                background.blue,
                background.alpha,
            ]);
        }
    }

    for (idy, row) in rows.into_iter().enumerate() {
        let default_color = row.default_color;
        for (offset_y, row) in row.pixels.into_iter().enumerate() {
            let pixel_row = idy * 6 + offset_y;
            if pixel_row >= height {
                break;
            }
            for (idx, pixel) in row
                .into_iter()
                .chain(std::iter::repeat(default_color))
                .take(width)
                .enumerate()
            {
                pixels[(pixel_row * width + idx) * 4] = pixel.red;
                pixels[(pixel_row * width + idx) * 4 + 1] = pixel.green;
                pixels[(pixel_row * width + idx) * 4 + 2] = pixel.blue;
                pixels[(pixel_row * width + idx) * 4 + 3] = pixel.alpha;
            }
        }
    }

    Some(DecodedImage::single_frame(
        width as u32,
        height as u32,
        pixels,
    ))
}

pub fn transparent_background(params: &Params) -> bool {
    params.iter().nth(1).and_then(|p| p.first()) == Some(&1)
}

fn process_data(
    palette: &mut [Srgba<u8>; 256],
    palette_entry: &mut usize,
    rows: &mut Vec<SixelRow>,
    extent: &mut RasterExtent,
    string: &[u8],
    background: Srgba<u8>,
    max_bytes: usize,
    paint_remaining: &mut usize,
) -> Option<usize> {
    let opaque = background.alpha != 0;
    match string[0] {
        0x3F..=0x7E | b'!' => {
            let (byte, count, consumed) = if string[0] == b'!' {
                let (count, digits) = usize::from_radix_10_checked(&string[1..]);
                let Some(&byte @ 0x3F..=0x7E) = string.get(1 + digits) else {
                    return Some(1 + digits);
                };
                (byte, if digits == 0 { 1 } else { count? }, 2 + digits)
            } else {
                (string[0], 1, 1)
            };
            if count == 0 {
                return Some(consumed);
            }
            let start = rows.get(extent.band).map_or(0, |row| row.cursor);
            let end = start.checked_add(count)?;
            if end > MAX_AXIS || extent.band > (MAX_AXIS - 1) / 6 {
                return None;
            }
            let written_bands = rows.len().max(extent.band + 1);
            let mask = byte - 0x3F;
            if mask != 0 {
                let last_pixel = extent.band * 6 + (u8::BITS - mask.leading_zeros()) as usize;
                extent.painted_height = extent.painted_height.max(last_pixel);
            }
            if mask != 0 || opaque {
                let width = extent.width.max(end);
                checked_size(width, extent.height(opaque, written_bands), max_bytes)?;
                extent.width = width;
            }
            // Materialize skipped bands only when data reaches a later band.
            rows.resize_with(written_bands, || SixelRow::new(background));
            let row = &mut rows[extent.band];
            if mask != 0 {
                *paint_remaining =
                    paint_remaining.checked_sub(count.checked_mul(mask.count_ones() as usize)?)?;
                write_sixel(row, end, mask, palette[*palette_entry]);
            }
            row.cursor = end;
            Some(consumed)
        }
        b'"' => Some(1 + process_raster(extent, opaque, rows.len(), &string[1..], max_bytes)?),
        b'#' => Some(1 + process_color(palette, palette_entry, &string[1..])),
        b'$' => {
            if let Some(row) = rows.get_mut(extent.band) {
                row.cursor = 0;
            }
            Some(1)
        }
        b'-' => {
            extent.band += 1;
            Some(1)
        }
        _ => Some(1),
    }
}

fn write_sixel(
    row: &mut SixelRow,
    end_x: usize,
    mask: u8,
    color: Srgba<u8>,
) {
    for bit in 0..6 {
        if mask & (1 << bit) == 0 {
            continue;
        }

        if end_x > row.pixels[bit].len() {
            row.pixels[bit].resize(end_x, row.default_color);
        }
        row.pixels[bit][row.cursor..end_x].fill(color);
    }
}

fn process_raster(
    extent: &mut RasterExtent,
    opaque: bool,
    written_bands: usize,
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
    checked_size(
        extent.width,
        extent.height(opaque, written_bands),
        max_bytes,
    )?;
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
            (px.min(100) * 255 / 100) as u8,
            (py.min(100) * 255 / 100) as u8,
            (pz.min(100) * 255 / 100) as u8,
            255,
        ),
        1 => {
            let hsl = Hsla::new(
                ((px % 360 + 240) % 360) as f32,
                pz.min(100) as f32 / 100.0,
                py.min(100) as f32 / 100.0,
                1.0,
            );
            let rgb: Srgba = hsl.into_color();
            rgb.into_format()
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
        let Some(vtepp::Action::Hook { params, .. }) = parser.parse(header).next() else {
            panic!("expected a sixel hook");
        };
        params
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

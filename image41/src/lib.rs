#![forbid(unsafe_code)]

//! Image codecs, terminal graphics protocols, and wallpaper playback.

#[cfg(feature = "wallpaper")]
pub mod background;
#[cfg(feature = "iterm-framing")]
pub mod iterm;
#[cfg(feature = "terminal-graphics")]
pub mod kitty;
/// Sixel decoder.
#[cfg(feature = "terminal-graphics")]
pub mod sixel;

#[cfg(feature = "oxideav")]
pub mod oxideav_decoder;

/// Whether OxideAV GIF/video decoding was compiled into `image41`.
pub const OXIDEAV_ENABLED: bool = cfg!(feature = "oxideav");

use std::sync::Arc;
use std::time::Duration;

use utils41::decode_png_rgba;

#[cfg(any(feature = "wallpaper", feature = "oxideav"))]
pub(crate) const DEFAULT_MEDIA_BUDGET_BYTES: usize = 128 * 1024 * 1024;

#[cfg(feature = "terminal-graphics")]
pub(crate) fn parse_decimal_u32(value: &[u8]) -> Option<u32> {
    if value.is_empty() {
        return None;
    }
    value.iter().try_fold(0u32, |number, &byte| {
        let digit = byte.checked_sub(b'0').filter(|&digit| digit < 10)?;
        number.checked_mul(10)?.checked_add(u32::from(digit))
    })
}

pub(crate) fn expand_rgb_to_rgba(rgb: &[u8]) -> Vec<u8> {
    let (pixels, remainder) = rgb.as_chunks::<3>();
    debug_assert!(remainder.is_empty());
    let mut rgba = Vec::with_capacity(pixels.len() * 4);
    for pixel in pixels {
        rgba.extend_from_slice(pixel);
        rgba.push(255);
    }
    rgba
}

pub(crate) fn duration_from_nanos(nanos: u128) -> Duration {
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
}
/// Why an image payload could not be decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    InvalidData,
    BudgetExceeded,
}

/// Bytes needed for decoded RGBA pixels, or `None` on size overflow.
pub fn rgba_bytes(
    width: u32,
    height: u32,
) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
}

/// A single frame of a decoded image. Static images carry exactly one
/// frame with `delay = Duration::ZERO`; animated images (GIFs today) carry
/// multiple frames with per-frame presentation delays.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Row-major RGBA8, `width * height * 4` bytes.
    pub pixels: Vec<u8>,
    /// How long this frame should be on screen before advancing to the next.
    pub delay: Duration,
}

/// Decoded image data in the renderer's RGBA frame format.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Frames in display order. Static images contain exactly one frame.
    pub frames: Arc<[Frame]>,
    /// Total cycles for finite animation, or `None` for continuous playback.
    pub play_count: Option<std::num::NonZeroU32>,
}

impl DecodedImage {
    /// Total bytes of pixel data across all frames, or `None` on overflow.
    pub fn byte_len(&self) -> Option<usize> {
        self.frames
            .iter()
            .try_fold(0usize, |total, frame| total.checked_add(frame.pixels.len()))
    }

    /// Build a one-frame image from a raw RGBA buffer. Used by the PNG and
    /// raw-pixel codepaths that have no concept of animation.
    pub fn single_frame(
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    ) -> Self {
        Self {
            width,
            height,
            frames: Arc::from([Frame {
                pixels,
                delay: Duration::ZERO,
            }]),
            play_count: None,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    /// Whether this image has more than one frame.
    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }

    /// Total length of one animation cycle. `Duration::ZERO` for static
    /// images and for degenerate animated images where every frame has
    /// zero delay (treated as "don't animate").
    pub fn cycle_duration(&self) -> Duration {
        self.frames.iter().map(|f| f.delay).sum()
    }

    /// Frame index to show at `elapsed` time since placement. Wraps around
    /// the cycle for infinite loops; static images always return 0.
    pub fn frame_at(
        &self,
        elapsed: Duration,
    ) -> usize {
        self.frame_timing(elapsed).0
    }

    /// Current frame and time remaining until the next frame, if animated.
    pub fn frame_timing(
        &self,
        elapsed: Duration,
    ) -> (usize, Option<Duration>) {
        if self.frames.len() <= 1 {
            return (0, None);
        }
        let cycle = self.cycle_duration();
        if cycle.is_zero() {
            return (0, None);
        }
        let cycle_index = elapsed.as_nanos() / cycle.as_nanos();
        if self
            .play_count
            .is_some_and(|count| cycle_index >= u128::from(count.get()))
        {
            return (self.frames.len() - 1, None);
        }
        // Phase modulo the cycle, computed in nanoseconds to stay within
        // the arithmetic range of `Duration`.
        let phase = duration_from_nanos(elapsed.as_nanos() % cycle.as_nanos());

        let mut acc = Duration::ZERO;
        for (i, f) in self.frames.iter().enumerate() {
            acc += f.delay;
            if phase < acc {
                let finished = i + 1 == self.frames.len()
                    && self
                        .play_count
                        .is_some_and(|count| cycle_index + 1 == u128::from(count.get()));
                return (i, (!finished).then_some(acc - phase));
            }
        }
        unreachable!("phase is smaller than the sum of frame delays")
    }
}

/// Decode an arbitrary image payload. Sniffs the format via the `infer`
/// crate and dispatches to the right decoder. Returns `None` on unknown
/// formats, malformed data, or formats whose decoder isn't compiled in.
///
/// PNG and JPEG are always available. GIF and video formats require the
/// `oxideav` cargo feature and have a 128 MiB budget for decoded frames.
pub fn decode_image(data: &[u8]) -> Option<DecodedImage> {
    decode_image_with_budget(data, None)
}

/// Decode an image within a budget for all packed RGBA frames.
pub fn decode_image_bounded(
    data: &[u8],
    max_bytes: usize,
) -> Option<DecodedImage> {
    decode_image_with_budget(data, Some(max_bytes))
}

fn decode_image_with_budget(
    data: &[u8],
    max_bytes: Option<usize>,
) -> Option<DecodedImage> {
    let kind = infer::get(data)?;
    match kind.mime_type() {
        mime @ ("image/png" | "image/jpeg") => {
            try_decode_png_or_jpeg_bounded(data, mime, max_bytes.unwrap_or(usize::MAX)).ok()
        }
        #[cfg(feature = "oxideav")]
        mime if is_animated_mime(mime) => {
            oxideav_decoder::decode(data, max_bytes.unwrap_or(DEFAULT_MEDIA_BUDGET_BYTES))
        }
        _ => None,
    }
}

#[cfg(any(feature = "oxideav", all(test, feature = "wallpaper")))]
fn is_animated_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/gif"
            | "video/mp4"
            | "video/x-m4v"
            | "video/webm"
            | "video/x-matroska"
            | "video/quicktime"
            | "video/x-msvideo"
    )
}

/// Decode a static encoded image payload in formats that are always available.
///
/// This intentionally excludes GIF/video even when the `oxideav` feature is
/// enabled. Protocols that accept arbitrary image/video payloads should use
/// [`decode_image`] instead; protocols with a PNG-shaped escape hatch can use
/// this for the PNG baseline plus term41's JPEG compatibility extension.
pub fn decode_png_or_jpeg(data: &[u8]) -> Option<DecodedImage> {
    try_decode_png_or_jpeg_bounded(data, infer::get(data)?.mime_type(), usize::MAX).ok()
}

fn try_decode_png_or_jpeg_bounded(
    data: &[u8],
    mime: &str,
    max_bytes: usize,
) -> Result<DecodedImage, DecodeError> {
    let (width, height, pixels) = try_decode_static_rgba(data, mime, max_bytes)?;
    Ok(DecodedImage::single_frame(width, height, pixels))
}

/// Decode the first frame of a PNG or JPEG into owned RGBA pixels.
/// Return its width, height, and pixels if it fits the decoded byte budget.
pub fn decode_static_rgba(
    data: &[u8],
    max_bytes: usize,
) -> Option<(u32, u32, Vec<u8>)> {
    try_decode_static_rgba(data, infer::get(data)?.mime_type(), max_bytes).ok()
}

fn try_decode_static_rgba(
    data: &[u8],
    mime: &str,
    max_bytes: usize,
) -> Result<(u32, u32, Vec<u8>), DecodeError> {
    match mime {
        "image/png" => utils41::try_decode_png_rgba(data, max_bytes).map_err(|error| match error {
            utils41::PngDecodeError::InvalidData => DecodeError::InvalidData,
            utils41::PngDecodeError::BudgetExceeded => DecodeError::BudgetExceeded,
        }),
        "image/jpeg" => decode_jpeg_rgba(data, max_bytes),
        _ => Err(DecodeError::InvalidData),
    }
}

/// Decode a PNG into eight-bit RGBA, including palette and tRNS transparency.
pub fn decode_png(data: &[u8]) -> Option<DecodedImage> {
    decode_png_bounded(data, usize::MAX)
}

fn decode_png_bounded(
    data: &[u8],
    max_bytes: usize,
) -> Option<DecodedImage> {
    let (width, height, pixels) = decode_png_rgba(data, max_bytes)?;
    Some(DecodedImage::single_frame(width, height, pixels))
}

/// Decode a JPEG into RGBA pixels. JPEG has no alpha channel, so the decoder
/// expands every pixel to opaque RGBA for the renderer.
pub fn decode_jpeg(data: &[u8]) -> Option<DecodedImage> {
    decode_jpeg_bounded(data, usize::MAX)
}

fn decode_jpeg_bounded(
    data: &[u8],
    max_bytes: usize,
) -> Option<DecodedImage> {
    let (width, height, pixels) = decode_jpeg_rgba(data, max_bytes).ok()?;
    Some(DecodedImage::single_frame(width, height, pixels))
}

fn decode_jpeg_rgba(
    data: &[u8],
    max_bytes: usize,
) -> Result<(u32, u32, Vec<u8>), DecodeError> {
    use DecodeError::BudgetExceeded;
    use DecodeError::InvalidData;
    use image::DynamicImage;
    use image::RgbaImage;
    use image::metadata::Orientation;
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options);
    decoder.decode_headers().map_err(|_| InvalidData)?;
    let (width, height) = decoder.dimensions().ok_or(InvalidData)?;
    let width = u32::try_from(width).map_err(|_| BudgetExceeded)?;
    let height = u32::try_from(height).map_err(|_| BudgetExceeded)?;
    let expected_len = rgba_bytes(width, height).ok_or(BudgetExceeded)?;
    if expected_len > max_bytes {
        return Err(BudgetExceeded);
    }
    let pixels = if matches!(
        decoder.input_colorspace(),
        Some(ColorSpace::RGB | ColorSpace::CMYK | ColorSpace::YCCK)
    ) {
        decoder.set_options(options.jpeg_set_out_colorspace(ColorSpace::RGB));
        let rgb = decoder.decode().map_err(|_| InvalidData)?;
        if rgb.len() != expected_len / 4 * 3 {
            return Err(InvalidData);
        }
        expand_rgb_to_rgba(&rgb)
    } else {
        decoder.decode().map_err(|_| InvalidData)?
    };
    if pixels.len() != expected_len {
        return Err(InvalidData);
    }

    let orientation = decoder
        .exif()
        .and_then(|exif| Orientation::from_exif_chunk(exif))
        .unwrap_or(Orientation::NoTransforms);
    drop(decoder);
    let mut image =
        DynamicImage::ImageRgba8(RgbaImage::from_raw(width, height, pixels).ok_or(InvalidData)?);
    image.apply_orientation(orientation);
    let rgba = image.into_rgba8();
    Ok((rgba.width(), rgba.height(), rgba.into_raw()))
}

#[cfg(test)]
pub(crate) const SMALL_JPEG_B64: &str = concat!(
    "/9j/4AAQSkZJRgABAQEASABIAAD/4QNeRXhpZgAATU0AKgAAAAgABgEOAAIAAAALAAAAVgEaAAUAAAABAAAAYgEbAAUAAAABAAAA",
    "agEoAAMAAAABAAIAAAEyAAIAAAAUAAAAcodpAAQAAAABAAAAhgAAALBUZXN0IGltYWdlAEYAAABIAAAAAQAAAEgAAAABMjAxNjow",
    "NTowNCAwMzowMjowMQAAA5AAAAcAAAAEMDIzMKACAAMAAAABAA8AAKADAAMAAAABAAcAAAAAAAAAAgIBAAQAAAABAAAAzgICAAQA",
    "AAABAAACiAAAAAD/2P/gABBKRklGAAEBAAABAAEAAP/bAEMACAYGBwYFCAcHBwkJCAoMFA0MCwsMGRITDxQdGh8eHRocHCAkLicg",
    "IiwjHBwoNyksMDE0NDQfJzk9ODI8LjM0Mv/bAEMBCQkJDAsMGA0NGDIhHCEyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIy",
    "MjIyMjIyMjIyMjIyMjIyMjIyMv/AABEIAAMABwMBIgACEQEDEQH/xAAfAAABBQEBAQEBAQAAAAAAAAAAAQIDBAUGBwgJCgv/xAC1",
    "EAACAQMDAgQDBQUEBAAAAX0BAgMABBEFEiExQQYTUWEHInEUMoGRoQgjQrHBFVLR8CQzYnKCCQoWFxgZGiUmJygpKjQ1Njc4OTpD",
    "REVGR0hJSlNUVVZXWFlaY2RlZmdoaWpzdHV2d3h5eoOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK",
    "0tPU1dbX2Nna4eLj5OXm5+jp6vHy8/T19vf4+fr/xAAfAQADAQEBAQEBAQEBAAAAAAAAAQIDBAUGBwgJCgv/xAC1EQACAQIEBAME",
    "BwUEBAABAncAAQIDEQQFITEGEkFRB2FxEyIygQgUQpGhscEJIzNS8BVictEKFiQ04SXxFxgZGiYnKCkqNTY3ODk6Q0RFRkdISUpT",
    "VFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqCg4SFhoeIiYqSk5SVlpeYmZqio6Slpqeoqaqys7S1tre4ubrCw8TFxsfIycrS09TV1tfY",
    "2dri4+Tl5ufo6ery8/T19vf4+fr/2gAMAwEAAhEDEQA/APRdHhW5ltIJmleJDIVTzWx39+aKKKAP/9n/2wBDAAMCAgMCAgMDAwME",
    "AwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQU",
    "FBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAAHAA8DAREAAhEBAxEB/8QAFQABAQAA",
    "AAAAAAAAAAAAAAAABgj/xAAfEAABBAMAAwEAAAAAAAAAAAACAQMEBQYHEhMUFRb/xAAUAQEAAAAAAAAAAAAAAAAAAAAA/8QAFBEB",
    "AAAAAAAAAAAAAAAAAAAAAP/dAAQAIP/aAAwDAQACEQMRAD8AqnB6zeWDzNmzGqawt59hk016sS7l+5HKtV6ycjlHQ7pQDkChILQx",
    "4fS+NlxUEjmRQVY/hW05+7MMurWX8rDKr9WUurbmynfO47Z81zjq+8ou9xCR0ANo24/DwIDauMJHD//Z",
);

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;

    #[test]
    fn rgb_jpeg_decodes_with_opaque_alpha_and_respects_the_rgba_budget() {
        let data = BASE64
            .decode(concat!(
                "/9j/7gAOQWRvYmUAZAAAAAAA/\
                 9sAQwAIBgYHBgUIBwcHCQkICgwUDQwLCwwZEhMPFB0aHx4dGhwcICQuJyAiLCMcHC",
                "g3KSwwMTQ0NB8nOT04MjwuMzQy/8AAEQgACAAIA1IRAEcRAEIRAP/\
                 EABYAAAMAAAAAAAAAAAAAAAAAAAQGB//EABQQ",
                "AQAAAAAAAAAAAAAAAAAAAAD/2gAMA1IARwBCAAA/AIiUhj//2Q==",
            ))
            .unwrap();
        let image = decode_jpeg_bounded(&data, 8 * 8 * 4).unwrap();
        assert_eq!((image.width, image.height), (8, 8));
        let rgba = &image.frames[0].pixels;
        for pixel in rgba.as_chunks::<4>().0 {
            assert_eq!(*pixel, [18, 83, 140, 255]);
        }
        assert!(decode_jpeg_bounded(&data, 8 * 8 * 3).is_none());
    }

    use super::*;

    #[test]
    fn rgba_size_is_checked_and_keeps_the_kitty_export() {
        let functions = [crate::rgba_bytes];
        #[cfg(feature = "terminal-graphics")]
        let functions = [functions[0], crate::kitty::rgba_bytes];
        for rgba_bytes in functions {
            assert_eq!(rgba_bytes(2, 3), Some(24));
            assert_eq!(rgba_bytes(0, u32::MAX), Some(0));
            assert_eq!(rgba_bytes(u32::MAX, u32::MAX), None);
        }
    }

    fn asymmetric_jpeg() -> Vec<u8> {
        BASE64
            .decode(concat!(
                "/9j/4AAQSkZJRgABAQAAAQABAAD/\
                 2wBDAAIBAQEBAQIBAQECAgICAgQDAgICAgUEBAMEBgUGBgYFBgYGBwkIBgcJ",
                "BwYGCAsICQoKCgoKBggLDAsKDAkKCgr/wAALCAACAAMBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACP/\
                 EAB4QAAEE",
                "AQUAAAAAAAAAAAAAAAIBAwQIBgAFESIx/9oACAEBAAA/\
                 AGJU+qdXZddMTky624C64e2ck45h0IiXuXqq1r//2Q==",
            ))
            .unwrap()
    }

    fn insert_exif(
        jpeg: &[u8],
        tiff: &[u8],
    ) -> Vec<u8> {
        let mut bytes = jpeg[..2].to_vec();
        bytes.extend_from_slice(&[0xff, 0xe1]);
        bytes.extend_from_slice(&u16::try_from(8 + tiff.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(b"Exif\0\0");
        bytes.extend_from_slice(tiff);
        bytes.extend_from_slice(&jpeg[2..]);
        bytes
    }

    #[test]
    fn jpeg_exif_orientation_reorders_pixels_within_the_decoded_budget() {
        let jpeg = asymmetric_jpeg();
        let source = decode_jpeg(&jpeg).unwrap();
        let pixels = source.frames[0].pixels.as_chunks::<4>().0;
        assert_eq!((source.width, source.height), (3, 2));
        assert!(pixels.windows(2).all(|pair| pair[0][0] < pair[1][0]));

        for (orientation, dimensions, order) in [
            (1, (3, 2), [0, 1, 2, 3, 4, 5]),
            (2, (3, 2), [2, 1, 0, 5, 4, 3]),
            (3, (3, 2), [5, 4, 3, 2, 1, 0]),
            (4, (3, 2), [3, 4, 5, 0, 1, 2]),
            (5, (2, 3), [0, 3, 1, 4, 2, 5]),
            (6, (2, 3), [3, 0, 4, 1, 5, 2]),
            (7, (2, 3), [5, 2, 4, 1, 3, 0]),
            (8, (2, 3), [2, 5, 1, 4, 0, 3]),
        ] {
            let mut big = *b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\0\0\0\0\0\0\0";
            let mut little = *b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\0\0\0\0\0\0\0\0";
            big[19] = orientation;
            little[18] = orientation;
            let expected = order.map(|index| pixels[index]);
            #[cfg(feature = "terminal-graphics")]
            let cmd = kitty::ImageData {
                format: kitty::PixelFormat::Encoded,
                ..Default::default()
            };
            for tiff in [big, little] {
                let tagged = insert_exif(&jpeg, &tiff);
                assert!(decode_image_bounded(&tagged, 23).is_none());
                let core = decode_image_bounded(&tagged, 24).unwrap();
                let images = [core];
                #[cfg(feature = "terminal-graphics")]
                let images = {
                    let payload = BASE64.encode(&tagged);
                    let decode =
                        |budget| kitty::decode_payload_bounded(&cmd, payload.as_bytes(), budget);
                    assert!(decode(23).is_none());
                    let [core] = images;
                    [core, decode(24).unwrap()]
                };
                for image in images {
                    assert_eq!(
                        (image.width, image.height),
                        dimensions,
                        "EXIF {orientation}"
                    );
                    assert_eq!(
                        image.frames[0].pixels.as_chunks::<4>().0,
                        expected,
                        "EXIF {orientation}"
                    );
                }
            }
        }
    }

    #[test]
    fn jpeg_ignores_invalid_exif() {
        let jpeg = asymmetric_jpeg();
        let source = decode_jpeg(&jpeg).unwrap();
        let mut tiff = *b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x09\0\0\0\0\0\0";
        for invalid in [
            insert_exif(&jpeg, &tiff),
            insert_exif(&jpeg, &tiff[..19]),
            {
                tiff[19] = 6;
                tiff[18] = 1;
                insert_exif(&jpeg, &tiff)
            },
            {
                tiff[4..8].fill(255);
                insert_exif(&jpeg, &tiff)
            },
        ] {
            let image = decode_image(&invalid).unwrap();
            assert_eq!((image.width, image.height), (3, 2));
            assert_eq!(image.frames[0].pixels, source.frames[0].pixels);
        }
    }

    #[test]
    #[cfg(feature = "wallpaper")]
    fn wallpaper_playback_uses_jpeg_exif_orientation() {
        let jpeg = asymmetric_jpeg();
        let source = decode_jpeg(&jpeg).unwrap();
        let pixels = source.frames[0].pixels.as_chunks::<4>().0;
        let tiff = b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let tagged = insert_exif(&jpeg, tiff);
        let path =
            std::env::temp_dir().join(format!("term41-wallpaper-exif-{}.jpg", std::process::id()));
        std::fs::write(&path, tagged).unwrap();
        let mut playback = background::BackgroundPlayback::open(&path).unwrap();
        let frame = playback.first_frame();
        std::fs::remove_file(path).unwrap();

        let frame = frame.unwrap();
        assert_eq!((frame.width, frame.height), (2, 3));
        assert_eq!(
            frame.pixels.as_chunks::<4>().0,
            [3, 0, 4, 1, 5, 2].map(|index| pixels[index])
        );
    }

    #[test]
    fn png_normalizes_color_and_depth_without_premultiplying() {
        use png::BitDepth::*;
        use png::ColorType::*;

        for (color, depth, input, expected) in [
            (Grayscale, One, &[128][..], [255; 4]),
            (GrayscaleAlpha, Eight, &[91, 42], [91, 91, 91, 42]),
            (Rgb, Eight, &[10, 20, 30], [10, 20, 30, 255]),
            (Rgba, Sixteen, &[1, 2, 3, 4, 5, 6, 7, 8], [1, 3, 5, 7]),
        ] {
            let mut encoded = Vec::new();
            let mut encoder = png::Encoder::new(&mut encoded, 1, 1);
            encoder.set_color(color);
            encoder.set_depth(depth);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(input)
                .unwrap();
            let image = decode_png_bounded(&encoded, 4).unwrap();
            assert_eq!(image.frames[0].pixels, expected, "{color:?} {depth:?}");
        }
    }

    #[test]
    fn indexed_png_expands_palette_and_transparency() {
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 2, 1);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_palette(vec![12, 34, 56, 78, 90, 123]);
            encoder.set_trns(vec![0, 127]);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[0, 1])
                .unwrap();
        }
        assert!(decode_png_bounded(&encoded, 7).is_none());
        let image = decode_png_bounded(&encoded, 8).unwrap();
        assert_eq!(image.frames[0].pixels, [12, 34, 56, 0, 78, 90, 123, 127]);
    }

    fn frame(delay_ms: u64) -> Frame {
        Frame {
            pixels: Vec::new(),
            delay: Duration::from_millis(delay_ms),
        }
    }

    #[test]
    fn static_image_always_returns_first_frame() {
        let img = DecodedImage::single_frame(1, 1, vec![0, 0, 0, 255]);
        assert!(!img.is_animated());
        assert_eq!(img.frame_at(Duration::from_secs(1_000)), 0);
        assert_eq!(img.cycle_duration(), Duration::ZERO);
    }

    #[test]
    fn frame_at_picks_correct_frame_within_cycle() {
        let img = DecodedImage {
            width: 1,
            height: 1,
            frames: vec![frame(100), frame(200), frame(50)].into(),
            play_count: None,
        };
        // Cycle = 350ms. Frame boundaries at [0..100), [100..300), [300..350).
        assert_eq!(img.frame_at(Duration::from_millis(0)), 0);
        assert_eq!(img.frame_at(Duration::from_millis(99)), 0);
        assert_eq!(img.frame_at(Duration::from_millis(100)), 1);
        assert_eq!(img.frame_at(Duration::from_millis(299)), 1);
        assert_eq!(img.frame_at(Duration::from_millis(300)), 2);
        assert_eq!(img.frame_at(Duration::from_millis(349)), 2);
        assert_eq!(
            img.frame_timing(Duration::from_millis(100)),
            (1, Some(Duration::from_millis(200)))
        );
        assert_eq!(
            img.frame_timing(Duration::from_millis(349)),
            (2, Some(Duration::from_millis(1)))
        );
    }

    #[test]
    fn frame_at_wraps_around_for_long_elapsed() {
        let img = DecodedImage {
            width: 1,
            height: 1,
            frames: vec![frame(100), frame(100)].into(),
            play_count: None,
        };
        // Cycle = 200ms. Elapsed 450ms -> phase 50ms -> frame 0.
        assert_eq!(img.frame_at(Duration::from_millis(450)), 0);
        // Elapsed 550ms -> phase 150ms -> frame 1.
        assert_eq!(img.frame_at(Duration::from_millis(550)), 1);
    }

    #[test]
    fn zero_delay_cycle_collapses_to_first_frame() {
        let img = DecodedImage {
            width: 1,
            height: 1,
            frames: vec![frame(0), frame(0)].into(),
            play_count: None,
        };
        // Every frame having zero delay would divide-by-zero if we tried
        // modulo. `frame_at` has to be defensive and pick a stable frame.
        assert_eq!(img.frame_at(Duration::from_millis(5)), 0);
    }

    #[test]
    fn decode_image_accepts_jpeg() {
        let bytes = BASE64.decode(SMALL_JPEG_B64).expect("valid fixture");
        let img = decode_image(&bytes).expect("decode ok");
        assert_eq!((img.width, img.height), (15, 7));
        assert_eq!(img.frames[0].pixels.len(), 15 * 7 * 4);
    }
}

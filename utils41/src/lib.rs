#![deny(unsafe_code)]

//! Shared helpers for environment lookup, file access, bounded buffers, images,
//! and timing.

mod environment;
mod file_stamp;

#[cfg(feature = "regular-file")]
pub mod lua_scripts;
mod paths;
#[cfg(feature = "regular-file")]
pub mod regular_file;
#[cfg(feature = "worker-process")]
pub mod worker_process;

use std::ffi::OsStr;
use std::path::PathBuf;

pub use environment::lookup_env;
pub use environment::scrub_allocator_env;
#[cfg(any(unix, windows))]
pub use file_stamp::FileIdentity;
pub use file_stamp::FileStamp;
#[cfg(windows)]
pub use file_stamp::is_reparse_point;
#[cfg(feature = "palette")]
use palette::Srgb;
pub use paths::ShellKind;
pub use paths::default_shell_path;
pub use paths::detect_shell_kind;
pub use paths::ensure_private_dir;
pub use paths::home_directory;

/// Permissions granted to one script by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScriptPermissions {
    pub filesystem: bool,
    pub shell: bool,
    pub process_info: bool,
    pub resource_usage: bool,
}

/// Split an executable search path into directories.
///
/// On Windows, empty entries do not search the current directory. An explicit
/// `.` still does. On other platforms, empty entries retain their usual
/// meaning.
pub fn executable_search_dirs(path: &OsStr) -> impl Iterator<Item = PathBuf> + '_ {
    std::env::split_paths(path).filter(|dir| !cfg!(windows) || !dir.as_os_str().is_empty())
}

/// Append bytes with geometric growth capped at `max` and `isize::MAX`.
/// Return false and leave the buffer unchanged if the append exceeds either
/// limit or allocation fails.
pub fn append_bounded(
    buf: &mut Vec<u8>,
    chunk: &[u8],
    max: usize,
) -> bool {
    let max = max.min(isize::MAX as usize);
    let Some(required) = buf.len().checked_add(chunk.len()).filter(|&len| len <= max) else {
        return false;
    };
    if required > buf.capacity() {
        let target = buf.capacity().saturating_mul(2).max(required).min(max);
        if buf.try_reserve_exact(target - buf.len()).is_err() {
            return false;
        }
    }
    buf.extend_from_slice(chunk);
    true
}

/// Decode standard padded base64, allowing embedded ASCII whitespace.
#[cfg(feature = "base64")]
pub fn decode_base64_ignoring_whitespace(data: &[u8]) -> Option<Vec<u8>> {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    if !data.iter().any(u8::is_ascii_whitespace) {
        return STANDARD.decode(data).ok();
    }
    let filtered: Vec<u8> = data
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    STANDARD.decode(&filtered).ok()
}

/// Run one job and return whether it completed without unwinding.
pub fn run_isolated(f: impl FnOnce()) -> bool {
    use std::panic::AssertUnwindSafe;
    use std::panic::catch_unwind;

    let Err(payload) = catch_unwind(AssertUnwindSafe(f)) else {
        return true;
    };
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        // Dropping this payload could unwind again.
        std::mem::forget(payload);
    }
    false
}

/// Write straight RGBA8 pixels as a complete PNG.
#[cfg(feature = "png")]
pub fn encode_png_rgba(
    writer: impl std::io::Write,
    width: u32,
    height: u32,
    rgba: &[u8],
    compression: png::Compression,
) -> std::io::Result<()> {
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(compression);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(())
}

/// Decode the first PNG frame as straight RGBA8. Bound the full canvas
/// before allocating, even if the frame covers only part of it.
#[cfg(feature = "png")]
pub fn decode_png_rgba(
    data: &[u8],
    max_bytes: usize,
) -> Option<(u32, u32, Vec<u8>)> {
    try_decode_png_rgba(data, max_bytes).ok()
}

#[cfg(feature = "png")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PngDecodeError {
    InvalidData,
    BudgetExceeded,
}

/// Decode the first PNG frame, distinguishing the full canvas budget from
/// malformed image data.
#[cfg(feature = "png")]
pub fn try_decode_png_rgba(
    data: &[u8],
    max_bytes: usize,
) -> Result<(u32, u32, Vec<u8>), PngDecodeError> {
    use png::ColorType;
    use png::Transformations;

    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(
        Transformations::ALPHA | Transformations::EXPAND | Transformations::STRIP_16,
    );
    let header = decoder
        .read_header_info()
        .map_err(|_| PngDecodeError::InvalidData)?;
    let pixels = (header.width as usize)
        .checked_mul(header.height as usize)
        .ok_or(PngDecodeError::BudgetExceeded)?;
    if pixels > max_bytes / 4 {
        return Err(PngDecodeError::BudgetExceeded);
    }
    let mut reader = decoder
        .read_info()
        .map_err(|_| PngDecodeError::InvalidData)?;
    let mut buf = vec![
        0;
        reader
            .output_buffer_size()
            .ok_or(PngDecodeError::InvalidData)?
    ];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|_| PngDecodeError::InvalidData)?;
    buf.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        ColorType::Rgba => buf,
        ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        _ => return Err(PngDecodeError::InvalidData),
    };
    Ok((frame.width, frame.height, rgba))
}

/// Linear interpolation between two `f32` values.
pub fn lerp(
    start: f32,
    end: f32,
    t: f32,
) -> f32 {
    start + (end - start) * t
}

/// DEC hue places blue at 0 degrees and red at 120. HSL places red at 0.
#[cfg(feature = "palette")]
pub const DEC_HUE_OFFSET: f32 = 120.0;

/// Convert a DEC RGB percentage to the nearest byte. Clamp at 100 percent.
#[cfg(feature = "palette")]
pub fn dec_rgb_component(percent: u16) -> u8 {
    ((percent.min(100) * 255 + 50) / 100) as u8
}

/// Convert DEC hue, lightness and saturation to RGB. Wrap hue and clamp
/// percentages.
#[cfg(feature = "palette")]
pub fn dec_hls_to_rgb(
    hue: u16,
    lightness: u16,
    saturation: u16,
) -> Srgb<u8> {
    use palette::FromColor;
    use palette::Hsl;
    use palette::RgbHue;

    if saturation == 0 {
        let gray = dec_rgb_component(lightness);
        return Srgb::new(gray, gray, gray);
    }

    let hue = RgbHue::from_degrees(f32::from(hue % 360) - DEC_HUE_OFFSET);
    let hsl = Hsl::new(
        hue,
        f32::from(saturation.min(100)) / 100.0,
        f32::from(lightness.min(100)) / 100.0,
    );
    Srgb::<f32>::from_color(hsl).into_format()
}

#[cfg(feature = "palette")]
#[test]
fn dec_hls_grayscale_matches_dec_rgb_at_every_percentage() {
    for lightness in 0..=100 {
        let gray = dec_rgb_component(lightness);
        for hue in [0, 120, 240, 359, u16::MAX] {
            assert_eq!(
                dec_hls_to_rgb(hue, lightness, 0),
                Srgb::new(gray, gray, gray),
                "hue {hue}, lightness {lightness}"
            );
        }
    }
}

/// Linear interpolation between two `u8` values, with rounding and clamping.
pub fn lerp_u8(
    start: u8,
    end: u8,
    t: f32,
) -> u8 {
    lerp(start as f32, end as f32, t).round().clamp(0.0, 255.0) as u8
}

#[cfg(feature = "palette")]
pub fn blend_colors(
    a: Srgb<u8>,
    b: Srgb<u8>,
    t: f32,
) -> Srgb<u8> {
    Srgb::new(
        lerp_u8(a.red, b.red, t),
        lerp_u8(a.green, b.green, t),
        lerp_u8(a.blue, b.blue, t),
    )
}

/// Monotonic frame and protocol clock, also available in browsers.
#[cfg(feature = "web-time")]
pub use web_time::Instant;

#[test]
fn bounded_append_caps_growth_and_preserves_the_prefix_on_rejection() {
    let mut bytes = Vec::with_capacity(8);
    assert!(append_bounded(&mut bytes, b"12345678", 10));
    assert!(append_bounded(&mut bytes, b"90", 10));
    assert_eq!(bytes.capacity(), 10);
    assert!(!append_bounded(&mut bytes, b"!", 10));
    assert!(!append_bounded(&mut bytes, b"", 9));
    assert_eq!(bytes, b"1234567890");
}

#[test]
fn isolated_job_contains_a_panicking_payload_destructor() {
    struct PanicsOnDrop;

    impl Drop for PanicsOnDrop {
        fn drop(&mut self) {
            std::panic::panic_any(PanicsAgain);
        }
    }

    struct PanicsAgain;

    impl Drop for PanicsAgain {
        fn drop(&mut self) {
            panic!("dropping the second panic payload");
        }
    }

    assert!(!run_isolated(|| std::panic::panic_any(PanicsOnDrop)));
    assert!(run_isolated(|| {}));
}

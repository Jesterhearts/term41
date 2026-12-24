#![deny(unsafe_code)]

//! Shared helpers for executable lookup, file access, interpolation, PNG
//! decoding, and timing.

#[cfg(feature = "regular-file")]
pub mod lua_scripts;
mod paths;
#[cfg(feature = "regular-file")]
pub mod regular_file;

use std::ffi::OsStr;
use std::path::PathBuf;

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

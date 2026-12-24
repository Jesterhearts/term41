#[cfg(feature = "file-media")]
use std::fs::File;
#[cfg(feature = "file-media")]
use std::io::Read;
#[cfg(feature = "file-media")]
use std::io::Seek;
#[cfg(feature = "file-media")]
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;

use super::Compression;
use super::ImageData;
use super::PixelFormat;
use super::TransmissionMedium;
use crate::DecodeError;
use crate::DecodeError::BudgetExceeded;
use crate::DecodeError::InvalidData;
use crate::DecodedImage;
use crate::rgba_bytes;

/// Decode a base64 payload, optionally decompress, then interpret as pixels.
///
/// Returns `None` on any decoding failure (bad base64, corrupt PNG, wrong
/// dimensions, etc.). Compressed payloads must contain one complete zlib
/// stream. Compressed RGB and RGBA must match the declared pixel count.
pub fn decode_payload(
    format: &ImageData,
    raw_b64: &[u8],
) -> Option<DecodedImage> {
    decode_payload_bounded(format, raw_b64, usize::MAX)
}

/// Decode with a bound on inflated data and decoded RGBA bytes.
pub fn decode_payload_bounded(
    format: &ImageData,
    raw_b64: &[u8],
    max_bytes: usize,
) -> Option<DecodedImage> {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;

    let decoded = engine.decode(raw_b64).ok()?;

    decode_data(format, decoded, max_bytes, max_bytes).ok()
}

/// Bound the encoded payload, inflated file data, and retained pixels
/// independently.
pub fn decode_payload_with_limits(
    format: &ImageData,
    raw_b64: &[u8],
    payload_limit: usize,
    decoded_limit: usize,
) -> Option<DecodedImage> {
    try_decode_payload_with_limits(format, raw_b64, payload_limit, decoded_limit).ok()
}

/// Decode an inline transfer, preserving failures of the decoded pixel budget.
pub fn try_decode_payload_with_limits(
    format: &ImageData,
    raw_b64: &[u8],
    payload_limit: usize,
    decoded_limit: usize,
) -> Result<DecodedImage, DecodeError> {
    use base64::Engine;
    if raw_b64.len() > payload_limit {
        return Err(InvalidData);
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw_b64)
        .map_err(|_| InvalidData)?;
    decode_data(format, bytes, payload_limit, decoded_limit)
}

pub fn file_payload_path(raw_b64: &[u8]) -> Option<PathBuf> {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;

    // A file request needs only a path, not the full inline payload budget.
    if raw_b64.len() > 4 * 4096usize.div_ceil(3) {
        return None;
    }
    let path_bytes = engine.decode(raw_b64).ok()?;
    let path_str = std::str::from_utf8(&path_bytes).ok()?;
    Some(PathBuf::from(path_str))
}

/// Resolve the path that will be used and shown in the approval dialog.
pub fn resolve_file_payload_path(
    path: &Path,
    delete: bool,
) -> Option<PathBuf> {
    // Ordinary file transfers never grant permission to unlink a name.
    (!delete && path.is_absolute()).then(|| path.to_owned())
}

#[cfg(feature = "file-media")]
pub fn decode_file_payload_from_path(
    format: &ImageData,
    path: &Path,
    delete: bool,
    max_bytes: usize,
) -> Option<DecodedImage> {
    decode_file_payload_with_limits(format, path, delete, max_bytes, max_bytes)
}

#[cfg(feature = "file-media")]
pub fn decode_file_payload_with_limits(
    format: &ImageData,
    path: &Path,
    delete: bool,
    payload_limit: usize,
    decoded_limit: usize,
) -> Option<DecodedImage> {
    try_decode_file_payload_with_limits(format, path, delete, payload_limit, decoded_limit).ok()
}

/// Decode a file transfer, preserving failures of the decoded pixel budget.
#[cfg(feature = "file-media")]
pub fn try_decode_file_payload_with_limits(
    format: &ImageData,
    path: &Path,
    delete: bool,
    payload_limit: usize,
    decoded_limit: usize,
) -> Result<DecodedImage, DecodeError> {
    // Raw transfers declare their pixel size before we open the file.
    if matches!(format.format, PixelFormat::Rgb | PixelFormat::Rgba) {
        raw_rgba_bytes(format, decoded_limit)?;
    }
    let file_limit =
        if format.format == PixelFormat::Encoded || format.compression == Compression::Zlib {
            payload_limit
        } else {
            payload_limit.min(decoded_limit)
        };
    if format.medium.is_temporary() {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if delete {
            #[cfg(any(target_os = "macos", windows))]
            if format.medium == TransmissionMedium::SharedMemory {
                let name = temporary_media_path(TransmissionMedium::SharedMemory, path)
                    .ok_or(InvalidData)?;
                let size = format.file_size as usize;
                // Windows mappings are page-rounded. Only raw formats
                // have an exact implicit size.
                #[cfg(windows)]
                let size = match (size, format.compression, format.format) {
                    (0, Compression::None, PixelFormat::Rgb) => {
                        raw_rgba_bytes(format, decoded_limit)? / 4 * 3
                    }
                    (0, Compression::None, PixelFormat::Rgba) => {
                        raw_rgba_bytes(format, decoded_limit)?
                    }
                    _ => size,
                };
                let name = name.to_str().ok_or(InvalidData)?;
                let start = format.file_offset as usize;
                #[cfg(windows)]
                let bytes =
                    media_io41::snapshot(name, start, size, file_limit).ok_or(InvalidData)?;
                #[cfg(target_os = "macos")]
                let (bytes, cleanup) =
                    media_io41::snapshot_with_cleanup(name, start, size, file_limit)
                        .ok_or(InvalidData)?;
                let image = decode_data(format, bytes, payload_limit, decoded_limit)?;
                #[cfg(target_os = "macos")]
                cleanup.unlink().ok_or(InvalidData)?;
                return Ok(image);
            }
            return consume_media(path, format, file_limit, payload_limit, decoded_limit);
        }
        return Err(InvalidData);
    }
    let path = resolve_file_payload_path(path, delete).ok_or(InvalidData)?;
    let file_data = read_file_payload(&path, format, file_limit).ok_or(InvalidData)?;

    decode_data(format, file_data, payload_limit, decoded_limit)
}

#[cfg(unix)]
#[cfg(feature = "file-media")]
fn read_file_payload(
    path: &Path,
    format: &ImageData,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    use rustix::fs::OFlags;
    use rustix::fs::{
        self,
    };

    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    let file = open_regular_kitty_file(fs::CWD, path, flags)?;
    read_ranged_file(&mut File::from(file), format, max_bytes)
}

#[cfg(target_os = "linux")]
#[cfg(feature = "file-media")]
fn open_regular_kitty_file(
    parent: impl rustix::fd::AsFd,
    path: &Path,
    flags: rustix::fs::OFlags,
) -> Option<rustix::fd::OwnedFd> {
    use rustix::fd::AsRawFd;
    use rustix::fs::FileType;
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::{
        self,
    };

    // O_PATH inspects the inode without opening a potentially special file
    // for I/O. Reopen that same inode, even if the path changes in between.
    let flags_for_path = OFlags::PATH | OFlags::CLOEXEC | (flags & OFlags::NOFOLLOW);
    let metadata = fs::openat(parent, path, flags_for_path, Mode::empty()).ok()?;
    let stat = fs::fstat(&metadata).ok()?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return None;
    }
    fs::open(
        format!("/proc/self/fd/{}", metadata.as_raw_fd()),
        flags - OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
#[cfg(feature = "file-media")]
fn open_regular_kitty_file(
    parent: impl rustix::fd::AsFd,
    path: &Path,
    flags: rustix::fs::OFlags,
) -> Option<rustix::fd::OwnedFd> {
    use rustix::fs::AtFlags;
    use rustix::fs::FileType;
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::{
        self,
    };

    let stat_flags = if flags.contains(OFlags::NOFOLLOW) {
        AtFlags::SYMLINK_NOFOLLOW
    } else {
        AtFlags::empty()
    };
    let before = fs::statat(&parent, path, stat_flags).ok()?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile {
        return None;
    }
    let file = fs::openat(parent, path, flags, Mode::empty()).ok()?;
    let after = fs::fstat(&file).ok()?;
    (before.st_dev == after.st_dev && before.st_ino == after.st_ino).then_some(file)
}

#[cfg(not(unix))]
#[cfg(feature = "file-media")]
fn read_file_payload(
    path: &Path,
    format: &ImageData,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    read_ranged_file(&mut File::open(path).ok()?, format, max_bytes)
}

pub const TEMPORARY_FILE_TRANSMISSION_SUPPORTED: bool = cfg!(all(
    any(target_os = "linux", target_os = "macos", windows),
    feature = "file-media"
));

fn temporary_file_path(input: &Path) -> Option<PathBuf> {
    let name = input.file_name()?.to_str()?;
    if !name.contains("tty-graphics-protocol") || name.contains('\0') {
        return None;
    }
    #[cfg(windows)]
    {
        // Exclude alternate streams and DOS device names, including names
        // with a suffix that Windows strips during device lookup.
        let stem = name.split('.').next()?.trim_end().to_ascii_uppercase();
        if name.contains(':')
            || name.ends_with([' ', '.'])
            || matches!(
                stem.as_str(),
                "NUL" | "CON" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
            )
            || stem.starts_with("COM")
            || stem.starts_with("LPT")
        {
            return None;
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        let temp = std::env::temp_dir();
        if temp.is_absolute() && input.parent()? == temp {
            return Some(temp.join(name));
        }
    }
    #[cfg(unix)]
    if input.parent()? == Path::new("/tmp") {
        return Some(Path::new("/tmp").join(name));
    }
    None
}

/// Resolve a single name without filesystem access. Never treat a POSIX
/// shared memory name as an arbitrary host path.
pub fn temporary_media_path(
    medium: TransmissionMedium,
    input: &Path,
) -> Option<PathBuf> {
    let raw = input.to_str()?;
    let name = match medium {
        TransmissionMedium::TemporaryFile => return temporary_file_path(input),
        TransmissionMedium::SharedMemory => raw.strip_prefix('/').unwrap_or(raw),
        _ => return None,
    };
    if matches!(name, "" | "." | "..") || name.contains(['/', '\\', '\0']) {
        return None;
    }
    #[cfg(target_os = "linux")]
    return Some(Path::new("/dev/shm").join(name));
    #[cfg(not(target_os = "linux"))]
    Some(input.to_owned())
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "file-media"))]
fn consume_media(
    path: &Path,
    format: &ImageData,
    file_limit: usize,
    payload_limit: usize,
    decoded_limit: usize,
) -> Result<DecodedImage, DecodeError> {
    use rustix::fs::AtFlags;
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::{
        self,
    };
    let name = path.file_name().ok_or(InvalidData)?;
    let input = if format.medium == TransmissionMedium::SharedMemory {
        Path::new(name)
    } else {
        path
    };
    let resolved = temporary_media_path(format.medium, input).ok_or(InvalidData)?;
    if resolved.as_os_str() != path.as_os_str() {
        return Err(InvalidData);
    }
    let flags = OFlags::CLOEXEC | OFlags::NOFOLLOW;
    #[cfg(target_os = "linux")]
    let directory = flags | OFlags::DIRECTORY | OFlags::PATH;
    // /tmp is a system symlink on macOS. Pin the trusted root, then
    // prohibit symlinks for the client-supplied leaf.
    #[cfg(target_os = "macos")]
    let directory = OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::RDONLY;
    let dir = fs::open(
        resolved.parent().ok_or(InvalidData)?,
        directory,
        Mode::empty(),
    )
    .map_err(|_| InvalidData)?;
    let file = open_regular_kitty_file(
        &dir,
        Path::new(name),
        flags | OFlags::RDONLY | OFlags::NONBLOCK,
    )
    .ok_or(InvalidData)?;
    let before = fs::fstat(&file).map_err(|_| InvalidData)?;
    if before.st_uid != rustix::process::geteuid().as_raw() || before.st_nlink != 1 {
        return Err(InvalidData);
    }
    // Keep the descriptor alive until cleanup so its inode cannot be reused.
    let mut file = File::from(file);
    let bytes = read_ranged_file(&mut file, format, file_limit).ok_or(InvalidData)?;
    let image = decode_data(format, bytes, payload_limit, decoded_limit)?;
    let after = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| InvalidData)?;
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino) || after.st_nlink != 1 {
        return Err(InvalidData);
    }
    fs::unlinkat(&dir, name, AtFlags::empty()).map_err(|_| InvalidData)?;
    Ok(image)
}

#[cfg(all(windows, feature = "file-media"))]
fn consume_media(
    path: &Path,
    format: &ImageData,
    file_limit: usize,
    payload_limit: usize,
    decoded_limit: usize,
) -> Result<DecodedImage, DecodeError> {
    let path = temporary_file_path(path).ok_or(InvalidData)?;
    let mut file = media_io41::open_temporary(&path).ok_or(InvalidData)?;
    let bytes = read_ranged_file(&mut file, format, file_limit).ok_or(InvalidData)?;
    let image = decode_data(format, bytes, payload_limit, decoded_limit)?;
    media_io41::delete_on_close(file).ok_or(InvalidData)?;
    Ok(image)
}

fn raw_rgba_bytes(
    format: &ImageData,
    decoded_limit: usize,
) -> Result<usize, DecodeError> {
    let bytes = rgba_bytes(format.pixel_width, format.pixel_height).ok_or(BudgetExceeded)?;
    if bytes == 0 {
        return Err(InvalidData);
    }
    if bytes > decoded_limit {
        return Err(BudgetExceeded);
    }
    Ok(bytes)
}

fn decode_data(
    format: &ImageData,
    data: Vec<u8>,
    payload_limit: usize,
    decoded_limit: usize,
) -> Result<DecodedImage, DecodeError> {
    if format.compression == Compression::Unsupported {
        return Err(InvalidData);
    }
    let inflate_limit = match format.format {
        PixelFormat::Encoded => payload_limit,
        PixelFormat::Rgb | PixelFormat::Rgba => {
            let rgba = raw_rgba_bytes(format, decoded_limit)?;
            if format.format == PixelFormat::Rgb {
                rgba / 4 * 3
            } else {
                rgba
            }
        }
        _ => return Err(InvalidData),
    };
    let pixels = if format.compression == Compression::Zlib {
        inflate(&data, inflate_limit).ok_or(InvalidData)?
    } else {
        // Uncompressed file ranges can include padding after the last pixel.
        if format.format != PixelFormat::Encoded && data.len() > decoded_limit {
            return Err(InvalidData);
        }
        data
    };

    match format.format {
        PixelFormat::Encoded => {
            let kind = infer::get(&pixels).ok_or(InvalidData)?;
            crate::try_decode_png_or_jpeg_bounded(&pixels, kind.mime_type(), decoded_limit)
        }
        PixelFormat::Rgb => {
            decode_rgb(&pixels, format.pixel_width, format.pixel_height).ok_or(InvalidData)
        }
        PixelFormat::Rgba => {
            decode_rgba(pixels, format.pixel_width, format.pixel_height).ok_or(InvalidData)
        }
        _ => Err(InvalidData),
    }
}

fn inflate(
    data: &[u8],
    limit: usize,
) -> Option<Vec<u8>> {
    use flate2::Decompress;
    use flate2::FlushDecompress;
    use flate2::Status;

    let mut decoder = Decompress::new(true);
    let mut output = Vec::new();
    loop {
        let consumed = decoder.total_in() as usize;
        let written = output.len();
        let input = &data[consumed..];
        let status = if written == limit {
            // Check the trailer without growing a full image buffer.
            decoder.decompress(input, &mut [0], FlushDecompress::None)
        } else {
            if written == output.capacity() {
                let growth = written.max(8192).min(limit - written);
                output.try_reserve_exact(growth).ok()?;
            }
            decoder.decompress_vec(input, &mut output, FlushDecompress::None)
        }
        .ok()?;
        if decoder.total_out() > limit as u64 {
            return None;
        }
        // Only StreamEnd confirms that the decoder verified the checksum.
        if status == Status::StreamEnd {
            return (decoder.total_in() == data.len() as u64).then_some(output);
        }
        if decoder.total_in() == consumed as u64 && output.len() == written {
            return None;
        }
    }
}

#[cfg(feature = "file-media")]
fn read_ranged_file(
    file: &mut File,
    format: &ImageData,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }

    let data_len = metadata.len();
    let start = format.file_offset as u64;
    if start > data_len {
        return None;
    }

    let requested_len = if format.file_size == 0 {
        data_len - start
    } else {
        u64::from(format.file_size)
    };
    if requested_len > data_len - start || requested_len > max_bytes as u64 {
        return None;
    }

    file.seek(SeekFrom::Start(start)).ok()?;
    let mut data = Vec::with_capacity(requested_len as usize);
    file.take(requested_len).read_to_end(&mut data).ok()?;
    (data.len() == requested_len as usize).then_some(data)
}

fn decode_rgb(
    data: &[u8],
    width: u32,
    height: u32,
) -> Option<DecodedImage> {
    let rgba_size = rgba_bytes(width, height)?;
    let expected = rgba_size / 4 * 3;
    if width == 0 || height == 0 || data.len() < expected {
        return None;
    }

    let rgba = crate::expand_rgb_to_rgba(&data[..expected]);

    Some(DecodedImage::single_frame(width, height, rgba))
}

fn decode_rgba(
    mut data: Vec<u8>,
    width: u32,
    height: u32,
) -> Option<DecodedImage> {
    let expected = rgba_bytes(width, height)?;
    if width == 0 || height == 0 || data.len() < expected {
        return None;
    }

    data.truncate(expected);
    // The storage budget counts pixel bytes, so do not retain excess capacity.
    data.shrink_to_fit();
    Some(DecodedImage::single_frame(width, height, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kitty::parse_command;

    fn parse_image_data(control: &[u8]) -> ImageData {
        parse_command(control).action.unwrap().image_data().unwrap()
    }

    #[test]
    fn temporary_media_rejects_traversal_and_ordinary_file_names() {
        for name in ["", "/", "..", "/../data", "/a/b", "a\\b", "test\0file"] {
            assert!(
                temporary_media_path(TransmissionMedium::SharedMemory, Path::new(name)).is_none()
            );
        }
        for name in [
            "/tmp/image",
            "/tmp/../tty-graphics-protocol-data",
            "tty-graphics-protocol-data",
        ] {
            assert!(
                temporary_media_path(TransmissionMedium::TemporaryFile, Path::new(name)).is_none()
            );
        }
    }

    #[cfg(all(
        feature = "file-media",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    #[test]
    fn temporary_image_is_removed_only_after_a_successful_decode() {
        use std::io::Write;
        #[cfg(target_os = "linux")]
        let root = PathBuf::from("/tmp");
        #[cfg(not(target_os = "linux"))]
        let root = std::env::temp_dir();
        let path = root.join(format!("tty-graphics-protocol-test-{}", std::process::id()));
        File::create_new(&path)
            .unwrap()
            .write_all(&[0, 12, 34, 56, 255])
            .unwrap();
        let cmd = parse_image_data(b"t=t,f=32,s=1,v=1,O=1,S=4");
        assert!(decode_file_payload_from_path(&cmd, &path, false, 4).is_none());
        assert!(decode_file_payload_from_path(&cmd, &path, true, 3).is_none());
        let oversized = parse_image_data(b"t=t,f=32,s=1,v=1,O=1,S=5");
        assert!(decode_file_payload_from_path(&oversized, &path, true, 8).is_none());
        for header in [
            "t=t,f=32,s=1bad,v=1",
            "t=t,f=32,s=1,v=1bad",
            "t=t,f=32bad,s=1,v=1",
            "t=t,f=32,s=1,v=1, s=1",
            "t=t,f=32,s=1,v=1,v",
            "t=t,f=32,s=4294967296,s=1,v=1",
            "t=t,f=24,f=32,s=1,v=1",
        ] {
            let cmd = parse_command(format!("{header},O=1,S=4").as_bytes());
            assert!(cmd.action.is_err(), "{header}");
            let image = cmd
                .action
                .ok()
                .and_then(|action| action.image_data())
                .and_then(|data| decode_file_payload_from_path(&data, &path, true, 4));
            assert!(image.is_none(), "{header}");
            assert_eq!(std::fs::read(&path).unwrap(), [0, 12, 34, 56, 255]);
        }
        #[cfg(unix)]
        {
            let link = path.with_extension("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(decode_file_payload_from_path(&cmd, &link, true, 4).is_none());
            std::fs::remove_file(&link).unwrap();
            std::fs::hard_link(&path, &link).unwrap();
            assert!(decode_file_payload_from_path(&cmd, &link, true, 4).is_none());
            std::fs::remove_file(link).unwrap();
        }
        let image = decode_file_payload_from_path(&cmd, &path, true, 4).unwrap();
        assert_eq!(image.frames[0].pixels, [12, 34, 56, 255]);
        assert!(!path.exists());
    }

    #[cfg(all(
        feature = "file-media",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    #[test]
    fn malformed_compression_preserves_a_decodable_temporary_file() {
        use std::io::Write;

        #[cfg(target_os = "linux")]
        let root = PathBuf::from("/tmp");
        #[cfg(not(target_os = "linux"))]
        let root = std::env::temp_dir();
        let path = root.join(format!(
            "tty-graphics-protocol-compressed-{}",
            std::process::id()
        ));
        let pixels = [12, 34, 56, 255];
        let compressed = compress(&pixels);
        File::create_new(&path)
            .unwrap()
            .write_all(&compressed)
            .unwrap();
        let limit = compressed.len();
        for field in ["o=zjunk", "o=z,o=z", "o=z,o", " o=z", "o=", "o=x"] {
            let cmd = parse_command(format!("t=t,f=32,s=1,v=1,{field}").as_bytes());
            assert!(cmd.action.is_err(), "{field}");
            let image = cmd
                .action
                .ok()
                .and_then(|action| action.image_data())
                .and_then(|data| decode_file_payload_from_path(&data, &path, true, limit));
            assert!(image.is_none(), "{field}");
            assert_eq!(std::fs::read(&path).unwrap(), compressed, "{field}");
        }
        let cmd = parse_image_data(b"t=t,f=32,s=1,v=1,o=z");
        let image = decode_file_payload_from_path(&cmd, &path, true, limit).unwrap();
        assert_eq!(image.frames[0].pixels, pixels);
        assert!(!path.exists());
    }

    #[cfg(all(target_os = "macos", feature = "file-media"))]
    #[test]
    fn posix_shared_memory_is_removed_only_after_a_successful_decode() {
        use rustix::shm;

        let name = format!("/term41-image-{}", std::process::id());
        let path = Path::new(&name);
        let fd = shm::open(
            &name,
            shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
            shm::Mode::RUSR | shm::Mode::WUSR,
        )
        .unwrap();
        rustix::fs::ftruncate(&fd, 16384).unwrap();
        let invalid = parse_image_data(b"t=s,f=100,S=4");
        assert!(decode_file_payload_from_path(&invalid, path, true, 4).is_none());
        let cmd = parse_image_data(b"t=s,f=32,s=1,v=1,S=4");
        let image = decode_file_payload_from_path(&cmd, path, true, 4);
        let name_remaining = shm::open(&name, shm::OFlags::RDONLY, shm::Mode::empty()).is_ok();
        let _ = shm::unlink(&name);
        assert_eq!(image.unwrap().frames[0].pixels, [0; 4]);
        assert!(!name_remaining);
    }

    #[cfg(windows)]
    #[test]
    fn temporary_media_rejects_windows_devices_streams_and_ambiguous_names() {
        let root = std::env::temp_dir();
        for name in [
            "NUL.tty-graphics-protocol",
            "com1.tty-graphics-protocol",
            "image:tty-graphics-protocol",
            "tty-graphics-protocol.",
            "tty-graphics-protocol ",
        ] {
            assert!(
                temporary_media_path(TransmissionMedium::TemporaryFile, &root.join(name)).is_none()
            );
        }
    }

    #[cfg(all(unix, feature = "file-media"))]
    #[test]
    fn refuses_nested_temporary_file_transfers_and_preserves_the_file() {
        let timestamp = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("term41-image-{}-{timestamp}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let cmd = parse_image_data(b"t=t,f=32,s=1,v=1");
        let marked_dir = dir.join("tty-graphics-protocol-dir");
        std::fs::create_dir(&marked_dir).unwrap();
        for path in [
            dir.join("tty-graphics-protocol-test"),
            marked_dir.join("pixel"),
        ] {
            std::fs::write(&path, [12, 34, 56, 255]).unwrap();
            assert!(decode_file_payload_from_path(&cmd, &path, true, 4).is_none());
            assert!(decode_file_payload_from_path(&cmd, &path, false, 4).is_none());
            let file_cmd = parse_image_data(b"t=f,f=32,s=1,v=1");
            let image = decode_file_payload_from_path(&file_cmd, &path, false, 4).unwrap();
            assert_eq!(image.frames[0].pixels, [12, 34, 56, 255]);
            assert_eq!(std::fs::read(&path).unwrap(), [12, 34, 56, 255]);
            std::fs::remove_file(path).unwrap();
        }
        assert!(resolve_file_payload_path(&dir.join("pixel"), true).is_none());
        std::fs::remove_dir(marked_dir).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    fn compress(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;

        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn compressed_raw_pixels_must_match_the_declared_size() {
        for (header, size) in [(b"f=24,s=1,v=1,o=z", 3), (b"f=32,s=1,v=1,o=z", 4)] {
            let cmd = parse_image_data(header);
            let decode = |bytes: &[u8]| decode_data(&cmd, compress(bytes), 1024, 1024);
            assert!(matches!(decode(&[0; 5][..size - 1]), Err(InvalidData)));
            assert!(matches!(decode(&[0; 5][..size + 1]), Err(InvalidData)));
            let image = decode(&[1, 2, 3, 255][..size]).unwrap();
            assert_eq!(image.frames[0].pixels, [1, 2, 3, 255]);
        }
    }

    #[test]
    fn inflation_requires_one_complete_stream_with_a_valid_checksum() {
        let pixels = vec![42; 32768];
        let mut stream = compress(&pixels);
        assert_eq!(inflate(&stream, pixels.len()).unwrap(), pixels);
        assert!(inflate(&stream, pixels.len() - 1).is_none());
        assert!(inflate(&stream[..stream.len() - 1], pixels.len()).is_none());
        stream.push(0);
        assert!(inflate(&stream, pixels.len()).is_none());
        stream.pop();
        *stream.last_mut().unwrap() ^= 1;
        assert!(inflate(&stream, pixels.len()).is_none());
    }

    #[test]
    fn rgba_reuses_exact_buffers_and_discards_uncompressed_padding() {
        let cmd = parse_image_data(b"f=32,s=1,v=1");
        let pixels = vec![1, 2, 3, 4];
        let buffer = pixels.as_ptr();
        let image = decode_data(&cmd, pixels, 4, 4).unwrap();
        assert_eq!(image.frames[0].pixels.as_ptr(), buffer);
        let padded = decode_data(&cmd, vec![1, 2, 3, 4, 5], 5, 5).unwrap();
        assert_eq!(padded.frames[0].pixels, [1, 2, 3, 4]);
    }

    #[test]
    fn bounded_decode_rejects_expansion_and_dimension_overflow() {
        use base64::Engine;
        let payload = base64::engine::general_purpose::STANDARD.encode(compress(&[0; 1024]));
        let compressed = parse_image_data(b"a=f,f=32,s=1,v=1,o=z");
        assert!(decode_payload_bounded(&compressed, payload.as_bytes(), 16).is_none());

        let huge = parse_image_data(b"a=f,f=32,s=4294967295,v=4294967295");
        assert!(decode_payload_bounded(&huge, b"AAAAAA==", usize::MAX).is_none());
        let cmd = parse_image_data(b"a=f,f=32,s=1,v=1");
        assert!(decode_payload_bounded(&cmd, b"AAAAAA==", 4).is_some());
        assert!(decode_payload_bounded(&cmd, b"AAAAAA==", 3).is_none());
    }

    #[test]
    fn bounded_png_decode_checks_canvas_size_before_pixel_allocation() {
        use base64::Engine;

        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 32, 32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[0; 4096])
                .unwrap();
        }
        assert!(png.len() < 1024);
        let payload = base64::engine::general_purpose::STANDARD.encode(png);
        let cmd = parse_image_data(b"a=f,f=100");
        assert!(decode_payload_bounded(&cmd, payload.as_bytes(), 1024).is_none());
        assert!(decode_payload_bounded(&cmd, payload.as_bytes(), 4096).is_some());
    }

    #[test]
    fn a_png_can_use_the_entire_rgba_budget() {
        use base64::Engine;
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[1, 2, 3, 255])
            .unwrap();
        let compressed = parse_image_data(b"a=t,f=100,o=z");
        let compressed_png = compress(&png);
        let image = decode_data(&compressed, compressed_png.clone(), png.len(), 4).unwrap();
        assert_eq!(image.frames[0].pixels, [1, 2, 3, 255]);
        assert!(matches!(
            decode_data(&compressed, compressed_png.clone(), png.len() - 1, 4),
            Err(InvalidData)
        ));
        assert!(matches!(
            decode_data(&compressed, compressed_png, png.len(), 3),
            Err(BudgetExceeded)
        ));
        let payload = base64::engine::general_purpose::STANDARD.encode(png);
        let cmd = parse_image_data(b"a=t,f=100");
        assert_eq!(
            decode_payload_with_limits(&cmd, payload.as_bytes(), payload.len(), 4)
                .unwrap()
                .frames[0]
                .pixels,
            [1, 2, 3, 255]
        );
        assert!(decode_payload_with_limits(&cmd, payload.as_bytes(), payload.len(), 3).is_none());
        assert!(
            decode_payload_with_limits(&cmd, payload.as_bytes(), payload.len() - 1, 4).is_none()
        );
    }

    #[test]
    fn decode_rgba_pixels() {
        use base64::Engine;
        let engine = base64::engine::general_purpose::STANDARD;

        let pixels: Vec<u8> = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
        ];
        let b64 = engine.encode(&pixels);

        let cmd = ImageData {
            format: PixelFormat::Rgba,
            pixel_width: 2,
            pixel_height: 1,
            ..Default::default()
        };
        let image = decode_payload(&cmd, b64.as_bytes()).unwrap();
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 1);
        assert_eq!(image.frames[0].pixels, pixels);
    }

    #[test]
    fn decode_rgb_pixels() {
        use base64::Engine;
        let engine = base64::engine::general_purpose::STANDARD;

        let rgb: Vec<u8> = vec![255, 0, 0, 0, 255, 0];
        let b64 = engine.encode(&rgb);

        let cmd = ImageData {
            format: PixelFormat::Rgb,
            pixel_width: 2,
            pixel_height: 1,
            ..Default::default()
        };
        let image = decode_payload(&cmd, b64.as_bytes()).unwrap();
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 1);
        assert_eq!(image.frames[0].pixels, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn decode_png_format_accepts_jpeg_payload() {
        use base64::Engine;
        let engine = base64::engine::general_purpose::STANDARD;

        let jpeg = engine
            .decode(crate::SMALL_JPEG_B64)
            .expect("valid JPEG fixture");
        let b64 = engine.encode(jpeg);

        let cmd = ImageData {
            format: PixelFormat::Encoded,
            ..Default::default()
        };
        let image = decode_payload(&cmd, b64.as_bytes()).unwrap();
        assert_eq!((image.width, image.height), (15, 7));
        assert_eq!(image.frames[0].pixels.len(), 15 * 7 * 4);
    }
}

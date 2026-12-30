//! MIME transfers use the same deadline and process isolation as text.

#[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
use std::io::Read;
use std::sync::Arc;

use arboard::Clipboard as ArboardClipboard;

use super::native::arboard_error;
use super::native::native_get;
use super::native::native_set;
use crate::ClipboardError;
use crate::ClipboardKind;
#[cfg(target_os = "linux")]
use crate::linux::DisplayEnv;
use crate::mime::Formats;
use crate::mime::Operation;
use crate::mime::{
    self,
};

const PNG: &str = "image/png";
const HTML: &str = "text/html";

// Only MIME names can cross the protocol boundary. Native targets such as
// DELETE can cause side effects even when requested as a read.
fn transferable(name: &str) -> bool {
    mime::valid_name(name)
        && name.split_once('/').is_some_and(|(kind, subtype)| {
            !kind.is_empty()
                && kind.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-')
                && !subtype.is_empty()
        })
}

#[cfg(any(windows, test))]
mod dib;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod extended;
#[cfg(target_os = "macos")]
mod pasteboard;
#[cfg(target_os = "linux")]
mod x11_selection;

#[cfg(target_os = "linux")]
pub(super) use extended::shutdown as shutdown_extended;

#[cfg(target_os = "linux")]
const ENCODED_IMAGE_TOTAL_BUDGET: std::time::Duration = std::time::Duration::from_millis(700);
#[cfg(target_os = "linux")]
const ENCODED_IMAGE_TARGET_BUDGET: std::time::Duration = std::time::Duration::from_millis(350);

// Design note (Linux encoded images): Linux routes `READ_ENCODED_IMAGE`
// through the same in-process Wayland (`wl-clipboard-rs`, gated by the
// `wayland-data-control` feature) and X11 (`x11_selection`) backends used by
// `native_formats` and `arboard`, rather than shelling out to `wl-paste` or
// `xclip`. This gives cross-platform parity with macOS and Windows and removes
// the separate `wl-paste`/`xclip` subprocess manager and helper thread. As
// accepted tradeoffs matching all other `clip41` operations:
// - Builds that disable `wayland-data-control` disable Wayland clipboard access
//   across text, MIME, and images and fall back to X11/XWayland when `DISPLAY`
//   is set.
// - Deadline isolation against stalled display servers and stripping an
//   inherited `WAYLAND_SOCKET` rely on `configure_platform_worker` (which
//   `term41` configures at startup); unconfigured direct mode shares the same
//   blocking and `WAYLAND_SOCKET` behavior as `open_native` and
//   `native_formats`.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn encoded_image() -> Result<Vec<u8>, ClipboardError> {
    #[cfg(target_os = "linux")]
    {
        let deadline = std::time::Instant::now() + ENCODED_IMAGE_TOTAL_BUDGET;
        #[cfg(feature = "wayland-data-control")]
        if let Some(result) = wayland_encoded_image(deadline) {
            return result;
        }
        x11_encoded_image(deadline)
    }
    #[cfg(any(target_os = "macos", windows))]
    image_targets(&extended::offered())
        .filter_map(|name| {
            extended::read(name, crate::MAX_CLIPBOARD_IMAGE_BYTES)
                .ok()
                .flatten()
        })
        .find(|bytes| is_encoded_image(bytes))
        .ok_or(ClipboardError::ContentNotAvailable)
}

#[cfg(target_os = "linux")]
fn x11_encoded_image(deadline: std::time::Instant) -> Result<Vec<u8>, ClipboardError> {
    if !DisplayEnv::current().has_x11() {
        return Err(ClipboardError::ContentNotAvailable);
    }
    x11_selection::read_encoded_image(
        &["image/gif", "image/png"],
        crate::MAX_CLIPBOARD_IMAGE_BYTES,
        deadline,
        ENCODED_IMAGE_TARGET_BUDGET,
        is_encoded_image,
    )
    .ok_or(ClipboardError::ContentNotAvailable)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn encoded_image() -> Result<Vec<u8>, ClipboardError> {
    Err(ClipboardError::NotSupported)
}

#[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
fn read_bounded_pipe(
    mut pipe: impl Read + std::os::fd::AsFd,
    max_bytes: usize,
    deadline: std::time::Instant,
) -> Option<Vec<u8>> {
    use std::io::ErrorKind;
    use std::time::Instant;

    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::event::Timespec;
    use rustix::event::poll;
    use rustix::fs::OFlags;
    use rustix::fs::fcntl_getfl;
    use rustix::fs::fcntl_setfl;

    let flags = fcntl_getfl(&pipe).ok()?;
    fcntl_setfl(&pipe, flags | OFlags::NONBLOCK).ok()?;
    let mut bytes = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match pipe.read(&mut buf) {
            Ok(0) => return Some(bytes),
            Ok(len) => {
                if len > max_bytes.saturating_sub(bytes.len()) {
                    return None;
                }
                bytes.extend_from_slice(&buf[..len]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let ts = Timespec {
                    tv_sec: remaining.as_secs() as i64,
                    tv_nsec: remaining.subsec_nanos().into(),
                };
                match poll(&mut [PollFd::new(&pipe, PollFlags::IN)], Some(&ts)) {
                    Ok(0) => return None,
                    Ok(_) => continue,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return None,
                }
            }
            Err(_) => return None,
        }
    }
}

#[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
fn wayland_encoded_image(deadline: std::time::Instant) -> Option<Result<Vec<u8>, ClipboardError>> {
    use std::time::Instant;

    use wl_clipboard_rs::paste;

    let display = DisplayEnv::current();
    if !display.has_wayland() || display.has_inherited_wayland_socket() {
        return None;
    }
    let selection = paste::ClipboardType::Regular;
    let seat = paste::Seat::Unspecified;
    let offered = match paste::get_mime_types_ordered(selection, seat) {
        Ok(names) => names,
        Err(paste::Error::ClipboardEmpty) => return Some(Err(ClipboardError::ContentNotAvailable)),
        Err(_) => return None,
    };
    let targets: Vec<_> = image_targets(&offered).collect();
    for (index, name) in targets.iter().enumerate() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let target_deadline = if index + 1 == targets.len() {
            deadline
        } else {
            deadline.min(now + ENCODED_IMAGE_TARGET_BUDGET)
        };
        let pipe = match paste::get_contents(selection, seat, paste::MimeType::Specific(name)) {
            Ok((pipe, _)) => pipe,
            Err(paste::Error::NoMimeType | paste::Error::ClipboardEmpty) => continue,
            Err(_) => return Some(Err(ClipboardError::ConversionFailed)),
        };
        if let Some(bytes) =
            read_bounded_pipe(pipe, crate::MAX_CLIPBOARD_IMAGE_BYTES, target_deadline)
            && is_encoded_image(&bytes)
        {
            return Some(Ok(bytes));
        }
    }
    Some(Err(ClipboardError::ContentNotAvailable))
}

#[cfg(any(
    all(target_os = "linux", feature = "wayland-data-control"),
    target_os = "macos",
    windows,
    test
))]
fn image_targets(offered: &[String]) -> impl Iterator<Item = &str> {
    // A static preview often accompanies a GIF. Try the original first.
    [
        "image/gif",
        "com.compuserve.gif",
        "GIF",
        "image/png",
        "public.png",
        "PNG",
    ]
    .into_iter()
    .filter_map(|alias| offered.iter().find(|name| name.eq_ignore_ascii_case(alias)))
    .map(String::as_str)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
fn is_encoded_image(bytes: &[u8]) -> bool {
    bytes.len() <= crate::MAX_CLIPBOARD_IMAGE_BYTES
        && [b"GIF89a".as_slice(), b"GIF87a", b"\x89PNG\r\n\x1a\n"]
            .iter()
            .any(|signature| bytes.starts_with(signature))
}

#[test]
fn native_images_prefer_animation_and_skip_unavailable_targets() {
    for (gif, png) in [("GIF", "PNG"), ("com.compuserve.gif", "public.png")] {
        let offered = [png.into(), gif.into()];
        assert_eq!(image_targets(&offered).collect::<Vec<_>>(), [gif, png]);
        assert!(is_encoded_image(b"\x89PNG\r\n\x1a\n"));
        assert!(is_encoded_image(b"GIF89a"));
        assert!(is_encoded_image(b"GIF87a"));
        assert!(!is_encoded_image(b"image/png"));
    }
}

// Format discovery can run before read approval. Never fetch clipboard
// contents just to determine which formats are available.
fn native_names(kind: ClipboardKind) -> Formats {
    #[cfg(target_os = "linux")]
    if kind == ClipboardKind::Primary
        && DisplayEnv::current().has_x11()
        && let Some(targets) = x11_selection::read_targets(kind)
    {
        return x11_names(targets.iter().map(String::as_str));
    }
    let _ = kind;
    mime::list(std::iter::once(mime::TEXT.into()))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn collect_mime_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut available = Vec::new();
    for name in names.filter(|name| transferable(name)) {
        if !available.contains(&name) {
            available.push(name);
            if available.len() == mime::MAX_TYPES {
                break;
            }
        }
    }
    available
}

#[cfg(target_os = "linux")]
fn x11_names<'a>(targets: impl Iterator<Item = &'a str>) -> Formats {
    let names = collect_mime_names(
        targets.map(|name| mime::normalize_native_name(name, mime::NativeAliases::X11)),
    );
    mime::list(names.into_iter().map(String::from))
}

fn encode_png(
    image: arboard::ImageData<'_>,
    budget: usize,
) -> Result<Vec<u8>, ClipboardError> {
    let width = u32::try_from(image.width).map_err(|_| ClipboardError::ConversionFailed)?;
    let height = u32::try_from(image.height).map_err(|_| ClipboardError::ConversionFailed)?;
    if image.bytes.len() > crate::MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(ClipboardError::TooLarge);
    }
    let mut data = Vec::new();
    utils41::encode_png_rgba(
        &mut data,
        width,
        height,
        &image.bytes,
        png::Compression::Fast,
    )
    .map_err(|_| ClipboardError::ConversionFailed)?;
    if data.len() > budget {
        return Err(ClipboardError::ConversionFailed);
    }
    Ok(data)
}

fn decode_png(bytes: &[u8]) -> Result<arboard::ImageData<'static>, ClipboardError> {
    let (width, height, rgba) = utils41::decode_png_rgba(bytes, crate::MAX_CLIPBOARD_IMAGE_BYTES)
        .ok_or(ClipboardError::ConversionFailed)?;
    Ok(arboard::ImageData {
        width: width as usize,
        height: height as usize,
        bytes: rgba.into(),
    })
}

pub(super) fn read_target(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<arboard::Get<'_>, ClipboardError> {
    if kind == ClipboardKind::Primary {
        #[cfg(target_os = "linux")]
        {
            use arboard::GetExtLinux;
            return Ok(cb.get().clipboard(arboard::LinuxClipboardKind::Primary));
        }
        #[cfg(not(target_os = "linux"))]
        return Err(ClipboardError::NotSupported);
    }
    Ok(cb.get())
}

pub(crate) fn native_image(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<arboard::ImageData<'static>, ClipboardError> {
    #[cfg(target_os = "macos")]
    {
        let _ = cb;
        if kind != ClipboardKind::Clipboard {
            return Err(ClipboardError::NotSupported);
        }
        pasteboard::image()
    }
    #[cfg(not(target_os = "macos"))]
    read_target(cb, kind)?.image().map_err(arboard_error)
}

pub(super) fn write_target(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<arboard::Set<'_>, ClipboardError> {
    if kind == ClipboardKind::Primary {
        #[cfg(target_os = "linux")]
        {
            use arboard::SetExtLinux;
            return Ok(cb.set().clipboard(arboard::LinuxClipboardKind::Primary));
        }
        #[cfg(not(target_os = "linux"))]
        return Err(ClipboardError::NotSupported);
    }
    Ok(cb.set())
}

enum NativeWrite<'a> {
    Text(&'a str),
    Html(&'a str, Option<&'a str>),
    Image(arboard::ImageData<'static>),
}

fn native_write(parts: &[(String, Arc<[u8]>)]) -> Result<NativeWrite<'_>, ClipboardError> {
    let utf8 = |data| std::str::from_utf8(data).map_err(|_| ClipboardError::ConversionFailed);
    // Arboard can offer HTML with plain text, or an image. A second write
    // would replace the first, so reject any combination it cannot offer
    // together.
    match parts {
        [(name, data)] if mime::is_text(name) => Ok(NativeWrite::Text(utf8(data)?)),
        [(name, data)] if name == HTML => Ok(NativeWrite::Html(utf8(data)?, None)),
        [(name, data)] if name == PNG => Ok(NativeWrite::Image(decode_png(data)?)),
        [(first, first_data), (second, second_data)] => {
            let (html, text) = if first == HTML && mime::is_text(second) {
                (first_data, second_data)
            } else if second == HTML && mime::is_text(first) {
                (second_data, first_data)
            } else {
                return Err(ClipboardError::NotSupported);
            };
            Ok(NativeWrite::Html(utf8(html)?, Some(utf8(text)?)))
        }
        _ => Err(ClipboardError::NotSupported),
    }
}

pub(crate) fn native_formats(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
    op: Operation,
) -> Result<Formats, ClipboardError> {
    #[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
    {
        let display = DisplayEnv::current();
        if display.has_wayland()
            && !display.has_inherited_wayland_socket()
            && let Some(result) = wayland(kind, &op)
        {
            return result;
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if kind == ClipboardKind::Clipboard
        && let Some(result) = extended::transfer(&op)
    {
        return result;
    }
    match op {
        Operation::List => Ok(native_names(kind)),
        Operation::Read(names) => {
            let mut remaining = mime::MAX_BYTES;
            let mut parts = Formats::new();
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            let offered = if kind == ClipboardKind::Clipboard
                && names
                    .iter()
                    .any(|n| !mime::is_text(n) && !matches!(n.as_str(), HTML | PNG))
            {
                extended::offered()
            } else {
                Vec::new()
            };
            for name in names {
                let result = if mime::is_text(&name) {
                    native_get(cb, kind).map(String::into_bytes)
                } else if name == HTML {
                    read_target(cb, kind)
                        .and_then(|get| get.html().map_err(arboard_error))
                        .map(String::into_bytes)
                } else if name == PNG {
                    native_image(cb, kind).and_then(|image| encode_png(image, remaining))
                } else if transferable(&name) {
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if kind == ClipboardKind::Clipboard {
                        if !offered.contains(&name) {
                            continue;
                        }
                        let Some(bytes) = extended::read(&name, remaining)? else {
                            continue;
                        };
                        remaining -= bytes.len();
                        parts.push((name, bytes.into()));
                        continue;
                    }
                    #[cfg(target_os = "linux")]
                    if let Some(bytes) = x11_selection::read_target(kind, &name, remaining)? {
                        Ok(bytes)
                    } else {
                        continue;
                    }
                    #[cfg(not(target_os = "linux"))]
                    continue;
                } else {
                    continue;
                };
                let bytes = match result {
                    Err(ClipboardError::NotSupported)
                        if kind == ClipboardKind::Primary && mime::is_text(&name) =>
                    {
                        // The application worker owns the local primary
                        // selection.
                        return Err(ClipboardError::NotSupported);
                    }
                    Err(ClipboardError::ContentNotAvailable | ClipboardError::NotSupported) => {
                        continue;
                    }
                    result => result?,
                };
                remaining = remaining
                    .checked_sub(bytes.len())
                    .ok_or(ClipboardError::ConversionFailed)?;
                parts.push((name, bytes.into()));
            }
            Ok(parts)
        }
        Operation::Write(parts) => {
            match native_write(&parts)? {
                NativeWrite::Text(text) => native_set(cb, kind, text)?,
                NativeWrite::Html(html, text) => write_target(cb, kind)?
                    .html(html, text)
                    .map_err(arboard_error)?,
                NativeWrite::Image(image) => write_target(cb, kind)?
                    .image(image)
                    .map_err(arboard_error)?,
            }
            Ok(vec![])
        }
    }
}

#[test]
fn native_write_rejects_formats_it_cannot_offer_together() {
    let text = (mime::TEXT.into(), Arc::from(b"text".as_slice()));
    let html = (HTML.into(), Arc::from(b"<b>text</b>".as_slice()));
    let png = encode_png(
        arboard::ImageData {
            width: 1,
            height: 1,
            bytes: [1, 2, 3, 4].as_slice().into(),
        },
        mime::MAX_BYTES,
    )
    .unwrap();
    let png = (PNG.into(), Arc::from(png));
    let custom = ("application/test".into(), Arc::from([0, 255]));
    for extra in [png.clone(), custom.clone()] {
        assert!(matches!(
            native_write(&[text.clone(), extra.clone()]),
            Err(ClipboardError::NotSupported)
        ));
        assert!(matches!(
            native_write(&[html.clone(), text.clone(), extra]),
            Err(ClipboardError::NotSupported)
        ));
    }
    assert!(matches!(
        native_write(&[png.clone(), custom]),
        Err(ClipboardError::NotSupported)
    ));
    assert!(matches!(native_write(&[png]), Ok(NativeWrite::Image(_))));
    for parts in [[html.clone(), text.clone()], [text, html]] {
        assert!(matches!(
            native_write(&parts),
            Ok(NativeWrite::Html("<b>text</b>", Some("text")))
        ));
    }
}

#[test]
fn native_png_preserves_transparency_and_enforces_the_transfer_budget() {
    let pixels = [1, 2, 3, 4, 5, 6, 7, 255];
    let image = arboard::ImageData {
        width: 2,
        height: 1,
        bytes: pixels.as_slice().into(),
    };
    let data = encode_png(image.clone(), mime::MAX_BYTES).unwrap();
    let decoded = decode_png(&data).unwrap();
    assert_eq!((decoded.width, decoded.height), (2, 1));
    assert_eq!(decoded.bytes.as_ref(), pixels);
    assert!(encode_png(image, data.len() - 1).is_err());
    assert!(decode_png(b"invalid").is_err());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an isolated Xvfb display with TERM41_TEST_X11 set"]
fn mixed_x11_selection_round_trip() {
    assert!(std::env::var_os("TERM41_TEST_X11").is_some());
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty()));
    let mut cb = super::native::open_native().unwrap();
    let kind = ClipboardKind::Clipboard;
    let parts: Formats = vec![
        (mime::TEXT.into(), b"text".as_slice().into()),
        (HTML.into(), b"<b>text</b>".as_slice().into()),
        ("application/test".into(), [0, 255].as_slice().into()),
    ];
    native_formats(&mut cb, kind, Operation::Write(parts.clone())).unwrap();
    let names = native_formats(&mut cb, kind, Operation::List).unwrap();
    let offered = std::str::from_utf8(&names[0].1).unwrap();
    for (name, _) in &parts {
        assert!(
            offered.split_ascii_whitespace().any(|s| s == name),
            "{offered}"
        );
    }
    let requested = parts.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(
        native_formats(&mut cb, kind, Operation::Read(requested)).unwrap(),
        parts
    );
    assert_eq!(
        extended::read("application/unavailable", mime::MAX_BYTES).unwrap(),
        None
    );
    let large = vec![
        (mime::TEXT.into(), b"fallback".as_slice().into()),
        ("application/test".into(), vec![42; 512 * 1024].into()),
    ];
    if extended::fits_selection(&large) {
        native_formats(&mut cb, kind, Operation::Write(large.clone())).unwrap();
        assert_eq!(native_get(&mut cb, kind).unwrap(), "fallback");
        assert_eq!(
            extended::read("application/test", mime::MAX_BYTES)
                .unwrap()
                .unwrap(),
            large[1].1.as_ref()
        );
    } else {
        assert!(matches!(
            native_formats(&mut cb, kind, Operation::Write(large)),
            Err(ClipboardError::NotSupported)
        ));
        assert_eq!(native_get(&mut cb, kind).unwrap(), "text");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn x11_lists_only_readable_targets() {
    let names = x11_names(
        "TARGETS\nUTF8_STRING\ntext/plain\ntext/html\nimage/png\nDELETE\napplication/json"
            .split_ascii_whitespace(),
    );
    assert_eq!(
        names[0].1.as_ref(),
        b"text/plain text/html image/png application/json"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn x11_stops_scanning_after_collecting_the_supported_target_limit() {
    let targets: Vec<_> = (0..4000)
        .map(|index| format!("application/x-{index}"))
        .collect();
    let mut scanned = 0;
    let names = x11_names(
        ["TARGETS", "UTF8_STRING", "TEXT"]
            .into_iter()
            .chain(targets.iter().map(String::as_str))
            .inspect(|_| scanned += 1),
    );

    let expected = std::iter::once(mime::TEXT)
        .chain(targets.iter().map(String::as_str).take(mime::MAX_TYPES - 1))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(names[0].1.as_ref(), expected.as_bytes());
    assert_eq!(scanned, mime::MAX_TYPES + 2);
}

#[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
fn wayland(
    kind: ClipboardKind,
    op: &Operation,
) -> Option<Result<Formats, ClipboardError>> {
    use wl_clipboard_rs::copy;
    use wl_clipboard_rs::paste;
    let selection = match kind {
        ClipboardKind::Clipboard => paste::ClipboardType::Regular,
        ClipboardKind::Primary => paste::ClipboardType::Primary,
    };
    // Some desktops expose a Wayland socket but no data-control protocol.
    // Leave their existing arboard fallback available.
    let seat = paste::Seat::Unspecified;
    let offered = match paste::get_mime_types_ordered(selection, seat) {
        Ok(names) => names,
        Err(paste::Error::ClipboardEmpty) => vec![],
        Err(_) => return None,
    };
    Some(match op {
        Operation::List => Ok(wayland_names(&offered)),
        Operation::Write(parts) => {
            let sources = parts
                .iter()
                .map(|(name, data)| copy::MimeSource {
                    mime_type: copy::MimeType::Specific(name.clone()),
                    source: copy::Source::Bytes(data.to_vec().into_boxed_slice()),
                })
                .collect();
            let mut options = copy::Options::new();
            // The library otherwise offers the first text/* entry as plain
            // text, even when it contains HTML or an unrelated document.
            options.omit_additional_text_mime_types(true);
            if kind == ClipboardKind::Primary {
                options.clipboard(copy::ClipboardType::Primary);
            }
            options
                .copy_multi(sources)
                .map(|()| vec![])
                .map_err(|_| ClipboardError::ConversionFailed)
        }
        Operation::Read(names) => {
            let mut remaining = mime::MAX_BYTES;
            let mut parts = Formats::new();
            for name in names {
                let Some(selected) = select_format(&offered, name) else {
                    continue;
                };
                let requested = paste::MimeType::Specific(selected);
                let pipe = match paste::get_contents(selection, seat, requested) {
                    Ok((pipe, _)) => pipe,
                    Err(paste::Error::NoMimeType | paste::Error::ClipboardEmpty) => continue,
                    Err(_) => return Some(Err(ClipboardError::ConversionFailed)),
                };
                let mut data = Vec::new();
                if pipe
                    .take(remaining as u64 + 1)
                    .read_to_end(&mut data)
                    .is_err()
                    || data.len() > remaining
                {
                    return Some(Err(ClipboardError::ConversionFailed));
                }
                remaining -= data.len();
                parts.push((name.clone(), data.into()));
            }
            Ok(parts)
        }
    })
}

#[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
fn wayland_names(offered: &[String]) -> Formats {
    let names = collect_mime_names(
        offered
            .iter()
            .map(|name| mime::normalize_native_name(name, mime::NativeAliases::Wayland)),
    );
    mime::list(names.into_iter().map(String::from))
}

#[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
fn select_format<'a>(
    offered: &'a [String],
    requested: &str,
) -> Option<&'a str> {
    let exact = offered.iter().find(|name| *name == requested);
    exact
        .or_else(|| {
            if !mime::is_text(requested) {
                return None;
            }
            offered.iter().find(|name| {
                mime::is_text(mime::normalize_native_name(
                    name,
                    mime::NativeAliases::Wayland,
                ))
            })
        })
        .map(String::as_str)
}

#[cfg(all(test, target_os = "linux", feature = "wayland-data-control"))]
#[test]
fn wayland_utf8_string_is_readable_in_text_and_mixed_paste() {
    use mime::PasteScope;
    let mut offered = ["UTF8_STRING", "application/test"]
        .map(String::from)
        .to_vec();
    let listed = wayland_names(&offered);
    let names = std::str::from_utf8(&listed[0].1).unwrap();
    assert_eq!(names, "text/plain application/test");

    let text = (mime::TEXT, "UTF8_STRING");
    let custom = ("application/test", "application/test");
    for (scope, expected) in [
        (PasteScope::Text, &[text][..]),
        (PasteScope::All, &[text, custom]),
    ] {
        let requests: Vec<_> = mime::snapshot_formats(names.split_ascii_whitespace(), |n| n, scope)
            .map(|name| (name, select_format(&offered, name).unwrap()))
            .collect();
        assert_eq!(requests, expected);
    }

    offered.extend([mime::TEXT, "UTF8_STRING", "application/test"].map(String::from));
    assert_eq!(wayland_names(&offered), listed);
}

#[cfg(all(test, target_os = "linux", feature = "wayland-data-control"))]
#[test]
fn rich_text_does_not_stand_in_for_plain_text() {
    let mut names = vec!["text/html".into()];
    assert_eq!(select_format(&names, mime::TEXT), None);
    names.push(mime::UTF8.into());
    assert_eq!(select_format(&names, mime::TEXT), Some(mime::UTF8));
    assert_eq!(select_format(&names, "text/html"), Some("text/html"));
}

#[cfg(all(test, target_os = "linux", feature = "wayland-data-control"))]
#[test]
fn bounded_pipe_read_enforces_size_and_timeout_limits() {
    use std::io::Write;
    use std::time::Duration;
    use std::time::Instant;

    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"GIF89a").unwrap();
    drop(writer);
    assert_eq!(
        read_bounded_pipe(reader, 6, Instant::now() + Duration::from_secs(1)).as_deref(),
        Some(b"GIF89a".as_slice())
    );

    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"too-long").unwrap();
    drop(writer);
    assert_eq!(
        read_bounded_pipe(reader, 4, Instant::now() + Duration::from_secs(1)),
        None
    );

    let (reader, _stalled_writer) = std::io::pipe().unwrap();
    let started = Instant::now();
    assert_eq!(
        read_bounded_pipe(reader, 64, started + Duration::from_millis(40)),
        None
    );
    assert!(started.elapsed() < Duration::from_millis(500));

    // Already-expired deadline rejects even a readable pipe.
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"ready").unwrap();
    drop(writer);
    assert_eq!(read_bounded_pipe(reader, 64, Instant::now()), None);
}

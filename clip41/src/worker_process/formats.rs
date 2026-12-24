//! MIME transfers use the same deadline and process isolation as text.

use super::*;
#[cfg(target_os = "linux")]
use crate::subprocess::RawClipboardRead;
#[cfg(target_os = "linux")]
use crate::subprocess::bounded_clipboard_output;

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

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn encoded_image() -> Result<Vec<u8>, Error> {
    #[cfg(target_os = "macos")]
    let read = pasteboard::read;
    #[cfg(windows)]
    let read = extended::read;
    original_image(&extended::offered(), read).ok_or(Error::ContentNotAvailable)
}

#[cfg(any(target_os = "macos", windows, test))]
fn original_image(
    offered: &[String],
    read: impl Fn(&str) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    // A static preview often accompanies a GIF. Prefer the original even
    // when the owner lists its preview first.
    for alias in [
        "image/gif",
        "com.compuserve.gif",
        "GIF",
        "image/png",
        "public.png",
        "PNG",
    ] {
        if let Some(name) = offered.iter().find(|name| name.eq_ignore_ascii_case(alias))
            && let Some(bytes) = read(name)
            && bytes.len() <= crate::MAX_CLIPBOARD_IMAGE_BYTES
            && (bytes.starts_with(b"GIF89a")
                || bytes.starts_with(b"GIF87a")
                || bytes.starts_with(b"\x89PNG\r\n\x1a\n"))
        {
            return Some(bytes);
        }
    }
    None
}

#[test]
fn native_images_prefer_animation_and_skip_unavailable_targets() {
    for (gif, png) in [("GIF", "PNG"), ("com.compuserve.gif", "public.png")] {
        let offered = [png.into(), gif.into()];
        let preview = b"\x89PNG\r\n\x1a\n";
        let original = b"GIF89a";
        assert_eq!(
            original_image(&offered, |name| Some(if name == gif {
                original.to_vec()
            } else {
                preview.to_vec()
            }))
            .unwrap(),
            original
        );
        assert_eq!(
            original_image(&offered, |name| (name == png).then(|| preview.to_vec())).unwrap(),
            preview
        );
    }
}

// Format discovery can run before read approval. Never fetch clipboard
// contents just to determine which formats are available.
fn native_names(kind: ClipboardKind) -> Formats {
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_some() {
        let selection = if kind == ClipboardKind::Primary {
            "primary"
        } else {
            "clipboard"
        };
        if let RawClipboardRead::Bytes(bytes) =
            bounded_clipboard_output(Command::new("xclip").args([
                "-selection",
                selection,
                "-t",
                "TARGETS",
                "-o",
            ]))
            && let Ok(targets) = std::str::from_utf8(&bytes)
        {
            return x11_names(targets.split_ascii_whitespace());
        }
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
    let names = collect_mime_names(targets.map(|target| match target {
        "UTF8_STRING" | "STRING" | "TEXT" | mime::TEXT | mime::UTF8 => mime::TEXT,
        _ => target,
    }));
    mime::list(names.into_iter().map(String::from))
}

fn encode_png(
    image: arboard::ImageData<'_>,
    budget: usize,
) -> Result<Vec<u8>, Error> {
    let width = u32::try_from(image.width).map_err(|_| Error::ConversionFailure)?;
    let height = u32::try_from(image.height).map_err(|_| Error::ConversionFailure)?;
    if image.bytes.len() > crate::MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(image_too_large());
    }
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder
        .write_header()
        .map_err(|_| Error::ConversionFailure)?;
    writer
        .write_image_data(&image.bytes)
        .map_err(|_| Error::ConversionFailure)?;
    writer.finish().map_err(|_| Error::ConversionFailure)?;
    if data.len() > budget {
        return Err(Error::ConversionFailure);
    }
    Ok(data)
}

fn decode_png(bytes: &[u8]) -> Result<arboard::ImageData<'static>, Error> {
    let (width, height, rgba) = utils41::decode_png_rgba(bytes, crate::MAX_CLIPBOARD_IMAGE_BYTES)
        .ok_or(Error::ConversionFailure)?;
    Ok(arboard::ImageData {
        width: width as usize,
        height: height as usize,
        bytes: rgba.into(),
    })
}

pub(crate) fn native_get(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<arboard::Get<'_>, Error> {
    if kind == ClipboardKind::Primary {
        #[cfg(target_os = "linux")]
        {
            use arboard::GetExtLinux;
            return Ok(cb.get().clipboard(arboard::LinuxClipboardKind::Primary));
        }
        #[cfg(not(target_os = "linux"))]
        return Err(Error::ClipboardNotSupported);
    }
    Ok(cb.get())
}

pub(crate) fn native_image(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<arboard::ImageData<'static>, Error> {
    #[cfg(target_os = "macos")]
    {
        let _ = cb;
        if kind != ClipboardKind::Clipboard {
            return Err(Error::ClipboardNotSupported);
        }
        pasteboard::image()
    }
    #[cfg(not(target_os = "macos"))]
    native_get(cb, kind)?.image()
}

pub(crate) fn native_set(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
) -> Result<arboard::Set<'_>, Error> {
    if kind == ClipboardKind::Primary {
        #[cfg(target_os = "linux")]
        {
            use arboard::SetExtLinux;
            return Ok(cb.set().clipboard(arboard::LinuxClipboardKind::Primary));
        }
        #[cfg(not(target_os = "linux"))]
        return Err(Error::ClipboardNotSupported);
    }
    Ok(cb.set())
}

enum NativeWrite<'a> {
    Text(&'a str),
    Html(&'a str, Option<&'a str>),
    Image(arboard::ImageData<'static>),
}

fn native_write(parts: &[(String, Arc<[u8]>)]) -> Result<NativeWrite<'_>, Error> {
    let utf8 = |data| std::str::from_utf8(data).map_err(|_| Error::ConversionFailure);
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
                return Err(Error::ClipboardNotSupported);
            };
            Ok(NativeWrite::Html(utf8(html)?, Some(utf8(text)?)))
        }
        _ => Err(Error::ClipboardNotSupported),
    }
}

impl ProcessClipboard {
    pub(crate) fn formats(
        &mut self,
        kind: ClipboardKind,
        operation: Operation,
        deadline: Instant,
    ) -> Result<Formats, Error> {
        let mut request = vec![FORMATS, encode_selection(kind)];
        match operation {
            Operation::List => request.push(0),
            Operation::Read(names) => {
                request.push(1);
                for name in names {
                    request.extend(name.as_bytes());
                    request.push(0);
                }
            }
            Operation::Write(parts) => {
                request.push(2);
                encode(&parts, &mut request);
            }
        }
        let response = self.exchange_before(request, deadline)?;
        decode(&response.payload)
    }
}

pub(super) fn encode(
    parts: &Formats,
    bytes: &mut Vec<u8>,
) {
    for (name, data) in parts {
        bytes.extend(name.as_bytes());
        bytes.push(0);
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
    }
}

fn decode(mut bytes: &[u8]) -> Result<Formats, Error> {
    let mut remaining = mime::MAX_BYTES;
    let mut parts = Formats::new();
    while !bytes.is_empty() {
        let end = bytes
            .iter()
            .position(|b| *b == 0)
            .ok_or(Error::ConversionFailure)?;
        let name = std::str::from_utf8(&bytes[..end]).map_err(|_| Error::ConversionFailure)?;
        if parts.len() >= mime::MAX_TYPES || (name != "." && !mime::valid_name(name)) {
            return Err(Error::ConversionFailure);
        }
        let (length, rest) = bytes[end + 1..]
            .split_first_chunk::<4>()
            .ok_or(Error::ConversionFailure)?;
        let len = u32::from_le_bytes(*length) as usize;
        remaining = remaining.checked_sub(len).ok_or(Error::ConversionFailure)?;
        let (data, tail) = rest.split_at_checked(len).ok_or(Error::ConversionFailure)?;
        parts.push((name.into(), Arc::from(data)));
        bytes = tail;
    }
    Ok(parts)
}

pub(super) fn decode_operation(
    action: u8,
    bytes: &[u8],
) -> Result<Operation, Error> {
    let op = match action {
        0 if bytes.is_empty() => Operation::List,
        1 if bytes.len() <= mime::MAX_TYPES * 257 => Operation::Read(
            std::str::from_utf8(bytes)
                .map_err(|_| Error::ConversionFailure)?
                .split_terminator('\0')
                .map(String::from)
                .collect(),
        ),
        2 => Operation::Write(decode(bytes)?),
        _ => return Err(Error::ConversionFailure),
    };
    op.valid().then_some(op).ok_or(Error::ConversionFailure)
}

pub(crate) fn native_formats(
    cb: &mut ArboardClipboard,
    kind: ClipboardKind,
    op: Operation,
) -> Result<Formats, Error> {
    #[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && let Some(result) = wayland(kind, &op)
    {
        return result;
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
                    native_get(cb, kind)
                        .and_then(arboard::Get::text)
                        .map(String::into_bytes)
                } else if name == HTML {
                    native_get(cb, kind)
                        .and_then(arboard::Get::html)
                        .map(String::into_bytes)
                } else if name == PNG {
                    native_image(cb, kind).and_then(|image| encode_png(image, remaining))
                } else if transferable(&name) {
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if kind == ClipboardKind::Clipboard {
                        if !offered.contains(&name) {
                            continue;
                        }
                        let Some(bytes) = extended::read(&name) else {
                            continue;
                        };
                        remaining = remaining
                            .checked_sub(bytes.len())
                            .ok_or(Error::ConversionFailure)?;
                        parts.push((name, bytes.into()));
                        continue;
                    }
                    #[cfg(target_os = "linux")]
                    if let RawClipboardRead::Bytes(bytes) =
                        bounded_clipboard_output(Command::new("xclip").args([
                            "-selection",
                            "primary",
                            "-t",
                            &name,
                            "-o",
                        ]))
                    {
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
                    Err(Error::ClipboardNotSupported)
                        if kind == ClipboardKind::Primary && mime::is_text(&name) =>
                    {
                        // The application worker owns the local primary
                        // selection.
                        return Err(Error::ClipboardNotSupported);
                    }
                    Err(Error::ContentNotAvailable | Error::ClipboardNotSupported) => continue,
                    result => result?,
                };
                remaining = remaining
                    .checked_sub(bytes.len())
                    .ok_or(Error::ConversionFailure)?;
                parts.push((name, bytes.into()));
            }
            Ok(parts)
        }
        Operation::Write(parts) => {
            match native_write(&parts)? {
                NativeWrite::Text(text) => native_set(cb, kind)?.text(text)?,
                NativeWrite::Html(html, text) => native_set(cb, kind)?.html(html, text)?,
                NativeWrite::Image(image) => native_set(cb, kind)?.image(image)?,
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
            Err(Error::ClipboardNotSupported)
        ));
        assert!(matches!(
            native_write(&[html.clone(), text.clone(), extra]),
            Err(Error::ClipboardNotSupported)
        ));
    }
    assert!(matches!(
        native_write(&[png.clone(), custom]),
        Err(Error::ClipboardNotSupported)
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
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    let mut cb = ArboardClipboard::new().unwrap();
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
    assert!(extended::read("application/unavailable").is_none());
    let large = vec![
        (mime::TEXT.into(), b"fallback".as_slice().into()),
        ("application/test".into(), vec![42; 512 * 1024].into()),
    ];
    if extended::fits_selection(&large) {
        native_formats(&mut cb, kind, Operation::Write(large.clone())).unwrap();
        assert_eq!(
            native_get(&mut cb, kind).unwrap().text().unwrap(),
            "fallback"
        );
        assert_eq!(
            extended::read("application/test").unwrap(),
            large[1].1.as_ref()
        );
    } else {
        assert!(matches!(
            native_formats(&mut cb, kind, Operation::Write(large)),
            Err(Error::ClipboardNotSupported)
        ));
        assert_eq!(native_get(&mut cb, kind).unwrap().text().unwrap(), "text");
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
) -> Option<Result<Formats, Error>> {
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
                .map_err(|_| Error::ConversionFailure)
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
                    Err(_) => return Some(Err(Error::ConversionFailure)),
                };
                let mut data = Vec::new();
                if pipe
                    .take(remaining as u64 + 1)
                    .read_to_end(&mut data)
                    .is_err()
                    || data.len() > remaining
                {
                    return Some(Err(Error::ConversionFailure));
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
    let names = collect_mime_names(offered.iter().map(|name| match name.as_str() {
        "UTF8_STRING" => mime::TEXT,
        name => name,
    }));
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
            offered
                .iter()
                .find(|name| mime::is_text(name) || *name == "UTF8_STRING")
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

#[test]
fn frames_preserve_binary_data_and_reject_incomplete_writes() {
    let parts = vec![
        ("image/png".into(), Arc::from([0, 255, 0])),
        ("text/plain".into(), Arc::from(*b"hi")),
    ];
    let mut bytes = vec![];
    encode(&parts, &mut bytes);
    assert_eq!(
        decode_operation(2, &bytes).unwrap(),
        Operation::Write(parts)
    );
    bytes.pop();
    assert!(decode_operation(2, &bytes).is_err());
}

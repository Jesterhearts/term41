//! MIME transfers use the same deadline and process isolation as text.

use super::*;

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
        decode(&response[1..])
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
    match op {
        Operation::List => Ok(mime::list(std::iter::once(mime::TEXT.into()))),
        Operation::Read(names) => {
            let mut remaining = mime::MAX_BYTES;
            let mut parts = Formats::new();
            for name in names {
                let result = if mime::is_text(&name) {
                    get_real(cb, kind)
                } else if name == "text/html" && kind == ClipboardKind::Clipboard {
                    cb.get().html()
                } else {
                    continue;
                };
                let text = match result {
                    Err(Error::ContentNotAvailable | Error::ClipboardNotSupported) => continue,
                    result => result?,
                };
                remaining = remaining
                    .checked_sub(text.len())
                    .ok_or(Error::ConversionFailure)?;
                parts.push((name, text.into_bytes().into()));
            }
            Ok(parts)
        }
        Operation::Write(parts) => {
            let find = |predicate: fn(&str) -> bool| {
                parts
                    .iter()
                    .find(|(n, _)| predicate(n))
                    .map(|(_, data)| {
                        std::str::from_utf8(data).map_err(|_| Error::ConversionFailure)
                    })
                    .transpose()
            };
            let text = find(mime::is_text)?;
            if kind == ClipboardKind::Clipboard
                && let Some(html) = find(|n| n == "text/html")?
            {
                cb.set().html(html, text)?;
            } else if let Some(text) = text {
                set_real(cb, kind, text)?;
            } else {
                return Err(Error::ClipboardNotSupported);
            }
            Ok(vec![])
        }
    }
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
        Operation::List => Ok(mime::list(offered.into_iter())),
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

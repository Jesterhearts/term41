//! Offer all representations together on the native system clipboard.

use clipboard_rs::Clipboard;
use clipboard_rs::ClipboardContent;
use clipboard_rs::ClipboardContext;

use super::Error;
use super::Formats;
use super::HTML;
use super::Operation;
use super::PNG;
use super::mime;
use super::transferable;

// On X11 the selection owner must keep serving requests after set returns.
thread_local! {
    static CONTEXT: Option<ClipboardContext> = ClipboardContext::new().ok();
}

fn native_name(name: &str) -> &str {
    match name {
        #[cfg(target_os = "macos")]
        PNG => "public.png",
        #[cfg(windows)]
        PNG => "PNG",
        _ => name,
    }
}

fn advertised(name: &str) -> Option<&str> {
    match name {
        "UTF8_STRING"
        | "TEXT"
        | "STRING"
        | "public.utf8-plain-text"
        | "CF_UNICODETEXT"
        | mime::UTF8 => Some(mime::TEXT),
        "public.html" | "HTML Format" => Some(HTML),
        "public.png" | "PNG" | "CF_DIB" | "CF_DIBV5" => Some(PNG),
        _ if transferable(name) => Some(name),
        _ => None,
    }
}

fn representations(parts: &Formats) -> Result<Vec<ClipboardContent>, Error> {
    let mut contents = Vec::new();
    for (name, bytes) in parts {
        let text = || String::from_utf8(bytes.to_vec()).map_err(|_| Error::ConversionFailure);
        if mime::is_text(name) {
            contents.push(ClipboardContent::Text(text()?));
        } else if name == HTML {
            contents.push(ClipboardContent::Html(text()?));
        } else if transferable(name) {
            if name == PNG {
                super::decode_png(bytes)?;
            }
            contents.push(ClipboardContent::Other(
                native_name(name).into(),
                bytes.to_vec(),
            ));
        } else {
            return Err(Error::ClipboardNotSupported);
        }
    }
    Ok(contents)
}

pub(super) fn transfer(op: &Operation) -> Option<Result<Formats, Error>> {
    CONTEXT.with(|context| {
        let cb = context.as_ref()?;
        match op {
            Operation::List => {
                let names = cb.available_formats().ok()?;
                let mut available = Vec::new();
                for name in names.iter().filter_map(|name| advertised(name)) {
                    if !available.contains(&name) {
                        available.push(name);
                    }
                    if available.len() == mime::MAX_TYPES {
                        break;
                    }
                }
                if available.is_empty() {
                    return None;
                }
                Some(Ok(mime::list(available.into_iter().map(String::from))))
            }
            Operation::Write(parts) => {
                if parts.len() == 1
                    && (mime::is_text(&parts[0].0) || matches!(parts[0].0.as_str(), HTML | PNG))
                {
                    return None;
                }
                // This X11 provider sends each property in one request.
                #[cfg(target_os = "linux")]
                if parts.iter().any(|(_, bytes)| bytes.len() > 240 * 1024) {
                    return Some(Err(Error::ClipboardNotSupported));
                }
                Some(representations(parts).and_then(|contents| {
                    cb.set(contents).map_err(super::platform_error)?;
                    Ok(Vec::new())
                }))
            }
            Operation::Read(names) => {
                if names
                    .iter()
                    .all(|n| mime::is_text(n) || matches!(n.as_str(), HTML | PNG))
                {
                    return None;
                }
                let offered = cb.available_formats().ok()?;
                let mut remaining = mime::MAX_BYTES;
                let mut parts = Vec::new();
                for name in names {
                    let result = if mime::is_text(name) {
                        cb.get_text().map(String::into_bytes)
                    } else if name == HTML {
                        cb.get_html().map(String::into_bytes)
                    } else if transferable(name) && offered.iter().any(|s| s == native_name(name)) {
                        cb.get_buffer(native_name(name))
                    } else {
                        continue;
                    };
                    if let Ok(data) = result {
                        let Some(left) = remaining.checked_sub(data.len()) else {
                            return Some(Err(Error::ConversionFailure));
                        };
                        remaining = left;
                        parts.push((name.clone(), data.into()));
                    }
                }
                Some(Ok(parts))
            }
        }
    })
}

#[test]
fn mixed_write_preserves_binary_and_rejects_selection_commands() {
    let mut parts: Formats = vec![
        ("text/plain".into(), b"hello".as_slice().into()),
        ("application/test".into(), [0, 255].as_slice().into()),
    ];
    let data = representations(&parts).unwrap();
    assert!(
        matches!(&data[1], ClipboardContent::Other(name, data) if name == "application/test" && data == &[0,255])
    );
    parts[1].0 = "DELETE".into();
    assert!(representations(&parts).is_err());
    assert!(advertised("DELETE").is_none());
}

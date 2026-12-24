//! Offer all representations together on the native system clipboard.

use clipboard_rs::Clipboard;
#[cfg(not(windows))]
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

#[cfg(target_os = "linux")]
pub(super) fn fits_selection(parts: &Formats) -> bool {
    use x11rb::connection::RequestConnection;
    let largest = parts
        .iter()
        .map(|(_, bytes)| bytes.len())
        .max()
        .unwrap_or(0);
    if largest <= 240 * 1024 {
        return true;
    }
    // The selection owner sends each property in one ChangeProperty.
    // Ask the same display for its BIG-REQUESTS limit before taking ownership.
    let Ok((connection, _)) = x11rb::connect(None) else {
        return false;
    };
    largest.next_multiple_of(4) + 24 + 4 <= connection.maximum_request_bytes()
}

#[cfg(not(windows))]
fn native_name(name: &str) -> &str {
    match name {
        #[cfg(target_os = "macos")]
        PNG => "public.png",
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

#[cfg(not(windows))]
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

pub(super) fn offered() -> Vec<String> {
    CONTEXT.with(|ctx| {
        ctx.as_ref()
            .and_then(|cb| cb.available_formats().ok())
            .unwrap_or_default()
    })
}

pub(super) fn read(name: &str) -> Option<Vec<u8>> {
    // The owner can decline an advertised target or change between list
    // and read. Other representations and the worker are still usable.
    #[cfg(windows)]
    {
        let format = super::dib::register_format(name).ok()?;
        clipboard_win::get_clipboard(clipboard_win::formats::RawData(format)).ok()
    }
    #[cfg(not(windows))]
    CONTEXT.with(|ctx| ctx.as_ref()?.get_buffer(name).ok())
}

pub(super) fn transfer(op: &Operation) -> Option<Result<Formats, Error>> {
    // Keep text, HTML and image reads on the same backend even for mixed
    // requests. Some native string getters return empty text on failure.
    match op {
        Operation::Read(_) => None,
        Operation::Write(parts)
            if parts.iter().all(|(n, _)| mime::is_text(n) || n == HTML)
                || (parts.len() == 1 && parts[0].0 == PNG) =>
        {
            None
        }
        Operation::List => {
            let names = offered();
            let mut available = Vec::new();
            for name in names.iter().filter_map(|name| advertised(name)) {
                if !available.contains(&name) {
                    available.push(name);
                }
                if available.len() == mime::MAX_TYPES {
                    break;
                }
            }
            (!available.is_empty()).then(|| Ok(mime::list(available.into_iter().map(String::from))))
        }
        #[cfg(windows)]
        Operation::Write(parts) => Some(super::dib::write_mixed(parts).map(|()| Vec::new())),
        #[cfg(not(windows))]
        Operation::Write(parts) => {
            #[cfg(target_os = "linux")]
            if !fits_selection(parts) {
                // Arboard supports incremental X11 image transfers.
                return None;
            }
            CONTEXT.with(|context| {
                let cb = context.as_ref()?;
                Some(representations(parts).and_then(|contents| {
                    cb.set(contents).map_err(super::platform_error)?;
                    Ok(Vec::new())
                }))
            })
        }
    }
}

#[cfg(not(windows))]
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

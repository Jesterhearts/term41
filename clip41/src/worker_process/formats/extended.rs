//! Offer all representations together on the native system clipboard.

#[cfg(target_os = "linux")]
use std::cell::RefCell;
#[cfg(not(windows))]
use std::sync::Arc;

#[cfg(target_os = "linux")]
use x11rb::connection::RequestConnection;

use super::Formats;
use super::HTML;
use super::Operation;
use super::PNG;
use super::collect_mime_names;
use super::mime;
#[cfg(not(windows))]
use super::transferable;
#[cfg(target_os = "linux")]
use super::x11_selection;
#[cfg(target_os = "linux")]
use super::x11_selection::SelectionOwner;
use crate::ClipboardError;
#[cfg(target_os = "linux")]
use crate::ClipboardKind;

#[cfg(target_os = "linux")]
thread_local! {
    // Keep a dedicated X11 owner window for mixed writes so shutdown can
    // hand off and release it synchronously.
    static OWNER: RefCell<Option<SelectionOwner>> = const { RefCell::new(None) };
}

#[cfg(target_os = "linux")]
pub(in crate::worker_process) fn shutdown() -> Result<(), ClipboardError> {
    if let Some(owner) = OWNER.take() {
        owner.shutdown()?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn fits_request(
    connection: &impl RequestConnection,
    parts: &Formats,
) -> bool {
    let largest = parts
        .iter()
        .map(|(_, bytes)| bytes.len())
        .max()
        .unwrap_or(0);
    // Each representation must fit in one ChangeProperty request.
    largest <= 240 * 1024
        || largest.next_multiple_of(4) + 24 + 4 <= connection.maximum_request_bytes()
}

#[cfg(all(target_os = "linux", test))]
pub(super) fn fits_selection(parts: &Formats) -> bool {
    x11rb::connect(None).is_ok_and(|(connection, _)| fits_request(&connection, parts))
}

#[cfg(not(windows))]
pub(super) enum Representation<'a> {
    Text(&'a str),
    Html(&'a str),
    Other(&'a str, &'a Arc<[u8]>),
}

#[cfg(not(windows))]
fn representations(parts: &Formats) -> Result<Vec<Representation<'_>>, ClipboardError> {
    parts
        .iter()
        .map(|(name, bytes)| {
            let text = || std::str::from_utf8(bytes).map_err(|_| ClipboardError::ConversionFailed);
            if mime::is_text(name) {
                Ok(Representation::Text(text()?))
            } else if name == HTML {
                Ok(Representation::Html(text()?))
            } else if transferable(name) {
                if name == PNG {
                    super::decode_png(bytes)?;
                }
                Ok(Representation::Other(name, bytes))
            } else {
                Err(ClipboardError::NotSupported)
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn write_mixed(parts: &Formats) -> Option<Result<(), ClipboardError>> {
    let (connection, screen) = x11rb::connect(None).ok()?;
    if !fits_request(&connection, parts) {
        // Arboard supports incremental X11 image transfers.
        return None;
    }
    Some(representations(parts).and_then(|parts| {
        let targets = parts
            .into_iter()
            .map(|part| match part {
                Representation::Text(text) => ("UTF8_STRING", text.as_bytes().into()),
                Representation::Html(html) => (HTML, html.as_bytes().into()),
                Representation::Other(name, bytes) => (name, bytes.clone()),
            })
            .collect();
        let owner = SelectionOwner::publish(connection, screen, targets)?;
        OWNER.replace(Some(owner));
        Ok(())
    }))
}

#[cfg(target_os = "macos")]
fn write_mixed(parts: &Formats) -> Option<Result<(), ClipboardError>> {
    Some(representations(parts).and_then(|parts| super::pasteboard::write_mixed(&parts)))
}

pub(super) fn offered() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        x11_selection::read_targets(ClipboardKind::Clipboard).unwrap_or_default()
    }
    #[cfg(target_os = "macos")]
    {
        super::pasteboard::offered()
    }
    #[cfg(windows)]
    {
        super::dib::offered()
    }
}

pub(super) fn read(
    name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ClipboardError> {
    // The owner can decline an advertised target or change between list
    // and read. Other representations and the worker are still usable.
    #[cfg(windows)]
    {
        super::dib::read(name, max_bytes)
    }
    #[cfg(target_os = "macos")]
    {
        super::pasteboard::read(name, max_bytes)
    }
    #[cfg(target_os = "linux")]
    {
        x11_selection::read_target(ClipboardKind::Clipboard, name, max_bytes)
    }
}

pub(super) fn transfer(op: &Operation) -> Option<Result<Formats, ClipboardError>> {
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
            let available = collect_mime_names(
                names
                    .iter()
                    .map(|name| mime::normalize_native_name(name, mime::NativeAliases::Extended)),
            );
            (!available.is_empty()).then(|| Ok(mime::list(available.into_iter().map(String::from))))
        }
        #[cfg(windows)]
        Operation::Write(parts) => Some(super::dib::write_mixed(parts).map(|()| Vec::new())),
        #[cfg(not(windows))]
        Operation::Write(parts) => write_mixed(parts).map(|result| result.map(|()| Vec::new())),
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
        matches!(&data[1], Representation::Other("application/test", data) if data.as_ref() == [0, 255])
    );
    drop(data);
    parts[1].0 = "DELETE".into();
    assert!(representations(&parts).is_err());
    assert!(!transferable(mime::normalize_native_name(
        "DELETE",
        mime::NativeAliases::Extended
    )));
}

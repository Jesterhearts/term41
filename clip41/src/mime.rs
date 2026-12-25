//! A single clipboard operation can offer or request several representations.

use std::sync::Arc;

use utils41::Instant;

use super::Backend;
use super::Clipboard;
use super::ClipboardKind;
use super::WriteOutcome;

pub const MAX_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_TYPES: usize = 32;
pub const TEXT: &str = "text/plain";
pub const UTF8: &str = "text/plain;charset=utf-8";
pub type Formats = Vec<(String, Arc<[u8]>)>;

pub struct PasteFormats {
    pub names: Arc<[u8]>,
    pub parts: Formats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteScope {
    Text,
    All,
}

#[test]
fn paste_captures_one_text_alias_and_only_explicitly_requested_binary_data() {
    let clipboard = Clipboard::in_memory();
    let kind = ClipboardKind::Clipboard;
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    let parts: Formats = vec![
        (UTF8.into(), b"first alias".as_slice().into()),
        ("application/test".into(), [0, 255].as_slice().into()),
        (TEXT.into(), b"second alias".as_slice().into()),
    ];
    assert!(clipboard.submit_formats(kind, Operation::Write(parts.clone()), deadline, |_| {}));
    for (scope, count) in [(PasteScope::Text, 1), (PasteScope::All, 2)] {
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(clipboard.paste_formats(kind, scope, deadline, move |data| tx.send(data).unwrap()));
        let snapshot = rx.try_recv().unwrap().unwrap();
        assert_eq!(snapshot.parts, parts[..count]);
        assert_eq!(
            &*snapshot.names,
            b"text/plain;charset=utf-8 application/test text/plain"
        );
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Operation {
    List,
    Read(Vec<String>),
    Write(Formats),
}

impl std::fmt::Debug for Operation {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match self {
            Self::List => f.write_str("List"),
            Self::Read(names) => f.debug_tuple("Read").field(names).finish(),
            Self::Write(parts) => f.debug_tuple("Write").field(&parts.len()).finish(),
        }
    }
}

pub enum Response {
    Data(Formats),
    Written(WriteOutcome),
    Unsupported,
    Failed,
}

pub fn is_text(name: &str) -> bool {
    name.eq_ignore_ascii_case(TEXT) || name.eq_ignore_ascii_case(UTF8)
}

#[cfg(all(
    feature = "system-clipboard",
    any(target_os = "linux", target_os = "macos", windows)
))]
#[derive(Clone, Copy)]
pub(super) enum NativeAliases {
    #[cfg(target_os = "linux")]
    X11,
    #[cfg(all(target_os = "linux", feature = "wayland-data-control"))]
    Wayland,
    Extended,
}

#[cfg(all(
    feature = "system-clipboard",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub(super) fn normalize_native_name(
    name: &str,
    aliases: NativeAliases,
) -> &str {
    match (name, aliases) {
        ("UTF8_STRING", _) => TEXT,
        #[cfg(target_os = "linux")]
        ("STRING" | "TEXT" | UTF8, NativeAliases::X11) => TEXT,
        (
            "STRING" | "TEXT" | UTF8 | "public.utf8-plain-text" | "CF_UNICODETEXT",
            NativeAliases::Extended,
        ) => TEXT,
        ("public.html" | "HTML Format", NativeAliases::Extended) => "text/html",
        ("public.png" | "PNG" | "CF_DIB" | "CF_DIBV5", NativeAliases::Extended) => "image/png",
        _ => name,
    }
}

pub(super) fn snapshot_formats<T>(
    formats: impl Iterator<Item = T>,
    name: impl Fn(&T) -> &str,
    scope: PasteScope,
) -> impl Iterator<Item = T> {
    let mut has_text = false;
    formats.filter(move |format| {
        if is_text(name(format)) {
            // A paste grant serves both text aliases from the first one
            // offered.
            !std::mem::replace(&mut has_text, true)
        } else {
            scope == PasteScope::All
        }
    })
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name.len() <= 256
        && name.bytes().all(|b| b.is_ascii_graphic())
}

impl Operation {
    pub fn valid(&self) -> bool {
        match self {
            Self::List => true,
            Self::Read(names) => {
                (1..=MAX_TYPES).contains(&names.len()) && names.iter().all(|n| valid_name(n))
            }
            Self::Write(parts) => {
                (1..=MAX_TYPES).contains(&parts.len())
                    && parts.iter().all(|(name, data)| {
                        valid_name(name)
                            && data.len() <= MAX_BYTES
                            && (!is_text(name) || std::str::from_utf8(data).is_ok())
                    })
                    && parts.iter().map(|(_, d)| d.len()).sum::<usize>() <= MAX_BYTES
            }
        }
    }
}

pub(super) fn list(names: impl Iterator<Item = String>) -> Formats {
    let names = names
        .filter(|n| valid_name(n))
        .take(MAX_TYPES)
        .collect::<Vec<_>>()
        .join(" ");
    vec![(".".into(), Arc::from(names.as_bytes()))]
}

pub(super) fn read_selection(
    names: Vec<String>,
    parts: &[(String, Arc<[u8]>)],
    text: &str,
) -> Response {
    let mut result = Formats::new();
    let mut remaining = MAX_BYTES;
    for name in names {
        let exact = parts.iter().find(|(n, _)| n == &name);
        let available = exact.or_else(|| parts.iter().find(|(n, _)| is_text(n) && is_text(&name)));
        let data = if let Some((_, data)) = available {
            data.clone()
        } else if parts.is_empty() && is_text(&name) {
            if text.len() > remaining {
                return Response::Failed;
            }
            Arc::from(text.as_bytes())
        } else {
            continue;
        };
        let Some(left) = remaining.checked_sub(data.len()) else {
            return Response::Failed;
        };
        remaining = left;
        result.push((name, data));
    }
    Response::Data(result)
}

impl Clipboard {
    /// Capture the available names and the representations allowed by the host.
    pub fn paste_formats(
        &self,
        kind: ClipboardKind,
        scope: PasteScope,
        deadline: Instant,
        complete: impl FnOnce(Option<PasteFormats>) + Send + 'static,
    ) -> bool {
        if Instant::now() >= deadline {
            return false;
        }
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(worker) => {
                super::worker::paste_formats(worker, kind, scope, deadline, Box::new(complete))
            }
            Backend::InMemory(selections) => {
                let snapshot = selections.lock().unwrap().paste_formats(kind, scope);
                complete((Instant::now() < deadline).then_some(snapshot));
                true
            }
        }
    }

    /// Submit an ordered MIME operation. A false return means the worker
    /// rejected it and will not call `complete`.
    pub fn submit_formats(
        &self,
        kind: ClipboardKind,
        operation: Operation,
        deadline: Instant,
        complete: impl FnOnce(Response) + Send + 'static,
    ) -> bool {
        if Instant::now() >= deadline || !operation.valid() {
            return false;
        }
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(worker) => {
                super::worker::submit_formats(worker, kind, operation, deadline, Box::new(complete))
            }
            Backend::InMemory(selections) => {
                let response = selections.lock().unwrap().submit_formats(kind, operation);
                let response =
                    if matches!(response, Response::Data(_)) && Instant::now() >= deadline {
                        Response::Failed
                    } else {
                        response
                    };
                complete(response);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[test]
    fn in_memory_paste_discards_a_snapshot_after_its_deadline() {
        let result = read_after_deadline(|clipboard, deadline, complete| {
            clipboard.paste_formats(
                ClipboardKind::Clipboard,
                PasteScope::All,
                deadline,
                move |snapshot| complete.send(snapshot).unwrap(),
            )
        });
        assert!(result.is_none());
    }

    #[test]
    fn in_memory_mime_reads_and_lists_fail_after_their_deadline() {
        for operation in [Operation::Read(vec![TEXT.into()]), Operation::List] {
            let result = read_after_deadline(move |clipboard, deadline, complete| {
                clipboard.submit_formats(
                    ClipboardKind::Clipboard,
                    operation,
                    deadline,
                    move |response| complete.send(response).unwrap(),
                )
            });
            assert!(matches!(result, Response::Failed));
        }
    }

    fn read_after_deadline<T: Send + 'static>(
        read: impl FnOnce(&Clipboard, Instant, mpsc::Sender<T>) -> bool + Send
    ) -> T {
        let clipboard = Clipboard::in_memory();
        clipboard.set(ClipboardKind::Clipboard, "clipboard text");
        let selections = match clipboard.backend.as_ref() {
            Backend::InMemory(selections) => selections.lock().unwrap(),
            #[cfg(feature = "system-clipboard")]
            Backend::Real(_) => unreachable!(),
        };
        let (starting, started) = mpsc::channel();
        let (complete, result) = mpsc::channel();
        thread::scope(|scope| {
            let clipboard = &clipboard;
            let reader = scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(200);
                starting.send(deadline).unwrap();
                assert!(read(clipboard, deadline, complete));
            });
            let deadline = started.recv().unwrap();
            // Hold the selection lock until the accepted read will finish late.
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                thread::sleep(remaining);
            }
            drop(selections);
            reader.join().unwrap();
        });
        result.try_recv().unwrap()
    }
}

#[cfg(all(test, feature = "system-clipboard", target_os = "linux"))]
#[test]
fn target_aliases_keep_the_platform_specific_names() {
    for (name, x11, extended) in [
        ("UTF8_STRING", TEXT, TEXT),
        ("STRING", TEXT, TEXT),
        ("TEXT", TEXT, TEXT),
        (UTF8, TEXT, TEXT),
        ("public.utf8-plain-text", "public.utf8-plain-text", TEXT),
        ("CF_UNICODETEXT", "CF_UNICODETEXT", TEXT),
        ("public.html", "public.html", "text/html"),
        ("HTML Format", "HTML Format", "text/html"),
        ("public.png", "public.png", "image/png"),
        ("CF_DIB", "CF_DIB", "image/png"),
        ("application/json", "application/json", "application/json"),
        ("DELETE", "DELETE", "DELETE"),
    ] {
        assert_eq!(normalize_native_name(name, NativeAliases::X11), x11);
        assert_eq!(
            normalize_native_name(name, NativeAliases::Extended),
            extended
        );
        #[cfg(feature = "wayland-data-control")]
        assert_eq!(
            normalize_native_name(name, NativeAliases::Wayland),
            if name == "UTF8_STRING" { TEXT } else { name },
        );
    }
}

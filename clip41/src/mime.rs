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
    let mut clipboard = Clipboard::in_memory();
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
        &mut self,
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
                let mut selections = selections.lock().unwrap();
                let parts = &selections.formats[kind as usize];
                let snapshot = if parts.is_empty() {
                    let text = selections.slot(kind);
                    PasteFormats {
                        names: TEXT.as_bytes().into(),
                        parts: (text.len() <= MAX_BYTES)
                            .then(|| (TEXT.into(), Arc::from(text.as_bytes())))
                            .into_iter()
                            .collect(),
                    }
                } else {
                    PasteFormats {
                        names: parts
                            .iter()
                            .map(|(name, _)| name.as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                            .into_bytes()
                            .into(),
                        parts: snapshot_formats(parts.iter(), |part| &part.0, scope)
                            .cloned()
                            .collect(),
                    }
                };
                drop(selections);
                complete(Some(snapshot));
                true
            }
        }
    }

    /// Submit an ordered MIME operation. A false return means the worker
    /// rejected it and will not call `complete`.
    pub fn submit_formats(
        &mut self,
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
                let mut selections = selections.lock().unwrap();
                let parts = &selections.formats[kind as usize];
                let response = match operation {
                    Operation::Write(parts) => {
                        let text = parts
                            .iter()
                            .find(|(n, _)| is_text(n))
                            .map(|(_, data)| std::str::from_utf8(data).expect("validated text"))
                            .unwrap_or_default();
                        *selections.slot(kind) = Arc::new(text.to_owned());
                        selections.formats[kind as usize] = parts;
                        Response::Written(WriteOutcome::LocalOnly)
                    }
                    Operation::List if parts.is_empty() => {
                        Response::Data(list(std::iter::once(TEXT.into())))
                    }
                    Operation::List => Response::Data(list(parts.iter().map(|(n, _)| n.clone()))),
                    Operation::Read(names) => {
                        let text = match kind {
                            ClipboardKind::Clipboard => &selections.clipboard,
                            ClipboardKind::Primary => &selections.primary,
                        };
                        read_selection(names, parts, text)
                    }
                };
                drop(selections);
                complete(response);
                true
            }
        }
    }
}

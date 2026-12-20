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
    pub text: Option<Arc<[u8]>>,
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
    /// Capture the available names and at most one plain text snapshot for
    /// a user paste. Leave other representations behind the read policy.
    pub fn paste_formats(
        &mut self,
        kind: ClipboardKind,
        deadline: Instant,
        complete: impl FnOnce(Option<PasteFormats>) + Send + 'static,
    ) -> bool {
        if Instant::now() >= deadline {
            return false;
        }
        match self.backend.as_ref() {
            #[cfg(feature = "system-clipboard")]
            Backend::Real(worker) => {
                super::worker::paste_formats(worker, kind, deadline, Box::new(complete))
            }
            Backend::InMemory(selections) => {
                let mut selections = selections.lock().unwrap();
                let parts = &selections.formats[kind as usize];
                let snapshot = if parts.is_empty() {
                    let text = selections.slot(kind);
                    PasteFormats {
                        names: TEXT.as_bytes().into(),
                        text: (text.len() <= MAX_BYTES).then(|| Arc::from(text.as_bytes())),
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
                        text: parts
                            .iter()
                            .find(|(name, _)| is_text(name))
                            .map(|(_, data)| data.clone()),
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

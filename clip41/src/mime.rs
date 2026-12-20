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

impl Clipboard {
    /// Capture the available names and at most one plain text snapshot for
    /// a user paste. Leave other representations behind the read policy.
    pub fn paste_formats(
        &mut self,
        kind: ClipboardKind,
        deadline: Instant,
        complete: impl FnOnce(Option<PasteFormats>) + Clone + Send + 'static,
    ) -> bool {
        let mut clipboard = Self {
            backend: self.backend.clone(),
        };
        self.submit_formats(kind, Operation::List, deadline, move |response| {
            let Response::Data(mut parts) = response else {
                return complete(None);
            };
            let Some((_, types)) = parts.pop() else {
                return complete(None);
            };
            if types.is_empty() {
                return complete(None);
            }
            if !std::str::from_utf8(&types).is_ok_and(|s| s.split_ascii_whitespace().any(is_text)) {
                return complete(Some(PasteFormats {
                    names: types,
                    text: None,
                }));
            }
            let pending = complete.clone();
            let names = types.clone();
            if !clipboard.submit_formats(
                kind,
                Operation::Read(vec![TEXT.into()]),
                deadline,
                move |response| {
                    let text = match response {
                        Response::Data(mut parts) => parts.pop().map(|(_, data)| data),
                        _ => None,
                    };
                    pending(Some(PasteFormats { names, text }));
                },
            ) {
                complete(Some(PasteFormats {
                    names: types,
                    text: None,
                }));
            }
        })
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
                        let mut result = Formats::new();
                        let mut remaining = MAX_BYTES;
                        for name in names {
                            let data = if parts.is_empty() && is_text(&name) {
                                let text = match kind {
                                    ClipboardKind::Clipboard => &selections.clipboard,
                                    ClipboardKind::Primary => &selections.primary,
                                };
                                if text.len() > remaining {
                                    break;
                                }
                                Arc::from(text.as_bytes())
                            } else if let Some((_, data)) =
                                parts.iter().find(|(n, _)| n == &name).or_else(|| {
                                    parts.iter().find(|(n, _)| is_text(n) && is_text(&name))
                                })
                            {
                                data.clone()
                            } else {
                                continue;
                            };
                            if data.len() > remaining {
                                break;
                            }
                            remaining -= data.len();
                            result.push((name, data));
                        }
                        Response::Data(result)
                    }
                };
                drop(selections);
                complete(response);
                true
            }
        }
    }
}

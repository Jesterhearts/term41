//! Clipboard requests and replies in terminal input/output order.
use std::sync::Arc;
use std::sync::mpsc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clip41::Clipboard;
use clip41::ClipboardKind;
use clip41::mime::Formats;
use clip41::mime::Operation;
use config41::PermissionPolicy;
use vte_mode41::C1Mode;

use crate::conformance;
use crate::osc::kitty_clipboard::Reply as KittyReply;

mod kitty;
mod osc52;
mod queue;

#[cfg(feature = "native-session")]
pub(crate) use kitty::PasteRead;
pub(crate) use kitty::submit_kitty;
#[cfg(feature = "native-session")]
pub(crate) use kitty::submit_paste;
pub(crate) use osc52::begin_clipboard_read;
pub(crate) use osc52::begin_clipboard_write;
pub(crate) use queue::ClipboardReads;
use queue::QueuedClipboardRequest;
use queue::WakeClipboardWorker;
pub(crate) use queue::drain_clipboard_read;
pub(crate) use queue::queue_clipboard_approval;

impl crate::Terminal {
    pub fn paste_scope(&self) -> clip41::mime::PasteScope {
        if self.protocol.feature_permissions.clipboard.read == PermissionPolicy::Allow {
            clip41::mime::PasteScope::All
        } else {
            clip41::mime::PasteScope::Text
        }
    }

    /// If programs cannot request clipboard data, keep ordinary user pastes.
    pub fn paste_events_enabled(&self) -> bool {
        self.modes.paste_events
            && self.protocol.feature_permissions.clipboard.read != PermissionPolicy::Deny
    }
}

/// Announce the available text representation without disclosing its contents.
pub fn paste_event(
    mode: C1Mode,
    kind: ClipboardKind,
) -> Vec<u8> {
    crate::osc::kitty_clipboard::paste_event(mode, kind)
}

pub struct ClipboardReply {
    data: ClipboardReplyData,
    foreground: Option<(Foreground, u32)>,
}

/// Holds a clipboard operation in PTY order until the window answers the
/// prompt. Dropping the handle denies the operation and releases its slot.
#[derive(Debug)]
pub struct ClipboardApproval {
    #[cfg(feature = "native-session")]
    kitty: Option<KittyReply>,
    request: Arc<ClipboardRequest>,
    // Disconnect the sender before waking the worker on denial.
    _sender: mpsc::SyncSender<QueuedClipboardRequest>,
    _wake: WakeClipboardWorker,
}

enum ClipboardReplyData {
    Bytes(Vec<u8>),
    Kitty {
        parts: Formats,
        reply: KittyReply,
    },
    Osc52 {
        text: Arc<String>,
        selector: Vec<u8>,
        c1_mode: C1Mode,
    },
}

impl ClipboardReplyData {
    fn append_to(
        self,
        output: &mut Vec<u8>,
    ) {
        match self {
            Self::Bytes(bytes) if output.is_empty() => *output = bytes,
            Self::Bytes(bytes) => output.extend(bytes),
            Self::Kitty { parts, reply } => reply.read(output, &parts),
            Self::Osc52 {
                text,
                selector,
                c1_mode,
            } => append_osc52_response(output, &text, &selector, c1_mode),
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.append_to(&mut bytes);
        bytes
    }
}

impl std::fmt::Debug for ClipboardReply {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("ClipboardReply").finish_non_exhaustive()
    }
}

#[cfg(feature = "native-session")]
use pty_pipe41::PtyForeground as Foreground;
// A portable host cannot grant a PTY foreground approval.
#[cfg(not(feature = "native-session"))]
#[derive(Debug)]
enum Foreground {}

impl ClipboardReply {
    /// Extract only replies with no foreground guard. Preserve guarded writes
    /// intact.
    pub fn into_unguarded(self) -> Result<Vec<u8>, Self> {
        if self.is_guarded() {
            Err(self)
        } else {
            Ok(self.data.into_bytes())
        }
    }

    pub(crate) fn unguarded(bytes: Vec<u8>) -> Self {
        Self {
            data: ClipboardReplyData::Bytes(bytes),
            foreground: None,
        }
    }

    pub(crate) fn needs_encoding(&self) -> bool {
        !matches!(self.data, ClipboardReplyData::Bytes(_))
    }

    pub(crate) fn is_guarded(&self) -> bool {
        self.foreground.is_some()
    }

    pub(crate) fn append_unguarded_to(
        self,
        output: &mut Vec<u8>,
    ) {
        debug_assert!(!self.is_guarded());
        self.data.append_to(output);
    }

    pub(crate) fn encode(&mut self) {
        if self.needs_encoding() {
            let data = std::mem::replace(&mut self.data, ClipboardReplyData::Bytes(Vec::new()));
            self.data = ClipboardReplyData::Bytes(data.into_bytes());
        }
    }

    #[cfg(all(test, unix, feature = "native-session"))]
    pub(crate) fn bytes(&self) -> &[u8] {
        match &self.data {
            ClipboardReplyData::Bytes(bytes) => bytes,
            _ => panic!("clipboard reply has not been encoded"),
        }
    }

    /// Keep the recipient check attached until the PTY writes the reply.
    #[cfg(feature = "native-session")]
    pub fn enqueue_reply(
        self,
        writer: &pty_pipe41::PtyReplyWriter,
    ) -> std::io::Result<()> {
        writer.write(self.data.into_bytes(), self.foreground)
    }
}

/// Host-driven clipboard operation that needs app-level approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardRequest {
    /// Kitty clipboard data. Listing formats does not require approval.
    Formats {
        kind: ClipboardKind,
        operation: Operation,
    },
    /// Read one local clipboard selection and report it to the PTY.
    Read {
        /// Selection requested by the host.
        kind: ClipboardKind,
        /// Selector bytes to echo in the OSC 52 response.
        response_selector: Vec<u8>,
        /// C1 encoding mode for the OSC response.
        c1_mode: C1Mode,
    },
    /// Write text to one or more local clipboard selections.
    Write {
        /// Selections targeted by the host.
        kinds: Vec<ClipboardKind>,
        /// Decoded UTF-8 text to write.
        text: String,
    },
}

impl ClipboardRequest {
    fn is_read(&self) -> bool {
        matches!(
            self,
            Self::Read { .. }
                | Self::Formats {
                    operation: Operation::Read(_) | Operation::List,
                    ..
                }
        )
    }

    /// Describe the selection and show a bounded preview of a write.
    pub fn permission_feature(&self) -> String {
        match self {
            Self::Formats { kind, operation } => {
                let target = selection_name(*kind);
                match operation {
                    Operation::List => format!("List {target} formats"),
                    Operation::Read(names) => format!("Read {target} ({})", names.join(", ")),
                    Operation::Write(parts) => {
                        let size: usize = parts.iter().map(|(_, data)| data.len()).sum();
                        let names = parts
                            .iter()
                            .map(|(n, _)| n.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let mut description = format!("Write {target} ({size} bytes)\n{names}");
                        if let Some((_, data)) =
                            parts.iter().find(|(name, _)| clip41::mime::is_text(name))
                            && let Ok(text) = std::str::from_utf8(data)
                        {
                            let preview = format_text_preview(text, 80);
                            description.push_str(&format!("\n\"{preview}\""));
                        }
                        description
                    }
                }
            }
            Self::Read { kind, .. } => format!("Read {}", selection_name(*kind)),
            Self::Write { kinds, text } => {
                let targets = kinds
                    .iter()
                    .map(|&kind| selection_name(kind))
                    .collect::<Vec<_>>();
                let preview = format_text_preview(text, 80);
                format!(
                    "Write {} ({} bytes)\n\"{preview}\"",
                    targets.join(" and "),
                    text.len()
                )
            }
        }
    }
}

fn selection_name(kind: ClipboardKind) -> &'static str {
    match kind {
        ClipboardKind::Clipboard => "clipboard",
        ClipboardKind::Primary => "primary selection",
    }
}
/// Append pasted text to `pending_output`, wrapping it in bracketed-paste
/// markers when mode 2004 is active.
pub fn paste(
    pending_output: &mut Vec<u8>,
    c1_mode: C1Mode,
    bracketed_paste: bool,
    text: &str,
) {
    if !bracketed_paste {
        pending_output.extend_from_slice(text.as_bytes());
        return;
    }
    conformance::write_csi(pending_output, c1_mode, format_args!("200~"));
    let body_start = pending_output.len();
    for chunk in text.split_inclusive('~') {
        pending_output.extend_from_slice(chunk.as_bytes());
        let body = &pending_output[body_start..];
        if body.ends_with(b"\x1b[201~") {
            pending_output.truncate(pending_output.len() - b"\x1b[201~".len());
        } else if body.ends_with(b"\x9b201~") {
            // A byte-oriented receiver can see CSI inside a UTF-8 character.
            // Remove the whole character to keep the remaining body valid
            // UTF-8.
            let mut start = pending_output.len() - b"\x9b201~".len();
            while pending_output[start] & 0xc0 == 0x80 {
                start -= 1;
            }
            pending_output.truncate(start);
        }
    }
    conformance::write_csi(pending_output, c1_mode, format_args!("201~"));
}

/// Queue a write to the ordinary system clipboard.
pub fn copy_to_clipboard(
    clipboard: &Clipboard,
    text: String,
) -> bool {
    clipboard.begin_write(vec![ClipboardKind::Clipboard], text)
}

fn append_osc52_response(
    output: &mut Vec<u8>,
    text: &str,
    response_selector: &[u8],
    c1_mode: C1Mode,
) {
    let encoded_len = base64::encoded_len(text.len(), true).expect("OSC 52 response fits");
    output.reserve(encoded_len + response_selector.len() + 8);
    conformance::push_osc_prefix(output, c1_mode);
    output.extend_from_slice(b"52;");
    output.extend_from_slice(response_selector);
    output.push(b';');
    let start = output.len();
    output.resize(start + encoded_len, 0);
    BASE64
        .encode_slice(text.as_bytes(), &mut output[start..])
        .expect("reserved space for the base64 response");
    conformance::push_st(output, c1_mode);
}

fn format_text_preview(
    text: &str,
    max_chars: usize,
) -> String {
    let mut chars = text.chars();
    let mut preview: String = chars
        .by_ref()
        .take(max_chars)
        .flat_map(char::escape_default)
        .collect();
    if chars.next().is_some() {
        preview.push_str("...");
    }
    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_write_previews_mark_truncated_text() {
        let text = format!("{}more", "x".repeat(80));
        let osc52 = ClipboardRequest::Write {
            kinds: vec![ClipboardKind::Clipboard],
            text: text.clone(),
        };
        let kitty = ClipboardRequest::Formats {
            kind: ClipboardKind::Clipboard,
            operation: Operation::Write(vec![("text/plain".into(), text.into_bytes().into())]),
        };
        for request in [osc52, kitty] {
            assert!(request.permission_feature().ends_with("...\""));
        }
        assert_eq!(format_text_preview("abc", 3), "abc");
    }
}

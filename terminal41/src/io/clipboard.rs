//! Clipboard-to-host byte conversion helpers.

use std::collections::VecDeque;
use std::task::Poll;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clip41::Clipboard;
use clip41::ClipboardKind;
use clip41::ClipboardRead;
use clip41::PendingText;
use vte_mode41::C1Mode;

use crate::conformance;

#[derive(Debug)]
struct PendingClipboardRead {
    text: PendingText,
    request: QueuedClipboardRead,
}

#[derive(Debug)]
struct QueuedClipboardRead {
    kind: ClipboardKind,
    selector: Vec<u8>,
    c1_mode: C1Mode,
    origin: ClipboardReadOrigin,
}

#[derive(Debug, Default)]
pub(crate) struct ClipboardReads {
    active: Option<PendingClipboardRead>,
    waiting: VecDeque<QueuedClipboardRead>,
}

#[derive(Debug)]
pub(crate) enum ClipboardReadOrigin {
    Automatic,
    Approved(Option<std::thread::Thread>),
}

pub(crate) fn begin_clipboard_read(
    clipboard: &mut Clipboard,
    kind: ClipboardKind,
    selector: Vec<u8>,
    c1_mode: C1Mode,
    origin: ClipboardReadOrigin,
    reads: &mut ClipboardReads,
    output: &mut Vec<u8>,
) {
    let request = QueuedClipboardRead {
        kind,
        selector,
        c1_mode,
        origin,
    };
    if reads.active.is_some() {
        if reads.waiting.len() < crate::effects::MAX_PERMISSION_REQUESTS {
            reads.waiting.push_back(request);
        } else {
            respond_to_read(&request, "", output);
        }
        return;
    }
    start_clipboard_read(clipboard, reads, request, output);
}

fn start_clipboard_read(
    clipboard: &mut Clipboard,
    reads: &mut ClipboardReads,
    request: QueuedClipboardRead,
    output: &mut Vec<u8>,
) {
    let read = match &request.origin {
        ClipboardReadOrigin::Automatic => clipboard.begin_read(request.kind),
        ClipboardReadOrigin::Approved(wake) => {
            clipboard.begin_read_waking(request.kind, wake.clone())
        }
    };
    match read {
        Some(ClipboardRead::Pending(text)) => {
            reads.active = Some(PendingClipboardRead { text, request });
        }
        Some(ClipboardRead::Ready(text)) => respond_to_read(&request, &text, output),
        None => respond_to_read(&request, "", output),
    }
}

pub(crate) fn drain_clipboard_read(
    clipboard: &mut Clipboard,
    reads: &mut ClipboardReads,
    policy: config41::PermissionPolicy,
    output: &mut Vec<u8>,
) {
    let permitted = |request: &QueuedClipboardRead| match policy {
        config41::PermissionPolicy::Allow => true,
        config41::PermissionPolicy::Ask => {
            matches!(request.origin, ClipboardReadOrigin::Approved(_))
        }
        config41::PermissionPolicy::Deny => false,
    };
    loop {
        if let Some(read) = &reads.active {
            if !permitted(&read.request) {
                respond_to_read(&read.request, "", output);
            } else if let Poll::Ready(text) = read.text.poll() {
                respond_to_read(&read.request, text.as_deref().unwrap_or_default(), output);
            } else {
                return;
            }
            reads.active = None;
        }
        let Some(request) = reads.waiting.pop_front() else {
            return;
        };
        if permitted(&request) {
            start_clipboard_read(clipboard, reads, request, output);
        } else {
            respond_to_read(&request, "", output);
        }
    }
}

fn respond_to_read(
    request: &QueuedClipboardRead,
    text: &str,
    output: &mut Vec<u8>,
) {
    output.extend(encode_osc52_response(
        text,
        &request.selector,
        request.c1_mode,
    ));
}

/// Start an approved OSC 52 operation without blocking the terminal.
/// Immediate clipboard reads return their response. Platform reads wake the
/// terminal worker, which delivers the response once the worker replies.
pub fn queue_approved_clipboard_request(
    terminal: &mut crate::Terminal,
    request: ClipboardRequest,
    terminal_thread: Option<std::thread::Thread>,
) -> Vec<u8> {
    let mut output = Vec::new();
    let permissions = &terminal.protocol.feature_permissions.clipboard;
    match request {
        ClipboardRequest::Read {
            kind,
            response_selector,
            c1_mode,
        } if permissions.read != config41::PermissionPolicy::Deny => {
            begin_clipboard_read(
                &mut terminal.clipboard,
                kind,
                response_selector,
                c1_mode,
                ClipboardReadOrigin::Approved(terminal_thread),
                &mut terminal.pending_clipboard_read,
                &mut output,
            );
        }
        ClipboardRequest::Write { kinds, text }
            if permissions.write != config41::PermissionPolicy::Deny =>
        {
            terminal.clipboard.begin_write(kinds, text);
        }
        _ => {}
    }
    output
}

/// Host-driven OSC 52 clipboard operation that needs app-level approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardRequest {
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
    /// Describe the selection and show a bounded preview of a write.
    pub fn permission_feature(&self) -> String {
        match self {
            Self::Read { kind, .. } => format!("Read {}", selection_name(*kind)),
            Self::Write { kinds, text } => {
                let targets = kinds
                    .iter()
                    .map(|&kind| selection_name(kind))
                    .collect::<Vec<_>>();
                let mut preview: String = text
                    .chars()
                    .take(80)
                    .flat_map(char::escape_default)
                    .collect();
                if text.chars().nth(80).is_some() {
                    preview.push_str("...");
                }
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
    const PASTE_END: &str = "\x1b[201~";
    const PASTE_END_C1: &str = "\u{009b}201~";
    if bracketed_paste {
        conformance::write_csi(pending_output, c1_mode, format_args!("200~"));
    }
    for chunk in text
        .split(PASTE_END)
        .flat_map(|chunk| chunk.split(PASTE_END_C1))
    {
        pending_output.extend_from_slice(chunk.as_bytes());
    }
    if bracketed_paste {
        conformance::write_csi(pending_output, c1_mode, format_args!("201~"));
    }
}

/// Read from the selected clipboard and append paste bytes if text exists.
pub fn paste_from_clipboard(
    clipboard: &mut Clipboard,
    pending_output: &mut Vec<u8>,
    c1_mode: C1Mode,
    bracketed_paste: bool,
    kind: ClipboardKind,
) {
    if let Some(text) = clipboard.get(kind)
        && !text.is_empty()
    {
        paste(pending_output, c1_mode, bracketed_paste, &text);
    }
}

/// Queue a write to the ordinary system clipboard.
pub fn copy_to_clipboard(
    clipboard: &mut Clipboard,
    text: String,
) -> bool {
    clipboard.begin_write(vec![ClipboardKind::Clipboard], text)
}

/// Apply one approved OSC 52 clipboard request. Write requests mutate the
/// clipboard and return no host bytes; read requests return an OSC 52 response
/// when the selected clipboard contains text.
pub fn apply_clipboard_request(
    clipboard: &mut Clipboard,
    request: ClipboardRequest,
) -> Vec<u8> {
    match request {
        ClipboardRequest::Read {
            kind,
            response_selector,
            c1_mode,
        } => osc52_read_response(clipboard, kind, &response_selector, c1_mode),
        ClipboardRequest::Write { kinds, text } => {
            for kind in kinds {
                clipboard.set(kind, &text);
            }
            Vec::new()
        }
    }
}

pub(crate) fn osc52_read_response(
    clipboard: &mut Clipboard,
    kind: ClipboardKind,
    response_selector: &[u8],
    c1_mode: C1Mode,
) -> Vec<u8> {
    let Some(text) = clipboard.get(kind) else {
        return Vec::new();
    };
    encode_osc52_response(&text, response_selector, c1_mode)
}

fn encode_osc52_response(
    text: &str,
    response_selector: &[u8],
    c1_mode: C1Mode,
) -> Vec<u8> {
    let encoded = BASE64.encode(text.as_bytes());
    let mut pending_output = Vec::new();
    conformance::push_osc_prefix(&mut pending_output, c1_mode);
    pending_output.extend_from_slice(b"52;");
    pending_output.extend_from_slice(response_selector);
    pending_output.push(b';');
    pending_output.extend_from_slice(encoded.as_bytes());
    conformance::push_st(&mut pending_output, c1_mode);
    pending_output
}

#[cfg(test)]
mod tests {
    use clip41::Clipboard;

    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    fn queued_osc52_reads_reply_to_both_selections_in_order() {
        let mut clipboard = Clipboard::in_memory();
        clipboard.set(ClipboardKind::Clipboard, "first");
        clipboard.set(ClipboardKind::Primary, "next");
        let mut reads = ClipboardReads {
            active: None,
            waiting: [
                QueuedClipboardRead {
                    kind: ClipboardKind::Clipboard,
                    selector: b"c".to_vec(),
                    c1_mode: C1Mode::SevenBit,
                    origin: ClipboardReadOrigin::Automatic,
                },
                QueuedClipboardRead {
                    kind: ClipboardKind::Primary,
                    selector: b"p".to_vec(),
                    c1_mode: C1Mode::SevenBit,
                    origin: ClipboardReadOrigin::Automatic,
                },
            ]
            .into(),
        };
        let mut responses = Vec::new();
        drain_clipboard_read(
            &mut clipboard,
            &mut reads,
            config41::PermissionPolicy::Allow,
            &mut responses,
        );
        assert_eq!(
            responses,
            b"\x1b]52;c;Zmlyc3Q=\x1b\\\x1b]52;p;bmV4dA==\x1b\\"
        );
        assert!(reads.active.is_none() && reads.waiting.is_empty());
    }

    #[test]
    fn paste_default_is_raw() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.paste_text("hello\n");
        assert_eq!(term.take_pending_output(), b"hello\n");
    }

    #[test]
    fn paste_wraps_when_mode_2004_enabled() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2004h");
        assert!(term.modes.bracketed_paste);
        term.paste_text("hello\n");
        assert_eq!(term.take_pending_output(), b"\x1b[200~hello\n\x1b[201~");
    }

    #[test]
    fn forced_bracketed_paste_wraps_without_mode_2004() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        assert!(!term.modes.bracketed_paste);
        term.paste_text_bracketed("hello\n");
        assert_eq!(term.take_pending_output(), b"\x1b[200~hello\n\x1b[201~");
    }

    #[test]
    fn forced_bracketed_paste_scrubs_embedded_end_marker() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.paste_text_bracketed("evil\x1b[201~injection");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[200~evilinjection\x1b[201~"
        );
    }

    #[test]
    fn paste_wraps_with_8bit_csi_after_s8c1t() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2004h\x1b G");
        term.paste_text("hello\n");
        assert_eq!(term.take_pending_output(), b"\x9b200~hello\n\x9b201~");
    }

    #[test]
    fn decrst_2004_disables_bracketed_paste() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2004h");
        term.process(b"\x1b[?2004l");
        assert!(!term.modes.bracketed_paste);
        term.paste_text("hi");
        assert_eq!(term.take_pending_output(), b"hi");
    }

    #[test]
    fn paste_scrubs_embedded_end_marker() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2004h");
        term.paste_text("evil\x1b[201~injection");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[200~evilinjection\x1b[201~"
        );
    }

    #[test]
    fn paste_from_clipboard_round_trips() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.clipboard = Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "hello");
        term.paste_from_clipboard(ClipboardKind::Clipboard);
        assert_eq!(term.take_pending_output(), b"hello");
    }

    #[test]
    fn paste_from_clipboard_ignores_empty_selection() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.clipboard = Clipboard::in_memory();
        term.paste_from_clipboard(ClipboardKind::Clipboard);
        assert!(term.take_pending_output().is_empty());
    }
}

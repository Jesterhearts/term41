//! Clipboard-to-host byte conversion helpers.

use std::collections::VecDeque;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clip41::Clipboard;
use clip41::ClipboardKind;
use clip41::ClipboardRead;
use clip41::PendingText;
use vte_mode41::C1Mode;

use crate::conformance;

const READ_DEADLINE: Duration = Duration::from_secs(1);
const BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(10);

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
    deadline: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct ClipboardReads {
    active: Option<PendingClipboardRead>,
    waiting: VecDeque<QueuedClipboardRead>,
    retry_at: Option<Instant>,
}

impl ClipboardReads {
    pub(crate) fn deadline(&self) -> Option<std::time::Instant> {
        self.active
            .as_ref()
            .map(|read| read.text.deadline().min(read.request.deadline))
            .or(self.retry_at)
    }
}

#[derive(Debug)]
pub(crate) enum ClipboardReadOrigin {
    Automatic,
    Approved(Option<std::thread::Thread>, pty_pipe41::PtyForeground, u32),
}

pub struct ClipboardReply {
    bytes: Vec<u8>,
    foreground: pty_pipe41::PtyForeground,
    group: u32,
}

impl std::fmt::Debug for ClipboardReply {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("ClipboardReply").finish_non_exhaustive()
    }
}

impl ClipboardReply {
    pub fn enqueue(
        self,
        writer: &mut pty_pipe41::PtyWriter,
    ) -> std::io::Result<()> {
        writer.write_foreground_reply(&self.bytes, self.foreground, self.group)
    }
}

pub(crate) fn begin_clipboard_read(
    clipboard: &mut Clipboard,
    kind: ClipboardKind,
    selector: Vec<u8>,
    c1_mode: C1Mode,
    origin: ClipboardReadOrigin,
    reads: &mut ClipboardReads,
    output: &mut crate::TerminalEffects,
) {
    let request = QueuedClipboardRead {
        kind,
        selector,
        c1_mode,
        origin,
        deadline: Instant::now() + READ_DEADLINE,
    };
    if reads.active.is_some() || !reads.waiting.is_empty() {
        if reads.waiting.len() < crate::effects::MAX_PERMISSION_REQUESTS {
            reads.waiting.push_back(request);
        } else {
            debug!("Clipboard read queue is full");
        }
        return;
    }
    start_clipboard_read(clipboard, reads, request, output);
}

fn start_clipboard_read(
    clipboard: &mut Clipboard,
    reads: &mut ClipboardReads,
    request: QueuedClipboardRead,
    output: &mut crate::TerminalEffects,
) {
    let read = match &request.origin {
        ClipboardReadOrigin::Automatic => {
            clipboard.begin_read_waking(request.kind, Some(std::thread::current()))
        }
        ClipboardReadOrigin::Approved(wake, _, _) => {
            clipboard.begin_read_waking(request.kind, wake.clone())
        }
    };
    match read {
        Some(ClipboardRead::Pending(text)) => {
            reads.active = Some(PendingClipboardRead { text, request });
        }
        Some(ClipboardRead::Ready(text)) => respond_to_read(&request, &text, output),
        None => {
            reads.retry_at = Some((Instant::now() + BUSY_RETRY_INTERVAL).min(request.deadline));
            reads.waiting.push_front(request);
        }
    }
}

pub(crate) fn drain_clipboard_read(
    clipboard: &mut Clipboard,
    reads: &mut ClipboardReads,
    policy: config41::PermissionPolicy,
    output: &mut crate::TerminalEffects,
) {
    let permitted = |request: &QueuedClipboardRead| match policy {
        config41::PermissionPolicy::Allow => true,
        config41::PermissionPolicy::Ask => {
            matches!(request.origin, ClipboardReadOrigin::Approved(..))
        }
        config41::PermissionPolicy::Deny => false,
    };
    loop {
        let now = Instant::now();
        if let Some(read) = &reads.active {
            if !permitted(&read.request) || now >= read.request.deadline {
                respond_to_read(&read.request, "", output);
            } else if let Poll::Ready(text) = read.text.poll() {
                respond_to_read(&read.request, text.as_deref().unwrap_or_default(), output);
            } else {
                return;
            }
            reads.active = None;
        }
        if reads.retry_at.is_some_and(|retry_at| now < retry_at) {
            return;
        }
        reads.retry_at = None;
        let Some(request) = reads.waiting.pop_front() else {
            return;
        };
        if permitted(&request) && now < request.deadline {
            start_clipboard_read(clipboard, reads, request, output);
        } else {
            respond_to_read(&request, "", output);
        }
    }
}

fn respond_to_read(
    request: &QueuedClipboardRead,
    text: &str,
    output: &mut crate::TerminalEffects,
) {
    let encode = || encode_osc52_response(text, &request.selector, request.c1_mode);
    match &request.origin {
        ClipboardReadOrigin::Automatic => output.host_bytes.extend(encode()),
        ClipboardReadOrigin::Approved(_, foreground, group)
            if foreground.process_group() == Some(*group) =>
        {
            output.clipboard_replies.push(ClipboardReply {
                bytes: encode(),
                foreground: foreground.clone(),
                group: *group,
            });
        }
        ClipboardReadOrigin::Approved(..) => {}
    }
}

/// Start an approved OSC 52 operation without blocking the terminal.
/// Immediate clipboard reads return their response. Platform reads wake the
/// terminal worker, which delivers the response once the worker replies.
pub fn queue_approved_clipboard_request(
    terminal: &mut crate::Terminal,
    request: ClipboardRequest,
    terminal_thread: Option<std::thread::Thread>,
    foreground: Option<(pty_pipe41::PtyForeground, u32)>,
    write_completed: impl FnOnce(clip41::WriteOutcome) + Send + 'static,
) -> Result<Vec<ClipboardReply>, &'static str> {
    let mut output = crate::TerminalEffects::default();
    let permissions = &terminal.protocol.feature_permissions.clipboard;
    match request {
        ClipboardRequest::Read {
            kind,
            response_selector,
            c1_mode,
        } if permissions.read != config41::PermissionPolicy::Deny => {
            let Some((foreground, group)) = foreground else {
                return Ok(Vec::new());
            };
            begin_clipboard_read(
                &mut terminal.clipboard,
                kind,
                response_selector,
                c1_mode,
                ClipboardReadOrigin::Approved(terminal_thread, foreground, group),
                &mut terminal.pending_clipboard_read,
                &mut output,
            );
        }
        ClipboardRequest::Write { kinds, text }
            if permissions.write != config41::PermissionPolicy::Deny =>
        {
            if !terminal
                .clipboard
                .write_text_async(kinds, text, write_completed)
            {
                return Err("Could not copy: clipboard worker is busy or unavailable");
            }
        }
        _ => {}
    }
    Ok(output.clipboard_replies)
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
    clipboard: &mut Clipboard,
    text: String,
) -> bool {
    clipboard.begin_write(vec![ClipboardKind::Clipboard], text)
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
                    deadline: Instant::now() + READ_DEADLINE,
                },
                QueuedClipboardRead {
                    kind: ClipboardKind::Primary,
                    selector: b"p".to_vec(),
                    c1_mode: C1Mode::SevenBit,
                    origin: ClipboardReadOrigin::Automatic,
                    deadline: Instant::now() + READ_DEADLINE,
                },
            ]
            .into(),
            retry_at: None,
        };
        let mut responses = crate::TerminalEffects::default();
        drain_clipboard_read(
            &mut clipboard,
            &mut reads,
            config41::PermissionPolicy::Allow,
            &mut responses,
        );
        assert_eq!(
            responses.host_bytes,
            b"\x1b]52;c;Zmlyc3Q=\x1b\\\x1b]52;p;bmV4dA==\x1b\\"
        );
        assert!(reads.active.is_none() && reads.waiting.is_empty());
    }

    #[test]
    fn paste_default_is_raw() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let text = "a\u{011b}201~b\n";
        term.paste_text(text);
        assert_eq!(term.take_pending_output(), text.as_bytes());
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
    fn paste_scrubs_end_markers_after_joining_filtered_text() {
        for c1_mode in [C1Mode::SevenBit, C1Mode::EightBit] {
            for forced in [false, true] {
                let mut term = TestTerm::new(80, 24, 100, 16, 8);
                if !forced {
                    term.process(b"\x1b[?2004h");
                }
                if c1_mode == C1Mode::EightBit {
                    term.process(b"\x1b G");
                }
                let text = "before\x1b[\u{009b}201~201~\u{011b}201~after";
                if forced {
                    term.paste_text_bracketed(text);
                } else {
                    term.paste_text(text);
                }
                let mut expected = Vec::new();
                conformance::write_csi(&mut expected, c1_mode, format_args!("200~"));
                expected.extend_from_slice(b"beforeafter");
                conformance::write_csi(&mut expected, c1_mode, format_args!("201~"));
                assert_eq!(term.take_pending_output(), expected);
            }
        }
    }
}

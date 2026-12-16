//! Clipboard-to-host byte conversion helpers.

use std::collections::VecDeque;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clip41::Clipboard;
use clip41::ClipboardKind;
use clip41::ClipboardRead;
use clip41::PendingText;
use clip41::WriteOutcome;
use config41::ClipboardPermissions;
use config41::PermissionPolicy;
use parking_lot::Mutex;
use vte_mode41::C1Mode;

use crate::conformance;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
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

type WriteCompleted = Box<dyn FnOnce(WriteOutcome) + Send>;

struct QueuedClipboardWrite {
    kinds: Vec<ClipboardKind>,
    text: String,
    completed: Option<WriteCompleted>,
    deadline: Instant,
}

impl std::fmt::Debug for QueuedClipboardWrite {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("QueuedClipboardWrite")
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
enum QueuedClipboardRequest {
    Read(QueuedClipboardRead),
    Write(QueuedClipboardWrite),
}

#[derive(Debug, Default)]
pub(crate) struct ClipboardReads {
    active: Option<PendingClipboardRead>,
    waiting: VecDeque<QueuedClipboardRequest>,
    retry_at: Option<Instant>,
}

impl ClipboardReads {
    fn is_busy(&self) -> bool {
        self.active.is_some() || !self.waiting.is_empty()
    }

    fn enqueue(
        &mut self,
        request: QueuedClipboardRequest,
    ) -> bool {
        if self.waiting.len() >= crate::effects::MAX_PERMISSION_REQUESTS {
            return false;
        }
        self.waiting.push_back(request);
        true
    }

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
        deadline: Instant::now() + REQUEST_TIMEOUT,
    };
    if reads.is_busy() {
        if !reads.enqueue(QueuedClipboardRequest::Read(request)) {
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
            reads
                .waiting
                .push_front(QueuedClipboardRequest::Read(request));
        }
    }
}

pub(crate) fn begin_clipboard_write(
    clipboard: &mut Clipboard,
    reads: &mut ClipboardReads,
    kinds: Vec<ClipboardKind>,
    text: String,
    completed: Option<WriteCompleted>,
) -> bool {
    if !reads.is_busy() {
        return match completed {
            Some(completed) => clipboard.write_text_async(kinds, text, completed),
            None => clipboard.begin_write(kinds, text),
        };
    }
    // The clipboard worker cannot order writes behind reads it has not seen.
    reads.enqueue(QueuedClipboardRequest::Write(QueuedClipboardWrite {
        kinds,
        text,
        completed,
        deadline: Instant::now() + REQUEST_TIMEOUT,
    }))
}

fn finish_queued_write(
    clipboard: &mut Clipboard,
    request: QueuedClipboardWrite,
    policy: PermissionPolicy,
    now: Instant,
    output: &mut crate::TerminalEffects,
) {
    let permitted = match policy {
        PermissionPolicy::Allow => true,
        PermissionPolicy::Ask => request.completed.is_some(),
        PermissionPolicy::Deny => false,
    };
    if !permitted || now >= request.deadline {
        if let Some(completed) = request.completed {
            completed(WriteOutcome::Failed);
        } else if permitted {
            output.bell = true;
        }
        return;
    }

    let Some(completed) = request.completed else {
        output.bell |= !clipboard.begin_write(request.kinds, request.text);
        return;
    };
    // Unlike a direct approval, a deferred rejection has no caller waiting
    // for the result. Keep the callback available if the backend rejects it.
    let completion = Arc::new(Mutex::new(Some(completed)));
    let worker_completion = Arc::clone(&completion);
    if !clipboard.write_text_async(request.kinds, request.text, move |outcome| {
        let callback = worker_completion.lock().take();
        if let Some(callback) = callback {
            callback(outcome);
        }
    }) {
        let callback = completion.lock().take();
        if let Some(callback) = callback {
            callback(WriteOutcome::Failed);
        }
    }
}

pub(crate) fn drain_clipboard_read(
    clipboard: &mut Clipboard,
    reads: &mut ClipboardReads,
    permissions: &ClipboardPermissions,
    output: &mut crate::TerminalEffects,
) {
    let permitted = |request: &QueuedClipboardRead| match permissions.read {
        PermissionPolicy::Allow => true,
        PermissionPolicy::Ask => {
            matches!(request.origin, ClipboardReadOrigin::Approved(..))
        }
        PermissionPolicy::Deny => false,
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
        match request {
            QueuedClipboardRequest::Read(request)
                if permitted(&request) && now < request.deadline =>
            {
                start_clipboard_read(clipboard, reads, request, output);
            }
            QueuedClipboardRequest::Read(request) => respond_to_read(&request, "", output),
            QueuedClipboardRequest::Write(request) => {
                finish_queued_write(clipboard, request, permissions.write, now, output);
            }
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
/// Immediate clipboard reads return their response. Pending operations are
/// delivered by the terminal worker.
pub fn queue_approved_clipboard_request(
    terminal: &mut crate::Terminal,
    request: ClipboardRequest,
    terminal_thread: Option<std::thread::Thread>,
    foreground: Option<(pty_pipe41::PtyForeground, u32)>,
    write_completed: impl FnOnce(WriteOutcome) + Send + 'static,
) -> Result<Vec<ClipboardReply>, &'static str> {
    let mut output = crate::TerminalEffects::default();
    let permissions = &terminal.protocol.feature_permissions.clipboard;
    match request {
        ClipboardRequest::Read {
            kind,
            response_selector,
            c1_mode,
        } if permissions.read != PermissionPolicy::Deny => {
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
        ClipboardRequest::Write { kinds, text } if permissions.write != PermissionPolicy::Deny => {
            if !begin_clipboard_write(
                &mut terminal.clipboard,
                &mut terminal.pending_clipboard_read,
                kinds,
                text,
                Some(Box::new(write_completed)),
            ) {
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

    fn queued_read(
        kind: ClipboardKind,
        selector: &[u8],
    ) -> QueuedClipboardRequest {
        QueuedClipboardRequest::Read(QueuedClipboardRead {
            kind,
            selector: selector.to_vec(),
            c1_mode: C1Mode::SevenBit,
            origin: ClipboardReadOrigin::Automatic,
            deadline: Instant::now() + Duration::from_secs(60),
        })
    }

    fn clipboard_test_term(write: PermissionPolicy) -> TestTerm {
        let mut term = TestTerm::new_80x24();
        term.clipboard = Clipboard::in_memory();
        term.protocol.feature_permissions.clipboard = ClipboardPermissions {
            read: PermissionPolicy::Allow,
            write,
        };
        term
    }

    #[test]
    fn queued_osc52_reads_reply_to_both_selections_in_order() {
        let mut clipboard = Clipboard::in_memory();
        clipboard.set(ClipboardKind::Clipboard, "first");
        clipboard.set(ClipboardKind::Primary, "next");
        let mut reads = ClipboardReads {
            active: None,
            waiting: [
                queued_read(ClipboardKind::Clipboard, b"c"),
                queued_read(ClipboardKind::Primary, b"p"),
            ]
            .into(),
            retry_at: None,
        };
        let mut responses = crate::TerminalEffects::default();
        drain_clipboard_read(
            &mut clipboard,
            &mut reads,
            &ClipboardPermissions {
                read: PermissionPolicy::Allow,
                write: PermissionPolicy::Allow,
            },
            &mut responses,
        );
        assert_eq!(
            responses.host_bytes,
            b"\x1b]52;c;Zmlyc3Q=\x1b\\\x1b]52;p;bmV4dA==\x1b\\"
        );
        assert!(reads.active.is_none() && reads.waiting.is_empty());
    }

    #[test]
    fn queued_osc52_read_write_read_observe_old_then_new_contents() {
        let mut term = clipboard_test_term(PermissionPolicy::Allow);
        term.clipboard.set(ClipboardKind::Clipboard, "old");

        // The platform worker finished the earlier read, but the next read
        // has not reached it yet. Hold the retry during the next PTY batch.
        term.pending_clipboard_read
            .waiting
            .push_back(queued_read(ClipboardKind::Clipboard, b"c"));
        term.pending_clipboard_read.retry_at = Some(Instant::now() + Duration::from_secs(60));

        term.process(b"\x1b]52;c;bmV3\x07\x1b]52;c;?\x07");
        assert!(!term.effects.bell);
        assert!(term.take_pending_output().is_empty());

        term.pending_clipboard_read.retry_at = None;
        term.process(b"");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]52;c;b2xk\x1b\\\x1b]52;c;bmV3\x1b\\"
        );
        assert!(!term.effects.bell);
        assert_eq!(
            term.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("new")
        );
    }

    #[test]
    fn queued_osc52_writes_respect_the_current_policy_and_deadline() {
        let now = Instant::now();
        for (policy, deadline, expected_bell) in [
            (PermissionPolicy::Ask, now + Duration::from_secs(60), false),
            (PermissionPolicy::Deny, now + Duration::from_secs(60), false),
            (PermissionPolicy::Allow, now, true),
        ] {
            let mut clipboard = Clipboard::in_memory();
            let mut reads = ClipboardReads::default();
            assert!(
                reads.enqueue(QueuedClipboardRequest::Write(QueuedClipboardWrite {
                    kinds: vec![ClipboardKind::Clipboard],
                    text: "new".into(),
                    completed: None,
                    deadline,
                }))
            );
            let mut output = crate::TerminalEffects::default();
            drain_clipboard_read(
                &mut clipboard,
                &mut reads,
                &ClipboardPermissions {
                    read: PermissionPolicy::Allow,
                    write: policy,
                },
                &mut output,
            );
            assert_eq!(clipboard.get(ClipboardKind::Clipboard).as_deref(), Some(""));
            assert_eq!(output.bell, expected_bell);
        }
    }

    #[test]
    fn automatic_osc52_write_rings_bell_when_the_queue_is_full() {
        let mut term = clipboard_test_term(PermissionPolicy::Allow);
        term.pending_clipboard_read.retry_at = Some(Instant::now() + Duration::from_secs(60));
        term.pending_clipboard_read
            .waiting
            .resize_with(crate::effects::MAX_PERMISSION_REQUESTS, || {
                queued_read(ClipboardKind::Clipboard, b"c")
            });

        term.process(b"\x1b]52;c;bmV3\x07");
        assert!(term.effects.bell);
        assert_eq!(
            term.pending_clipboard_read.waiting.len(),
            crate::effects::MAX_PERMISSION_REQUESTS
        );
        assert_eq!(
            term.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
    }

    #[test]
    fn approved_osc52_write_can_wait_behind_an_earlier_read() {
        let mut term = clipboard_test_term(PermissionPolicy::Ask);
        term.clipboard.set(ClipboardKind::Clipboard, "old");
        term.pending_clipboard_read
            .waiting
            .push_back(queued_read(ClipboardKind::Clipboard, b"c"));
        let (complete, outcome) = std::sync::mpsc::channel();
        queue_approved_clipboard_request(
            &mut term.inner,
            ClipboardRequest::Write {
                kinds: vec![ClipboardKind::Clipboard],
                text: "new".into(),
            },
            None,
            None,
            move |outcome| complete.send(outcome).unwrap(),
        )
        .unwrap();
        assert_eq!(
            outcome.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );

        term.process(b"");
        assert_eq!(term.take_pending_output(), b"\x1b]52;c;b2xk\x1b\\");
        assert_eq!(outcome.try_recv(), Ok(WriteOutcome::LocalOnly));
        assert_eq!(
            term.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("new")
        );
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

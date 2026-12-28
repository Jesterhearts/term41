use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::mpsc;
use std::task::Poll;
use std::time::Duration;

use clip41::Clipboard;
use clip41::ClipboardKind;
use clip41::ClipboardWrite;
use clip41::PendingText;
#[cfg(feature = "native-session")]
use clip41::WriteOutcome;
use config41::ClipboardPermissions;
use config41::PermissionPolicy;
#[cfg(feature = "native-session")]
use tokio::sync::Notify;
use utils41::Instant;
use vte_mode41::C1Mode;

use super::ClipboardApproval;
use super::ClipboardRequest;
#[cfg(feature = "native-session")]
use super::Foreground;
use super::KittyReply;
use super::kitty::KittyJob;
use super::kitty::advance_kitty;
use super::osc52::ClipboardReadOrigin;
use super::osc52::finish_clipboard_read;
use super::osc52::finish_queued_write;
use super::osc52::start_clipboard_read;

pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
pub(super) const BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(10);
// Consent can take arbitrarily long. Keep earlier complete reports if the
// host generates more replies than we can hold while waiting.
const MAX_DEFERRED_REPLY_BYTES: usize = 64 * 1024;
#[derive(Debug)]
pub(super) struct PendingClipboardRead {
    pub(super) text: PendingText,
    pub(super) request: QueuedClipboardRead,
}

#[derive(Debug)]
pub(super) struct QueuedClipboardRead {
    pub(super) kind: ClipboardKind,
    pub(super) selector: Vec<u8>,
    pub(super) c1_mode: C1Mode,
    pub(super) origin: ClipboardReadOrigin,
    pub(super) deadline: Option<Instant>,
    pub(super) following_replies: Vec<u8>,
}

pub(super) struct QueuedClipboardWrite {
    pub(super) write: ClipboardWrite,
    pub(super) deadline: Option<Instant>,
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
pub(super) enum QueuedClipboardRequest {
    Read(QueuedClipboardRead),
    Write(QueuedClipboardWrite),
    Approval(PendingClipboardApproval),
    Kitty(Box<KittyJob>),
    Canceled(Vec<u8>),
}

#[derive(Debug)]
pub(super) struct PendingClipboardApproval {
    request: Weak<ClipboardRequest>,
    decision: mpsc::Receiver<QueuedClipboardRequest>,
    read: bool,
    kitty: Option<KittyReply>,
    // OSC 52 writes are silent, while Kitty writes require a status.
    following_replies: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
pub(crate) struct ClipboardReads {
    #[cfg(feature = "native-session")]
    task_wake: Option<Arc<Notify>>,
    pub(super) active: Option<PendingClipboardRead>,
    pub(super) waiting: VecDeque<QueuedClipboardRequest>,
    pub(super) retry_at: Option<Instant>,
    deferred_reply_bytes: usize,
}

impl ClipboardReads {
    pub(crate) fn is_full(&self) -> bool {
        self.waiting.len() >= crate::effects::MAX_PERMISSION_REQUESTS
    }

    pub(crate) fn cancel_kitty_write(&mut self) {
        // A new transfer replaces any write still waiting for consent.
        // Leave unrelated replies at the same position in PTY order.
        for operation in &mut self.waiting {
            let following = match operation {
                QueuedClipboardRequest::Approval(pending)
                    if !pending.read && pending.kitty.is_some() =>
                {
                    pending.following_replies.take().unwrap_or_default()
                }
                QueuedClipboardRequest::Kitty(pending) if pending.write => {
                    std::mem::take(&mut pending.following)
                }
                _ => continue,
            };
            *operation = QueuedClipboardRequest::Canceled(following);
        }
    }

    #[cfg(feature = "native-session")]
    pub(crate) fn set_task_wake(
        &mut self,
        wake: Arc<Notify>,
    ) {
        self.task_wake = Some(wake);
    }

    pub(super) fn wake_target(&self) -> ClipboardWake {
        #[cfg(not(feature = "native-session"))]
        {
            ClipboardWake::Inline
        }
        #[cfg(feature = "native-session")]
        match &self.task_wake {
            Some(wake) => ClipboardWake::Task(wake.clone()),
            None => ClipboardWake::Thread(std::thread::current()),
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.active.is_some() || !self.waiting.is_empty()
    }

    pub(super) fn operation_deadline(&self) -> Option<Instant> {
        // Time spent waiting for user consent is not platform clipboard time.
        (!self
            .waiting
            .iter()
            .any(|request| matches!(request, QueuedClipboardRequest::Approval(_))))
        .then(|| Instant::now() + REQUEST_TIMEOUT)
    }

    pub(super) fn enqueue(
        &mut self,
        request: QueuedClipboardRequest,
    ) -> bool {
        if self.is_full() {
            return false;
        }
        self.waiting.push_back(request);
        true
    }

    pub(crate) fn deadline(&self) -> Option<utils41::Instant> {
        self.active
            .as_ref()
            .map(|read| read.text.deadline())
            .or(self.retry_at)
            .or_else(|| match self.waiting.front()? {
                QueuedClipboardRequest::Kitty(job) => job.deadline,
                QueuedClipboardRequest::Canceled(_) => Some(Instant::now()),
                _ => None,
            })
    }

    pub(crate) fn defer_host_replies(
        &mut self,
        output: &mut crate::TerminalEffects,
        reply_start: usize,
    ) {
        if self.hold_host_replies(&output.host_bytes[reply_start..], &mut output.bell) {
            output.host_bytes.truncate(reply_start);
        }
    }

    pub(crate) fn hold_host_replies(
        &mut self,
        bytes: &[u8],
        bell: &mut bool,
    ) -> bool {
        if bytes.is_empty() {
            return false;
        }

        // Attach bytes to the last operation that sends a reply.
        let following_replies = self
            .waiting
            .iter_mut()
            .rev()
            .find_map(|entry| match entry {
                QueuedClipboardRequest::Read(read) => Some(&mut read.following_replies),
                QueuedClipboardRequest::Approval(approval) => approval.following_replies.as_mut(),
                QueuedClipboardRequest::Kitty(pending) => Some(&mut pending.following),
                QueuedClipboardRequest::Canceled(bytes) => Some(bytes),
                QueuedClipboardRequest::Write(_) => None,
            })
            .or_else(|| {
                self.active
                    .as_mut()
                    .map(|active| &mut active.request.following_replies)
            });
        let Some(following_replies) = following_replies else {
            return false;
        };
        if bytes.len() <= MAX_DEFERRED_REPLY_BYTES - self.deferred_reply_bytes {
            following_replies.extend_from_slice(bytes);
            self.deferred_reply_bytes += bytes.len();
        } else {
            *bell = true;
        }
        true
    }

    pub(super) fn release_host_replies(
        &mut self,
        replies: Vec<u8>,
        output: &mut crate::TerminalEffects,
    ) {
        self.deferred_reply_bytes -= replies.len();
        output.append_host_bytes(replies);
    }
}

pub(crate) fn drain_clipboard_read(
    clipboard: &Clipboard,
    reads: &mut ClipboardReads,
    permissions: &ClipboardPermissions,
    output: &mut crate::TerminalEffects,
) {
    let permitted = |request: &QueuedClipboardRead| {
        super::clipboard_permitted(
            permissions.read,
            !matches!(request.origin, ClipboardReadOrigin::Automatic),
        )
    };
    loop {
        let now = Instant::now();
        if let Some(read) = reads.active.take() {
            if !permitted(&read.request) || now >= read.text.deadline() {
                finish_clipboard_read(reads, read.request, None, output);
                continue;
            }
            let text = if let Poll::Ready(text) = read.text.poll() {
                text
            } else {
                reads.active = Some(read);
                return;
            };
            finish_clipboard_read(reads, read.request, text.map(Arc::new), output);
        }
        if reads.retry_at.is_some_and(|retry_at| now < retry_at) {
            return;
        }
        reads.retry_at = None;
        let Some(mut request) = reads.waiting.pop_front() else {
            return;
        };
        if let QueuedClipboardRequest::Approval(approval) = request {
            let policy = if approval.read {
                permissions.read
            } else {
                permissions.write
            };
            request = match approval.decision.try_recv() {
                Ok(QueuedClipboardRequest::Read(mut read)) => {
                    read.following_replies = approval.following_replies.unwrap_or_default();
                    QueuedClipboardRequest::Read(read)
                }
                Ok(QueuedClipboardRequest::Kitty(mut job)) => {
                    job.following = approval.following_replies.unwrap_or_default();
                    QueuedClipboardRequest::Kitty(job)
                }
                Ok(operation) => operation,
                Err(mpsc::TryRecvError::Empty) if policy != PermissionPolicy::Deny => {
                    reads
                        .waiting
                        .push_front(QueuedClipboardRequest::Approval(approval));
                    return;
                }
                Err(_) => {
                    if let Some(reply) = approval.kitty {
                        let mut bytes = Vec::new();
                        reply.status(&mut bytes, "EPERM");
                        output.append_host_bytes(bytes);
                    }
                    if let Some(replies) = approval.following_replies {
                        reads.release_host_replies(replies, output);
                    }
                    continue;
                }
            };
        }
        match request {
            QueuedClipboardRequest::Canceled(bytes) => reads.release_host_replies(bytes, output),
            QueuedClipboardRequest::Kitty(job) => {
                if advance_kitty(clipboard, reads, job, permissions, output).is_pending() {
                    return;
                }
            }
            QueuedClipboardRequest::Read(request)
                if permitted(&request)
                    && request.deadline.is_none_or(|deadline| now < deadline) =>
            {
                start_clipboard_read(clipboard, reads, request, output);
            }
            QueuedClipboardRequest::Read(request) => {
                finish_clipboard_read(reads, request, None, output);
            }
            QueuedClipboardRequest::Write(request) => {
                finish_queued_write(clipboard, reads, request, permissions.write, now, output);
            }
            QueuedClipboardRequest::Approval(_) => unreachable!("approval has no nested approval"),
        }
    }
}

pub(crate) fn queue_clipboard_approval(
    reads: &mut ClipboardReads,
    output: &mut crate::TerminalEffects,
    request: ClipboardRequest,
) {
    queue_approval(reads, output, request, None);
}

pub(super) fn queue_approval(
    reads: &mut ClipboardReads,
    output: &mut crate::TerminalEffects,
    request: ClipboardRequest,
    kitty: Option<KittyReply>,
) {
    // Repeated adjacent writes can share a prompt. A read always needs its own
    // reply, and any queued read or automatic write separates write approvals.
    if kitty.is_none()
        && matches!(request, ClipboardRequest::Write { .. })
        && let Some(QueuedClipboardRequest::Approval(previous)) = reads.waiting.back()
        && previous.kitty.is_none()
        && previous
            .request
            .upgrade()
            .is_some_and(|previous| *previous == request)
    {
        return;
    }
    let request = Arc::new(request);
    let (sender, decision) = mpsc::sync_channel(1);
    let read = request.is_read();
    let pending = PendingClipboardApproval {
        request: Arc::downgrade(&request),
        decision,
        read,
        following_replies: (read || kitty.is_some()).then(Vec::new),
        kitty: kitty.clone(),
    };
    if !reads.enqueue(QueuedClipboardRequest::Approval(pending)) {
        output.bell = true;
        return;
    }
    output.offer_clipboard_approval(ClipboardApproval {
        #[cfg(feature = "native-session")]
        kitty,
        request,
        _sender: sender,
        _wake: WakeClipboardWorker(reads.wake_target()),
    });
}

#[derive(Debug)]
pub(super) struct WakeClipboardWorker(ClipboardWake);

impl Drop for WakeClipboardWorker {
    fn drop(&mut self) {
        self.0.notify();
    }
}

#[derive(Debug)]
pub(super) enum ClipboardWake {
    #[cfg(not(feature = "native-session"))]
    Inline,
    #[cfg(feature = "native-session")]
    Task(Arc<Notify>),
    #[cfg(feature = "native-session")]
    Thread(std::thread::Thread),
}

impl ClipboardWake {
    pub(super) fn notify(&self) {
        match self {
            #[cfg(not(feature = "native-session"))]
            Self::Inline => (),
            #[cfg(feature = "native-session")]
            Self::Task(wake) => wake.notify_one(),
            #[cfg(feature = "native-session")]
            Self::Thread(thread) => thread.unpark(),
        }
    }
}

impl ClipboardApproval {
    pub fn request(&self) -> &ClipboardRequest {
        &self.request
    }

    pub fn is_read(&self) -> bool {
        self.request().is_read()
    }

    /// Release this operation to the terminal worker at its original position.
    #[cfg(feature = "native-session")]
    pub fn approve(
        self,
        foreground: Option<(Foreground, u32)>,
        write_completed: impl FnOnce(WriteOutcome) + Send + 'static,
    ) -> Result<(), &'static str> {
        let operation = match Arc::unwrap_or_clone(self.request) {
            ClipboardRequest::Formats { kind, operation } => {
                let mut job =
                    KittyJob::new(kind, operation, self.kitty.ok_or("Missing Kitty reply")?);
                if job.write {
                    job.write_completed = Some(Box::new(write_completed));
                } else {
                    job.foreground = Some(
                        foreground
                            .ok_or("Clipboard read canceled: missing foreground process")?
                            .into(),
                    );
                }
                QueuedClipboardRequest::Kitty(Box::new(job))
            }
            ClipboardRequest::Read {
                kind,
                response_selector,
                c1_mode,
            } => {
                let foreground =
                    foreground.ok_or("Clipboard read canceled: missing foreground process")?;
                QueuedClipboardRequest::Read(QueuedClipboardRead {
                    kind,
                    selector: response_selector,
                    c1_mode,
                    origin: ClipboardReadOrigin::Approved(foreground.into()),
                    deadline: None,
                    following_replies: Vec::new(),
                })
            }
            ClipboardRequest::Write { kinds, text } => {
                QueuedClipboardRequest::Write(QueuedClipboardWrite {
                    write: ClipboardWrite {
                        kinds,
                        text,
                        completed: Some(Box::new(write_completed)),
                    },
                    deadline: None,
                })
            }
        };
        self._sender
            .try_send(operation)
            .map_err(|_| "Clipboard request canceled: clipboard worker is unavailable")
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use clip41::Clipboard;
    use parking_lot::Mutex;

    use super::super::osc52::INLINE_REPLY_TEXT_BYTES;
    use super::super::osc52::MAX_REPLY_TEXT_BYTES;
    use super::*;
    use crate::conformance;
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
            deadline: Some(Instant::now() + Duration::from_secs(60)),
            following_replies: Vec::new(),
        })
    }

    fn clipboard_test_term(write: PermissionPolicy) -> TestTerm {
        let mut term = TestTerm::new_80x24();
        term.pane.clipboard = Clipboard::in_memory();
        term.pane.protocol.feature_permissions.clipboard = ClipboardPermissions {
            read: PermissionPolicy::Allow,
            write,
        };
        term
    }

    #[test]
    fn oversized_osc52_read_returns_empty_and_preserves_following_replies() {
        let mut term = crate::test_support::TestTerm::new_80x24();
        term.pane.clipboard = Clipboard::in_memory();
        term.pane.protocol.feature_permissions.clipboard.read = PermissionPolicy::Allow;
        term.pane.clipboard.set(
            ClipboardKind::Clipboard,
            &"x".repeat(MAX_REPLY_TEXT_BYTES + 1),
        );
        term.process(b"\x1b]52;c;?\x07\x1b[5n");
        assert!(term.effects.bell);
        assert_eq!(term.take_pending_output(), b"\x1b]52;c;\x1b\\\x1b[0n");
        term.pane
            .clipboard
            .set(ClipboardKind::Clipboard, &"x".repeat(MAX_REPLY_TEXT_BYTES));
        term.process(b"\x1b]52;c;?\x07");
        assert_eq!(
            term.take_pending_output().len(),
            base64::encoded_len(MAX_REPLY_TEXT_BYTES, true).unwrap() + b"\x1b]52;c;\x1b\\".len()
        );
    }

    #[test]
    fn shared_parser_stages_large_osc52_text_before_encoding() {
        let term = clipboard_test_term(PermissionPolicy::Allow);
        let text = "snapshot".repeat(INLINE_REPLY_TEXT_BYTES) + "!";
        term.pane.clipboard.set(ClipboardKind::Clipboard, &text);
        let terminal = Mutex::new(term.inner);
        let query = b"\x1b G\x9d52;c;?\x9c";
        let input = [query.as_slice(), b"\x1b[5n"].concat();
        let (consumed, mut effects) = crate::TerminalProcessor::new().process(
            crate::processing::TerminalAccess::Shared(&mut terminal.lock()),
            &input,
            None,
        );
        assert_eq!(consumed, query.len());
        assert!(effects.host_bytes.is_empty());
        assert_eq!(effects.clipboard_replies.len(), 1);
        assert!(effects.clipboard_replies[0].needs_encoding());

        terminal
            .lock()
            .pane
            .clipboard
            .set(ClipboardKind::Clipboard, "new");
        effects.encode_clipboard_replies();
        assert!(effects.clipboard_replies.is_empty());
        let encoded = effects
            .host_bytes
            .strip_prefix(b"\x9d52;c;")
            .unwrap()
            .strip_suffix(b"\x9c")
            .unwrap();
        assert_eq!(BASE64.decode(encoded).unwrap(), text.as_bytes());
    }

    #[test]
    fn standalone_parser_finishes_a_slice_with_a_large_osc52_reply() {
        let mut term = clipboard_test_term(PermissionPolicy::Allow);
        let text = "x".repeat(INLINE_REPLY_TEXT_BYTES + 1);
        term.pane.clipboard.set(ClipboardKind::Clipboard, &text);
        term.process(b"\x1b]52;c;?\x07\x1b[6n");
        let replies = term.take_pending_output();
        let encoded = replies
            .strip_prefix(b"\x1b]52;c;")
            .unwrap()
            .strip_suffix(b"\x1b\\\x1b[1;1R")
            .unwrap();
        assert_eq!(BASE64.decode(encoded).unwrap(), text.as_bytes());
    }

    #[test]
    fn queued_osc52_reads_reply_to_both_selections_in_order() {
        let clipboard = Clipboard::in_memory();
        clipboard.set(ClipboardKind::Clipboard, "first");
        clipboard.set(ClipboardKind::Primary, "next");
        let mut reads = ClipboardReads {
            waiting: [
                queued_read(ClipboardKind::Clipboard, b"c"),
                queued_read(ClipboardKind::Primary, b"p"),
            ]
            .into(),
            ..Default::default()
        };
        let mut responses = crate::TerminalEffects::default();
        drain_clipboard_read(
            &clipboard,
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
        term.pane.clipboard.set(ClipboardKind::Clipboard, "old");

        // The platform worker finished the earlier read, but the next read
        // has not reached it yet. Hold the retry during the next PTY batch.
        term.pane
            .pending_clipboard_read
            .waiting
            .push_back(queued_read(ClipboardKind::Clipboard, b"c"));
        term.pane.pending_clipboard_read.retry_at = Some(Instant::now() + Duration::from_secs(60));

        term.process(b"\x1b]52;c;bmV3\x07\x1b]52;c;?\x07");
        assert!(!term.effects.bell);
        assert!(term.take_pending_output().is_empty());

        term.pane.pending_clipboard_read.retry_at = None;
        term.process(b"");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]52;c;b2xk\x1b\\\x1b]52;c;bmV3\x1b\\"
        );
        assert!(!term.effects.bell);
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("new")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[cfg(feature = "native-session")]
    fn saturated_osc52_writes_retry_in_order_behind_a_delayed_read() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        const CHILD_TEST: &str = "TERM41_TEST_SATURATED_OSC52_WRITES";
        if std::env::var_os(CHILD_TEST).is_none() {
            // Configure the real clipboard worker in an isolated process.
            let (_, module) = module_path!().split_once("::").unwrap();
            let test =
                format!("{module}::saturated_osc52_writes_retry_in_order_behind_a_delayed_read");
            assert!(
                Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &test])
                    .env(CHILD_TEST, "1")
                    .status()
                    .unwrap()
                    .success()
            );
            return;
        }

        let script =
            std::env::temp_dir().join(format!("term41-osc52-worker-{}", std::process::id()));
        let release_read = script.with_extension("release-read");
        let release_write = script.with_extension("release-write");
        struct WorkerFiles([std::path::PathBuf; 3]);
        impl Drop for WorkerFiles {
            fn drop(&mut self) {
                clip41::shutdown_platform_workers();
                for path in &self.0 {
                    let _ = fs::remove_file(path);
                }
            }
        }
        let _files = WorkerFiles([script.clone(), release_read.clone(), release_write.clone()]);
        fs::write(
            &script,
            r#"#!/bin/sh
set -eu
skip() { dd bs=1 count=$1 of=/dev/null 2>/dev/null; }
await() { while [ ! -f "$0.$1" ]; do sleep 0.005; done; }
skip 5
printf '\001\000\000\000\000'
skip 6
await release-read
printf '\004\000\000\000\000old'
for expected in one two end; do
    skip 6
    test "$(dd bs=1 count=3 2>/dev/null)" = "$expected"
    if [ "$expected" = one ]; then await release-write; fi
    printf '\001\000\000\000\000'
done
skip 6
printf '\004\000\000\000\000end'
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        clip41::configure_platform_worker(script);

        let mut term = clipboard_test_term(PermissionPolicy::Allow);
        term.pane.clipboard = Clipboard::new();
        term.process(b"\x1b]52;c;?\x07");
        assert!(term.pane.pending_clipboard_read.active.is_some());
        term.process(b"\x1b]52;c;b25l\x07\x1b]52;c;dHdv\x07\x1b]52;c;ZW5k\x07\x1b]52;c;?\x07");
        assert_eq!(term.pane.pending_clipboard_read.waiting.len(), 4);
        let Some(QueuedClipboardRequest::Write(third)) =
            term.pane.pending_clipboard_read.waiting.get(2)
        else {
            panic!("expected the third write");
        };
        let third_deadline = third.deadline.unwrap();
        assert!(term.take_pending_output().is_empty());
        fs::write(&release_read, []).unwrap();

        let timeout = Instant::now() + Duration::from_secs(3);
        loop {
            term.process(b"");
            assert!(!term.effects.bell);
            let pending = &term.pane.pending_clipboard_read;
            if pending.retry_at.is_some() {
                assert!(matches!(
                    pending.waiting.front(),
                    Some(QueuedClipboardRequest::Write(request))
                        if request.write.text == "end" && request.deadline == Some(third_deadline)
                ));
                break;
            }
            assert!(Instant::now() < timeout, "the third write never retried");
            std::thread::park_timeout(BUSY_RETRY_INTERVAL);
        }
        assert_eq!(term.take_pending_output(), b"\x1b]52;c;b2xk\x1b\\");
        fs::write(release_write, []).unwrap();

        while term.pane.pending_clipboard_read.is_busy() {
            assert!(Instant::now() < timeout, "clipboard requests never drained");
            term.process(b"");
            assert!(!term.effects.bell);
            std::thread::park_timeout(BUSY_RETRY_INTERVAL);
        }
        assert_eq!(term.take_pending_output(), b"\x1b]52;c;ZW5k\x1b\\");
    }

    #[test]
    fn pending_osc52_reads_hold_later_replies_across_parser_batches() {
        for split in [false, true] {
            let mut term = clipboard_test_term(PermissionPolicy::Allow);
            term.pane.clipboard.set(ClipboardKind::Clipboard, "first");
            term.pane.clipboard.set(ClipboardKind::Primary, "next");
            term.process(b"\x1b[5n");
            assert_eq!(term.take_pending_output(), b"\x1b[0n");

            // Model the platform backend being busy when the first read
            // starts. The read stays at the front during a later PTY batch.
            term.pane
                .pending_clipboard_read
                .waiting
                .push_back(queued_read(ClipboardKind::Clipboard, b"c"));
            term.pane.pending_clipboard_read.retry_at = Some(Instant::now() + REQUEST_TIMEOUT);
            let queries = b"\x1b[5n\x1b]52;p;?\x07\x1b[6n";
            if split {
                for byte in queries {
                    term.process(std::slice::from_ref(byte));
                    assert!(term.take_pending_output().is_empty());
                }
            } else {
                term.process(queries);
                assert!(term.take_pending_output().is_empty());
            }
            assert!(!term.effects.bell);

            term.pane.pending_clipboard_read.retry_at = None;
            term.process(b"\x1b[5n");
            assert_eq!(
                term.take_pending_output(),
                b"\x1b]52;c;Zmlyc3Q=\x1b\\\x1b[0n\x1b]52;p;bmV4dA==\x1b\\\x1b[1;1R\x1b[0n"
            );
        }
    }

    #[test]
    fn expired_osc52_read_releases_later_replies_after_an_empty_response() {
        let mut term = clipboard_test_term(PermissionPolicy::Allow);
        term.pane
            .clipboard
            .set(ClipboardKind::Clipboard, "too late");
        term.pane
            .pending_clipboard_read
            .waiting
            .push_back(queued_read(ClipboardKind::Clipboard, b"c"));
        term.pane.pending_clipboard_read.retry_at = Some(Instant::now() + REQUEST_TIMEOUT);
        term.process(b"\x1b[5n");
        assert!(term.take_pending_output().is_empty());

        let Some(QueuedClipboardRequest::Read(read)) =
            term.pane.pending_clipboard_read.waiting.front_mut()
        else {
            panic!("expected a pending clipboard read");
        };
        read.deadline = Some(Instant::now());
        term.pane.pending_clipboard_read.retry_at = None;
        term.process(b"");
        assert_eq!(term.take_pending_output(), b"\x1b]52;c;\x1b\\\x1b[0n");
        term.process(b"");
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn clipboard_read_approval_bounds_pending_reports_without_stopping_the_parser() {
        let mut term = clipboard_test_term(PermissionPolicy::Ask);
        term.pane.protocol.feature_permissions.clipboard.read = PermissionPolicy::Ask;
        term.process(b"\x1b[5n\x1b]52;c;?\x07\x1b]52;c;bmV3\x07");
        assert_eq!(term.take_pending_output(), b"\x1b[0n");
        let [read, _write] = std::mem::take(&mut term.effects.clipboard_requests)
            .try_into()
            .expect("both operations need approval");

        let reply_count = MAX_DEFERRED_REPLY_BYTES / b"\x1b[0n".len();
        term.process(&b"\x1b[5n".repeat(reply_count));
        assert!(!term.effects.bell);
        term.process(b"\x1b[6nX");
        assert!(term.effects.bell);
        assert!(term.take_pending_output().is_empty());
        assert_eq!(term.cell_char(0, 0), 'X');

        drop(read);
        term.process(b"\x1b[6n");
        let mut expected = b"\x1b[0n".repeat(reply_count);
        expected.extend_from_slice(b"\x1b[1;2R");
        assert_eq!(term.take_pending_output(), expected);
    }

    #[cfg(unix)]
    #[test]
    #[cfg(feature = "native-session")]
    fn approved_osc52_replies_preserve_clipboard_operations_and_pty_reply_order() {
        use pty_pipe41::LaunchCommand;
        use pty_pipe41::Pty;
        use pty_pipe41::PtyLaunchOptions;
        use pty_pipe41::test_support::TEST_GEOMETRY;

        let (pty, _writer, _reader) = Pty::spawn_with_options(
            1_u64,
            TEST_GEOMETRY,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "exec cat".into(),
                ])),
                ..Default::default()
            },
            Arc::new(std::sync::OnceLock::from(std::thread::current())),
            |_, _| {},
        )
        .unwrap();
        let foreground = pty.foreground();
        let group = foreground.process_group().unwrap();
        let mut term = clipboard_test_term(PermissionPolicy::Allow);
        term.pane.protocol.feature_permissions.clipboard.read = PermissionPolicy::Ask;
        term.pane.clipboard.set(ClipboardKind::Clipboard, "old");

        term.process(b"\x1b]52;c;?\x07\x1b]52;c;bmV3\x07\x1b]52;c;?\x07\x1b[5n");
        let [first, second] = std::mem::take(&mut term.effects.clipboard_requests)
            .try_into()
            .expect("both reads need approval");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("old")
        );
        assert!(term.effects.clipboard_replies.is_empty());
        first
            .approve(Some((foreground.clone(), group)), |_| {})
            .unwrap();
        term.process(b"");
        assert_eq!(term.effects.clipboard_replies.len(), 1);
        assert_eq!(
            term.effects.clipboard_replies[0].bytes(),
            b"\x1b]52;c;b2xk\x1b\\"
        );
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("new")
        );

        term.pane.protocol.feature_permissions.clipboard.read = PermissionPolicy::Allow;
        term.process(b"\x1b]52;p;?\x07");
        assert_eq!(term.effects.clipboard_replies.len(), 1);
        assert!(term.effects.host_bytes.is_empty());
        second.approve(Some((foreground, group)), |_| {}).unwrap();
        term.process(b"\x1b[5n\x1b]52;c;?\x07\x1b[6n");
        assert_eq!(term.effects.clipboard_replies.len(), 5);
        assert_eq!(
            term.effects.clipboard_replies[1].bytes(),
            b"\x1b]52;c;bmV3\x1b\\"
        );
        assert_eq!(term.effects.clipboard_replies[2].bytes(), b"\x1b[0n");
        assert_eq!(
            term.effects.clipboard_replies[3].bytes(),
            b"\x1b]52;p;\x1b\\"
        );
        assert!(term.effects.clipboard_replies[0].foreground.is_some());
        assert!(term.effects.clipboard_replies[1].foreground.is_some());
        assert!(term.effects.clipboard_replies[2].foreground.is_none());
        assert!(term.effects.clipboard_replies[3].foreground.is_none());
        assert_eq!(
            term.effects.clipboard_replies[4].bytes(),
            b"\x1b[0n\x1b]52;c;bmV3\x1b\\\x1b[1;1R"
        );
        assert!(term.effects.clipboard_replies[4].foreground.is_none());
        assert!(term.effects.host_bytes.is_empty());
        let mut replies = term.effects.clipboard_replies.drain(..);
        for reply in replies.by_ref().take(2) {
            let bytes = reply.bytes().to_vec();
            let guarded = reply.into_unguarded().unwrap_err();
            assert!(guarded.is_guarded());
            assert_eq!(guarded.bytes(), bytes);
        }
        let tail: Vec<_> = replies
            .flat_map(|reply| reply.into_unguarded().unwrap())
            .collect();
        assert_eq!(
            tail,
            b"\x1b[0n\x1b]52;p;\x1b\\\x1b[0n\x1b]52;c;bmV3\x1b\\\x1b[1;1R"
        );
    }

    #[test]
    fn denying_a_clipboard_read_releases_the_allowed_write_behind_it() {
        let mut term = clipboard_test_term(PermissionPolicy::Allow);
        term.pane.protocol.feature_permissions.clipboard.read = PermissionPolicy::Ask;
        term.pane.clipboard.set(ClipboardKind::Clipboard, "old");
        term.process(b"\x1b]52;c;?\x07\x1b]52;c;bmV3\x07");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("old")
        );

        drop(term.effects.clipboard_requests.pop().unwrap());
        term.process(b"");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("new")
        );
        assert!(term.effects.clipboard_replies.is_empty());
    }

    #[test]
    #[cfg(feature = "native-session")]
    fn revoking_write_permission_releases_later_clipboard_and_pty_replies() {
        let mut term = clipboard_test_term(PermissionPolicy::Ask);
        term.pane.clipboard.set(ClipboardKind::Clipboard, "old");
        term.process(b"\x1b]52;c;bmV3\x07\x1b]52;c;?\x07\x1b[5n");
        let approval = term.effects.clipboard_requests.pop().unwrap();
        assert!(term.take_pending_output().is_empty());

        term.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Deny;
        term.process(b"");
        assert_eq!(term.take_pending_output(), b"\x1b]52;c;b2xk\x1b\\\x1b[0n");
        assert!(approval.approve(None, |_| {}).is_err());
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("old")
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
            let clipboard = Clipboard::in_memory();
            let mut reads = ClipboardReads::default();
            assert!(
                reads.enqueue(QueuedClipboardRequest::Write(QueuedClipboardWrite {
                    write: ClipboardWrite {
                        kinds: vec![ClipboardKind::Clipboard],
                        text: "new".into(),
                        completed: None,
                    },
                    deadline: Some(deadline),
                }))
            );
            let mut output = crate::TerminalEffects::default();
            drain_clipboard_read(
                &clipboard,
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
        term.pane.pending_clipboard_read.retry_at = Some(Instant::now() + Duration::from_secs(60));
        term.pane
            .pending_clipboard_read
            .waiting
            .resize_with(crate::effects::MAX_PERMISSION_REQUESTS, || {
                queued_read(ClipboardKind::Clipboard, b"c")
            });

        term.process(b"\x1b]52;c;bmV3\x07");
        assert!(term.effects.bell);
        assert_eq!(
            term.pane.pending_clipboard_read.waiting.len(),
            crate::effects::MAX_PERMISSION_REQUESTS
        );
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
    }

    #[test]
    fn automatic_and_approval_osc52_reads_report_a_full_queue() {
        for read in [PermissionPolicy::Allow, PermissionPolicy::Ask] {
            let mut term = clipboard_test_term(PermissionPolicy::Allow);
            term.pane.protocol.feature_permissions.clipboard.read = read;
            term.pane.pending_clipboard_read.retry_at =
                Some(Instant::now() + Duration::from_secs(60));
            term.pane
                .pending_clipboard_read
                .waiting
                .resize_with(crate::effects::MAX_PERMISSION_REQUESTS, || {
                    queued_read(ClipboardKind::Clipboard, b"c")
                });

            term.process(b"\x1b]52;p;?\x07");
            assert!(term.effects.bell);
            assert!(term.effects.clipboard_requests.is_empty());
            assert!(term.take_pending_output().is_empty());
            assert_eq!(
                term.pane.pending_clipboard_read.waiting.len(),
                crate::effects::MAX_PERMISSION_REQUESTS
            );
        }
    }

    #[test]
    #[cfg(feature = "native-session")]
    fn approved_osc52_write_can_wait_behind_an_earlier_read() {
        let mut term = clipboard_test_term(PermissionPolicy::Ask);
        term.pane.clipboard.set(ClipboardKind::Clipboard, "old");
        term.pane
            .pending_clipboard_read
            .waiting
            .push_back(queued_read(ClipboardKind::Clipboard, b"c"));
        term.pane.pending_clipboard_read.retry_at = Some(Instant::now() + Duration::from_secs(60));
        term.process(b"\x1b]52;c;bmV3\x07");
        let (complete, outcome) = std::sync::mpsc::channel();
        term.effects
            .clipboard_requests
            .pop()
            .unwrap()
            .approve(None, move |outcome| complete.send(outcome).unwrap())
            .unwrap();
        assert_eq!(
            outcome.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );

        term.pane.pending_clipboard_read.retry_at = None;
        term.process(b"");
        assert_eq!(term.take_pending_output(), b"\x1b]52;c;b2xk\x1b\\");
        assert_eq!(outcome.try_recv(), Ok(WriteOutcome::LocalOnly));
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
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
        assert!(term.pane.modes.bracketed_paste);
        term.paste_text("hello\n");
        assert_eq!(term.take_pending_output(), b"\x1b[200~hello\n\x1b[201~");
    }

    #[test]
    fn forced_bracketed_paste_wraps_without_mode_2004() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        assert!(!term.pane.modes.bracketed_paste);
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
        assert!(!term.pane.modes.bracketed_paste);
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

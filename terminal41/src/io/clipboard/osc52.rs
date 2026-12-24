use std::sync::Arc;

use clip41::Clipboard;
use clip41::ClipboardKind;
use clip41::ClipboardRead;
use clip41::ClipboardWrite;
use clip41::WriteAdmissionError;
use clip41::WriteOutcome;
use config41::PermissionPolicy;
use utils41::Instant;
use vte_mode41::C1Mode;

use super::ClipboardReply;
use super::ClipboardReplyData;
#[cfg(feature = "native-session")]
use super::Foreground;
use super::append_osc52_response;
use super::queue::BUSY_RETRY_INTERVAL;
use super::queue::ClipboardReads;
use super::queue::PendingClipboardRead;
use super::queue::QueuedClipboardRead;
use super::queue::QueuedClipboardRequest;
use super::queue::QueuedClipboardWrite;
use super::queue::REQUEST_TIMEOUT;

pub(super) const INLINE_REPLY_TEXT_BYTES: usize = 4096;
// A started OSC reply must finish before the writer can send an interrupt.
pub(super) const MAX_REPLY_TEXT_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub(super) enum ClipboardReadOrigin {
    Automatic,
    #[cfg(feature = "native-session")]
    Approved(Foreground, u32),
}

pub(crate) fn begin_clipboard_read(
    clipboard: &Clipboard,
    kind: ClipboardKind,
    selector: Vec<u8>,
    c1_mode: C1Mode,
    reads: &mut ClipboardReads,
    output: &mut crate::TerminalEffects,
) -> bool {
    let request = QueuedClipboardRead {
        kind,
        selector,
        c1_mode,
        origin: ClipboardReadOrigin::Automatic,
        deadline: reads.operation_deadline(),
        following_replies: Vec::new(),
    };
    if reads.is_busy() {
        return reads.enqueue(QueuedClipboardRequest::Read(request));
    }
    start_clipboard_read(clipboard, reads, request, output);
    true
}

pub(super) fn start_clipboard_read(
    clipboard: &Clipboard,
    reads: &mut ClipboardReads,
    mut request: QueuedClipboardRead,
    output: &mut crate::TerminalEffects,
) {
    let now = Instant::now();
    let deadline = *request.deadline.get_or_insert(now + REQUEST_TIMEOUT);
    #[cfg(feature = "native-session")]
    if let ClipboardReadOrigin::Approved(foreground, group) = &request.origin
        && foreground.process_group() != Some(*group)
    {
        reads.release_host_replies(request.following_replies, output);
        return;
    }
    let wake = reads.wake_target();
    let read =
        clipboard.begin_shared_read_before(request.kind, Some(move || wake.notify()), deadline);
    match read {
        Some(ClipboardRead::Pending(text)) => {
            reads.active = Some(PendingClipboardRead { text, request });
        }
        Some(ClipboardRead::Ready(text)) => {
            finish_clipboard_read(reads, request, Some(text), output);
        }
        None => {
            reads.retry_at = Some((now + BUSY_RETRY_INTERVAL).min(deadline));
            reads
                .waiting
                .push_front(QueuedClipboardRequest::Read(request));
        }
    }
}

pub(crate) fn begin_clipboard_write(
    clipboard: &Clipboard,
    reads: &mut ClipboardReads,
    kinds: Vec<ClipboardKind>,
    text: String,
) -> bool {
    let write = ClipboardWrite {
        kinds,
        text,
        completed: None,
    };
    let deadline = reads.operation_deadline();
    if reads.is_busy() {
        // The clipboard worker cannot order writes behind reads it has not
        // seen.
        return reads.enqueue(QueuedClipboardRequest::Write(QueuedClipboardWrite {
            write,
            deadline,
        }));
    }
    let now = Instant::now();
    let deadline = deadline.unwrap_or(now + REQUEST_TIMEOUT);
    match clipboard.try_write_text_before(write, deadline) {
        Ok(()) => true,
        Err((WriteAdmissionError::Busy, write)) => {
            retry_queued_write(reads, write, now, deadline);
            true
        }
        Err(_) => false,
    }
}

fn retry_queued_write(
    reads: &mut ClipboardReads,
    write: ClipboardWrite,
    now: Instant,
    deadline: Instant,
) {
    reads.retry_at = Some((now + BUSY_RETRY_INTERVAL).min(deadline));
    reads
        .waiting
        .push_front(QueuedClipboardRequest::Write(QueuedClipboardWrite {
            write,
            deadline: Some(deadline),
        }));
}

pub(super) fn finish_queued_write(
    clipboard: &Clipboard,
    reads: &mut ClipboardReads,
    request: QueuedClipboardWrite,
    policy: PermissionPolicy,
    now: Instant,
    output: &mut crate::TerminalEffects,
) {
    let permitted = match policy {
        PermissionPolicy::Allow => true,
        PermissionPolicy::Ask => request.write.completed.is_some(),
        PermissionPolicy::Deny => false,
    };
    let deadline = request.deadline.unwrap_or(now + REQUEST_TIMEOUT);
    let failed = if permitted {
        match clipboard.try_write_text_before(request.write, deadline) {
            Ok(()) => return,
            Err((WriteAdmissionError::Busy, write)) => {
                retry_queued_write(reads, write, now, deadline);
                return;
            }
            Err((_, write)) => write,
        }
    } else {
        request.write
    };
    if let Some(completed) = failed.completed {
        completed(WriteOutcome::Failed);
    } else if permitted {
        output.bell = true;
    }
}

pub(super) fn finish_clipboard_read(
    reads: &mut ClipboardReads,
    request: QueuedClipboardRead,
    text: Option<Arc<String>>,
    output: &mut crate::TerminalEffects,
) {
    let foreground = match request.origin {
        ClipboardReadOrigin::Automatic => None,
        #[cfg(feature = "native-session")]
        ClipboardReadOrigin::Approved(foreground, group)
            if foreground.process_group() == Some(group) =>
        {
            Some((foreground, group))
        }
        #[cfg(feature = "native-session")]
        ClipboardReadOrigin::Approved(..) => {
            reads.release_host_replies(request.following_replies, output);
            return;
        }
    };
    // Use the same complete, empty response as a failed read. Truncating
    // would silently change what the application pastes.
    let text = text.filter(|text| {
        if text.len() > MAX_REPLY_TEXT_BYTES {
            output.bell = true;
            return false;
        }
        true
    });
    match text {
        Some(text) if text.len() > INLINE_REPLY_TEXT_BYTES => {
            output.clipboard_replies.push(ClipboardReply {
                data: ClipboardReplyData::Osc52 {
                    text,
                    selector: request.selector,
                    c1_mode: request.c1_mode,
                },
                foreground,
            });
        }
        text => {
            let mut bytes = Vec::new();
            let text = text.as_ref().map_or("", |text| text.as_str());
            append_osc52_response(&mut bytes, text, &request.selector, request.c1_mode);
            match foreground {
                None => output.append_host_bytes(bytes),
                Some(foreground) => output.clipboard_replies.push(ClipboardReply {
                    data: ClipboardReplyData::Bytes(bytes),
                    foreground: Some(foreground),
                }),
            }
        }
    }
    reads.release_host_replies(request.following_replies, output);
}

use std::sync::mpsc;
use std::task::Poll;

use clip41::Clipboard;
use clip41::ClipboardKind;
use clip41::WriteOutcome;
#[cfg(feature = "native-session")]
use clip41::mime::Formats;
use clip41::mime::Operation;
use clip41::mime::Response;
use config41::ClipboardPermissions;
use config41::PermissionPolicy;
use utils41::Instant;

use super::ClipboardReply;
use super::ClipboardReplyData;
use super::ClipboardRequest;
use super::Foreground;
use super::KittyReply;
use super::queue::ClipboardReads;
use super::queue::QueuedClipboardRequest;
use super::queue::REQUEST_TIMEOUT;
use super::queue::drain_clipboard_read;
use super::queue::queue_approval;

pub(super) struct KittyJob {
    reply: KittyReply,
    pub(super) following: Vec<u8>,
    kind: ClipboardKind,
    stage: KittyStage,
    pub(super) deadline: Option<Instant>,
    pub(super) foreground: Option<(Foreground, u32)>,
    pub(super) write_completed: Option<Box<dyn FnOnce(WriteOutcome) + Send>>,
    pub(super) write: bool,
    list: bool,
}

enum KittyStage {
    #[cfg(feature = "native-session")]
    Paste(Formats),
    Start(Operation),
    Pending(mpsc::Receiver<Response>),
}

impl std::fmt::Debug for KittyJob {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("KittyJob")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl KittyJob {
    pub(super) fn new(
        kind: ClipboardKind,
        operation: Operation,
        reply: KittyReply,
    ) -> Self {
        Self {
            kind,
            reply,
            following: Vec::new(),
            deadline: None,
            foreground: None,
            write_completed: None,
            write: matches!(operation, Operation::Write(_)),
            list: matches!(operation, Operation::List),
            stage: KittyStage::Start(operation),
        }
    }
}

pub(crate) fn submit_kitty(
    clipboard: &Clipboard,
    reads: &mut ClipboardReads,
    permissions: &ClipboardPermissions,
    output: &mut crate::TerminalEffects,
    kind: ClipboardKind,
    operation: Operation,
    reply: KittyReply,
) {
    let policy = match operation {
        Operation::Read(_) | Operation::List => permissions.read,
        Operation::Write(_) => permissions.write,
    };
    if policy == PermissionPolicy::Deny {
        return reply.status(&mut output.host_bytes, "EPERM");
    }
    if reads.is_full() {
        return reply.status(&mut output.host_bytes, "EBUSY");
    }
    if policy == PermissionPolicy::Ask && !matches!(operation, Operation::List) {
        return queue_approval(
            reads,
            output,
            ClipboardRequest::Formats { kind, operation },
            Some(reply),
        );
    }
    let mut job = KittyJob::new(kind, operation, reply);
    job.deadline = reads.operation_deadline();
    let busy = reads.is_busy();
    reads
        .waiting
        .push_back(QueuedClipboardRequest::Kitty(Box::new(job)));
    if !busy {
        drain_clipboard_read(clipboard, reads, permissions, output);
    }
}

#[cfg(feature = "native-session")]
pub(crate) struct PasteRead {
    pub(crate) kind: ClipboardKind,
    pub(crate) reply: KittyReply,
    pub(crate) foreground: (Foreground, u32),
    pub(crate) parts: Formats,
}

#[cfg(feature = "native-session")]
pub(crate) fn submit_paste(
    clipboard: &Clipboard,
    reads: &mut ClipboardReads,
    permissions: &ClipboardPermissions,
    output: &mut crate::TerminalEffects,
    PasteRead {
        kind,
        reply,
        foreground,
        parts,
    }: PasteRead,
) {
    debug_assert!(!reads.is_full());
    let job = KittyJob {
        reply,
        kind,
        foreground: Some(foreground),
        following: Vec::new(),
        stage: KittyStage::Paste(parts),
        write_completed: None,
        write: false,
        list: false,
        deadline: Some(Instant::now() + REQUEST_TIMEOUT),
    };
    reads
        .waiting
        .push_back(QueuedClipboardRequest::Kitty(Box::new(job)));
    drain_clipboard_read(clipboard, reads, permissions, output);
}

pub(super) fn advance_kitty(
    clipboard: &Clipboard,
    reads: &mut ClipboardReads,
    mut job: Box<KittyJob>,
    permissions: &ClipboardPermissions,
    output: &mut crate::TerminalEffects,
) -> Poll<()> {
    #[cfg(feature = "native-session")]
    if let Some((foreground, group)) = &job.foreground
        && foreground.process_group() != Some(*group)
    {
        reads.release_host_replies(job.following, output);
        return Poll::Ready(());
    }
    let policy = if job.write {
        permissions.write
    } else {
        permissions.read
    };
    let approved = job.list || job.foreground.is_some() || job.write_completed.is_some();
    let now = Instant::now();
    let deadline = *job.deadline.get_or_insert(now + REQUEST_TIMEOUT);
    let result =
        if policy == PermissionPolicy::Deny || (policy == PermissionPolicy::Ask && !approved) {
            Err("EPERM")
        } else if now >= deadline {
            Err(if job.write { "EIO" } else { "EBUSY" })
        } else {
            let receiver = match job.stage {
                #[cfg(feature = "native-session")]
                KittyStage::Paste(parts) => {
                    output.clipboard_replies.push(ClipboardReply {
                        data: ClipboardReplyData::Kitty {
                            parts,
                            reply: job.reply,
                        },
                        foreground: job.foreground,
                    });
                    reads.release_host_replies(job.following, output);
                    return Poll::Ready(());
                }
                KittyStage::Start(operation) => {
                    let wake = reads.wake_target();
                    let (tx, rx) = mpsc::sync_channel(1);
                    if clipboard.submit_formats(job.kind, operation, deadline, move |result| {
                        let _ = tx.try_send(result);
                        wake.notify();
                    }) {
                        Ok(rx)
                    } else {
                        Err("EBUSY")
                    }
                }
                KittyStage::Pending(rx) => Ok(rx),
            };
            match receiver {
                Err(status) => Err(status),
                Ok(rx) => match rx.try_recv() {
                    Ok(Response::Unsupported) => Err("ENOSYS"),
                    Ok(Response::Failed) | Err(mpsc::TryRecvError::Disconnected) => {
                        Err(if job.write { "EIO" } else { "EBUSY" })
                    }
                    Ok(response) => Ok(response),
                    Err(mpsc::TryRecvError::Empty) => {
                        job.stage = KittyStage::Pending(rx);
                        reads.waiting.push_front(QueuedClipboardRequest::Kitty(job));
                        return Poll::Pending;
                    }
                },
            }
        };
    if let Some(complete) = job.write_completed {
        complete(match &result {
            Ok(Response::Written(outcome)) => *outcome,
            _ => WriteOutcome::Failed,
        });
    }
    match result {
        Ok(Response::Data(parts)) => output.clipboard_replies.push(ClipboardReply {
            data: ClipboardReplyData::Kitty {
                parts,
                reply: job.reply,
            },
            foreground: job.foreground,
        }),
        result => {
            let mut bytes = Vec::new();
            job.reply.status(&mut bytes, result.err().unwrap_or("DONE"));
            output.append_host_bytes(bytes);
        }
    }
    reads.release_host_replies(job.following, output);
    Poll::Ready(())
}

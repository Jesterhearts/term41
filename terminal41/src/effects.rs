use crate::Terminal;
use crate::graphics::KittyFileRequest;
use crate::io::clipboard::ClipboardApproval;
use crate::io::clipboard::ClipboardReads;
use crate::io::clipboard::ClipboardReply;

/// Maximum queued requests of each permission kind in a terminal batch.
pub const MAX_PERMISSION_REQUESTS: usize = 4;

/// Maximum number of deferred Kitty file replies in a batch or tab queue.
pub const MAX_PENDING_KITTY_FILE_REPLIES: usize = 64;

const MAX_PENDING_HOST_REPLY_BYTES: usize = 64 * 1024;

/// Overflow replies waiting to follow earlier Kitty file requests.
#[derive(Debug, Default)]
pub struct KittyFileDenials {
    replies: Vec<Vec<u8>>,
    warned_full: bool,
}

impl KittyFileDenials {
    /// Take the denials in the order in which the requests were rejected.
    pub fn into_replies(self) -> Vec<Vec<u8>> {
        self.replies
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.replies.is_empty()
    }

    pub(crate) fn push(
        &mut self,
        reply: Vec<u8>,
    ) {
        if reply.is_empty() {
            return;
        }
        if self.replies.len() < MAX_PENDING_KITTY_FILE_REPLIES {
            self.replies.push(reply);
        } else if !self.warned_full {
            self.warned_full = true;
            warn!("Dropping Kitty file replies because the pending denial batch is full");
        }
    }
}

#[derive(Debug)]
pub struct ItermDownload {
    pub suggested_name: Option<String>,
    pub bytes: Vec<u8>,
}

/// Verified shell-hook command completion reported by the emulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandFinished {
    pub exit_status: i32,
    /// Captured visible command text when the prompt and execution were
    /// verified.
    pub command: Option<String>,
}

/// Host-facing side effects produced while applying terminal input.
#[derive(Debug, Default)]
pub struct TerminalEffects {
    /// Unguarded PTY reply bytes to write before `clipboard_replies`.
    pub host_bytes: Vec<u8>,
    /// Ordered PTY replies after `host_bytes`, including guarded clipboard
    /// replies and any unguarded replies generated after them.
    pub clipboard_replies: Vec<ClipboardReply>,
    /// True when pane-side terminal state changed in a way that can affect
    /// host-side input routing or cached editor UI.
    pub input_context_changed: bool,
    /// True when pane-side fields reflected in [`crate::InputMirror`] changed
    /// while applying terminal input.
    pub pane_input_mirror_changed: bool,
    /// True when attached view state reflected in [`crate::InputMirror`]
    /// (`search_active`, `has_selection`, or `viewport_offset`) changed while
    /// applying terminal input.
    pub view_input_mirror_changed: bool,
    /// Latest host-driven geometry request emitted by VT controls such as
    /// DECSNLS / DECSCPP.
    pub resize_request: Option<(u32, u32)>,
    /// The emulator changed its text area without a host window resize.
    pub text_area_changed: bool,
    /// Ring the bell for a BEL or a failed terminal operation.
    pub bell: bool,
    /// Coalesce desktop messages so output cannot grow an unbounded queue.
    pub notification: Option<String>,
    pub kitty_notifications: crate::NotificationBatch,
    pub pointer_changed: bool,
    /// Last verified completion reported by a term41 shell hook in this batch.
    pub command_finished: Option<CommandFinished>,
    /// Latest runtime emoji compatibility mode selected by a host action.
    pub emoji_compatibility_mode: Option<config41::EmojiCompatibilityMode>,
    /// Host-driven OSC 52 clipboard requests that need app-level approval.
    pub clipboard_requests: Vec<ClipboardApproval>,
    /// Host-driven kitty graphics file reads that need app-level approval.
    pub kitty_file_requests: Vec<KittyFileRequest>,
    /// When enabled by the host, deliver these denials after the file requests
    /// in this batch instead of writing them directly to the PTY.
    pub kitty_file_denials: Option<KittyFileDenials>,
    /// Host-driven downloads that need app-level approval.
    pub iterm_downloads: Vec<ItermDownload>,
    /// Completed downloads dropped because a pending request batch was full.
    pub dropped_iterm_downloads: usize,
}

impl TerminalEffects {
    /// Append unguarded PTY reply bytes after all replies already in this
    /// batch.
    pub fn append_host_bytes(
        &mut self,
        bytes: Vec<u8>,
    ) {
        if bytes.is_empty() {
            return;
        }
        if self.clipboard_replies.is_empty() {
            if self.host_bytes.is_empty() {
                self.host_bytes = bytes;
            } else {
                self.host_bytes.extend(bytes);
            }
        } else {
            self.clipboard_replies
                .push(ClipboardReply::unguarded(bytes));
        }
    }

    pub(crate) fn offer_clipboard_approval(
        &mut self,
        approval: ClipboardApproval,
    ) {
        if self.clipboard_requests.len() < MAX_PERMISSION_REQUESTS {
            self.clipboard_requests.push(approval);
        } else {
            self.bell = true;
        }
    }

    pub(crate) fn offer_download(
        &mut self,
        download: ItermDownload,
    ) -> bool {
        if self.iterm_downloads.len() >= MAX_PERMISSION_REQUESTS {
            self.dropped_iterm_downloads = self.dropped_iterm_downloads.saturating_add(1);
            return false;
        }
        self.iterm_downloads.push(download);
        true
    }

    /// Return whether any pane-side or view-side field reflected in
    /// [`crate::InputMirror`] changed during this batch.
    pub fn input_mirror_changed(&self) -> bool {
        self.pane_input_mirror_changed || self.view_input_mirror_changed
    }

    /// Return whether this batch produced no host-visible side effects.
    pub fn is_empty(&self) -> bool {
        self.host_bytes.is_empty()
            && self.clipboard_replies.is_empty()
            && !self.input_context_changed
            && !self.pane_input_mirror_changed
            && !self.view_input_mirror_changed
            && self.resize_request.is_none()
            && !self.text_area_changed
            && !self.bell
            && !self.pointer_changed
            && self.notification.is_none()
            && self.kitty_notifications.is_empty()
            && self.command_finished.is_none()
            && self.emoji_compatibility_mode.is_none()
            && self.clipboard_requests.is_empty()
            && self.kitty_file_requests.is_empty()
            && self
                .kitty_file_denials
                .as_ref()
                .is_none_or(KittyFileDenials::is_empty)
            && self.iterm_downloads.is_empty()
            && self.dropped_iterm_downloads == 0
    }

    pub(crate) fn encode_clipboard_replies(&mut self) {
        // Keep the ordinary reply stream together up to the first guarded
        // reply, which the PTY writer must validate separately.
        let unguarded = self
            .clipboard_replies
            .iter()
            .take_while(|reply| !reply.is_guarded())
            .count();
        for reply in self.clipboard_replies.drain(..unguarded) {
            reply.append_unguarded_to(&mut self.host_bytes);
        }
        for reply in &mut self.clipboard_replies {
            reply.encode();
        }
    }

    /// Merge another batch while preserving reply order and the latest resize
    /// request. Ring the bell if either batch requests it or the merge drops
    /// a clipboard approval.
    pub fn extend(
        &mut self,
        other: Self,
    ) {
        let denied_file_replies = self.merge(other);
        self.append_host_bytes(denied_file_replies);
    }

    pub(crate) fn extend_in_pty_order(
        &mut self,
        other: Self,
        clipboard_reads: &mut ClipboardReads,
    ) {
        // The merge can reject permission requests that did not overflow
        // during parsing. Those new replies also follow any pending read.
        let denied_file_replies = self.merge(other);
        self.append_pty_replies(denied_file_replies, clipboard_reads);
    }

    fn append_pty_replies(
        &mut self,
        bytes: Vec<u8>,
        clipboard_reads: &mut ClipboardReads,
    ) {
        if !clipboard_reads.hold_host_replies(&bytes, &mut self.bell) {
            self.append_host_bytes(bytes);
        }
    }

    fn merge(
        &mut self,
        other: Self,
    ) -> Vec<u8> {
        self.append_host_bytes(other.host_bytes);
        self.clipboard_replies.extend(other.clipboard_replies);
        self.input_context_changed |= other.input_context_changed;
        self.pane_input_mirror_changed |= other.pane_input_mirror_changed;
        self.view_input_mirror_changed |= other.view_input_mirror_changed;
        self.text_area_changed |= other.text_area_changed;
        if other.resize_request.is_some() {
            self.resize_request = other.resize_request;
        }
        self.bell |= other.bell;
        self.pointer_changed |= other.pointer_changed;
        self.kitty_notifications.extend(other.kitty_notifications);
        if other.notification.is_some() {
            self.notification = other.notification;
        }
        if other.command_finished.is_some() {
            self.command_finished = other.command_finished;
        }
        self.emoji_compatibility_mode = other
            .emoji_compatibility_mode
            .or(self.emoji_compatibility_mode);
        for request in other.clipboard_requests {
            self.offer_clipboard_approval(request);
        }
        let denied_file_replies =
            self.merge_kitty_file_requests(other.kitty_file_requests, other.kitty_file_denials);
        let available = MAX_PERMISSION_REQUESTS.saturating_sub(self.iterm_downloads.len());
        self.dropped_iterm_downloads = self
            .dropped_iterm_downloads
            .saturating_add(other.dropped_iterm_downloads)
            .saturating_add(other.iterm_downloads.len().saturating_sub(available));
        self.iterm_downloads
            .extend(other.iterm_downloads.into_iter().take(available));
        denied_file_replies
    }

    fn merge_kitty_file_requests(
        &mut self,
        requests: Vec<KittyFileRequest>,
        denials: Option<KittyFileDenials>,
    ) -> Vec<u8> {
        if denials.is_some() {
            self.kitty_file_denials.get_or_insert_default();
        }
        let mut denied_file_replies = Vec::new();
        for request in requests {
            if self
                .kitty_file_requests
                .iter()
                .any(|pending| pending.coalesces_with(&request))
            {
                continue;
            }
            if self.kitty_file_requests.len() < MAX_PERMISSION_REQUESTS {
                self.kitty_file_requests.push(request);
            } else if let Some(pending) = &mut self.kitty_file_denials {
                pending.push(request.denial_reply());
            } else {
                crate::graphics::deny_kitty_file_request(request, &mut denied_file_replies);
            }
        }
        if let Some(denials) = denials {
            // The parser reached its limit after the requests merged above.
            let pending = self.kitty_file_denials.get_or_insert_default();
            for reply in denials.into_replies() {
                pending.push(reply);
            }
        }
        denied_file_replies
    }
}

impl crate::PaneCore {
    /// Keep Kitty file overflow replies with the permission requests so a
    /// host that settles requests asynchronously can deliver them in order.
    pub fn defer_kitty_file_denials(&mut self) {
        self.host_reports.defer_kitty_file_denials = true;
    }

    /// Queue a reply from a host permission decision. The caller must wake
    /// the terminal worker so it can deliver the reply after earlier effects.
    /// Returns `WouldBlock` if the pending bytes would exceed the queue limit.
    pub fn queue_host_reply(
        &mut self,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        if bytes.len() > MAX_PENDING_HOST_REPLY_BYTES - self.host_reports.pending_host_replies.len()
        {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        }
        self.host_reports
            .pending_host_replies
            .extend_from_slice(bytes);
        Ok(())
    }

    /// Append replies generated by the host while handling this PTY batch,
    /// deferring them behind any pending clipboard read.
    pub fn append_pty_replies(
        &mut self,
        effects: &mut TerminalEffects,
        bytes: Vec<u8>,
    ) {
        effects.append_pty_replies(bytes, &mut self.pending_clipboard_read);
    }
}

impl Terminal {
    /// Keep Kitty file overflow replies with the permission requests so a
    /// host that settles requests asynchronously can deliver them in order.
    pub fn defer_kitty_file_denials(&mut self) {
        self.pane.defer_kitty_file_denials();
    }

    /// Queue a reply from a host permission decision. The caller must wake
    /// the terminal worker so it can deliver the reply after earlier effects.
    /// Returns `WouldBlock` if the pending bytes would exceed the queue limit.
    pub fn queue_host_reply(
        &mut self,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        self.pane.queue_host_reply(bytes)
    }

    /// Append replies generated by the host while handling this PTY batch,
    /// deferring them behind any pending clipboard read.
    pub fn append_pty_replies(
        &mut self,
        effects: &mut TerminalEffects,
        bytes: Vec<u8>,
    ) {
        self.pane.append_pty_replies(effects, bytes);
    }
}

#[test]
fn clipboard_writes_coalesce_only_without_an_intervening_operation() {
    use config41::PermissionPolicy;

    use crate::io::clipboard::ClipboardRequest;
    use crate::test_support::TestTerm;

    let mut term = TestTerm::new_80x24();
    term.inner.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Ask;
    term.process(b"\x1b]52;c;QQ==\x07\x1b]52;c;QQ==\x07\x1b]52;c;Qg==\x07\x1b]52;c;QQ==\x07");
    term.process(b"\x1b]52;c;QQ==\x07\x1b]52;c;Qg==\x07");
    let texts: Vec<_> = term
        .effects
        .clipboard_requests
        .iter()
        .map(|approval| match approval.request() {
            ClipboardRequest::Write { text, .. } => text.as_str(),
            _ => panic!("expected a clipboard write"),
        })
        .collect();
    assert_eq!(texts, ["A", "B", "A", "B"]);
}

#[test]
fn merging_command_finished_keeps_latest_command_pairing() {
    let mut first = TerminalEffects {
        command_finished: Some(CommandFinished {
            exit_status: 0,
            command: Some("cargo test".into()),
        }),
        ..Default::default()
    };
    let second = TerminalEffects {
        command_finished: Some(CommandFinished {
            exit_status: 1,
            command: None,
        }),
        ..Default::default()
    };
    first.extend(second);
    assert_eq!(
        first.command_finished,
        Some(CommandFinished {
            exit_status: 1,
            command: None,
        })
    );
}

use crate::graphics::KittyFileRequest;
use crate::io::clipboard::ClipboardRequest;

/// Maximum queued requests of each permission kind in a terminal batch.
pub const MAX_PERMISSION_REQUESTS: usize = 4;

#[derive(Debug)]
pub struct ItermDownload {
    pub suggested_name: Option<String>,
    pub bytes: Vec<u8>,
}

pub(crate) fn push_permission<T: PartialEq>(
    pending: &mut Vec<T>,
    request: T,
) {
    if pending.len() < MAX_PERMISSION_REQUESTS && pending.last() != Some(&request) {
        pending.push(request);
    }
}

/// Host-facing side effects produced while applying terminal input.
#[derive(Debug, Default)]
pub struct TerminalEffects {
    /// Bytes that must be written back to the PTY, such as query replies.
    pub host_bytes: Vec<u8>,
    /// Sensitive replies that must stay bound to the approved foreground job.
    pub clipboard_replies: Vec<crate::io::clipboard::ClipboardReply>,
    /// True when terminal state changed in a way that can affect host-side
    /// input routing or cached editor UI.
    pub input_context_changed: bool,
    /// Latest host-driven geometry request emitted by VT controls such as
    /// DECSNLS / DECSCPP.
    pub resize_request: Option<(u32, u32)>,
    /// The emulator changed its text area without a host window resize.
    pub text_area_changed: bool,
    /// True if at least one BEL was seen while producing this batch.
    pub bell: bool,
    /// Last exit status reported by a term41 shell hook in this batch.
    pub command_finished: Option<i32>,
    /// Host-driven OSC 52 clipboard requests that need app-level approval.
    pub clipboard_requests: Vec<ClipboardRequest>,
    /// Host-driven kitty graphics file reads that need app-level approval.
    pub kitty_file_requests: Vec<KittyFileRequest>,
    /// Host-driven downloads that need app-level approval.
    pub iterm_downloads: Vec<ItermDownload>,
    /// Completed downloads dropped because a pending request batch was full.
    pub dropped_iterm_downloads: usize,
}

impl TerminalEffects {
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

    /// Return whether this batch produced no host-visible side effects.
    pub fn is_empty(&self) -> bool {
        self.host_bytes.is_empty()
            && self.clipboard_replies.is_empty()
            && !self.input_context_changed
            && self.resize_request.is_none()
            && !self.text_area_changed
            && !self.bell
            && self.command_finished.is_none()
            && self.clipboard_requests.is_empty()
            && self.kitty_file_requests.is_empty()
            && self.iterm_downloads.is_empty()
            && self.dropped_iterm_downloads == 0
    }

    /// Merge another batch into this one, preserving the latest resize
    /// request and OR-ing bell state.
    pub fn extend(
        &mut self,
        other: Self,
    ) {
        self.host_bytes.extend(other.host_bytes);
        self.clipboard_replies.extend(other.clipboard_replies);
        self.input_context_changed |= other.input_context_changed;
        self.text_area_changed |= other.text_area_changed;
        if other.resize_request.is_some() {
            self.resize_request = other.resize_request;
        }
        self.bell |= other.bell;
        self.command_finished = other.command_finished.or(self.command_finished);
        for request in other.clipboard_requests {
            push_permission(&mut self.clipboard_requests, request);
        }
        for request in other.kitty_file_requests {
            if self
                .kitty_file_requests
                .iter()
                .any(|pending| pending.coalesces_with(&request))
            {
                continue;
            }
            if self.kitty_file_requests.len() < MAX_PERMISSION_REQUESTS {
                self.kitty_file_requests.push(request);
            } else {
                crate::graphics::deny_kitty_file_request(request, &mut self.host_bytes);
            }
        }
        let available = MAX_PERMISSION_REQUESTS.saturating_sub(self.iterm_downloads.len());
        self.dropped_iterm_downloads = self
            .dropped_iterm_downloads
            .saturating_add(other.dropped_iterm_downloads)
            .saturating_add(other.iterm_downloads.len().saturating_sub(available));
        self.iterm_downloads
            .extend(other.iterm_downloads.into_iter().take(available));
    }
}

#[test]
fn clipboard_writes_coalesce_only_without_an_intervening_operation() {
    use config41::PermissionPolicy;

    use crate::test_support::TestTerm;

    let mut term = TestTerm::new_80x24();
    term.inner.protocol.feature_permissions.clipboard.write = PermissionPolicy::Ask;
    term.process(b"\x1b]52;c;QQ==\x07\x1b]52;c;QQ==\x07\x1b]52;c;Qg==\x07\x1b]52;c;QQ==\x07");
    term.process(b"\x1b]52;c;QQ==\x07\x1b]52;c;Qg==\x07");
    let texts: Vec<_> = term
        .effects
        .clipboard_requests
        .iter()
        .map(|request| match request {
            ClipboardRequest::Write { text, .. } => text.as_str(),
            _ => panic!("expected a clipboard write"),
        })
        .collect();
    assert_eq!(texts, ["A", "B", "A", "B"]);
}

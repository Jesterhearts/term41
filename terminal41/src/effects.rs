use crate::graphics::KittyFileRequest;
use crate::io::clipboard::ClipboardRequest;

/// Clipboard operation already allowed by policy, ordered with PTY replies.
#[derive(Debug, PartialEq, Eq)]
pub struct ImmediateClipboardRequest {
    /// Number of host bytes that precede this operation in the batch.
    pub after_host_bytes: usize,
    pub request: ClipboardRequest,
}

/// Host-facing side effects produced while applying terminal input.
#[derive(Debug, Default)]
pub struct TerminalEffects {
    /// Bytes that must be written back to the PTY, such as query replies.
    pub host_bytes: Vec<u8>,
    /// True when terminal state changed in a way that can affect host-side
    /// input routing or cached editor UI.
    pub input_context_changed: bool,
    /// Latest host-driven geometry request emitted by VT controls such as
    /// DECSNLS / DECSCPP.
    pub resize_request: Option<(u32, u32)>,
    /// True if at least one BEL was seen while producing this batch.
    pub bell: bool,
    /// Clipboard operations to apply in order, without a permission prompt.
    pub immediate_clipboard_requests: Vec<ImmediateClipboardRequest>,
    /// Host-driven OSC 52 clipboard requests that need app-level approval.
    pub clipboard_requests: Vec<ClipboardRequest>,
    /// Host-driven kitty graphics file reads that need app-level approval.
    pub kitty_file_requests: Vec<KittyFileRequest>,
}

impl TerminalEffects {
    /// Return whether this batch produced no host-visible side effects.
    pub fn is_empty(&self) -> bool {
        self.host_bytes.is_empty()
            && !self.input_context_changed
            && self.resize_request.is_none()
            && !self.bell
            && self.immediate_clipboard_requests.is_empty()
            && self.clipboard_requests.is_empty()
            && self.kitty_file_requests.is_empty()
    }

    /// Append another batch, keeping clipboard requests positioned relative
    /// to their PTY replies. Preserve the latest resize request and any bell.
    pub fn extend(
        &mut self,
        other: Self,
    ) {
        let host_bytes_before = self.host_bytes.len();
        self.immediate_clipboard_requests.extend(
            other
                .immediate_clipboard_requests
                .into_iter()
                .map(|mut request| {
                    request.after_host_bytes += host_bytes_before;
                    request
                }),
        );
        self.host_bytes.extend(other.host_bytes);
        self.input_context_changed |= other.input_context_changed;
        if other.resize_request.is_some() {
            self.resize_request = other.resize_request;
        }
        self.bell |= other.bell;
        self.clipboard_requests.extend(other.clipboard_requests);
        self.kitty_file_requests.extend(other.kitty_file_requests);
    }
}

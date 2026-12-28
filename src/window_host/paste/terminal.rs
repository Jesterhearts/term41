use std::time::Duration;
use std::time::Instant;

use clip41::ClipboardKind;
use terminal41::C1Mode;

use super::PasteFailure;
use super::PendingLocalPaste;
use super::PendingPasteInput;
use super::fail_local_paste;
use crate::window_host::InputEndpoint;
use crate::window_host::InputRuntime;
use crate::window_host::PermissionDecision;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::input::reset_viewport_and_invalidate;
use crate::window_host::terminal_state::PASTE_TARGET_CHANGED;
use crate::window_host::terminal_state::PasteId;
use crate::window_host::terminal_state::PasteTerminalState;

pub(super) const MAX_RAW_PASTE_REVIEW_BYTES: usize = 16 * 1024;
pub(crate) enum PreparedTerminalPaste {
    Kitty {
        c1: C1Mode,
        kind: ClipboardKind,
        formats: clip41::mime::PasteFormats,
    },
    Bytes(Vec<u8>, Option<C1Mode>),
    Review(String),
}

pub(super) fn prepare_terminal_paste(
    bracketed: bool,
    c1: C1Mode,
    text: Option<String>,
) -> Result<PreparedTerminalPaste, &'static str> {
    let text = super::clipboard_text(text)?;
    if bracketed {
        let mut bytes = Vec::with_capacity(text.len() + 12);
        terminal41::io::clipboard::paste(&mut bytes, c1, true, &text);
        // Scrubbing end markers can leave a small payload in a large
        // allocation.
        bytes.shrink_to_fit();
        return Ok(PreparedTerminalPaste::Bytes(bytes, Some(c1)));
    }
    if text.chars().any(|ch| ch != '\t' && ch.is_control()) {
        if text.len() > MAX_RAW_PASTE_REVIEW_BYTES {
            return Err("Paste is too large to review without bracketed paste");
        }
        return Ok(PreparedTerminalPaste::Review(text));
    }
    Ok(PreparedTerminalPaste::Bytes(text.into_bytes(), None))
}

pub(super) fn finish_kitty_paste(
    endpoint: &mut InputEndpoint,
    target: PasteTerminalState,
    c1: C1Mode,
    kind: ClipboardKind,
    formats: clip41::mime::PasteFormats,
) -> Result<(), &'static str> {
    let mut nonce = [0; 24];
    let random = getrandom::fill(&mut nonce).ok().map(|()| nonce);
    let recipient = target
        .foreground()
        .map(|group| (endpoint.foreground.clone(), group));
    let mut terminal = endpoint.terminal.lock();
    if !endpoint.paste_target_matches(target, &terminal) || terminal.pane().modes.c1_mode != c1 {
        return Err(PASTE_TARGET_CHANGED);
    }
    let bytes = terminal.kitty_paste_event(kind, formats, recipient, random);
    drop(terminal);
    finish_terminal_paste(endpoint, target, bytes, Some(c1))
}

pub(super) enum TerminalPastePhase {
    Reading,
    Reviewing(RawPasteReview),
}

pub(super) const RAW_PASTE_REVIEW_IDLE: Duration = Duration::from_secs(60);
pub(super) const RAW_PASTE_REVIEW_LIFETIME: Duration = Duration::from_secs(5 * 60);

pub(super) struct RawPasteReview {
    pub(super) deadline: Instant,
    expires_at: Instant,
    reviewed_bytes: usize,
}

impl RawPasteReview {
    pub(super) fn new(requested_at: Instant) -> Self {
        Self {
            deadline: requested_at + RAW_PASTE_REVIEW_IDLE,
            expires_at: requested_at + RAW_PASTE_REVIEW_LIFETIME,
            reviewed_bytes: 0,
        }
    }

    fn can_advance(
        &self,
        now: Instant,
        reviewed_bytes: usize,
    ) -> bool {
        now < self.deadline && reviewed_bytes > self.reviewed_bytes
    }

    pub(super) fn advance(
        &mut self,
        now: Instant,
        reviewed_bytes: usize,
    ) {
        if self.can_advance(now, reviewed_bytes) {
            self.reviewed_bytes = reviewed_bytes;
            self.deadline = (now + RAW_PASTE_REVIEW_IDLE).min(self.expires_at);
        }
    }
}

pub(in crate::window_host) fn advance_raw_paste_review(
    input: &mut InputRuntime,
    tab_id: ViewId,
    id: PasteId,
    target: PasteTerminalState,
    now: Instant,
    reviewed_bytes: usize,
) {
    if input.active_tab != Some(tab_id)
        || input.closing_tabs.contains(&tab_id)
        || input.pending_tab_focus.is_some()
    {
        return;
    }
    let Some(endpoint) = input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if !endpoint.paste_target_matches(target, &endpoint.terminal.lock()) {
        return;
    }
    let Some(PendingLocalPaste {
        id: pending_id,
        input: PendingPasteInput::Terminal(_, TerminalPastePhase::Reviewing(review)),
        ..
    }) = &mut endpoint.pending_local_paste
    else {
        return;
    };
    if *pending_id == id {
        review.advance(now, reviewed_bytes);
    }
}

pub(in crate::window_host) fn raw_paste_pending(
    input: &InputRuntime,
    tab_id: ViewId,
    id: PasteId,
) -> bool {
    input.endpoints.get(&tab_id).is_some_and(|endpoint| {
        endpoint
            .pending_local_paste
            .as_ref()
            .is_some_and(|pending| pending.id == id && pending.review().is_some())
    })
}

pub(in crate::window_host) fn resolve_raw_paste(
    host: &mut WindowHost,
    tab_id: ViewId,
    id: PasteId,
    target: PasteTerminalState,
    text: String,
    decision: PermissionDecision,
) {
    let active = host.input.active_tab == Some(tab_id);
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let Some(deadline) = endpoint
        .pending_local_paste
        .as_ref()
        .filter(|pending| pending.id == id)
        .and_then(PendingLocalPaste::review)
        .map(|review| review.deadline)
    else {
        return;
    };
    let Some(pending) = endpoint.pending_local_paste.take() else {
        return;
    };
    let result = if decision == PermissionDecision::Deny {
        Err("Paste canceled")
    } else if Instant::now() >= deadline {
        Err("Clipboard paste request expired")
    } else if !active
        || host.input.closing_tabs.contains(&tab_id)
        || host.input.pending_tab_focus.is_some()
    {
        Err(PASTE_TARGET_CHANGED)
    } else {
        finish_terminal_paste(endpoint, target, text.into_bytes(), None)
    };
    if let Err(reason) = result {
        fail_local_paste(host, tab_id, &pending, reason, PasteFailure::Review);
    }
}

pub(super) fn finish_terminal_paste(
    endpoint: &mut InputEndpoint,
    target: PasteTerminalState,
    bytes: Vec<u8>,
    framing: Option<C1Mode>,
) -> Result<(), &'static str> {
    let mut terminal = endpoint.terminal.lock();
    if !endpoint.paste_target_matches(target, &terminal)
        || (target.bracketed() || target.paste_events()).then_some(terminal.pane().modes.c1_mode)
            != framing
    {
        return Err(PASTE_TARGET_CHANGED);
    }
    if bytes.is_empty()
        || (target.bracketed()
            && matches!(
                bytes.as_slice(),
                b"\x1b[200~\x1b[201~" | b"\x9b200~\x9b201~"
            ))
    {
        return Err("Clipboard paste contained no usable text");
    }
    endpoint
        .writer
        .finish_deferred_paste_owned(bytes, target.bracketed() && !target.paste_events())
        .map_err(|_| "Could not paste: terminal input is full or closed; queued input canceled")?;
    crate::window_host::shell_editing::invalidate_shell_submission(
        &mut endpoint.shell_editor.editing,
        &terminal,
    );
    reset_viewport_and_invalidate(&mut terminal);
    drop(terminal);
    crate::window_host::shell_editing::suspend_shell_editing_at(
        &mut endpoint.shell_editor.editing,
        target.prompt(),
    );
    endpoint.terminal_thread.notify();
    Ok(())
}

pub(in crate::window_host) fn raw_paste_permission_details(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        escaped.extend(ch.escape_debug());
        if ch == '\n' {
            escaped.push('\n');
        }
    }
    format!(
        "Paste control characters without bracketed paste? This may edit or submit commands \
         immediately.\nClipboard text (escaped):\n{escaped}"
    )
}

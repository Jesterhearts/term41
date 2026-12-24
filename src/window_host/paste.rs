use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use clip41::ClipboardKind;
use input_encoding41::ctrl_byte;
use input_encoding41::latin_shortcut_letter;
use smol_str::SmolStr;
use terminal41::C1Mode;
use terminal41::Terminal;
use terminal41::view::SearchAction;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use super::InputEndpoint;
use super::InputRuntime;
use super::KeyboardRuntime;
use super::PermissionDecision;
use super::PermissionRequest;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::command_editor_input_allowed;
use super::input::editor::EditorInputOrigin;
use super::input::editor::handle_command_editor_input;
use super::input::handle_search_key;
use super::input::reset_viewport_and_invalidate;
use super::keyboard::discard_unforwarded_input;
use crate::window_host::command_runtime::command_editor_config;
use crate::window_host::interaction::show_toast;
use crate::window_host::state::MouseRuntime;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalPasteDestination {
    Terminal,
    Editor,
    Search,
}

enum LocalPasteTarget {
    Terminal(PasteTerminalState, C1Mode, ClipboardKind),
    Editor(PasteTerminalState),
    Search,
}

pub(crate) enum PreparedLocalPaste {
    Kitty(
        PasteTerminalState,
        C1Mode,
        ClipboardKind,
        clip41::mime::PasteFormats,
    ),
    Terminal(PasteTerminalState, Vec<u8>, Option<C1Mode>),
    Review(PasteTerminalState, String),
    Editor(PasteTerminalState, String),
    Search(String),
    Rejected(LocalPasteDestination, &'static str),
}

impl PreparedLocalPaste {
    fn destination(&self) -> LocalPasteDestination {
        match self {
            Self::Terminal(..) | Self::Review(..) | Self::Kitty(..) => {
                LocalPasteDestination::Terminal
            }
            Self::Editor(..) => LocalPasteDestination::Editor,
            Self::Search(_) => LocalPasteDestination::Search,
            Self::Rejected(destination, _) => *destination,
        }
    }
}

fn prepare_local_paste(
    target: LocalPasteTarget,
    text: Option<String>,
) -> PreparedLocalPaste {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        let destination = match target {
            LocalPasteTarget::Terminal(..) => LocalPasteDestination::Terminal,
            LocalPasteTarget::Editor(_) => LocalPasteDestination::Editor,
            LocalPasteTarget::Search => LocalPasteDestination::Search,
        };
        return PreparedLocalPaste::Rejected(destination, "Clipboard paste returned no text");
    };
    let (target, c1) = match target {
        LocalPasteTarget::Search => return PreparedLocalPaste::Search(text),
        LocalPasteTarget::Editor(state) => return PreparedLocalPaste::Editor(state, text),
        LocalPasteTarget::Terminal(state, c1, _) => (state, c1),
    };
    if target.bracketed {
        let mut bytes = Vec::with_capacity(text.len() + 12);
        terminal41::io::clipboard::paste(&mut bytes, c1, true, &text);
        // The writer accounts for length. Scrubbing repeated end markers
        // can leave a small payload backed by a large clipboard allocation.
        bytes.shrink_to_fit();
        return PreparedLocalPaste::Terminal(target, bytes, Some(c1));
    }
    if text.chars().any(|ch| ch != '\t' && ch.is_control()) {
        if text.len() > MAX_RAW_PASTE_REVIEW_BYTES {
            return PreparedLocalPaste::Rejected(
                LocalPasteDestination::Terminal,
                "Paste is too large to review without bracketed paste",
            );
        }
        return PreparedLocalPaste::Review(target, text);
    }
    PreparedLocalPaste::Terminal(target, text.into_bytes(), None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PasteTerminalState {
    alternate: bool,
    bracketed: bool,
    paste_events: bool,
    phase: terminal41::ShellIntegrationPhase,
    prompt: Option<u64>,
    // Job control can redirect input before new prompt metadata arrives.
    foreground: Option<u32>,
}

impl PasteTerminalState {
    pub(super) fn prompt(self) -> Option<u64> {
        self.prompt
    }

    pub(super) fn capture(
        terminal: &Terminal,
        endpoint: &InputEndpoint,
    ) -> Self {
        Self {
            alternate: terminal.on_alt_screen(),
            bracketed: terminal.modes.bracketed_paste,
            paste_events: terminal.paste_events_enabled(),
            phase: terminal.metadata.shell_integration_phase,
            prompt: terminal.shell_prompt_id(),
            foreground: endpoint.foreground.process_group(),
        }
    }

    pub(super) fn matches(
        self,
        terminal: &Terminal,
        endpoint: &InputEndpoint,
    ) -> bool {
        !endpoint.route.exited.load(Ordering::Acquire) && Self::capture(terminal, endpoint) == self
    }

    pub(super) fn bracketed(self) -> bool {
        self.bracketed
    }
}

pub(super) const PASTE_TARGET_CHANGED: &str = "Paste canceled because the terminal state changed";
pub(super) const EDITOR_PASTE_UNAVAILABLE: &str =
    "Paste canceled because the command editor closed";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditorPasteOutcome {
    Applied,
    Queued,
}

pub(crate) struct PendingLocalPaste {
    requested_at: Instant,
    skip_submit_guard: bool,
    input: PendingPasteInput,
}

enum PendingPasteInput {
    Terminal(TerminalPastePhase),
    Editor(Vec<DeferredEditorAction>),
    Search(Vec<(Key, ModifiersState)>),
}

enum TerminalPastePhase {
    Reading,
    Reviewing(RawPasteReview),
}

impl PendingLocalPaste {
    pub(super) fn destination(&self) -> LocalPasteDestination {
        match self.input {
            PendingPasteInput::Terminal(_) => LocalPasteDestination::Terminal,
            PendingPasteInput::Editor(_) => LocalPasteDestination::Editor,
            PendingPasteInput::Search(_) => LocalPasteDestination::Search,
        }
    }

    fn review(&self) -> Option<&RawPasteReview> {
        let PendingPasteInput::Terminal(TerminalPastePhase::Reviewing(review)) = &self.input else {
            return None;
        };
        Some(review)
    }
}

pub(super) enum DeferredEditorAction {
    Key {
        key: Key,
        produced_text: Option<SmolStr>,
        modifiers: ModifiersState,
        origin: EditorInputOrigin,
    },
    Paste {
        text: String,
        target: PasteTerminalState,
    },
}

pub(super) fn pending_editor_actions(
    endpoint: &mut InputEndpoint
) -> Option<&mut Vec<DeferredEditorAction>> {
    let pending = endpoint.pending_local_paste.as_mut()?;
    match &mut pending.input {
        PendingPasteInput::Editor(actions) => Some(actions),
        _ => None,
    }
}

pub(crate) fn request_editor_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    kind: ClipboardKind,
) -> bool {
    if !command_editor_config(&host.render).enabled {
        return false;
    }
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return false;
    };
    crate::window_host::shell_editing::adopt_shell_input(target);
    if !crate::window_host::shell_editing::shell_editing_active(target)
        || !command_editor_input_allowed(&target.terminal.lock())
    {
        return false;
    }
    request_local_paste(host, tab_id, kind, LocalPasteDestination::Editor);
    true
}

pub(crate) fn request_local_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    kind: ClipboardKind,
    destination: LocalPasteDestination,
) {
    host.keyboard.rejected_paste_submit = None;
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if endpoint.pending_local_paste.is_some() {
        reject_local_paste(
            host,
            tab_id,
            destination,
            "A clipboard read is already pending",
        );
        return;
    }
    let terminal = endpoint.terminal.lock();
    let destination = if destination == LocalPasteDestination::Editor
        && super::shell_editing::editor_paste_uses_terminal_brackets(endpoint, &terminal)
    {
        LocalPasteDestination::Terminal
    } else {
        destination
    };
    if destination == LocalPasteDestination::Terminal
        && endpoint.writer.begin_deferred_write().is_err()
    {
        drop(terminal);
        reject_local_paste(
            host,
            tab_id,
            destination,
            "Could not paste: terminal input is unavailable",
        );
        return;
    }
    let proxy = host.render.event_proxy.clone();
    let requested_at = Instant::now();
    let (target, input) = match destination {
        LocalPasteDestination::Terminal => (
            LocalPasteTarget::Terminal(
                PasteTerminalState::capture(&terminal, endpoint),
                terminal.modes.c1_mode,
                kind,
            ),
            PendingPasteInput::Terminal(TerminalPastePhase::Reading),
        ),
        LocalPasteDestination::Editor => (
            LocalPasteTarget::Editor(PasteTerminalState::capture(&terminal, endpoint)),
            PendingPasteInput::Editor(Vec::new()),
        ),
        LocalPasteDestination::Search => (
            LocalPasteTarget::Search,
            PendingPasteInput::Search(Vec::new()),
        ),
    };
    let started = if let LocalPasteTarget::Terminal(state, c1, selection) = target
        && state.paste_events
    {
        let scope = terminal.paste_scope();
        terminal.clipboard.paste_formats(
            selection,
            scope,
            requested_at + LOCAL_PASTE_TIMEOUT,
            move |formats| {
                let paste = match formats {
                    Some(formats) => PreparedLocalPaste::Kitty(state, c1, selection, formats),
                    None => PreparedLocalPaste::Rejected(
                        LocalPasteDestination::Terminal,
                        "Clipboard paste returned no formats",
                    ),
                };
                proxy.send_tab_event(
                    tab_id,
                    TabMessage::LocalPasteReady {
                        requested_at,
                        paste,
                    },
                );
            },
        )
    } else {
        terminal.clipboard.read_text_async(kind, move |text| {
            // The platform clipboard worker scans and frames the paste before
            // waking the window. Only the in-memory backend calls us inline.
            let paste = prepare_local_paste(target, text);
            proxy.send_tab_event(
                tab_id,
                TabMessage::LocalPasteReady {
                    requested_at,
                    paste,
                },
            );
        })
    };
    drop(terminal);
    if started {
        endpoint.pending_local_paste = Some(PendingLocalPaste {
            requested_at,
            skip_submit_guard: false,
            input,
        });
    } else {
        if destination == LocalPasteDestination::Terminal {
            endpoint.writer.cancel_deferred_write();
        }
        reject_local_paste(
            host,
            tab_id,
            destination,
            "Could not paste: clipboard is busy or unavailable",
        );
    }
}

const REJECTED_PASTE_SUBMIT_WINDOW: Duration = Duration::from_millis(250);

fn arm_rejected_paste_submit(
    keyboard: &mut KeyboardRuntime,
    tab_id: TabId,
    destination: LocalPasteDestination,
) {
    if destination != LocalPasteDestination::Search {
        keyboard.rejected_paste_submit =
            Some((tab_id, Instant::now() + REJECTED_PASTE_SUBMIT_WINDOW));
    }
}

fn reject_local_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    destination: LocalPasteDestination,
    reason: &str,
) {
    if host.input.active_tab == Some(tab_id) {
        arm_rejected_paste_submit(&mut host.keyboard, tab_id, destination);
    }
    show_paste_cancellation(host, reason, false);
}

pub(crate) fn note_input_after_paste(host: &mut WindowHost) {
    host.keyboard.rejected_paste_submit = None;
    if let Some(tab_id) = host.input.active_tab
        && let Some(endpoint) = host.input.endpoints.get_mut(&tab_id)
        && let Some(pending) = endpoint.pending_local_paste.as_mut()
    {
        pending.skip_submit_guard = true;
    }
}

pub(super) fn is_paste_submit_key(
    key: &Key,
    physical: PhysicalKey,
    modifiers: ModifiersState,
    editor: bool,
) -> bool {
    if modifiers.intersects(ModifiersState::ALT | ModifiersState::SUPER) {
        return false;
    }
    if matches!(key, Key::Named(NamedKey::Enter))
        || physical == PhysicalKey::Code(KeyCode::NumpadEnter)
    {
        return !(editor && modifiers.shift_key() && !modifiers.control_key());
    }
    modifiers.control_key()
        && match key {
            Key::Character(text) => {
                matches!(text.as_str(), "\r" | "\n")
                    || matches!(ctrl_byte(text), Some(b'\r' | b'\n'))
                    || matches!(
                        latin_shortcut_letter(key.into(), physical.into()),
                        Some('m' | 'j')
                    )
            }
            _ => false,
        }
}

pub(super) fn legacy_paste_submit_bytes(bytes: &[u8]) -> bool {
    matches!(bytes, b"\r" | b"\n" | b"\r\n")
}

pub(super) fn cancel_rejected_paste_submit(
    host: &mut WindowHost,
    physical: PhysicalKey,
) {
    note_input_after_paste(host);
    host.keyboard.local_keys.remove(&physical);
    show_toast(
        host,
        "Clipboard paste failed; submission canceled. Press Enter again to submit.",
    );
}

// Bound how long later terminal writes can wait for the clipboard.
const LOCAL_PASTE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_RAW_PASTE_REVIEW_BYTES: usize = 16 * 1024;
// The editor rebuilds syntax spans for the whole draft on the window thread.
pub(super) const MAX_EDITOR_PASTE_BYTES: usize = 64 * 1024;
// The Find matcher builds a prefix table for the entire query on each edit.
const MAX_FIND_PASTE_QUERY_BYTES: usize = 16 * 1024;
const RAW_PASTE_REVIEW_IDLE: Duration = Duration::from_secs(60);
const RAW_PASTE_REVIEW_LIFETIME: Duration = Duration::from_secs(5 * 60);

struct RawPasteReview {
    deadline: Instant,
    expires_at: Instant,
    reviewed_bytes: usize,
}

impl RawPasteReview {
    fn new(requested_at: Instant) -> Self {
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

    fn advance(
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

pub(super) fn advance_raw_paste_review(
    input: &mut InputRuntime,
    tab_id: TabId,
    requested_at: Instant,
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
    if !raw_paste_target_matches(endpoint, target) {
        return;
    }
    let Some(PendingLocalPaste {
        requested_at: pending_at,
        input: PendingPasteInput::Terminal(TerminalPastePhase::Reviewing(review)),
        ..
    }) = &mut endpoint.pending_local_paste
    else {
        return;
    };
    if *pending_at == requested_at && review.can_advance(now, reviewed_bytes) {
        review.advance(now, reviewed_bytes);
    }
}

pub(crate) fn expire_local_pastes(
    host: &mut WindowHost,
    now: Instant,
) -> Option<Instant> {
    let mut next_deadline = None;
    let mut active_timed_out = false;
    let mut canceled_input = false;
    let mut expired_consent = false;
    for (&tab_id, endpoint) in &mut host.input.endpoints {
        let Some(pending) = &endpoint.pending_local_paste else {
            continue;
        };
        let review = pending.review();
        let deadline = review.map_or(pending.requested_at + LOCAL_PASTE_TIMEOUT, |review| {
            review.deadline
        });
        if now >= deadline || (review.is_some() && endpoint.route.exited.load(Ordering::Acquire)) {
            expired_consent |= review.is_some();
            let pending = endpoint.pending_local_paste.take().unwrap();
            let canceled = cancel_pending_paste(
                endpoint,
                &pending,
                (&mut host.keyboard, &mut host.mouse),
                tab_id,
            );
            canceled_input |= canceled;
            if host.input.active_tab == Some(tab_id) {
                active_timed_out = true;
                if !pending.skip_submit_guard {
                    arm_rejected_paste_submit(&mut host.keyboard, tab_id, pending.destination());
                }
            }
        } else {
            next_deadline =
                Some(next_deadline.map_or(deadline, |next: Instant| next.min(deadline)));
        }
    }
    if expired_consent {
        super::permissions::discard_stale_raw_paste_permissions(host);
    }
    if active_timed_out || canceled_input {
        show_paste_cancellation(host, "Clipboard paste request expired", canceled_input);
    }
    next_deadline
}

fn cancel_pending_paste(
    endpoint: &mut InputEndpoint,
    pending: &PendingLocalPaste,
    devices: (&mut KeyboardRuntime, &mut MouseRuntime),
    tab_id: TabId,
) -> bool {
    // The queued input may submit a command that depended on the pasted text.
    match &pending.input {
        PendingPasteInput::Terminal(_) => {
            let canceled = endpoint.writer.cancel_deferred_write();
            discard_unforwarded_input(devices, tab_id);
            canceled
        }
        PendingPasteInput::Editor(actions) => !actions.is_empty(),
        PendingPasteInput::Search(keys) => {
            replay_search_keys(&mut endpoint.terminal.lock(), keys);
            false
        }
    }
}

pub(super) fn cancel_raw_paste_on_detach(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    if let Some(endpoint) = host.input.endpoints.get_mut(&tab_id)
        && let Some(pending) = endpoint
            .pending_local_paste
            .take_if(|paste| paste.review().is_some())
    {
        cancel_pending_paste(
            endpoint,
            &pending,
            (&mut host.keyboard, &mut host.mouse),
            tab_id,
        );
    }
}

pub(super) fn cancel_paste_for_interrupt(
    endpoint: &mut InputEndpoint,
    devices: (&mut KeyboardRuntime, &mut MouseRuntime),
    tab_id: TabId,
) -> bool {
    if let Some(pending) = endpoint
        .pending_local_paste
        .take_if(|paste| paste.destination() != LocalPasteDestination::Search)
    {
        cancel_pending_paste(endpoint, &pending, devices, tab_id);
        return pending.review().is_some();
    }
    false
}

fn show_paste_cancellation(
    host: &mut WindowHost,
    reason: &str,
    canceled_input: bool,
) {
    if canceled_input {
        show_toast(host, format!("{reason}; queued input canceled"));
    } else {
        show_toast(host, reason);
    }
}

pub(crate) fn finish_local_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    requested_at: Instant,
    paste: PreparedLocalPaste,
) {
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let Some(mut pending) = endpoint.pending_local_paste.take_if(|pending| {
        pending.requested_at == requested_at
            && pending.destination() == paste.destination()
            && pending.review().is_none()
    }) else {
        return;
    };
    let exited = paste.destination() != LocalPasteDestination::Search
        && endpoint.route.exited.load(Ordering::Acquire);
    let active = host.input.active_tab == Some(tab_id);
    let result = if exited {
        Err("Paste canceled because the child process exited")
    } else if !active {
        Err("Paste canceled because the tab is no longer active")
    } else if requested_at.elapsed() >= LOCAL_PASTE_TIMEOUT {
        Err("Clipboard paste request expired")
    } else {
        match (paste, &mut pending.input) {
            (
                PreparedLocalPaste::Kitty(target, c1, kind, formats),
                PendingPasteInput::Terminal(TerminalPastePhase::Reading),
            ) => {
                let mut nonce = [0; 24];
                let random = getrandom::fill(&mut nonce).ok().map(|()| nonce);
                let recipient = target
                    .foreground
                    .map(|group| (endpoint.foreground.clone(), group));
                let mut terminal = endpoint.terminal.lock();
                if !target.matches(&terminal, endpoint) || terminal.modes.c1_mode != c1 {
                    Err(PASTE_TARGET_CHANGED)
                } else {
                    let bytes = terminal.kitty_paste_event(kind, formats, recipient, random);
                    drop(terminal);
                    finish_terminal_paste(endpoint, target, bytes, Some(c1))
                }
            }
            (PreparedLocalPaste::Rejected(_, reason), _) => Err(reason),
            (PreparedLocalPaste::Search(text), PendingPasteInput::Search(keys)) => {
                apply_search_paste(endpoint, &text, keys)
            }
            (PreparedLocalPaste::Editor(target, text), PendingPasteInput::Editor(actions)) => {
                match crate::window_host::command_runtime::insert_command_editor_paste(
                    host,
                    tab_id,
                    text,
                    Some(target),
                ) {
                    Ok(EditorPasteOutcome::Applied) => {
                        replay_editor_actions(host, tab_id, target, std::mem::take(actions));
                        return;
                    }
                    Ok(EditorPasteOutcome::Queued) => Err(EDITOR_PASTE_UNAVAILABLE),
                    Err(reason) => Err(reason),
                }
            }
            (
                PreparedLocalPaste::Review(target, text),
                PendingPasteInput::Terminal(TerminalPastePhase::Reading),
            ) => {
                if !raw_paste_target_matches(endpoint, target) {
                    Err(PASTE_TARGET_CHANGED)
                } else {
                    pending.input = PendingPasteInput::Terminal(TerminalPastePhase::Reviewing(
                        RawPasteReview::new(requested_at),
                    ));
                    endpoint.pending_local_paste = Some(pending);
                    crate::window_host::permissions::request_permission(
                        host,
                        tab_id,
                        PermissionRequest::RawPaste {
                            requested_at,
                            target,
                            text,
                        },
                    );
                    return;
                }
            }
            (
                PreparedLocalPaste::Terminal(target, bytes, c1),
                PendingPasteInput::Terminal(TerminalPastePhase::Reading),
            ) => finish_terminal_paste(endpoint, target, bytes, c1),
            _ => unreachable!("the clipboard reply matched the pending paste destination"),
        }
    };
    if let Err(reason) = result {
        fail_local_paste(
            host,
            tab_id,
            &pending,
            reason,
            PasteFailure::ClipboardReply { exited },
        );
    }
    host.notify_interaction_changed();
}

enum PasteFailure {
    ClipboardReply { exited: bool },
    Review,
}

fn fail_local_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    pending: &PendingLocalPaste,
    reason: &'static str,
    failure: PasteFailure,
) {
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let canceled = cancel_pending_paste(
        endpoint,
        pending,
        (&mut host.keyboard, &mut host.mouse),
        tab_id,
    );
    let active = host.input.active_tab == Some(tab_id);
    let (arm_submit, report) = match failure {
        PasteFailure::ClipboardReply { exited } => (
            active && !exited && !pending.skip_submit_guard,
            !exited || canceled,
        ),
        PasteFailure::Review => (active, active),
    };
    if arm_submit {
        arm_rejected_paste_submit(&mut host.keyboard, tab_id, pending.destination());
    }
    if report {
        show_paste_cancellation(host, reason, canceled);
    }
}

pub(super) fn raw_paste_pending(
    input: &InputRuntime,
    tab_id: TabId,
    requested_at: Instant,
) -> bool {
    input.endpoints.get(&tab_id).is_some_and(|endpoint| {
        endpoint
            .pending_local_paste
            .as_ref()
            .is_some_and(|pending| {
                pending.review().is_some() && pending.requested_at == requested_at
            })
    })
}

fn raw_paste_target_matches(
    endpoint: &InputEndpoint,
    target: PasteTerminalState,
) -> bool {
    target.matches(&endpoint.terminal.lock(), endpoint)
}

pub(super) fn resolve_raw_paste(
    host: &mut WindowHost,
    tab_id: TabId,
    requested_at: Instant,
    target: PasteTerminalState,
    text: String,
    decision: PermissionDecision,
) {
    let active = host.input.active_tab == Some(tab_id);
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let Some(pending) = endpoint
        .pending_local_paste
        .take_if(|pending| pending.requested_at == requested_at && pending.review().is_some())
    else {
        return;
    };
    let review = pending.review().unwrap();
    let result = if decision == PermissionDecision::Deny {
        Err("Paste canceled")
    } else if Instant::now() >= review.deadline {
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

fn finish_terminal_paste(
    endpoint: &mut InputEndpoint,
    target: PasteTerminalState,
    bytes: Vec<u8>,
    framing: Option<C1Mode>,
) -> Result<(), &'static str> {
    let mut terminal = endpoint.terminal.lock();
    if !target.matches(&terminal, endpoint)
        || (target.bracketed || target.paste_events).then_some(terminal.modes.c1_mode) != framing
    {
        return Err(PASTE_TARGET_CHANGED);
    }
    if bytes.is_empty()
        || (target.bracketed
            && matches!(
                bytes.as_slice(),
                b"\x1b[200~\x1b[201~" | b"\x9b200~\x9b201~"
            ))
    {
        return Err("Clipboard paste contained no usable text");
    }
    endpoint
        .writer
        .finish_deferred_paste_owned(bytes, target.bracketed && !target.paste_events)
        .map_err(|_| "Could not paste: terminal input is full or closed; queued input canceled")?;
    super::shell_editing::invalidate_shell_submission(&mut endpoint.shell_editing, &terminal);
    reset_viewport_and_invalidate(&mut terminal);
    drop(terminal);
    super::shell_editing::suspend_shell_editing_at(&mut endpoint.shell_editing, target.prompt);
    endpoint.terminal_thread.notify();
    Ok(())
}

pub(super) fn queue_search_key_during_paste(
    endpoint: &mut InputEndpoint,
    key: &Key,
    modifiers: ModifiersState,
    closes_search: bool,
) -> bool {
    let Some(PendingLocalPaste {
        input: PendingPasteInput::Search(keys),
        ..
    }) = &mut endpoint.pending_local_paste
    else {
        return false;
    };
    if !closes_search {
        keys.push((key.clone(), modifiers));
        return true;
    }
    let keys = std::mem::take(keys);
    endpoint.pending_local_paste = None;
    replay_search_keys(&mut endpoint.terminal.lock(), &keys);
    false
}

pub(super) fn discard_search_paste(endpoint: &mut InputEndpoint) {
    endpoint
        .pending_local_paste
        .take_if(|pending| pending.destination() == LocalPasteDestination::Search);
}

fn apply_search_paste(
    endpoint: &InputEndpoint,
    text: &str,
    keys: &[(Key, ModifiersState)],
) -> Result<(), &'static str> {
    let mut terminal = endpoint.terminal.lock();
    if !terminal.search().is_active() {
        return Ok(());
    }
    let remaining = MAX_FIND_PASTE_QUERY_BYTES.saturating_sub(terminal.search().query().len());
    if text.len() > remaining {
        return Err("Clipboard text would make the Find query too long");
    }
    terminal.update_search(SearchAction::Append(text));
    replay_search_keys(&mut terminal, keys);
    Ok(())
}

fn replay_search_keys(
    terminal: &mut Terminal,
    keys: &[(Key, ModifiersState)],
) {
    if !terminal.search().is_active() {
        return;
    }
    for (key, modifiers) in keys {
        handle_search_key(terminal, key, *modifiers);
    }
}

fn replay_editor_actions(
    host: &mut WindowHost,
    tab_id: TabId,
    target: PasteTerminalState,
    actions: Vec<DeferredEditorAction>,
) {
    let mut actions = actions.into_iter();
    while let Some(action) = actions.next() {
        let endpoint = &host.input.endpoints[&tab_id];
        if !target.matches(&endpoint.terminal.lock(), endpoint) {
            show_toast(
                host,
                "Queued editor actions canceled because the terminal state changed",
            );
            break;
        }
        let result = match action {
            DeferredEditorAction::Key {
                key,
                modifiers,
                origin,
                produced_text,
            } => handle_command_editor_input(
                host,
                tab_id,
                &key,
                modifiers,
                produced_text.as_ref(),
                origin.replayed(),
                Some(target),
            ),
            DeferredEditorAction::Paste { text, target } => {
                crate::window_host::command_runtime::insert_command_editor_paste(
                    host,
                    tab_id,
                    text,
                    Some(target),
                )
                .and_then(|outcome| match outcome {
                    EditorPasteOutcome::Applied => Ok(true),
                    EditorPasteOutcome::Queued => Err(EDITOR_PASTE_UNAVAILABLE),
                })
            }
        };
        match result {
            Ok(true)
                if crate::window_host::shell_editing::shell_editing_active(
                    &host.input.endpoints[&tab_id],
                ) => {}
            Ok(false) => {
                show_toast(
                    host,
                    "Queued input canceled: a key requires native shell editing",
                );
                break;
            }
            Ok(true) => {
                if actions.len() != 0 {
                    show_toast(
                        host,
                        "Queued editor actions canceled after leaving the editor",
                    );
                }
                break;
            }
            Err(error) => {
                show_paste_cancellation(host, error, actions.len() != 0);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use terminal41::test_support::TestTerm;
    #[cfg(unix)]
    use winit::event::MouseButton;
    #[cfg(unix)]
    use winit::keyboard::KeyLocation;

    #[cfg(unix)]
    use super::super::input::InputSource;
    #[cfg(unix)]
    use super::super::input::handle_ime_commit;
    #[cfg(unix)]
    use super::super::input::handle_key_press;
    #[cfg(unix)]
    use super::super::input::handle_modifiers_changed;
    #[cfg(unix)]
    use super::super::input::route_local_input;
    #[cfg(unix)]
    use super::super::keyboard::handle_key_release;
    #[cfg(unix)]
    use super::super::test_support::PTY_MARKER;
    #[cfg(unix)]
    use super::super::test_support::capture_pty_input;
    #[cfg(unix)]
    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::press_ctrl_c;
    #[cfg(unix)]
    use super::super::test_support::press_test_key;
    #[cfg(unix)]
    use super::super::test_support::read_pty_until;
    #[cfg(unix)]
    use super::super::test_support::reserve_remaining_input;
    #[cfg(unix)]
    use super::super::test_support::test_pty;
    #[cfg(unix)]
    use super::super::test_support::write_pty_marker;
    use super::*;
    #[cfg(unix)]
    use crate::app_events::AppEvent;
    #[cfg(unix)]
    use crate::window_host::permissions::settle_permission_modal;
    #[cfg(unix)]
    use crate::window_host::test_support::attach_echo_pty;
    #[cfg(unix)]
    use crate::window_host::test_support::ready_echo_pty;

    #[cfg(unix)]
    #[test]
    fn rejected_terminal_paste_preserves_pending_shell_history() {
        use super::super::shell_editing::tests::assert_submitted_command_recalled;
        use super::super::shell_editing::tests::endpoint_with_pending_submission;

        let (mut endpoint, _pty) =
            endpoint_with_pending_submission(TabId(1), TestTerm::new_80x24());
        let target = PasteTerminalState::capture(&endpoint.terminal.lock(), &endpoint);
        let stale = PasteTerminalState {
            bracketed: !target.bracketed,
            ..target
        };
        assert_eq!(
            finish_terminal_paste(&mut endpoint, stale, b"later".to_vec(), None),
            Err("Paste canceled because the terminal state changed")
        );
        assert_eq!(
            finish_terminal_paste(&mut endpoint, target, Vec::new(), None),
            Err("Clipboard paste contained no usable text")
        );
        endpoint.writer.begin_deferred_write().unwrap();
        let reservations = reserve_remaining_input(&mut endpoint.writer);
        assert_eq!(
            finish_terminal_paste(&mut endpoint, target, b"later".to_vec(), None),
            Err("Could not paste: terminal input is full or closed; queued input canceled")
        );
        drop(reservations);
        assert_submitted_command_recalled(&mut endpoint);
    }

    #[test]
    fn raw_paste_review_cannot_extend_at_expiry_or_beyond_the_lifetime() {
        let request = Instant::now();
        let mut review = RawPasteReview::new(request);
        review.advance(request + RAW_PASTE_REVIEW_IDLE, 1);
        assert_eq!(review.deadline, request + RAW_PASTE_REVIEW_IDLE);

        let lifetime = request + RAW_PASTE_REVIEW_LIFETIME;
        let mut now = request + RAW_PASTE_REVIEW_IDLE / 2;
        let mut bytes = 0;
        while now < lifetime {
            bytes += 1;
            review.advance(now, bytes);
            assert_eq!(review.deadline, (now + RAW_PASTE_REVIEW_IDLE).min(lifetime));
            now += RAW_PASTE_REVIEW_IDLE / 2;
        }
        review.advance(lifetime, bytes + 1);
        assert_eq!(review.deadline, lifetime);
    }
    #[cfg(unix)]
    #[test]
    fn raw_paste_commits_before_enter_or_cancels_the_enter() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        for (clipboard, expire, expected) in [
            ("", false, b"|".as_slice()),
            ("arg", true, b"|"),
            ("arg", false, b"arg\r|"),
            ("a\t\u{100}", false, "a\t\u{100}\r|".as_bytes()),
        ] {
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .clipboard
                .set(ClipboardKind::Clipboard, clipboard);
            request_local_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Terminal,
            );
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            if expire {
                expire_local_pastes(&mut host, Instant::now() + LOCAL_PASTE_TIMEOUT);
            }
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
            let physical = PhysicalKey::Code(KeyCode::Enter);
            if expected == b"|" {
                press_test_key(&mut host, Key::Named(NamedKey::Enter), KeyCode::Enter, true);
            }
            handle_key_release(&mut host, physical);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");
    }

    #[cfg(unix)]
    #[test]
    fn a_paste_with_only_an_end_marker_cancels_queued_enter() {
        for mode in [b"\x1b F", b"\x1b G"] {
            let (mut host, replies) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b[?2004h");
            term.process(mode);
            term.clipboard = clip41::Clipboard::in_memory();
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            let timeout = Duration::from_secs(5);

            for text in ["\x1b[201~", "\u{009b}201~"] {
                begin_raw_paste_test(&mut host, tab, text);
                press_test_key(
                    &mut host,
                    Key::Named(NamedKey::Enter),
                    KeyCode::Enter,
                    false,
                );
                dispatch_local_paste_reply(&mut host, &replies, timeout);
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
                let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
                assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn oversized_unbracketed_multiline_paste_cancels_queued_enter() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);
        let text = "x".repeat(MAX_RAW_PASTE_REVIEW_BYTES) + "\n";
        begin_raw_paste_test(&mut host, tab, &text);
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        dispatch_local_paste_reply(&mut host, &replies, timeout);
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert!(endpoint.pending_local_paste.is_none());
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
            b"|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn authorized_paste_keeps_the_original_binary_representation() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let timeout = Duration::from_secs(5);
        let mut term = TestTerm::new_80x24();
        term.protocol.feature_permissions.clipboard.read = config41::PermissionPolicy::Allow;
        term.process(b"\x1b[?5522h");
        term.clipboard = clip41::Clipboard::in_memory();
        let kind = ClipboardKind::Clipboard;
        let parts = vec![("application/test".into(), [0, 255].as_slice().into())];
        assert!(term.clipboard.submit_formats(
            kind,
            clip41::mime::Operation::Write(parts),
            Instant::now() + timeout,
            |_| {}
        ));
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        request_local_paste(&mut host, tab, kind, LocalPasteDestination::Terminal);
        dispatch_local_paste_reply(&mut host, &replies, timeout);
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        let event = capture_pty_input(&mut endpoint.writer, &mut reader, timeout);
        let password = std::str::from_utf8(&event)
            .unwrap()
            .split_once(":pw=")
            .unwrap()
            .1
            .split_once('\x1b')
            .unwrap()
            .0;
        let query =
            format!("\x1b]5522;type=read:name=YQ==:pw={password};YXBwbGljYXRpb24vdGVzdA==\x07");
        let mut terminal = endpoint.terminal.lock();
        terminal.clipboard.set(kind, "later");
        let mut effects =
            terminal41::TerminalProcessor::new().process_bytes(&mut terminal, query.as_bytes());
        drop(terminal);
        effects
            .clipboard_replies
            .pop()
            .unwrap()
            .enqueue_reply(&endpoint.writer.reply_writer())
            .unwrap();
        let response = capture_pty_input(&mut endpoint.writer, &mut reader, timeout);
        assert_eq!(response, b"\x1b]5522;type=read:status=OK\x1b\\\x1b]5522;type=read:status=DATA:mime=YXBwbGljYXRpb24vdGVzdA==;AP8=\x1b\\\x1b]5522;type=read:status=DONE\x1b\\|");
    }

    #[cfg(unix)]
    #[test]
    fn kitty_paste_password_reads_only_the_original_text_once() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.apply_settings((&config41::Config::default()).into());
        term.process(b"\x1b[?2004;5522h");
        term.clipboard = clip41::Clipboard::in_memory();
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);
        begin_raw_paste_test(&mut host, tab, "private text");
        dispatch_local_paste_reply(&mut host, &replies, timeout);
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        let event = capture_pty_input(&mut endpoint.writer, &mut reader, timeout);
        let password = std::str::from_utf8(&event)
            .unwrap()
            .strip_prefix("\x1b]5522;type=read:status=OK:pw=")
            .unwrap()
            .strip_suffix(concat!(
                "\x1b\\",
                "\x1b]5522;type=read:status=DATA:mime=Lg==;dGV4dC9wbGFpbg==\x1b\\",
                "\x1b]5522;type=read:status=DONE\x1b\\|"
            ))
            .unwrap();
        assert_eq!(password.len(), 44);
        let query = format!(
            "\x1b]5522;type=read:name=UGFzdGUgZXZlbnQ=:pw={password};\
             dGV4dC9wbGFpbiB0ZXh0L3BsYWluO2NoYXJzZXQ9dXRmLTg=\x07"
        );
        let mut processor = terminal41::TerminalProcessor::new();
        let mut terminal = endpoint.terminal.lock();
        terminal.clipboard.set(ClipboardKind::Clipboard, "later");
        let mut effects = processor.process_bytes(&mut terminal, query.as_bytes());
        assert!(effects.clipboard_requests.is_empty());
        effects
            .clipboard_replies
            .pop()
            .unwrap()
            .enqueue_reply(&endpoint.writer.reply_writer())
            .unwrap();
        assert_eq!(
            processor
                .process_bytes(&mut terminal, query.as_bytes())
                .clipboard_requests
                .len(),
            1
        );
        drop(terminal);
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
            concat!(
                "\x1b]5522;type=read:status=OK\x1b\\",
                "\x1b]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==;cHJpdmF0ZSB0ZXh0\x1b\\",
                "\x1b]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbjtjaGFyc2V0PXV0Zi04;\
                 cHJpdmF0ZSB0ZXh0\x1b\\",
                "\x1b]5522;type=read:status=DONE\x1b\\|"
            )
            .as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepared_bracketed_paste_rechecks_c1_mode_before_releasing_enter() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2004h");
        term.clipboard = clip41::Clipboard::in_memory();
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        for (mode, expected) in [
            (b"\x1b G", b"|".as_slice()),
            (b"\x1b G", b"\x9b200~ab\x9b201~\r|"),
        ] {
            begin_raw_paste_test(&mut host, tab, "a\x1b[201~b");
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            terminal41::TerminalProcessor::new()
                .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), mode);
            dispatch_local_paste_reply(&mut host, &replies, timeout);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn terminal_paste_rechecks_the_foreground_group_before_writing() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let (other, _other_pty, _other_reader) =
            ready_echo_pty(TabId(2), TestTerm::new_80x24().inner);
        let tab_group = endpoint.foreground.process_group().unwrap();
        let other_group = other.foreground.process_group().unwrap();
        assert_ne!(tab_group, other_group);
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let timeout = Duration::from_secs(5);
        for (mode, text) in [(b"\x1b[?2004l", "arg"), (b"\x1b[?2004h", "one\ntwo")] {
            terminal41::TerminalProcessor::new()
                .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), mode);
            begin_raw_paste_test(&mut host, tab, text);
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));

            // The program can return control to the shell without changing the
            // terminal modes or prompt.
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            let foreground = std::mem::replace(&mut endpoint.foreground, other.foreground.clone());
            dispatch_local_paste_reply(&mut host, &replies, timeout);
            assert!(host.modals.permission_modal.is_none());
            assert_eq!(
                host.render.input_state.lock().toast.as_ref().unwrap().text,
                "Paste canceled because the terminal state changed; queued input canceled"
            );
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            assert_eq!(
                capture_pty_input(&mut endpoint.writer, &mut reader, timeout),
                b"|"
            );
            endpoint.foreground = foreground;
        }
    }

    #[cfg(unix)]
    #[test]
    fn raw_paste_with_controls_requires_review_and_defaults_to_deny() {
        let (mut host, replies) = super::super::test_support::headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        host.input.window_focused = true;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
            state.tab_order = vec![tab];
        }

        for (text, decision, expected) in [
            ("one\rtwo", Some(NamedKey::Enter), b"|".as_slice()),
            ("one\ntwo", Some(NamedKey::Escape), b"|"),
            ("one\r\ntwo\n", None, b"one\r\ntwo\nx|"),
            ("a\x1bb", Some(NamedKey::Enter), b"|"),
            ("\x18\x05", Some(NamedKey::Escape), b"|"),
            ("\x15", Some(NamedKey::Escape), b"|"),
            ("\x17", Some(NamedKey::Escape), b"|"),
            ("\x7f", Some(NamedKey::Escape), b"|"),
            ("a\u{9b}b", None, "a\u{9b}bx|".as_bytes()),
        ] {
            let start = begin_raw_paste_test(&mut host, tab, text);
            press_test_key(&mut host, Key::Character("x".into()), KeyCode::KeyX, false);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyX));
            dispatch_local_paste_reply(&mut host, &replies, timeout);
            assert!(raw_paste_pending(&host.input, tab, start));
            let modal = host
                .render
                .input_state
                .lock()
                .permission_modal
                .clone()
                .unwrap();
            assert!(
                modal
                    .feature()
                    .starts_with("Tab 1: Paste control characters")
            );
            assert!(modal.feature().contains("may edit or submit commands"));
            assert!(
                modal
                    .feature()
                    .contains(&text.escape_debug().to_string().replace("\\n", "\\n\n"))
            );
            press_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyY));
            host.input
                .endpoints
                .get_mut(&tab)
                .unwrap()
                .writer
                .write_reply(PTY_MARKER)
                .unwrap();
            assert_eq!(read_pty_until(&mut reader, PTY_MARKER, timeout), b"|");

            if let Some(decision) = decision {
                let code = if decision == NamedKey::Enter {
                    KeyCode::Enter
                } else {
                    KeyCode::Escape
                };
                press_test_key(&mut host, Key::Named(decision), code, false);
                handle_key_release(&mut host, PhysicalKey::Code(code));
            } else {
                let state = host.render.input_state.lock();
                let geometry =
                    super::super::geometry::consent_geometry(&state, host.metrics.window_size);
                modal.acknowledge_if_readable(geometry, Instant::now() - timeout);
                drop(state);
                press_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyY));
            }
            assert!(host.modals.permission_modal.is_none());
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }

        terminal41::TerminalProcessor::new().process_bytes(
            &mut host.input.endpoints[&tab].terminal.lock(),
            b"\x1b[?2004h",
        );
        begin_raw_paste_test(&mut host, tab, "one\ntwo");
        dispatch_local_paste_reply(&mut host, &replies, timeout);
        assert!(host.modals.permission_modal.is_none());
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, timeout),
            b"\x1b[200~one\ntwo\x1b[201~|"
        );
    }

    #[cfg(unix)]
    #[test]
    fn raw_paste_review_grants_more_time_only_for_new_pages() {
        use super::super::permissions::navigate_permission_modal_at;

        let (mut host, replies) = super::super::test_support::headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (endpoint, _pty, mut reader) =
            super::super::test_support::ready_echo_pty(tab, term.inner);
        let timeout = Duration::from_secs(5);
        let read = |reader: &mut _, suffix| {
            super::super::test_support::read_pty_until(reader, suffix, timeout)
        };
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        host.input.window_focused = true;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let text = format!("{}end|", "line\n".repeat(55));
        begin_raw_paste_test(&mut host, tab, &text);
        dispatch_local_paste_reply(&mut host, &replies, timeout);

        let now = Instant::now();
        let requested_at = now - RAW_PASTE_REVIEW_IDLE - Duration::from_secs(5);
        let initial_deadline = requested_at + RAW_PASTE_REVIEW_IDLE;
        let pending = host
            .input
            .endpoints
            .get_mut(&tab)
            .unwrap()
            .pending_local_paste
            .as_mut()
            .unwrap();
        pending.requested_at = requested_at;
        let PendingPasteInput::Terminal(TerminalPastePhase::Reviewing(review)) = &mut pending.input
        else {
            panic!("expected an active paste review");
        };
        *review = RawPasteReview::new(requested_at);
        let PermissionRequest::RawPaste {
            requested_at: modal_request,
            ..
        } = &mut host.modals.permission_modal.as_mut().unwrap().request
        else {
            panic!("expected a raw paste review");
        };
        *modal_request = requested_at;

        let present = |host: &WindowHost, at| {
            let state = host.render.input_state.lock();
            let geometry =
                super::super::geometry::consent_geometry(&state, host.metrics.window_size);
            let view = state.permission_modal.as_ref().unwrap();
            view.acknowledge_if_readable(geometry, at);
            view.layout(geometry).page.unwrap()
        };
        let first_progress = initial_deadline - Duration::from_secs(1);
        navigate_permission_modal_at(&mut host, true, first_progress);
        assert_eq!(
            expire_local_pastes(&mut host, first_progress),
            Some(initial_deadline)
        );
        assert_eq!(present(&host, first_progress).0, 0);
        navigate_permission_modal_at(&mut host, true, first_progress);
        let renewed_deadline = first_progress + RAW_PASTE_REVIEW_IDLE;
        assert_eq!(expire_local_pastes(&mut host, now), Some(renewed_deadline));
        let (page, pages) = present(&host, now);
        assert!(pages > 2);
        assert_eq!(page, 1);
        press_test_key(
            &mut host,
            Key::Named(NamedKey::PageDown),
            KeyCode::PageDown,
            true,
        );
        press_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
        assert!(host.modals.permission_modal.is_some());
        assert_eq!(present(&host, now).0, 1);

        let mut processor = terminal41::TerminalProcessor::new();
        let terminal = host.input.endpoints[&tab].terminal.clone();
        let _ = processor.process_bytes(&mut terminal.lock(), b"\x1b[?2004h");
        navigate_permission_modal_at(&mut host, true, now);
        assert_eq!(present(&host, now).0, 2);
        assert_eq!(expire_local_pastes(&mut host, now), Some(renewed_deadline));
        let _ = processor.process_bytes(&mut terminal.lock(), b"\x1b[?2004l");
        navigate_permission_modal_at(&mut host, false, now);

        navigate_permission_modal_at(&mut host, false, now);
        assert_eq!(present(&host, now).0, 0);
        navigate_permission_modal_at(&mut host, true, now);
        assert_eq!(expire_local_pastes(&mut host, now), Some(renewed_deadline));

        host.handle_resize(winit::dpi::PhysicalSize::new(400, 240));
        assert_eq!(present(&host, now).0, 0);
        navigate_permission_modal_at(&mut host, true, now);
        assert_eq!(expire_local_pastes(&mut host, now), Some(renewed_deadline));

        let (_, pages) = present(&host, now);
        for expected_page in 1..pages {
            assert_eq!(
                present(&host, now - Duration::from_secs(1)).0,
                expected_page
            );
            if expected_page + 1 < pages {
                navigate_permission_modal_at(&mut host, true, now);
            }
        }
        assert_eq!(
            expire_local_pastes(&mut host, now),
            Some(now + RAW_PASTE_REVIEW_IDLE)
        );
        press_test_key(&mut host, Key::Character("y".into()), KeyCode::KeyY, false);
        assert!(host.modals.permission_modal.is_none());
        assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
        assert_eq!(read(&mut reader, b"|"), text.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn raw_multiline_paste_does_not_survive_target_change_or_expiry() {
        let (mut host, replies) = super::super::test_support::headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        let mut processor = terminal41::TerminalProcessor::new();
        let process = |processor: &mut terminal41::TerminalProcessor,
                       host: &WindowHost,
                       bytes: &[u8]| {
            let _ = processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), bytes);
        };
        for scenario in 0..5 {
            let requested_at = begin_raw_paste_test(&mut host, tab, "one\ntwo");
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            dispatch_local_paste_reply(&mut host, &replies, timeout);
            assert!(raw_paste_pending(&host.input, tab, requested_at));
            match scenario {
                0 => {
                    let original = host.input.endpoints[&tab].terminal.lock().shell_prompt_id();
                    process(&mut processor, &host,
                        b"\x1b]133;C;term41=paste-test\x07\x1b]133;D;0;term41=paste-test\x07\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07",
                    );
                    assert_ne!(
                        host.input.endpoints[&tab].terminal.lock().shell_prompt_id(),
                        original
                    );
                    settle_permission_modal(&mut host, PermissionDecision::Allow);
                }
                1 => {
                    process(&mut processor, &host, b"\x1b[?2004h");
                    settle_permission_modal(&mut host, PermissionDecision::Allow);
                    process(&mut processor, &host, b"\x1b[?2004l");
                }
                2 => {
                    super::super::events::activate_input_tab(&mut host, None);
                    super::super::events::activate_input_tab(&mut host, Some(tab));
                }
                3 => {
                    let endpoint = host.take_input_endpoint(tab).unwrap();
                    assert!(endpoint.pending_local_paste.is_none());
                    host.input.endpoints.insert(tab, endpoint);
                }
                _ => {
                    let deadline = requested_at + RAW_PASTE_REVIEW_IDLE;
                    assert_eq!(
                        expire_local_pastes(&mut host, requested_at + LOCAL_PASTE_TIMEOUT),
                        Some(deadline)
                    );
                    assert_eq!(expire_local_pastes(&mut host, deadline), None);
                }
            }
            assert!(host.modals.permission_modal.is_none());
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
        }
    }

    #[cfg(unix)]
    fn begin_raw_paste_test(
        host: &mut WindowHost,
        tab: TabId,
        text: &str,
    ) -> Instant {
        host.input.endpoints[&tab]
            .terminal
            .lock()
            .clipboard
            .set(ClipboardKind::Clipboard, text);
        request_local_paste(
            host,
            tab,
            ClipboardKind::Clipboard,
            LocalPasteDestination::Terminal,
        );
        host.input.endpoints[&tab]
            .pending_local_paste
            .as_ref()
            .unwrap()
            .requested_at
    }

    #[cfg(unix)]
    fn dispatch_local_paste_reply(
        host: &mut WindowHost,
        replies: &std::sync::mpsc::Receiver<crate::app_events::AppEvent>,
        timeout: Duration,
    ) {
        loop {
            if let AppEvent::Tab(tab, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(tab, reply);
                break;
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_second_paste_cannot_submit_the_first_paste() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>10u");
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "first");
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        for deliver_first_before_enter in [false, true] {
            for _ in 0..2 {
                request_local_paste(
                    &mut host,
                    tab,
                    ClipboardKind::Clipboard,
                    LocalPasteDestination::Terminal,
                );
            }
            let reply = loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    break (id, reply);
                }
            };
            let mut reply = Some(reply);
            if deliver_first_before_enter {
                let (id, message) = reply.take().unwrap();
                host.handle_tab_message(id, message);
            }
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            press_test_key(&mut host, Key::Named(NamedKey::Enter), KeyCode::Enter, true);
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            if let Some((id, message)) = reply {
                host.handle_tab_message(id, message);
            }
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"first|");
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            assert_eq!(
                read_pty_until(&mut reader, b"\x1b[13;1:3u", timeout),
                b"\x1b[13;1:1u\x1b[13;1:3u"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejected_paste_blocks_super_enter_only_when_it_sends_a_legacy_return() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        let mut processor = terminal41::TerminalProcessor::new();

        for (modes, expected) in [
            (b"".as_slice(), b"|".as_slice()),
            (b"\x1b[>1u", b"\x1b[13;9u|"),
        ] {
            processor.process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), modes);
            begin_raw_paste_test(&mut host, tab, "");
            dispatch_local_paste_reply(&mut host, &replies, timeout);

            host.keyboard.modifiers = ModifiersState::SUPER;
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            handle_key_release(&mut host, PhysicalKey::Code(KeyCode::Enter));
            host.keyboard.modifiers = ModifiersState::empty();
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_paste_reply_blocks_only_an_immediate_uninterrupted_submit() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.clipboard = clip41::Clipboard::in_memory();
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
        let timeout = Duration::from_secs(5);

        let reject = |host: &mut WindowHost| {
            request_local_paste(
                host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Terminal,
            );
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
        };
        let enter = |host: &mut WindowHost| {
            press_test_key(host, Key::Named(NamedKey::Enter), KeyCode::Enter, false);
            handle_key_release(host, PhysicalKey::Code(KeyCode::Enter));
        };
        reject(&mut host);
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::NumpadEnter,
            false,
        );
        handle_key_release(&mut host, PhysicalKey::Code(KeyCode::NumpadEnter));
        assert!(
            host.render
                .input_state
                .lock()
                .toast
                .as_ref()
                .unwrap()
                .text
                .contains("submission canceled")
        );
        enter(&mut host);
        press_test_key(
            &mut host,
            Key::Character("|".into()),
            KeyCode::Backslash,
            false,
        );
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"\r|");

        reject(&mut host);
        press_test_key(&mut host, Key::Character("a".into()), KeyCode::KeyA, false);
        enter(&mut host);
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"a\r");

        request_local_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard,
            LocalPasteDestination::Terminal,
        );
        press_test_key(&mut host, Key::Character("x".into()), KeyCode::KeyX, false);
        loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        }
        enter(&mut host);
        press_test_key(
            &mut host,
            Key::Character("|".into()),
            KeyCode::Backslash,
            false,
        );
        assert_eq!(read_pty_until(&mut reader, b"|", timeout), b"|");

        reject(&mut host);
        host.keyboard.rejected_paste_submit = Some((tab, Instant::now()));
        enter(&mut host);
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");

        reject(&mut host);
        host.handle_window_event(winit::event::WindowEvent::Focused(false), false);
        host.handle_window_event(winit::event::WindowEvent::Focused(true), false);
        enter(&mut host);
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");

        reject(&mut host);
        super::super::events::activate_input_tab(&mut host, None);
        super::super::events::activate_input_tab(&mut host, Some(tab));
        enter(&mut host);
        assert_eq!(read_pty_until(&mut reader, b"\r", timeout), b"\r");
    }

    #[cfg(unix)]
    #[test]
    fn hooked_fish_clipboard_paste_uses_native_brackets_when_enabled() {
        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        for (shell, bracketed, native, expected) in [
            (
                hooks41::Shell::Fish,
                true,
                true,
                b"\x1b[200~one\n\ttwo\x1b[201~|".as_slice(),
            ),
            (hooks41::Shell::Fish, false, false, b"|".as_slice()),
            (
                hooks41::Shell::Bash,
                true,
                false,
                b"\x1b[200~one\n\ttwo\x1b[201~|".as_slice(),
            ),
        ] {
            let (mut host, replies) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("test-token"));
            term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=test-token\x07");
            if bracketed {
                term.process(b"\x1b[?2004h");
            }
            term.clipboard = clip41::Clipboard::in_memory();
            term.clipboard.set(ClipboardKind::Clipboard, "one\n\ttwo");
            let (mut endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
            endpoint.hooked_shell = Some(shell);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
                .enabled = true;

            assert!(request_editor_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard
            ));
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            let destination = endpoint.pending_local_paste.as_ref().unwrap().destination();
            assert_eq!(destination == LocalPasteDestination::Terminal, native);
            if native {
                write_pty_marker(&mut endpoint.writer);
            }
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
            let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
            assert!(endpoint.pending_local_paste.is_none());
            assert_eq!(
                crate::window_host::shell_editing::shell_editing_active(endpoint),
                !native
            );
            if !native {
                write_pty_marker(&mut endpoint.writer);
            }
            assert_eq!(read_pty_until(&mut reader, PTY_MARKER, timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn hooked_fish_shift_enter_inserts_a_newline_only_with_bracketed_paste() {
        let timeout = Duration::from_secs(5);
        let tab = TabId(1);
        for (bracketed, draft, expected) in [
            (true, "'\n'", b"'\x1b[200~\n\x1b[201~'\r".as_slice()),
            (false, "''", b"''\r".as_slice()),
        ] {
            let (mut host, _) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("test-token"));
            term.process(
                b"\x1b]133;A;term41=test-token;fish=1\x07$ \x1b]133;B;term41=test-token\x07",
            );
            if bracketed {
                term.process(b"\x1b[?2004h");
            }
            let (mut endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
            endpoint.hooked_shell = Some(hooks41::Shell::Fish);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
                .enabled = true;

            let quote = |host: &mut WindowHost| {
                press_test_key(host, Key::Character("'".into()), KeyCode::Quote, false);
                handle_key_release(host, PhysicalKey::Code(KeyCode::Quote));
            };
            let enter = |host: &mut WindowHost| {
                press_test_key(host, Key::Named(NamedKey::Enter), KeyCode::Enter, false);
                handle_key_release(host, PhysicalKey::Code(KeyCode::Enter));
            };
            quote(&mut host);
            host.keyboard.modifiers = ModifiersState::SHIFT;
            enter(&mut host);
            host.keyboard.modifiers = ModifiersState::empty();
            quote(&mut host);
            let endpoint = &host.input.endpoints[&tab];
            assert!(crate::window_host::shell_editing::shell_editing_active(
                endpoint
            ));
            assert_eq!(
                endpoint.command_editor.view(&Default::default()).text,
                draft
            );
            enter(&mut host);
            assert_eq!(read_pty_until(&mut reader, b"\r", timeout), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_cancels_raw_paste_and_preserves_terminal_key_encoding() {
        for (kitty, clipboard, interrupt) in [
            (false, "", b"\x03".as_slice()),
            (true, "stale", b"\x1b[99;5:1u\x1b[99;5:3u"),
        ] {
            let (mut host, replies) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.clipboard = clip41::Clipboard::in_memory();
            if kitty {
                term.process(b"\x1b[>11u");
            }
            let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);
            let timeout = Duration::from_secs(5);

            let paste = |host: &mut WindowHost, text| {
                host.input.endpoints[&tab]
                    .terminal
                    .lock()
                    .clipboard
                    .set(ClipboardKind::Clipboard, text);
                request_local_paste(
                    host,
                    tab,
                    ClipboardKind::Clipboard,
                    LocalPasteDestination::Terminal,
                );
            };
            let deliver_reply = |host: &mut WindowHost| loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            };
            paste(&mut host, clipboard);
            handle_ime_commit(&mut host, "discarded");
            let enter_physical = PhysicalKey::Code(KeyCode::Enter);
            press_test_key(
                &mut host,
                Key::Named(NamedKey::Enter),
                KeyCode::Enter,
                false,
            );
            press_ctrl_c(&mut host);
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
            handle_key_release(&mut host, enter_physical);
            assert_eq!(read_pty_until(&mut reader, interrupt, timeout), interrupt);

            paste(&mut host, "fresh");
            deliver_reply(&mut host);
            assert!(host.input.endpoints[&tab].pending_local_paste.is_some());
            deliver_reply(&mut host);
            assert_eq!(read_pty_until(&mut reader, b"fresh", timeout), b"fresh");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_cuts_off_an_accepted_clipboard_paste() {
        let gate = tempfile::tempdir().unwrap();
        for (bracketed, kitty, first, interrupt) in [
            (false, false, b"ppaused".as_slice(), b"\x03".as_slice()),
            (true, false, b"\x1bpaused", b"\x03"),
            (
                true,
                true,
                b"\x1b[97;1:1u\x1bpaused",
                b"\x1b[99;5:1u\x1b[99;5:3u",
            ),
        ] {
            let read = gate.path().join("read");
            let count = first.len() - b"paused".len();
            let script = format!(
                "stty raw -echo; printf ready; dd bs=1 count={count} 2>/dev/null; printf paused; \
                 while [ ! -f '{}' ]; do sleep 0.01; done; exec cat",
                read.display(),
            );
            let (mut host, replies) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.clipboard = clip41::Clipboard::in_memory();
            if bracketed {
                term.process(b"\x1b[?2004h");
            }
            if kitty {
                let config = config41::Config {
                    feature_permissions: config41::FeaturePermissions {
                        udks: config41::ProgramAllowlist::AllowAll,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                term.apply_settings((&config).into());
                term.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[>11u\x1b[4;2+r");
            }
            let text = "p".repeat(1024 * 1024);
            term.clipboard.set(ClipboardKind::Clipboard, &text);
            let (endpoint, _pty, mut reader) = test_pty(tab, term.inner, &script);
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let key = |host: &mut WindowHost, text: &str, code, repeat| {
                press_test_key(host, Key::Character(text.into()), code, repeat);
            };
            if kitty {
                {
                    let mut state = host.render.input_state.lock();
                    state.cell_width = 8;
                    state.cell_height = 16;
                    state.tab_count = 1;
                }
                host.metrics.window_size = (640, 408);
                host.mouse.pos = (12.0, 40.0);
                key(&mut host, "a", KeyCode::KeyA, false);
            }
            request_local_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Terminal,
            );
            if kitty {
                key(&mut host, "b", KeyCode::KeyB, false);
                super::super::mouse::handle_mouse_input(&mut host, true, MouseButton::Left, false);
                assert!(host.mouse.reported_presses.contains_key(&MouseButton::Left));
                handle_modifiers_changed(&mut host, ModifiersState::CONTROL);
                assert!(host.keyboard.dec_modifier_owners[1].is_some());
            }
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
            assert!(host.input.endpoints[&tab].pending_local_paste.is_none());
            assert_eq!(read_pty_until(&mut reader, b"paused", timeout), first);
            if kitty {
                key(&mut host, "b", KeyCode::KeyB, true);
            }
            press_ctrl_c(&mut host);
            let mut suffix = interrupt.to_vec();
            if kitty {
                host.keyboard.modifiers = ModifiersState::CONTROL;
                handle_modifiers_changed(&mut host, ModifiersState::empty());
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyB));
                super::super::mouse::handle_mouse_input(&mut host, false, MouseButton::Left, false);
                handle_key_release(&mut host, PhysicalKey::Code(KeyCode::KeyA));
                suffix.extend_from_slice(b"\x1b[97;1:3u");
            }
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            write_pty_marker(writer);
            suffix.push(b'|');
            std::fs::write(&read, b"").unwrap();
            let output = read_pty_until(&mut reader, PTY_MARKER, timeout);
            let prefix = output.strip_suffix(suffix.as_slice()).unwrap();
            let body = if bracketed {
                prefix
                    .strip_prefix(b"[200~")
                    .unwrap()
                    .strip_suffix(b"\x1b[201~")
                    .unwrap()
            } else {
                prefix
            };
            assert!(body.len() < text.len());
            assert!(body.iter().all(|&byte| byte == b'p'));
            std::fs::remove_file(&read).unwrap();
        }
    }

    #[cfg(unix)]
    struct EditorPastePty {
        host: WindowHost,
        tab: TabId,
        replies: std::sync::mpsc::Receiver<crate::app_events::AppEvent>,
        _pty: pty_pipe41::Pty,
        reader: pty_pipe41::PtyReader,
    }

    #[cfg(unix)]
    impl EditorPastePty {
        const TIMEOUT: Duration = Duration::from_secs(5);

        fn with_draft() -> Self {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("paste-test"));
            term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07");
            term.clipboard = clip41::Clipboard::in_memory();
            let tab = TabId(1);
            let (endpoint, pty, reader) = ready_echo_pty(tab, term.inner);
            let (mut host, replies) = headless_host();
            std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
                .enabled = true;
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let mut fixture = Self {
                host,
                tab,
                replies,
                _pty: pty,
                reader,
            };
            fixture.type_key(Key::Character("echo ".into()));
            assert_eq!(fixture.capture_input(), b"echo |");
            fixture
        }

        fn endpoint(&self) -> &InputEndpoint {
            &self.host.input.endpoints[&self.tab]
        }

        fn capture_input(&mut self) -> Vec<u8> {
            let writer = &mut self.host.input.endpoints.get_mut(&self.tab).unwrap().writer;
            capture_pty_input(writer, &mut self.reader, Self::TIMEOUT)
        }

        fn type_key(
            &mut self,
            key: Key,
        ) {
            assert_eq!(
                route_local_input(&mut self.host, &key, InputSource::Keyboard, None),
                None
            );
        }

        fn request_paste(
            &mut self,
            clipboard: &str,
        ) {
            self.endpoint()
                .terminal
                .lock()
                .clipboard
                .set(ClipboardKind::Clipboard, clipboard);
            assert!(request_editor_paste(
                &mut self.host,
                self.tab,
                ClipboardKind::Clipboard
            ));
        }

        fn deliver_clipboard_reply(&mut self) {
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    self.replies.recv_timeout(Self::TIMEOUT).unwrap()
                {
                    assert_eq!(id, self.tab);
                    self.host.handle_tab_message(id, reply);
                    break;
                }
            }
        }

        fn expect_toast(
            &self,
            expected: &str,
        ) {
            let state = self.host.render.input_state.lock();
            assert_eq!(state.toast.as_ref().unwrap().text, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn editor_paste_reaches_the_pty_before_later_text_and_enter() {
        let mut fixture = EditorPastePty::with_draft();
        fixture.request_paste("one");

        // Hold the clipboard reply while the host processes later input.
        fixture.type_key(Key::Named(NamedKey::Space));
        let host = &mut fixture.host;
        let press = |host: &mut WindowHost, key, code, location, unmodified, text| {
            handle_key_press(
                host,
                key,
                location,
                PhysicalKey::Code(code),
                false,
                unmodified,
                text,
            );
        };
        for (modifier, code, mods) in [
            (
                NamedKey::Control,
                KeyCode::ControlLeft,
                ModifiersState::CONTROL,
            ),
            (NamedKey::Shift, KeyCode::ShiftLeft, ModifiersState::SHIFT),
        ] {
            let key = Key::Named(modifier);
            handle_modifiers_changed(host, mods);
            press(host, key.clone(), code, KeyLocation::Left, key, None);
            if modifier == NamedKey::Shift {
                press(
                    host,
                    Key::Character("T".into()),
                    KeyCode::KeyT,
                    KeyLocation::Standard,
                    Key::Character("t".into()),
                    Some("T".into()),
                );
                handle_key_release(host, PhysicalKey::Code(KeyCode::KeyT));
            }
            handle_key_release(host, PhysicalKey::Code(code));
            handle_modifiers_changed(host, ModifiersState::empty());
        }
        handle_ime_commit(host, "wo");
        let enter = Key::Named(NamedKey::Enter);
        press(
            host,
            enter.clone(),
            KeyCode::Enter,
            KeyLocation::Standard,
            enter,
            Some("\r".into()),
        );
        fixture.type_key(Key::Character("after enter".into()));
        assert!(crate::window_host::shell_editing::shell_editing_active(
            fixture.endpoint()
        ));
        assert_eq!(fixture.capture_input(), PTY_MARKER);

        fixture.deliver_clipboard_reply();
        fixture.expect_toast("Queued editor actions canceled after leaving the editor");
        assert_eq!(fixture.capture_input(), b"one Two\r|");
    }

    #[cfg(unix)]
    #[test]
    fn editor_paste_cannot_grow_the_draft_past_its_byte_limit() {
        let mut fixture = EditorPastePty::with_draft();
        let oversized = "a ".repeat(MAX_EDITOR_PASTE_BYTES / 2 + 1);
        let at_limit = format!("{}é", "x".repeat(MAX_EDITOR_PASTE_BYTES - "echo é".len()));
        for (clipboard, expected_draft, expected_input, rejected) in [
            (oversized.as_str(), "echo ".to_owned(), "|".to_owned(), true),
            (
                at_limit.as_str(),
                format!("echo {at_limit}"),
                format!("{at_limit}|"),
                false,
            ),
            ("z", format!("echo {at_limit}"), "|".to_owned(), true),
        ] {
            fixture.request_paste(clipboard);
            if rejected {
                fixture.type_key(Key::Character(" discarded".into()));
                fixture.type_key(Key::Named(NamedKey::Enter));
            }
            fixture.deliver_clipboard_reply();
            if rejected {
                fixture.expect_toast(
                    "Paste exceeds the command editor size limit; queued input canceled",
                );
            }
            assert_eq!(
                fixture.host.render.input_state.lock().command_editor_views[&fixture.tab].text,
                expected_draft
            );
            assert_eq!(fixture.capture_input(), expected_input.as_bytes());
        }
    }

    #[cfg(unix)]
    #[test]
    fn queued_editor_paste_keeps_its_own_target() {
        let mut fixture = EditorPastePty::with_draft();
        fixture.request_paste("one");
        let terminal = fixture.endpoint().terminal.clone();
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut terminal.lock(), b"\x1b[?2004h");
        let target = PasteTerminalState::capture(&terminal.lock(), fixture.endpoint());
        assert_eq!(
            crate::window_host::command_runtime::insert_command_editor_paste(
                &mut fixture.host,
                fixture.tab,
                "two".into(),
                Some(target),
            ),
            Ok(EditorPasteOutcome::Queued)
        );
        fixture.type_key(Key::Named(NamedKey::Enter));
        processor.process_bytes(&mut terminal.lock(), b"\x1b[?2004l");

        fixture.deliver_clipboard_reply();
        fixture.expect_toast(
            "Paste canceled because the terminal state changed; queued input canceled",
        );
        assert_eq!(fixture.capture_input(), b"one|");
        assert_eq!(
            fixture.host.render.input_state.lock().command_editor_views[&fixture.tab].text,
            "echo one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn oversized_deferred_editor_paste_cancels_the_queued_submit() {
        let mut fixture = EditorPastePty::with_draft();
        fixture.request_paste("one");
        assert_eq!(
            crate::window_host::command_runtime::insert_command_editor_text(
                &mut fixture.host,
                fixture.tab,
                "a ".repeat(MAX_EDITOR_PASTE_BYTES / 2 + 1),
            ),
            Ok(EditorPasteOutcome::Queued)
        );
        fixture.type_key(Key::Named(NamedKey::Enter));
        fixture.deliver_clipboard_reply();
        fixture.expect_toast("Paste exceeds the command editor size limit; queued input canceled");
        assert_eq!(fixture.capture_input(), b"one|");
        assert_eq!(
            fixture.host.render.input_state.lock().command_editor_views[&fixture.tab].text,
            "echo one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bracketed_terminal_paste_can_exceed_the_editor_limit() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2004h");
        term.clipboard = clip41::Clipboard::in_memory();
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term.inner);

        let text = "a ".repeat(MAX_EDITOR_PASTE_BYTES / 2 + 1);
        begin_raw_paste_test(&mut host, tab, &text);
        let timeout = Duration::from_secs(5);
        dispatch_local_paste_reply(&mut host, &replies, timeout);
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, timeout),
            format!("\x1b[200~{text}\x1b[201~|").as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn disabling_the_editor_cancels_a_pending_paste_and_dependent_input() {
        let mut fixture = EditorPastePty::with_draft();
        fixture.request_paste("one");
        super::super::command_runtime::toggle_command_editor(&mut fixture.host);
        fixture.host.handle_window_event(
            winit::event::WindowEvent::Ime(winit::event::Ime::Preedit("composing".into(), None)),
            false,
        );
        fixture.type_key(Key::Named(NamedKey::Enter));
        fixture.deliver_clipboard_reply();
        fixture.expect_toast(
            "Paste canceled because the command editor closed; queued input canceled",
        );
        fixture.host.handle_window_event(
            winit::event::WindowEvent::Ime(winit::event::Ime::Commit("stale".into())),
            false,
        );
        assert_eq!(fixture.capture_input(), PTY_MARKER);
    }

    #[cfg(unix)]
    #[test]
    fn rejected_editor_paste_suppresses_ctrl_m() {
        let mut fixture = EditorPastePty::with_draft();
        let ctrl_m = |host: &mut WindowHost| {
            let key = Key::Character("m".into());
            host.keyboard.modifiers = ModifiersState::CONTROL;
            handle_key_press(
                host,
                key.clone(),
                KeyLocation::Standard,
                PhysicalKey::Code(KeyCode::KeyM),
                false,
                key,
                Some("\r".into()),
            );
            handle_key_release(host, PhysicalKey::Code(KeyCode::KeyM));
            host.keyboard.modifiers = ModifiersState::empty();
        };
        for (clipboard, enter_before_reply) in [("", true), ("", false), ("\x1b", false)] {
            fixture.request_paste(clipboard);
            if enter_before_reply {
                ctrl_m(&mut fixture.host);
            }
            fixture.deliver_clipboard_reply();
            if !enter_before_reply {
                ctrl_m(&mut fixture.host);
            }
            assert_eq!(fixture.capture_input(), PTY_MARKER);
            assert!(crate::window_host::shell_editing::shell_editing_active(
                fixture.endpoint()
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn expired_editor_paste_cancels_dependent_input() {
        let mut fixture = EditorPastePty::with_draft();
        fixture.request_paste("one");
        fixture.type_key(Key::Character(" discarded".into()));
        fixture.type_key(Key::Named(NamedKey::Enter));
        assert_eq!(
            expire_local_pastes(&mut fixture.host, Instant::now() + LOCAL_PASTE_TIMEOUT),
            None
        );
        fixture.deliver_clipboard_reply();
        fixture.expect_toast("Clipboard paste request expired; queued input canceled");
        assert_eq!(fixture.capture_input(), PTY_MARKER);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_state_change_cancels_editor_paste_and_dependent_input() {
        let mut fixture = EditorPastePty::with_draft();
        fixture.request_paste("one");
        fixture.type_key(Key::Named(NamedKey::Enter));
        terminal41::TerminalProcessor::new()
            .process_bytes(&mut fixture.endpoint().terminal.lock(), b"\x1b[?2004h");
        fixture.deliver_clipboard_reply();
        fixture.expect_toast(
            "Paste canceled because the terminal state changed; queued input canceled",
        );
        assert_eq!(fixture.capture_input(), PTY_MARKER);
    }

    #[cfg(unix)]
    #[test]
    fn foreground_group_change_cancels_editor_paste_and_dependent_input() {
        let mut fixture = EditorPastePty::with_draft();
        let (other, _pty, _reader) = ready_echo_pty(TabId(2), TestTerm::new_80x24().inner);
        let original_group = fixture.endpoint().foreground.process_group().unwrap();
        assert_ne!(other.foreground.process_group().unwrap(), original_group);

        fixture.request_paste("one");
        fixture.type_key(Key::Named(NamedKey::Enter));
        fixture
            .host
            .input
            .endpoints
            .get_mut(&fixture.tab)
            .unwrap()
            .foreground = other.foreground;
        fixture.deliver_clipboard_reply();

        fixture.expect_toast(
            "Paste canceled because the terminal state changed; queued input canceled",
        );
        assert_eq!(
            fixture.host.render.input_state.lock().command_editor_views[&fixture.tab].text,
            "echo "
        );
        assert_eq!(fixture.capture_input(), PTY_MARKER);
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_cancels_editor_paste_and_the_live_command() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[>11u");
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "stale");
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let timeout = Duration::from_secs(5);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let type_key = |host: &mut WindowHost, key: Key| {
            assert_eq!(
                route_local_input(host, &key, InputSource::Keyboard, None),
                None
            );
        };
        type_key(&mut host, Key::Character("command".into()));
        assert_eq!(read_pty_until(&mut reader, b"command", timeout), b"command");
        assert!(request_editor_paste(
            &mut host,
            tab,
            ClipboardKind::Clipboard
        ));
        type_key(&mut host, Key::Character(" extra".into()));
        type_key(&mut host, Key::Named(NamedKey::Enter));

        press_ctrl_c(&mut host);
        let endpoint = &host.input.endpoints[&tab];
        assert!(endpoint.pending_local_paste.is_none());
        assert!(endpoint.command_editor.is_empty());
        assert!(!crate::window_host::shell_editing::shell_editing_active(
            endpoint
        ));
        assert_eq!(read_pty_until(&mut reader, b"\x03", timeout), b"\x03");

        loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        }
        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_cuts_off_an_accepted_editor_paste() {
        check_interrupt_editor_paste(false);
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_drops_editor_paste_replay_but_preserves_independent_writes() {
        check_interrupt_editor_paste(true);
    }

    #[cfg(unix)]
    fn check_interrupt_editor_paste(replay: bool) {
        let gate = tempfile::tempdir().unwrap();
        let read = gate.path().join("read");
        let script = format!(
            "stty raw -echo; printf ready; dd bs=1 count=1 2>/dev/null; printf paused; while [ ! \
             -f '{}' ]; do sleep 0.01; done; exec cat",
            read.display(),
        );
        for bracketed in [false, true] {
            let (mut host, replies) = headless_host();
            let tab = TabId(1);
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("paste-test"));
            term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[>11u");
            if bracketed {
                term.process(b"\x1b[?2004h");
            }
            term.clipboard = clip41::Clipboard::in_memory();
            let text = "p".repeat(MAX_EDITOR_PASTE_BYTES);
            term.clipboard.set(ClipboardKind::Clipboard, &text);
            let (endpoint, _pty, mut reader) = test_pty(tab, term.inner, &script);
            let timeout = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
            std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
                .enabled = true;
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            assert!(request_editor_paste(
                &mut host,
                tab,
                ClipboardKind::Clipboard
            ));
            if replay {
                handle_ime_commit(&mut host, "dependent edit");
                press_test_key(
                    &mut host,
                    Key::Named(NamedKey::Enter),
                    KeyCode::Enter,
                    false,
                );
            }
            loop {
                if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                    replies.recv_timeout(timeout).unwrap()
                {
                    host.handle_tab_message(id, reply);
                    break;
                }
            }
            let endpoint = &host.input.endpoints[&tab];
            assert!(endpoint.pending_local_paste.is_none());
            assert_eq!(endpoint.command_editor.is_empty(), replay);
            assert_eq!(
                crate::window_host::shell_editing::shell_editing_active(endpoint),
                !replay
            );
            let first = if bracketed { b"\x1bpaused" } else { b"ppaused" };
            assert_eq!(read_pty_until(&mut reader, b"paused", timeout), first);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            writer.write_reply(b"reply").unwrap();
            writer.write(b"independent|").unwrap();
            press_ctrl_c(&mut host);
            let endpoint = &host.input.endpoints[&tab];
            assert!(endpoint.command_editor.is_empty());
            assert!(!crate::window_host::shell_editing::shell_editing_active(
                endpoint
            ));
            std::fs::write(&read, b"").unwrap();
            let suffix = if replay {
                b"\x1b[99;5:1uindependent|\x1b[99;5:3u".as_slice()
            } else {
                b"\x03independent|"
            };
            let output = read_pty_until(&mut reader, suffix, timeout);
            let prefix = output.strip_suffix(suffix).unwrap_or_else(|| {
                panic!(
                    "unexpected paste tail: {:?}",
                    &output[output.len().saturating_sub(80)..]
                );
            });
            let body = if bracketed {
                prefix
                    .strip_prefix(b"[200~")
                    .unwrap()
                    .strip_suffix(b"\x1b[201~")
                    .unwrap()
            } else {
                prefix
            };
            assert!(body.len() < text.len() - 1);
            assert!(body.iter().all(|&byte| byte == b'p'));
            std::fs::remove_file(&read).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn editor_paste_rejected_by_a_full_queue_restores_the_draft() {
        let (mut host, _) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("paste-test"));
        term.process(b"\x1b]133;A\x07$ \x1b]133;B;term41=paste-test\x07\x1b[?2004h");
        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        let timeout = Duration::from_secs(5);
        std::sync::Arc::make_mut(&mut host.render.input_state.lock().command_editor_config)
            .enabled = true;
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let insert = crate::window_host::command_runtime::insert_command_editor_text;
        assert_eq!(
            insert(&mut host, tab, "draft".into()),
            Ok(EditorPasteOutcome::Applied)
        );
        let draft = b"\x1b[200~draft\x1b[201~";
        assert_eq!(read_pty_until(&mut reader, b"\x1b[201~", timeout), draft);
        let reserved =
            reserve_remaining_input(&mut host.input.endpoints.get_mut(&tab).unwrap().writer);
        assert_eq!(
            insert(&mut host, tab, "rejected".into()),
            Err("terminal input queue is full or closed")
        );
        assert_eq!(
            host.render.input_state.lock().command_editor_views[&tab].text,
            "draft"
        );
        drop(reserved);
        assert_eq!(
            insert(&mut host, tab, " next".into()),
            Ok(EditorPasteOutcome::Applied)
        );
        assert_eq!(
            read_pty_until(&mut reader, b"\x1b[201~", timeout),
            b"\x1b[200~ next\x1b[201~"
        );
    }

    #[test]
    #[cfg(unix)]
    fn find_rejects_paste_that_would_exceed_the_query_limit_and_replays_keys() {
        let (mut host, replies) = super::super::test_support::headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24().inner;
        term.clipboard = clip41::Clipboard::in_memory();
        term.update_search(SearchAction::Open);
        let (endpoint, _pty, _reader) = super::super::test_support::test_pty(tab, term, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let request = |host: &mut WindowHost, text| {
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .clipboard
                .set(ClipboardKind::Clipboard, text);
            request_local_paste(
                host,
                tab,
                ClipboardKind::Clipboard,
                LocalPasteDestination::Search,
            );
        };
        let deliver = |host: &mut WindowHost| {
            dispatch_local_paste_reply(host, &replies, Duration::from_secs(5));
        };
        let prefix = "x".repeat(MAX_FIND_PASTE_QUERY_BYTES - "é".len());
        request(&mut host, &prefix);
        deliver(&mut host);
        request(&mut host, "é");
        deliver(&mut host);
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search().query(),
            format!("{prefix}é")
        );

        request(&mut host, "z");
        assert_eq!(
            route_local_input(
                &mut host,
                &Key::Named(NamedKey::Backspace),
                InputSource::Keyboard,
                None,
            ),
            None
        );
        deliver(&mut host);
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search().query(),
            prefix
        );
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Clipboard text would make the Find query too long"
        );
    }

    #[test]
    #[cfg(unix)]
    fn find_paste_never_reaches_the_child() {
        let (mut host, replies) = headless_host();
        let tab = TabId(1);
        let mut term = TestTerm::new_80x24().inner;
        term.clipboard = clip41::Clipboard::in_memory();
        term.clipboard.set(ClipboardKind::Clipboard, "needle");
        term.update_search(SearchAction::Open);
        let (_pty, mut reader) = attach_echo_pty(&mut host, tab, term);
        let timeout = Duration::from_secs(5);

        {
            let mut state = host.render.input_state.lock();
            state.keybindings = config41::keybindings::Keybindings::defaults();
            state.cell_width = 10;
            state.cell_height = 20;
            state.tab_count = 1;
        }
        host.keyboard.modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        handle_key_press(
            &mut host,
            Key::Character("V".into()),
            KeyLocation::Standard,
            PhysicalKey::Code(KeyCode::KeyV),
            false,
            Key::Character("v".into()),
            None,
        );
        let handle_reply = |host: &mut WindowHost| loop {
            if let AppEvent::Tab(id, reply @ TabMessage::LocalPasteReady { .. }) =
                replies.recv_timeout(timeout).unwrap()
            {
                host.handle_tab_message(id, reply);
                break;
            }
        };
        handle_reply(&mut host);
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search().query(),
            "needle"
        );
        host.keyboard.modifiers = ModifiersState::empty();
        let height = renderer41::layout::tab_bar_height(20) + 24 * 20 + 19;
        host.metrics.window_size = (800, height);
        host.mouse.pos = (80.0, f64::from(height - 2));
        super::super::mouse::handle_mouse_input(&mut host, true, MouseButton::Right, false);
        handle_reply(&mut host);
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search().query(),
            "needleneedle"
        );
        let mut palette = crate::window_host::command_palette::command_palette_view();
        crate::window_host::command_palette::set_command_palette_query(
            &mut palette,
            "Paste".into(),
        );
        host.modals.command_palette = Some(palette);
        crate::window_host::command_palette::publish_command_palette(&mut host);
        press_test_key(
            &mut host,
            Key::Named(NamedKey::Enter),
            KeyCode::Enter,
            false,
        );
        assert_eq!(
            route_local_input(
                &mut host,
                &Key::Character("X".into()),
                InputSource::Keyboard,
                None,
            ),
            None
        );
        handle_reply(&mut host);
        assert_eq!(
            host.input.endpoints[&tab].terminal.lock().search().query(),
            "needleneedleneedleX"
        );

        super::super::mouse::handle_mouse_input(&mut host, true, MouseButton::Right, false);
        assert_eq!(
            route_local_input(
                &mut host,
                &Key::Named(NamedKey::Escape),
                InputSource::Keyboard,
                None,
            ),
            None
        );
        host.input.endpoints[&tab]
            .terminal
            .lock()
            .update_search(SearchAction::Open);
        handle_reply(&mut host);
        assert!(
            host.input.endpoints[&tab]
                .terminal
                .lock()
                .search()
                .query()
                .is_empty()
        );

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");
    }
}

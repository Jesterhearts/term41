mod editor;
mod search;
pub(super) mod submit_guard;
mod terminal;
#[cfg(test)]
mod tests;

use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use clip41::ClipboardKind;
pub(super) use editor::DeferredEditorAction;
pub(super) use editor::EditorPasteOutcome;
pub(super) use editor::insert_command_editor_paste;
#[cfg(test)]
pub(super) use editor::insert_command_editor_text;
pub(super) use editor::pending_editor_actions;
use editor::replay_editor_actions;
use search::apply_search_paste;
pub(super) use search::discard_search_paste;
pub(super) use search::queue_search_key_during_paste;
use search::replay_search_keys;
use submit_guard::arm_rejected_paste_submit;
pub(crate) use submit_guard::note_input_after_paste;
use submit_guard::reject_local_paste;
use terminal::PreparedTerminalPaste;
use terminal::RawPasteReview;
use terminal::TerminalPastePhase;
pub(super) use terminal::advance_raw_paste_review;
use terminal::finish_kitty_paste;
use terminal::finish_terminal_paste;
use terminal::prepare_terminal_paste;
pub(super) use terminal::raw_paste_pending;
pub(super) use terminal::raw_paste_permission_details;
pub(super) use terminal::resolve_raw_paste;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;

use super::InputEndpoint;
use super::KeyboardRuntime;
use super::PermissionRequest;
use super::TabMessage;
use super::ViewId;
use super::WindowHost;
use super::command_runtime::apply_command_editor_paste;
use super::command_runtime::command_editor_config;
use super::interaction::show_toast;
use super::keyboard::discard_unforwarded_input;
use super::state::MouseRuntime;
use super::terminal_state::PASTE_TARGET_CHANGED;
use super::terminal_state::PasteId;
use super::terminal_state::PasteTerminalState;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalPasteDestination {
    Terminal,
    Editor,
    Search,
}

pub(crate) enum ClipboardPaste {
    Terminal(PreparedTerminalPaste),
    Text(String),
}

pub(crate) type PreparedLocalPaste = Result<ClipboardPaste, &'static str>;

fn clipboard_text(text: Option<String>) -> Result<String, &'static str> {
    text.filter(|text| !text.is_empty())
        .ok_or("Clipboard paste returned no text")
}

pub(crate) struct PendingLocalPaste {
    id: PasteId,
    requested_at: Instant,
    skip_submit_guard: bool,
    input: PendingPasteInput,
}

enum PendingPasteInput {
    Terminal(PasteTerminalState, TerminalPastePhase),
    Editor {
        target: PasteTerminalState,
        actions: Vec<DeferredEditorAction>,
    },
    Search(Vec<(Key, ModifiersState)>),
}

impl PendingLocalPaste {
    pub(super) fn destination(&self) -> LocalPasteDestination {
        match self.input {
            PendingPasteInput::Terminal(..) => LocalPasteDestination::Terminal,
            PendingPasteInput::Editor { .. } => LocalPasteDestination::Editor,
            PendingPasteInput::Search(_) => LocalPasteDestination::Search,
        }
    }

    fn review(&self) -> Option<&RawPasteReview> {
        let PendingPasteInput::Terminal(_, TerminalPastePhase::Reviewing(review)) = &self.input
        else {
            return None;
        };
        Some(review)
    }
}

pub(crate) fn request_editor_paste(
    host: &mut WindowHost,
    tab_id: ViewId,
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
        || !crate::window_host::command_editor::command_editor_input_allowed_for_mirror(
            &target.input_mirror(),
        )
    {
        return false;
    }
    request_local_paste(host, tab_id, kind, LocalPasteDestination::Editor);
    true
}

pub(crate) fn request_local_paste(
    host: &mut WindowHost,
    tab_id: ViewId,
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
    let id = PasteId::next();
    let requested_at = Instant::now();
    let (started, input) = match destination {
        LocalPasteDestination::Terminal => {
            let mirror = terminal.input_mirror();
            let state = endpoint.paste_target_from_mirror(&mirror);
            let c1 = mirror.keyboard_modes.c1;
            let started = if state.paste_events() {
                terminal.pane().clipboard.paste_formats(
                    kind,
                    mirror.paste_scope,
                    requested_at + LOCAL_PASTE_TIMEOUT,
                    move |formats| {
                        let paste = formats
                            .map(|formats| {
                                ClipboardPaste::Terminal(PreparedTerminalPaste::Kitty {
                                    c1,
                                    kind,
                                    formats,
                                })
                            })
                            .ok_or("Clipboard paste returned no formats");
                        proxy.send_tab_event(tab_id, TabMessage::LocalPasteReady { id, paste });
                    },
                )
            } else {
                terminal
                    .pane()
                    .clipboard
                    .read_text_async(kind, move |text| {
                        // Frame large pastes on the clipboard worker before
                        // waking the window.
                        let paste = prepare_terminal_paste(state.bracketed(), c1, text)
                            .map(ClipboardPaste::Terminal);
                        proxy.send_tab_event(tab_id, TabMessage::LocalPasteReady { id, paste });
                    })
            };
            (
                started,
                PendingPasteInput::Terminal(state, TerminalPastePhase::Reading),
            )
        }
        LocalPasteDestination::Editor | LocalPasteDestination::Search => {
            let input = if destination == LocalPasteDestination::Editor {
                PendingPasteInput::Editor {
                    target: endpoint.paste_target(&terminal),
                    actions: Vec::new(),
                }
            } else {
                PendingPasteInput::Search(Vec::new())
            };
            let started = terminal
                .pane()
                .clipboard
                .read_text_async(kind, move |text| {
                    let paste = clipboard_text(text).map(ClipboardPaste::Text);
                    proxy.send_tab_event(tab_id, TabMessage::LocalPasteReady { id, paste });
                });
            (started, input)
        }
    };
    drop(terminal);
    if started {
        endpoint.pending_local_paste = Some(PendingLocalPaste {
            id,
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

// Bound how long later terminal writes can wait for the clipboard.
const LOCAL_PASTE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) fn expire_pastes(
    host: &mut WindowHost,
    now: Instant,
) -> (Option<Instant>, bool) {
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
    if active_timed_out || canceled_input {
        show_paste_cancellation(host, "Clipboard paste request expired", canceled_input);
    }
    (next_deadline, expired_consent)
}

fn cancel_pending_paste(
    endpoint: &mut InputEndpoint,
    pending: &PendingLocalPaste,
    devices: (&mut KeyboardRuntime, &mut MouseRuntime),
    tab_id: ViewId,
) -> bool {
    // The queued input may submit a command that depended on the pasted text.
    match &pending.input {
        PendingPasteInput::Terminal(..) => {
            let canceled = endpoint.writer.cancel_deferred_write();
            discard_unforwarded_input(devices, tab_id);
            canceled
        }
        PendingPasteInput::Editor { actions, .. } => !actions.is_empty(),
        PendingPasteInput::Search(keys) => {
            replay_search_keys(&mut endpoint.terminal.lock(), keys);
            false
        }
    }
}

pub(super) fn cancel_raw_paste_on_detach(
    host: &mut WindowHost,
    tab_id: ViewId,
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
    tab_id: ViewId,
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
    tab_id: ViewId,
    id: PasteId,
    paste: PreparedLocalPaste,
) -> Option<PermissionRequest> {
    let endpoint = host.input.endpoints.get_mut(&tab_id)?;
    let mut pending = endpoint
        .pending_local_paste
        .take_if(|pending| pending.id == id && pending.review().is_none())?;
    let exited = pending.destination() != LocalPasteDestination::Search
        && endpoint.route.exited.load(Ordering::Acquire);
    let active = host.input.active_tab == Some(tab_id);
    let result = if exited {
        Err("Paste canceled because the child process exited")
    } else if !active {
        Err("Paste canceled because the tab is no longer active")
    } else if pending.requested_at.elapsed() >= LOCAL_PASTE_TIMEOUT {
        Err("Clipboard paste request expired")
    } else {
        match paste {
            Ok(paste) => match (&mut pending.input, paste) {
                (PendingPasteInput::Terminal(target, phase), ClipboardPaste::Terminal(paste)) => {
                    let target = *target;
                    match paste {
                        PreparedTerminalPaste::Kitty { c1, kind, formats } => {
                            finish_kitty_paste(endpoint, target, c1, kind, formats)
                        }
                        PreparedTerminalPaste::Bytes(bytes, c1) => {
                            finish_terminal_paste(endpoint, target, bytes, c1)
                        }
                        PreparedTerminalPaste::Review(text) => {
                            if !endpoint.paste_target_matches(target, &endpoint.terminal.lock()) {
                                Err(PASTE_TARGET_CHANGED)
                            } else {
                                let review = RawPasteReview::new(pending.requested_at);
                                *phase = TerminalPastePhase::Reviewing(review);
                                endpoint.pending_local_paste = Some(pending);
                                return Some(PermissionRequest::RawPaste { id, target, text });
                            }
                        }
                    }
                }
                (PendingPasteInput::Search(keys), ClipboardPaste::Text(text)) => {
                    apply_search_paste(endpoint, &text, keys)
                }
                (PendingPasteInput::Editor { target, actions }, ClipboardPaste::Text(text)) => {
                    let target = *target;
                    match apply_command_editor_paste(host, tab_id, text, Some(target)) {
                        Ok(()) => {
                            replay_editor_actions(host, tab_id, target, std::mem::take(actions));
                            return None;
                        }
                        Err(reason) => Err(reason),
                    }
                }
                (PendingPasteInput::Terminal(..), ClipboardPaste::Text(_))
                | (
                    PendingPasteInput::Search(_) | PendingPasteInput::Editor { .. },
                    ClipboardPaste::Terminal(_),
                ) => Err("Clipboard reply did not match the paste request"),
            },
            Err(reason) => Err(reason),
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
    None
}

enum PasteFailure {
    ClipboardReply { exited: bool },
    Review,
}

fn fail_local_paste(
    host: &mut WindowHost,
    tab_id: ViewId,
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

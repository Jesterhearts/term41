use std::io;
use std::sync::Arc;

use parking_lot::Mutex;
use terminal41::Terminal;
use terminal41::TerminalEffects;
use terminal41::io::clipboard::ClipboardApproval;
use view41::ViewId;

use super::launch::pty_geometry;
use super::route::SessionRoute;
use crate::app_events::AppEvent;
use crate::app_events::WindowEventSender;
use crate::window_host::TabMessage;

#[derive(Default)]
pub(crate) struct PendingPermissions {
    pub(crate) clipboard: Vec<(ClipboardApproval, Option<u32>)>,
    pub(crate) files: TerminalEffects,
}

impl PendingPermissions {
    /// Returns whether the session dropped a clipboard approval because its
    /// queue was full.
    pub(super) fn extend(
        &mut self,
        mut requests: TerminalEffects,
        group: Option<u32>,
    ) -> bool {
        let mut dropped_clipboard_request = false;
        for request in std::mem::take(&mut requests.clipboard_requests) {
            if self.clipboard.len() < terminal41::MAX_PERMISSION_REQUESTS {
                self.clipboard.push((request, group));
            } else {
                dropped_clipboard_request = true;
            }
        }
        self.files.kitty_file_denials.get_or_insert_default();
        self.files.extend(requests);
        dropped_clipboard_request
    }
}

/// Return whether the window thread needs a notification for the queued
/// requests.
pub(super) fn queue_permission_requests(
    pending: &Mutex<PendingPermissions>,
    effects: &mut TerminalEffects,
    process_group: Option<u32>,
) -> bool {
    let requests = TerminalEffects {
        clipboard_requests: std::mem::take(&mut effects.clipboard_requests),
        kitty_file_requests: std::mem::take(&mut effects.kitty_file_requests),
        kitty_file_denials: effects.kitty_file_denials.take(),
        iterm_downloads: std::mem::take(&mut effects.iterm_downloads),
        dropped_iterm_downloads: std::mem::take(&mut effects.dropped_iterm_downloads),
        ..TerminalEffects::default()
    };
    if requests.is_empty() {
        return false;
    }
    let mut pending = pending.lock();
    let notify = pending.clipboard.is_empty() && pending.files.is_empty();
    effects.bell |= pending.extend(requests, process_group);
    notify
}

#[derive(Default)]
pub(crate) struct WindowEffects {
    pub(crate) input_context_changed: bool,
    pub(crate) resize_request: Option<(u32, u32)>,
    pub(crate) bell: bool,
    pub(crate) notification: Option<String>,
    pub(crate) kitty_notifications: terminal41::NotificationBatch,
    pub(crate) pointer_changed: bool,
    pub(crate) command_finished: Option<i32>,
    pub(crate) reply_error: Option<io::Error>,
}

#[derive(Default, Clone)]
pub(crate) struct PendingEffects(Arc<Mutex<Option<WindowEffects>>>);

impl PendingEffects {
    /// Only the transition from empty to pending needs a window event.
    /// Taking the batch under the same lock rearms the next notification.
    pub(crate) fn publish(
        &self,
        writer: &pty_pipe41::PtyReplyWriter,
        mut effects: TerminalEffects,
    ) -> Option<TabMessage> {
        // Stop at the first rejection so later replies cannot overtake it.
        let replies = std::mem::take(&mut effects.clipboard_replies);
        let result = writer
            .write(std::mem::take(&mut effects.host_bytes), None)
            .and_then(|()| {
                replies
                    .into_iter()
                    .try_for_each(|reply| reply.enqueue_reply(writer))
            });
        // View-only mirror changes (such as scrollback offset shifts while the
        // user reads history) do not affect the command editor or require a
        // window-loop wake because the in-process host reads fresh view state.
        effects.view_input_mirror_changed = false;
        if effects.is_empty() && result.is_ok() {
            return None;
        }
        debug_assert!(
            effects.clipboard_requests.is_empty()
                && effects.kitty_file_requests.is_empty()
                && effects.kitty_file_denials.is_none()
                && effects.iterm_downloads.is_empty()
                && effects.dropped_iterm_downloads == 0
                && !effects.text_area_changed
        );
        let mut slot = self.0.lock();
        let notify = slot.is_none();
        let pending = slot.get_or_insert_default();
        pending.input_context_changed |=
            effects.input_context_changed || effects.pane_input_mirror_changed;
        pending.bell |= effects.bell;
        pending.pointer_changed |= effects.pointer_changed;
        pending
            .kitty_notifications
            .extend(effects.kitty_notifications);
        if effects.notification.is_some() {
            pending.notification = effects.notification;
        }
        pending.resize_request = effects.resize_request.or(pending.resize_request);
        pending.command_finished = effects.command_finished.or(pending.command_finished);
        if let Err(error) = result {
            pending.reply_error = Some(error);
        }
        notify.then(|| TabMessage::TerminalEffects(self.clone()))
    }

    pub(crate) fn take(&self) -> WindowEffects {
        self.0
            .lock()
            .take()
            .expect("one notification per pending batch")
    }
}

pub(super) struct PtyEffects {
    pub(super) id: ViewId,
    pub(super) events: WindowEventSender,
    pub(super) route: Arc<SessionRoute>,
    pub(super) terminal: Arc<Mutex<Terminal>>,
    pub(super) foreground: pty_pipe41::PtyForeground,
    pub(super) replies: pty_pipe41::PtyReplyWriter,
    pub(super) pending: PendingEffects,
}

pub(super) fn handle_terminal_effects(
    state: &PtyEffects,
    resize: &pty_pipe41::PtyResize,
    mut effects: TerminalEffects,
) {
    if std::mem::take(&mut effects.text_area_changed) {
        // Read under the same lock as window-driven resizes so an older VT
        // update cannot overwrite newer PTY dimensions.
        let mut terminal = state.terminal.lock();
        match resize.resize_to(pty_geometry(&terminal)) {
            Ok(()) => terminal.queue_resize_report(),
            Err(error) => warn!("could not resize PTY for tab {}: {error}", state.id.0),
        }
    }
    let process_group = (!effects.clipboard_requests.is_empty())
        .then(|| state.foreground.process_group())
        .flatten();
    let notify_permissions = queue_permission_requests(
        &state.route.pending_permissions,
        &mut effects,
        process_group,
    );
    if let Some(message) = state.pending.publish(&state.replies, effects) {
        state.events.send(AppEvent::Tab(state.id, message));
    }
    if notify_permissions {
        state
            .events
            .send(AppEvent::Tab(state.id, TabMessage::PermissionRequestsReady));
    }
}

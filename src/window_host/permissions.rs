use std::time::Instant;

use super::PermissionDecision;
use super::PermissionModalState;
use super::PermissionRequest;
use super::TabId;
use super::WindowHost;
use super::close_gutter_popup;
use super::notify_interaction_changed;
use super::resolve_permission_request;
use super::stop_selection_drag;
use super::update_tab_context_menu;
use crate::renderer::PermissionChoice;
use crate::renderer::PermissionModal;

pub(crate) const UNVERIFIED_CLIPBOARD_READ: &str =
    "Clipboard read canceled: could not verify the foreground process";

pub(crate) fn permission_approval_ready(host: &WindowHost) -> bool {
    let state = host.render.input_state.lock();
    state.permission_modal.as_ref().is_some_and(|modal| {
        let geometry = super::interaction::consent_geometry(&state, host.metrics.window_size);
        modal.approval_ready(geometry, Instant::now())
    })
}

pub(super) fn permission_input_focused(host: &WindowHost) -> bool {
    !host.input.window_hidden
        && host
            .window
            .as_ref()
            .map_or(host.input.window_focused, |window| window.has_focus())
}

pub(super) fn navigate_permission_modal(
    host: &mut WindowHost,
    forward: bool,
) {
    navigate_permission_modal_at(host, forward, Instant::now());
}

pub(super) fn navigate_permission_modal_at(
    host: &mut WindowHost,
    forward: bool,
    now: Instant,
) {
    let Some(modal) = &mut host.modals.permission_modal else {
        return;
    };
    let reviewed_bytes = {
        let mut state = host.render.input_state.lock();
        let geometry = super::interaction::consent_geometry(&state, host.metrics.window_size);
        state
            .permission_modal
            .as_mut()
            .and_then(|view| view.navigate_with_review_progress(geometry, forward, now))
    };
    if let Some(reviewed_bytes) = reviewed_bytes {
        modal.pressed = None;
        if forward
            && let PermissionRequest::RawPaste {
                requested_at,
                target,
                ..
            } = &modal.request
        {
            super::paste::advance_raw_paste_review(
                &mut host.input,
                modal.tab_id,
                *requested_at,
                *target,
                now,
                reviewed_bytes,
            );
        }
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
    }
}

pub(crate) fn update_permission_modal_view(
    host: &mut WindowHost,
    modal: Option<PermissionModal>,
) {
    if modal.is_some() {
        host.modals.invalidate_history_lookup();
    }
    host.render.input_state.lock().permission_modal = modal;
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

pub(crate) fn update_permission_hover(
    host: &mut WindowHost,
    hovered: Option<PermissionChoice>,
) {
    let mut state = host.render.input_state.lock();
    let Some(modal) = state.permission_modal.as_mut() else {
        return;
    };
    if modal.hovered != hovered {
        modal.hovered = hovered;
        drop(state);
        notify_interaction_changed(
            &host.input,
            &mut host.render,
            &host.startup,
            host.window.as_ref(),
        );
    }
}

pub(crate) fn request_permission(
    host: &mut WindowHost,
    tab_id: TabId,
    request: PermissionRequest,
) {
    if queue_permission_request(host, tab_id, request) {
        notify_dropped_downloads(host, 1);
    }
}

pub(super) fn notify_dropped_downloads(
    host: &mut WindowHost,
    dropped: usize,
) {
    match dropped {
        0 => {}
        1 => super::show_toast(host, "Download dropped: approval queue is full"),
        _ => super::show_toast(
            host,
            format!("{dropped} downloads dropped: approval queue is full"),
        ),
    }
}

/// Returns true if a download was dropped because the approval queue was full.
pub(super) fn queue_permission_request(
    host: &mut WindowHost,
    tab_id: TabId,
    request: PermissionRequest,
) -> bool {
    if host.input.active_tab != Some(tab_id) {
        resolve_permission_request(host, tab_id, request, PermissionDecision::Deny);
        return false;
    }
    if matches!(
        request,
        PermissionRequest::Clipboard(terminal41::ClipboardRequest::Read { .. }, None)
    ) {
        super::show_toast(host, UNVERIFIED_CLIPBOARD_READ);
        return false;
    }
    let modal = host.modals.permission_modal.as_ref();
    if modal.is_some()
        || host.modals.pending_download.is_some()
        || matches!(
            host.modals.recording_popup,
            Some(
                super::RecordingPopupState::PendingClose { .. }
                    | super::RecordingPopupState::FinishingWindow { .. }
            )
        )
        || matches!(
            host.modals.confirmation,
            Some(super::Confirmation::CloseWindow(_))
        )
    {
        let pending = &mut host.modals.queued_permission_requests;
        if modal
            .is_some_and(|modal| modal.tab_id == tab_id && modal.request.coalesces_with(&request))
            || pending
                .iter()
                .any(|(tab, queued)| *tab == tab_id && queued.coalesces_with(&request))
        {
            return false;
        }
        if pending.len() >= 3 {
            let dropped_download = matches!(
                request,
                PermissionRequest::ItermDownload(_) | PermissionRequest::SaveDownloadCopy { .. }
            );
            resolve_permission_request(host, tab_id, request, PermissionDecision::Deny);
            return dropped_download;
        }
        pending.push_back((tab_id, request));
        return false;
    }
    show_permission_modal(host, tab_id, request);
    false
}

fn show_permission_modal(
    host: &mut WindowHost,
    tab_id: TabId,
    request: PermissionRequest,
) {
    let detail = match &request {
        PermissionRequest::Clipboard(request, _) => request.permission_feature(),
        PermissionRequest::KittyFile(request) => request.permission_feature(),
        PermissionRequest::ItermDownload(download) => {
            super::downloads::permission_details(download)
        }
        PermissionRequest::SaveDownloadCopy { path, .. } => {
            let path: String = path
                .to_string_lossy()
                .chars()
                .flat_map(char::escape_debug)
                .collect();
            format!("Save a numbered copy?\n{path}")
        }
        PermissionRequest::OpenLink(url) => {
            let escaped: String = url.chars().flat_map(char::escape_debug).collect();
            format!("Open link in browser\n{escaped}")
        }
        PermissionRequest::RawPaste { text, .. } => {
            let mut escaped = String::new();
            for ch in text.chars() {
                escaped.extend(ch.escape_debug());
                if ch == '\n' {
                    escaped.push('\n');
                }
            }
            format!(
                "Paste with line breaks without bracketed paste? This may submit commands \
                 immediately.\nClipboard text (escaped):\n{escaped}"
            )
        }
    };
    let position = host
        .render
        .input_state
        .lock()
        .tab_order
        .iter()
        .position(|id| *id == tab_id);
    let title = position.map_or_else(
        || "Active tab".to_owned(),
        |index| format!("Tab {}", index + 1),
    );
    close_gutter_popup(&host.render, &mut host.input);
    update_tab_context_menu(&host.render, None);
    stop_selection_drag(&mut host.mouse);
    host.modals.permission_modal = Some(PermissionModalState {
        tab_id,
        request,
        pressed: None,
    });
    update_permission_modal_view(
        host,
        Some(PermissionModal::new(format!("{title}: {detail}"))),
    );
}

pub(crate) fn settle_permission_modal(
    host: &mut WindowHost,
    decision: PermissionDecision,
) {
    if let Some(modal) = host.modals.permission_modal.take() {
        resolve_permission_request(host, modal.tab_id, modal.request, decision);
    }
    update_permission_modal_view(host, None);
    super::show_pending_close_confirmation(host);
    show_next_permission(host);
}

pub(crate) fn show_next_permission(host: &mut WindowHost) {
    if host.modals.permission_modal.is_none()
        && host.modals.pending_download.is_none()
        && !matches!(
            host.modals.recording_popup,
            Some(
                super::RecordingPopupState::PendingClose { .. }
                    | super::RecordingPopupState::FinishingWindow { .. }
            )
        )
        && !matches!(
            host.modals.confirmation,
            Some(super::Confirmation::CloseWindow(_))
        )
    {
        let queue = &mut host.modals.queued_permission_requests;
        if let Some((tab_id, next)) = queue.pop_front() {
            show_permission_modal(host, tab_id, next);
        }
    }
}

pub(super) fn discard_stale_raw_paste_permissions(host: &mut WindowHost) {
    let is_stale = |(tab_id, request): &(TabId, PermissionRequest)| {
        let PermissionRequest::RawPaste { requested_at, .. } = request else {
            return false;
        };
        !super::paste::raw_paste_pending(&host.input, *tab_id, *requested_at)
    };
    host.modals
        .queued_permission_requests
        .retain(|entry| !is_stale(entry));
    if host.modals.permission_modal.as_ref().is_some_and(|modal| {
        matches!(&modal.request, PermissionRequest::RawPaste { requested_at, .. }
            if !super::paste::raw_paste_pending(&host.input, modal.tab_id, *requested_at))
    }) {
        settle_permission_modal(host, PermissionDecision::Deny);
    }
}

pub(crate) fn discard_tab_permissions(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    super::downloads::cancel_for_tab(&mut host.modals.pending_download, tab_id);
    let mut queued = std::mem::take(&mut host.modals.queued_permission_requests);
    while let Some((tab, request)) = queued.pop_front() {
        if tab == tab_id {
            resolve_permission_request(host, tab, request, PermissionDecision::Deny);
        } else {
            host.modals
                .queued_permission_requests
                .push_back((tab, request));
        }
    }
    if host
        .modals
        .permission_modal
        .as_ref()
        .is_some_and(|modal| modal.tab_id == tab_id)
    {
        settle_permission_modal(host, PermissionDecision::Deny);
    } else {
        show_next_permission(host);
    }
}

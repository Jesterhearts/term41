use std::sync::atomic::Ordering;
use std::time::Instant;

use renderer41::PermissionModal;
use terminal41::io::clipboard::ClipboardApproval;

use super::PermissionDecision;
use super::PermissionRequest;
use super::TabMessage;
use super::ViewId;
use super::WindowHost;
use super::WindowMessage;
use super::kitty_files::kitty_file_reply_queue_with_room;
use super::kitty_files::queue_kitty_file_denial;
use super::kitty_files::resolve_kitty_file_request;
use super::paste::resolve_raw_paste;
use super::permissions::QueueOutcome;
use super::permissions::SettledPermission;
use super::permissions::escape_debug_inline;
use crate::window_host::interaction::show_toast;

const UNVERIFIED_CLIPBOARD_READ: &str =
    "Clipboard read canceled: could not verify the foreground process";

pub(crate) fn permission_approval_ready(host: &WindowHost) -> bool {
    let state = host.render.input_state.lock();
    state.modals.permission.as_ref().is_some_and(|modal| {
        let geometry = super::geometry::consent_geometry(&state, host.metrics.window_size);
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
    let Some(modal) = host.modals.permissions.active() else {
        return;
    };
    let reviewed_bytes = {
        let mut state = host.render.input_state.lock();
        let geometry = super::geometry::consent_geometry(&state, host.metrics.window_size);
        state
            .modals
            .permission
            .as_mut()
            .and_then(|view| view.navigate_with_review_progress(geometry, forward, now))
    };
    if let Some(reviewed_bytes) = reviewed_bytes {
        crate::window_host::mouse::cancel_overlay_mouse_press(&mut host.mouse);
        if forward && let PermissionRequest::RawPaste { id, target, .. } = &modal.request {
            super::paste::advance_raw_paste_review(
                &mut host.input,
                modal.tab_id,
                *id,
                *target,
                now,
                reviewed_bytes,
            );
        }
        host.notify_interaction_changed();
    }
}

pub(super) fn receive_permission_requests(
    host: &mut WindowHost,
    tab_id: ViewId,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    let pending = std::mem::take(&mut *target.route.pending_permissions.lock());
    let mut dropped = pending.files.dropped_iterm_downloads;
    for request in pending
        .clipboard
        .into_iter()
        .map(|(request, group)| PermissionRequest::Clipboard(request, group))
        .chain(
            pending
                .files
                .kitty_file_requests
                .into_iter()
                .map(|request| PermissionRequest::KittyFile(Box::new(request))),
        )
        .chain(
            pending
                .files
                .iterm_downloads
                .into_iter()
                .map(PermissionRequest::ItermDownload),
        )
    {
        dropped = dropped.saturating_add(apply_queue_outcome(host, tab_id, request));
    }
    if let Some(denials) = pending.files.kitty_file_denials {
        for reply in denials.into_replies() {
            queue_kitty_file_denial(host, tab_id, reply);
        }
    }
    notify_dropped_downloads(host, dropped);
}

fn reject_unqueued_permission(
    host: &mut WindowHost,
    settled: SettledPermission,
) {
    match settled.request {
        PermissionRequest::KittyFile(request) => {
            queue_kitty_file_denial(host, settled.tab_id, request.denial_reply());
        }
        _ => dispatch_permission(host, settled),
    }
}

fn dispatch_permission(
    host: &mut WindowHost,
    settled: SettledPermission,
) {
    let SettledPermission {
        tab_id,
        request,
        decision,
    } = settled;
    let requires_live_child = matches!(
        &request,
        PermissionRequest::Clipboard(..) | PermissionRequest::KittyFile(_)
    );
    if !host
        .input
        .endpoints
        .get(&tab_id)
        .is_some_and(|target| !requires_live_child || !target.route.exited.load(Ordering::Acquire))
    {
        return;
    }
    match request {
        PermissionRequest::Clipboard(request, process_group) => {
            resolve_clipboard_request(host, tab_id, request, process_group, decision)
        }
        PermissionRequest::KittyFile(request) => {
            resolve_kitty_file_request(host, tab_id, *request, decision)
        }
        PermissionRequest::ItermDownload(download) if decision == PermissionDecision::Allow => {
            super::downloads::start_save(host, tab_id, download);
        }
        PermissionRequest::ItermDownload(_) => {}
        PermissionRequest::SaveDownloadCopy { path, bytes }
            if decision == PermissionDecision::Allow =>
        {
            super::downloads::save_copy(host, tab_id, path, bytes);
        }
        PermissionRequest::SaveDownloadCopy { .. } => {}
        PermissionRequest::OpenLink(url) if decision == PermissionDecision::Allow => {
            launch_browser(host, move || open::that(url));
        }
        PermissionRequest::OpenLink(_) => {}
        PermissionRequest::RawPaste { id, target, text } => {
            resolve_raw_paste(host, tab_id, id, target, text, decision)
        }
    }
}

fn launch_browser(
    host: &mut WindowHost,
    open: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) {
    let proxy = host.render.event_proxy.clone();
    if let Err(error) = runtime41::spawn_blocking(move || {
        if let Err(error) = open() {
            proxy.send_event(WindowMessage::ShowToast(format!(
                "Could not open link in browser: {error}"
            )));
        }
    }) {
        show_toast(host, format!("Could not open link in browser: {error}"));
    }
}

fn resolve_clipboard_request(
    host: &mut WindowHost,
    tab_id: ViewId,
    request: ClipboardApproval,
    process_group: Option<u32>,
    decision: PermissionDecision,
) {
    if decision != PermissionDecision::Allow {
        return;
    }
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    if request.is_read()
        && (process_group.is_none() || target.foreground.process_group() != process_group)
    {
        show_toast(host, UNVERIFIED_CLIPBOARD_READ);
        return;
    }
    let proxy = host.render.event_proxy.clone();
    if let Err(message) = request.approve(
        process_group.map(|group| (target.foreground.clone(), group)),
        move |outcome| proxy.send_tab_event(tab_id, TabMessage::ClipboardWritten(outcome)),
    ) {
        show_toast(host, message);
    }
}

pub(crate) fn request_permission(
    host: &mut WindowHost,
    tab_id: ViewId,
    request: PermissionRequest,
) {
    let dropped = apply_queue_outcome(host, tab_id, request);
    notify_dropped_downloads(host, dropped);
}

fn notify_dropped_downloads(
    host: &mut WindowHost,
    dropped: usize,
) {
    match dropped {
        0 => {}
        1 => show_toast(host, "Download dropped: approval queue is full"),
        _ => show_toast(
            host,
            format!("{dropped} downloads dropped: approval queue is full"),
        ),
    }
}

fn apply_queue_outcome(
    host: &mut WindowHost,
    tab_id: ViewId,
    request: PermissionRequest,
) -> usize {
    let mut kitty_replies = None;
    if matches!(&request, PermissionRequest::KittyFile(_)) {
        let Some(pending) = host
            .input
            .endpoints
            .get_mut(&tab_id)
            .and_then(|target| kitty_file_reply_queue_with_room(target, tab_id))
        else {
            return 0;
        };
        kitty_replies = Some(pending);
    }
    match host
        .modals
        .permissions
        .enqueue(host.input.active_tab, tab_id, request)
    {
        QueueOutcome::Queued => {
            if let Some(pending) = kitty_replies {
                // Reserve the slot before the prompt can be settled or a
                // later request can be rejected by either queue.
                pending.await_permission();
            }
            super::modals::advance_pending_modals(host);
        }
        QueueOutcome::Coalesced => {}
        QueueOutcome::UnverifiedClipboardRead => show_toast(host, UNVERIFIED_CLIPBOARD_READ),
        QueueOutcome::Inactive(settled) => reject_unqueued_permission(host, settled),
        QueueOutcome::Full(settled) => {
            if matches!(&settled.request, PermissionRequest::Clipboard(approval, _) if approval.is_read())
            {
                show_toast(host, "Clipboard read canceled: approval queue is full");
            }
            let dropped_download = matches!(
                &settled.request,
                PermissionRequest::ItermDownload(_) | PermissionRequest::SaveDownloadCopy { .. }
            );
            reject_unqueued_permission(host, settled);
            return usize::from(dropped_download);
        }
    }
    0
}
impl PermissionRequest {
    fn prompt_detail(&self) -> String {
        match self {
            PermissionRequest::Clipboard(approval, _) => approval.request().permission_feature(),
            PermissionRequest::KittyFile(request) => request.permission_feature(),
            PermissionRequest::ItermDownload(download) => {
                super::downloads::permission_details(download)
            }
            PermissionRequest::SaveDownloadCopy { path, .. } => {
                super::downloads::save_copy_permission_details(path)
            }
            PermissionRequest::OpenLink(url) => {
                format!("Open link in browser\n{}", escape_debug_inline(url))
            }
            PermissionRequest::RawPaste { text, .. } => {
                super::paste::raw_paste_permission_details(text)
            }
        }
    }
}

pub(super) fn show_next_permission_modal(host: &mut WindowHost) {
    let Some(modal) = host.modals.permissions.show_next() else {
        return;
    };
    let tab_id = modal.tab_id;
    let detail = modal.request.prompt_detail();
    let position = {
        let state = host.render.input_state.lock();
        state
            .splits
            .tab_id_for_pane(tab_id)
            .and_then(|owner_tab| state.tab_order.iter().position(|id| *id == owner_tab))
    };
    let title = position.map_or_else(
        || "Active tab".to_owned(),
        |index| format!("Tab {}", index + 1),
    );
    host.set_permission_view(PermissionModal::new(format!("{title}: {detail}")));
}

pub(crate) fn settle_permission_modal(
    host: &mut WindowHost,
    decision: PermissionDecision,
) {
    if let Some(settled) = host.modals.permissions.settle(decision) {
        dispatch_permission(host, settled);
    }
    host.dismiss_permission_view();
}

pub(super) fn discard_stale_raw_paste_permissions(host: &mut WindowHost) {
    let stale: Vec<_> = host
        .modals
        .permissions
        .raw_pastes()
        .filter(|&(tab, id)| !super::paste::raw_paste_pending(&host.input, tab, id))
        .collect();
    for (tab, id) in stale {
        if let Some(settled) = host.modals.permissions.discard_raw_paste(tab, id) {
            dispatch_permission(host, settled);
            host.dismiss_permission_view();
        }
    }
}

pub(crate) fn discard_tab_permissions(
    host: &mut WindowHost,
    tab_id: ViewId,
) {
    super::downloads::cancel_for_tab(&mut host.modals.pending_download, tab_id);
    let (active, queued) = host.modals.permissions.discard_tab(tab_id);
    let dismissed = active.is_some();
    for settled in active.into_iter().chain(queued) {
        dispatch_permission(host, settled);
    }
    if dismissed {
        host.dismiss_permission_view();
    } else {
        super::modals::advance_pending_modals(host);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::time::Duration;

    use config41::PermissionPolicy;
    #[cfg(unix)]
    use terminal41::TerminalProcessor;
    use terminal41::test_support::TestTerm;

    use super::super::test_support::headless_host;
    #[cfg(unix)]
    use super::super::test_support::read_pty_until;
    #[cfg(unix)]
    use super::super::test_support::ready_echo_pty;
    #[cfg(unix)]
    use super::super::test_support::test_pty;
    use super::*;

    #[cfg(unix)]
    const KITTY_FILE_QUERY: &[u8] = b"\x1b_Ga=q,t=f,f=32,s=1,v=1,i=7;L2Rldi9udWxs\x1b\\";

    #[cfg(unix)]
    fn approve_file_and_wait_for_worker(
        host: &mut WindowHost,
        events: &std::sync::mpsc::Receiver<crate::app_events::AppEvent>,
        id: ViewId,
        request: terminal41::KittyFileRequest,
    ) -> TabMessage {
        host.input.active_tab = Some(id);
        request_permission(host, id, PermissionRequest::KittyFile(Box::new(request)));
        settle_permission_modal(host, PermissionDecision::Allow);
        match events.recv_timeout(Duration::from_secs(5)).unwrap() {
            crate::app_events::AppEvent::Tab(tab, message @ TabMessage::KittyFileReady(_))
                if tab == id =>
            {
                message
            }
            _ => panic!("expected a Kitty file worker reply"),
        }
    }

    #[cfg(unix)]
    fn drain_terminal_replies(
        host: &mut WindowHost,
        tab_id: ViewId,
        processor: &mut TerminalProcessor,
    ) {
        let effects =
            processor.process_bytes(&mut host.input.endpoints[&tab_id].terminal.lock(), b"");
        crate::window_host::input::apply_terminal_effects(host, tab_id, effects);
    }

    fn clipboard_approvals(bytes: &[u8]) -> Vec<ClipboardApproval> {
        let mut term = TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.feature_permissions.clipboard.read = PermissionPolicy::Ask;
        config.feature_permissions.clipboard.write = PermissionPolicy::Ask;
        term.apply_settings((&config).into());
        term.process(bytes);
        term.effects.clipboard_requests
    }

    #[test]
    fn unverified_clipboard_reads_do_not_open_permission_prompts() {
        let (mut host, _) = headless_host();
        let tab_id = ViewId(1);
        host.input.active_tab = Some(tab_id);
        let read = clipboard_approvals(b"\x1b]52;c;?\x07").pop().unwrap();
        request_permission(&mut host, tab_id, PermissionRequest::Clipboard(read, None));
        assert!(host.modals.permissions.active().is_none());
        assert!(host.modals.permissions.queued().is_empty());
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            UNVERIFIED_CLIPBOARD_READ,
        );
    }

    #[test]
    fn clipboard_reads_each_get_a_prompt() {
        let (mut host, _) = headless_host();
        let id = ViewId(1);
        host.input.active_tab = Some(id);
        for approval in
            clipboard_approvals(b"\x1b]52;c;?\x07\x1b]52;c;?\x07\x1b]52;c;bmV3\x07\x1b]52;c;?\x07")
        {
            request_permission(
                &mut host,
                id,
                PermissionRequest::Clipboard(approval, Some(3)),
            );
        }
        for is_read in [true, true, false, true] {
            crate::window_host::modals::advance_pending_modals(&mut host);
            assert!(matches!(
                &host.modals.permissions.active().as_ref().unwrap().request,
                PermissionRequest::Clipboard(approval, Some(3)) if approval.is_read() == is_read
            ));
            settle_permission_modal(&mut host, PermissionDecision::Deny);
        }
        assert!(host.modals.permissions.active().is_none());
    }

    #[test]
    fn close_prompts_block_new_and_queued_permissions() {
        use crate::window_host::recording::set_test_finishing_recordings;
        use crate::window_host::recording::set_test_recording_close_prompt;
        use crate::window_host::state::Confirmation;

        let id = ViewId(1);
        for case in 0..3 {
            let (mut host, _) = headless_host();
            host.input.active_tab = Some(id);
            match case {
                0 => set_test_recording_close_prompt(&mut host, vec![id]),
                1 => set_test_finishing_recordings(&mut host, vec![id], Vec::new()),
                _ => host.modals.confirmation = Some(Confirmation::CloseWindow(vec![id])),
            }
            request_permission(
                &mut host,
                id,
                PermissionRequest::OpenLink("https://example.com".into()),
            );
            assert!(host.modals.permissions.active().is_none());
            assert_eq!(host.modals.permissions.queued().len(), 1);

            crate::window_host::modals::advance_pending_modals(&mut host);
            assert!(host.modals.permissions.active().is_none());
            assert_eq!(host.modals.permissions.queued().len(), 1);

            crate::window_host::recording::dismiss_recording_popup(&mut host);
            host.modals.confirmation = None;
            crate::window_host::modals::advance_pending_modals(&mut host);
            assert!(host.modals.permissions.active().is_some());
            assert!(host.modals.permissions.queued().is_empty());
        }
    }

    #[test]
    fn full_permission_queue_reports_a_dropped_clipboard_read() {
        let (mut host, _) = headless_host();
        let id = ViewId(1);
        host.input.active_tab = Some(id);
        request_permission(
            &mut host,
            id,
            PermissionRequest::OpenLink("https://example.com".into()),
        );
        for approval in
            clipboard_approvals(b"\x1b]52;c;?\x07\x1b]52;c;?\x07\x1b]52;c;?\x07\x1b]52;c;?\x07")
        {
            request_permission(
                &mut host,
                id,
                PermissionRequest::Clipboard(approval, Some(3)),
            );
        }
        assert_eq!(host.modals.permissions.queued().len(), 3);
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Clipboard read canceled: approval queue is full",
        );
    }

    #[test]
    fn browser_launch_failure_reaches_the_window() {
        let (mut host, events) = headless_host();
        launch_browser(&mut host, || {
            Err(std::io::Error::other("no browser available"))
        });
        let event = events
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let crate::app_events::AppEvent::Window(_, message @ WindowMessage::ShowToast(_)) = event
        else {
            panic!("expected a browser failure toast");
        };
        host.handle_message(message).unwrap();
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "Could not open link in browser: no browser available"
        );
    }

    #[cfg(unix)]
    #[test]
    fn inactive_tab_kitty_denial_follows_status_replies_held_by_a_clipboard_read() {
        let id = ViewId(1);
        let (mut host, _) = headless_host();
        host.input.active_tab = Some(ViewId(2));
        let mut term = TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.feature_permissions.clipboard.read = PermissionPolicy::Ask;
        term.apply_settings((&config).into());
        let (endpoint, _pty, mut reader) = ready_echo_pty(id, term.inner);
        let mut processor = TerminalProcessor::new();
        let mut batch = b"\x1b[5n\x1b]52;c;?\x07\x1b[6n".to_vec();
        batch.extend_from_slice(KITTY_FILE_QUERY);
        let mut effects = processor.process_bytes(&mut endpoint.terminal.lock(), &batch);
        assert_eq!(effects.host_bytes, b"\x1b[0n");
        {
            let mut pending = endpoint.route.pending_permissions.lock();
            pending.clipboard = std::mem::take(&mut effects.clipboard_requests)
                .into_iter()
                .map(|request| (request, Some(3)))
                .collect();
            pending.files.kitty_file_requests = std::mem::take(&mut effects.kitty_file_requests);
        }
        host.input.endpoints.insert(id, endpoint);

        // A previous notification can observe coalesced requests before their
        // effect batch reaches the window.
        host.handle_tab_message(id, TabMessage::PermissionRequestsReady);
        crate::window_host::input::apply_terminal_effects(&mut host, id, effects);
        drain_terminal_replies(&mut host, id, &mut processor);
        assert_eq!(
            read_pty_until(&mut reader, b"EPERM\x1b\\", Duration::from_secs(5)),
            b"\x1b[0n\x1b[1;1R\x1b_Gi=7;EPERM\x1b\\"
        );
        assert!(host.modals.permissions.active().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn kitty_file_permissions_report_a_full_pty_reply_queue() {
        use super::super::test_support::reserve_remaining_input;

        for worker_result in [false, true] {
            let id = ViewId(1);
            let (mut host, events) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.process(KITTY_FILE_QUERY);
            let request = term.effects.kitty_file_requests.pop().unwrap();
            let (mut endpoint, _pty, _reader) = test_pty(id, term.inner, "exec cat");
            let _reservations = reserve_remaining_input(&mut endpoint.writer);
            host.input.endpoints.insert(id, endpoint);

            if worker_result {
                let reply = approve_file_and_wait_for_worker(&mut host, &events, id, request);
                host.handle_tab_message(id, reply);
            } else {
                request_permission(
                    &mut host,
                    id,
                    PermissionRequest::KittyFile(Box::new(request)),
                );
            }
            drain_terminal_replies(&mut host, id, &mut TerminalProcessor::new());
            assert_eq!(
                host.render.input_state.lock().toast.as_ref().unwrap().text,
                "Terminal replies were dropped: the input queue is full",
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn kitty_file_reply_is_only_written_for_a_live_child() {
        let (mut host, events) = headless_host();
        for (id, exited, expected) in [
            (
                ViewId(1),
                false,
                b"\x1b_Gi=7;EINVAL: invalid data\x1b\\|".as_slice(),
            ),
            (ViewId(2), true, b"|".as_slice()),
        ] {
            let mut term = TestTerm::new_80x24();
            term.process(KITTY_FILE_QUERY);
            let request = term.effects.kitty_file_requests.pop().unwrap();
            let (endpoint, _pty, mut reader) = ready_echo_pty(id, term.inner);
            let route = endpoint.route.clone();
            host.input.endpoints.insert(id, endpoint);

            let reply = approve_file_and_wait_for_worker(&mut host, &events, id, request);
            route.exited.store(exited, Ordering::Release);
            host.handle_tab_message(id, reply);
            drain_terminal_replies(&mut host, id, &mut TerminalProcessor::new());
            host.input
                .endpoints
                .get_mut(&id)
                .unwrap()
                .writer
                .write_reply(b"|")
                .unwrap();
            assert_eq!(
                read_pty_until(&mut reader, b"|", Duration::from_secs(5)),
                expected
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn downloads_use_the_permission_queue_only_for_the_active_tab() {
        let id = ViewId(1);
        for active_tab in [ViewId(2), id] {
            let (mut host, _) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b]1337;File=name=YS50eHQ=:YQ==\x07");
            let [download] = term.effects.iterm_downloads.as_slice() else {
                panic!("expected exactly one parsed download");
            };
            assert_eq!(download.suggested_name.as_deref(), Some("a.txt"));
            assert_eq!(download.bytes, b"a");
            let (endpoint, _pty, _reader) = test_pty(id, term.inner, "exec cat");
            endpoint.route.pending_permissions.lock().files = term.effects;
            host.input.endpoints.insert(id, endpoint);
            host.input.active_tab = Some(active_tab);

            host.handle_tab_message(id, TabMessage::PermissionRequestsReady);
            assert!(host.modals.permissions.queued().is_empty());
            if active_tab == id {
                {
                    let state = host.render.input_state.lock();
                    let modal = state.modals.permission.as_ref().unwrap();
                    assert!(modal.feature().contains("Save incoming file?"));
                    assert!(modal.feature().contains("a.txt (1 byte)"));
                }
                settle_permission_modal(&mut host, PermissionDecision::Deny);
            }
            assert!(host.modals.permissions.active().is_none());
            assert!(host.modals.pending_download.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn download_overflow_from_both_queues_is_reported_together() {
        let (mut host, _) = headless_host();
        let id = ViewId(1);
        let (endpoint, _pty, _reader) = test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        let route = endpoint.route.clone();
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);

        request_permission(
            &mut host,
            id,
            PermissionRequest::OpenLink("https://example.com".into()),
        );
        route.pending_permissions.lock().files = terminal41::TerminalEffects {
            iterm_downloads: (1..=4)
                .map(|number| terminal41::ItermDownload {
                    suggested_name: Some(format!("{number}.txt")),
                    bytes: vec![number],
                })
                .collect(),
            dropped_iterm_downloads: 1,
            ..Default::default()
        };
        host.handle_tab_message(id, TabMessage::PermissionRequestsReady);

        let queued = &host.modals.permissions.queued();
        let names: Vec<_> = queued
            .iter()
            .map(|modal| match &modal.request {
                PermissionRequest::ItermDownload(download) => {
                    download.suggested_name.as_deref().unwrap()
                }
                _ => panic!("unexpected queued permission"),
            })
            .collect();
        assert_eq!(names, ["1.txt", "2.txt", "3.txt"]);
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            "2 downloads dropped: approval queue is full"
        );
    }
}

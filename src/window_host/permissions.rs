use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::Instant;

use renderer41::PermissionModal;
use terminal41::KittyFileRequest;
use terminal41::PreparedKittyFile;
use terminal41::io::clipboard::ClipboardApproval;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

use super::PermissionDecision;
use super::PermissionModalState;
use super::PermissionRequest;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::WindowMessage;
use super::paste::resolve_raw_paste;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::interaction::show_toast;

const UNVERIFIED_CLIPBOARD_READ: &str =
    "Clipboard read canceled: could not verify the foreground process";

pub(crate) fn permission_approval_ready(host: &WindowHost) -> bool {
    let state = host.render.input_state.lock();
    state.permission_modal.as_ref().is_some_and(|modal| {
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
    let Some(modal) = &mut host.modals.permission_modal else {
        return;
    };
    let reviewed_bytes = {
        let mut state = host.render.input_state.lock();
        let geometry = super::geometry::consent_geometry(&state, host.metrics.window_size);
        state
            .permission_modal
            .as_mut()
            .and_then(|view| view.navigate_with_review_progress(geometry, forward, now))
    };
    if let Some(reviewed_bytes) = reviewed_bytes {
        crate::window_host::mouse::cancel_overlay_mouse_press(&mut host.mouse);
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
        host.notify_interaction_changed();
    }
}

pub(super) fn receive_permission_requests(
    host: &mut WindowHost,
    tab_id: TabId,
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
        if queue_permission_request(host, tab_id, request) {
            dropped = dropped.saturating_add(1);
        }
    }
    notify_dropped_downloads(host, dropped);
}

fn resolve_permission_request(
    host: &mut WindowHost,
    tab_id: TabId,
    request: PermissionRequest,
    decision: PermissionDecision,
) {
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
        PermissionRequest::RawPaste {
            requested_at,
            target,
            text,
        } => resolve_raw_paste(host, tab_id, requested_at, target, text, decision),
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
    tab_id: TabId,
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

fn resolve_kitty_file_request(
    host: &mut WindowHost,
    tab_id: TabId,
    request: KittyFileRequest,
    decision: PermissionDecision,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    if decision == PermissionDecision::Allow && request.allowed_by(&target.terminal.lock()) {
        let approved = request.clone();
        let route = Arc::downgrade(&target.route);
        let terminal = Arc::downgrade(&target.terminal);
        let proxy = host.render.event_proxy.clone();
        if queue_kitty_file_job(move || {
            if route
                .upgrade()
                .is_some_and(|route| !route.exited.load(Ordering::Acquire))
            {
                let config = config41::config();
                let permitted = terminal.upgrade().is_some_and(|terminal| {
                    approved.allowed_by(&terminal.lock())
                        && approved.permitted_by(&config.feature_permissions)
                });
                let file = if permitted {
                    approved.prepare_with_limits(config.limits)
                } else {
                    approved.reject()
                };
                proxy.send_tab_event(tab_id, TabMessage::KittyFileReady(Box::new(file)));
            }
        }) {
            return;
        }
        warn!("Kitty image file worker is busy");
    }
    finish_kitty_file_request(host, tab_id, request.reject());
}

fn queue_kitty_file_job(job: impl FnOnce() + Send + 'static) -> bool {
    type Job = Box<dyn FnOnce() + Send>;
    static SEND: OnceLock<Option<tokio::sync::mpsc::Sender<Job>>> = OnceLock::new();
    SEND.get_or_init(|| {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Job>(1);
        runtime41::io_runtime().ok()?.spawn(async move {
            while let Some(job) = receiver.recv().await {
                if let Err(error) = tokio::task::spawn_blocking(job).await {
                    warn!("Kitty file job failed: {error}");
                }
            }
        });
        Some(sender)
    })
    .as_ref()
    .is_some_and(|sender| sender.try_send(Box::new(job)).is_ok())
}

pub(super) fn finish_kitty_file_request(
    host: &mut WindowHost,
    tab_id: TabId,
    file: PreparedKittyFile,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    if target.route.exited.load(Ordering::Acquire) {
        return;
    }
    let queued = {
        let mut terminal = target.terminal.lock();
        let effects = terminal41::Terminal::apply_prepared_kitty_file_shared(&mut terminal, file);
        terminal.queue_host_reply(&effects.host_bytes)
    };
    target.terminal_thread.notify();
    if let Err(error) = queued {
        host.show_pty_write_error(error, PtyWriteKind::Reply);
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

/// Returns true if a download was dropped because the approval queue was full.
fn queue_permission_request(
    host: &mut WindowHost,
    tab_id: TabId,
    request: PermissionRequest,
) -> bool {
    if host.input.active_tab != Some(tab_id) {
        resolve_permission_request(host, tab_id, request, PermissionDecision::Deny);
        return false;
    }
    if matches!(
        &request,
        PermissionRequest::Clipboard(approval, None) if approval.is_read()
    ) {
        show_toast(host, UNVERIFIED_CLIPBOARD_READ);
        return false;
    }
    {
        let modal = host.modals.permission_modal.as_ref();
        let pending = &mut host.modals.queued_permission_requests;
        let duplicate = pending
            .iter()
            .rev()
            .map(|(tab, queued)| (*tab, queued))
            .chain(modal.map(|modal| (modal.tab_id, &modal.request)))
            .any(|(tab, queued)| tab == tab_id && queued.coalesces_with(&request));
        if duplicate {
            return false;
        }
        if pending.len() >= 3 {
            if matches!(&request, PermissionRequest::Clipboard(approval, _) if approval.is_read()) {
                show_toast(host, "Clipboard read canceled: approval queue is full");
            }
            let dropped_download = matches!(
                request,
                PermissionRequest::ItermDownload(_) | PermissionRequest::SaveDownloadCopy { .. }
            );
            resolve_permission_request(host, tab_id, request, PermissionDecision::Deny);
            return dropped_download;
        }
        pending.push_back((tab_id, request));
    }
    crate::window_host::modals::advance_pending_modals(host);
    false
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
                    "Paste control characters without bracketed paste? This may edit or submit \
                     commands immediately.\nClipboard text (escaped):\n{escaped}"
                )
            }
        }
    }
}

pub(super) fn show_permission_modal(
    host: &mut WindowHost,
    tab_id: TabId,
    request: PermissionRequest,
) {
    let detail = request.prompt_detail();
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
    host.modals.permission_modal = Some(PermissionModalState { tab_id, request });
    host.set_permission_view(PermissionModal::new(format!("{title}: {detail}")));
}

pub(crate) fn settle_permission_modal(
    host: &mut WindowHost,
    decision: PermissionDecision,
) {
    if let Some(modal) = host.modals.permission_modal.take() {
        resolve_permission_request(host, modal.tab_id, modal.request, decision);
    }
    finish_permission_modal(host);
}

fn finish_permission_modal(host: &mut WindowHost) {
    host.dismiss_permission_view();
}

fn is_stale_raw_paste(
    input: &super::InputRuntime,
    tab_id: TabId,
    request: &PermissionRequest,
) -> bool {
    matches!(request, PermissionRequest::RawPaste { requested_at, .. }
        if !super::paste::raw_paste_pending(input, tab_id, *requested_at))
}

pub(super) fn discard_stale_raw_paste_permissions(host: &mut WindowHost) {
    host.modals
        .queued_permission_requests
        .retain(|(tab_id, request)| !is_stale_raw_paste(&host.input, *tab_id, request));
    if host
        .modals
        .permission_modal
        .as_ref()
        .is_some_and(|modal| is_stale_raw_paste(&host.input, modal.tab_id, &modal.request))
    {
        settle_permission_modal(host, PermissionDecision::Deny);
    }
}

pub(crate) fn discard_tab_permissions(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    super::downloads::cancel_for_tab(&mut host.modals.pending_download, tab_id);
    let modal = host
        .modals
        .permission_modal
        .take_if(|modal| modal.tab_id == tab_id);
    let dismissed = modal.is_some();
    if let Some(modal) = modal {
        resolve_permission_request(host, tab_id, modal.request, PermissionDecision::Deny);
    }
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
    if dismissed {
        finish_permission_modal(host);
    } else {
        crate::window_host::modals::advance_pending_modals(host);
    }
}

pub(crate) fn permission_key_decision(
    key: &Key,
    modifiers: ModifiersState,
) -> Option<PermissionDecision> {
    let letter_allowed = !modifiers
        .intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER);
    match key {
        Key::Character(text) if letter_allowed && text.eq_ignore_ascii_case("y") => {
            Some(PermissionDecision::Allow)
        }
        Key::Character(text) if letter_allowed && text.eq_ignore_ascii_case("n") => {
            Some(PermissionDecision::Deny)
        }
        Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Escape) => {
            Some(PermissionDecision::Deny)
        }
        _ => None,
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
    const KITTY_FILE_QUERY: &[u8] = b"\x1b_Ga=q,t=f,f=32,s=1,v=1,i=7;L3RtcC9pbWFnZS5yZ2Jh\x1b\\";

    #[cfg(unix)]
    fn drain_terminal_replies(
        host: &mut WindowHost,
        tab_id: TabId,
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
        let tab_id = TabId(1);
        host.input.active_tab = Some(tab_id);
        let read = clipboard_approvals(b"\x1b]52;c;?\x07").pop().unwrap();
        request_permission(&mut host, tab_id, PermissionRequest::Clipboard(read, None));
        assert!(host.modals.permission_modal.is_none());
        assert!(host.modals.queued_permission_requests.is_empty());
        assert_eq!(
            host.render.input_state.lock().toast.as_ref().unwrap().text,
            UNVERIFIED_CLIPBOARD_READ,
        );
    }

    #[test]
    fn clipboard_reads_each_get_a_prompt() {
        let (mut host, _) = headless_host();
        let id = TabId(1);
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
                &host.modals.permission_modal.as_ref().unwrap().request,
                PermissionRequest::Clipboard(approval, Some(3)) if approval.is_read() == is_read
            ));
            settle_permission_modal(&mut host, PermissionDecision::Deny);
        }
        assert!(host.modals.permission_modal.is_none());
    }

    #[test]
    fn close_prompts_block_new_and_queued_permissions() {
        use crate::window_host::recording::set_test_finishing_recordings;
        use crate::window_host::recording::set_test_recording_close_prompt;
        use crate::window_host::state::Confirmation;

        let id = TabId(1);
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
            assert!(host.modals.permission_modal.is_none());
            assert_eq!(host.modals.queued_permission_requests.len(), 1);

            crate::window_host::modals::advance_pending_modals(&mut host);
            assert!(host.modals.permission_modal.is_none());
            assert_eq!(host.modals.queued_permission_requests.len(), 1);

            crate::window_host::recording::dismiss_recording_popup(&mut host);
            host.modals.confirmation = None;
            crate::window_host::modals::advance_pending_modals(&mut host);
            assert!(host.modals.permission_modal.is_some());
            assert!(host.modals.queued_permission_requests.is_empty());
        }
    }

    #[test]
    fn full_permission_queue_reports_a_dropped_clipboard_read() {
        let (mut host, _) = headless_host();
        let id = TabId(1);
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
        assert_eq!(host.modals.queued_permission_requests.len(), 3);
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
        let id = TabId(1);
        let (mut host, _) = headless_host();
        host.input.active_tab = Some(TabId(2));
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
        assert!(host.modals.permission_modal.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn kitty_file_permissions_report_a_full_pty_reply_queue() {
        use super::super::test_support::reserve_remaining_input;

        for worker_result in [false, true] {
            let id = TabId(1);
            let (mut host, _) = headless_host();
            let mut term = TestTerm::new_80x24();
            term.process(KITTY_FILE_QUERY);
            let request = term.effects.kitty_file_requests.pop().unwrap();
            let (mut endpoint, _pty, _reader) = test_pty(id, term.inner, "exec cat");
            let _reservations = reserve_remaining_input(&mut endpoint.writer);
            host.input.endpoints.insert(id, endpoint);

            if worker_result {
                host.handle_tab_message(id, TabMessage::KittyFileReady(Box::new(request.reject())));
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
        let (mut host, _) = headless_host();
        for (id, exited, expected) in [
            (TabId(1), false, b"\x1b_Gi=7;EPERM\x1b\\|".as_slice()),
            (TabId(2), true, b"|".as_slice()),
        ] {
            let mut term = TestTerm::new_80x24();
            // The encoded path is "/tmp/image.rgba". Rejecting the request
            // never opens it.
            term.process(KITTY_FILE_QUERY);
            let request = term.effects.kitty_file_requests.pop().unwrap();
            let (endpoint, _pty, mut reader) = ready_echo_pty(id, term.inner);
            endpoint.route.exited.store(exited, Ordering::Release);
            host.input.endpoints.insert(id, endpoint);

            host.handle_tab_message(id, TabMessage::KittyFileReady(Box::new(request.reject())));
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
        let id = TabId(1);
        for active_tab in [TabId(2), id] {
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
            assert!(host.modals.queued_permission_requests.is_empty());
            if active_tab == id {
                {
                    let state = host.render.input_state.lock();
                    let modal = state.permission_modal.as_ref().unwrap();
                    assert!(modal.feature().contains("Save incoming file?"));
                    assert!(modal.feature().contains("a.txt (1 byte)"));
                }
                settle_permission_modal(&mut host, PermissionDecision::Deny);
            }
            assert!(host.modals.permission_modal.is_none());
            assert!(host.modals.pending_download.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn download_overflow_from_both_queues_is_reported_together() {
        let (mut host, _) = headless_host();
        let id = TabId(1);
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

        let queued = &host.modals.queued_permission_requests;
        let names: Vec<_> = queued
            .iter()
            .map(|(_, request)| match request {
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

#[cfg(test)]
mod permission_key_tests {
    use super::*;

    #[test]
    fn permission_keys_accept_y_in_either_case() {
        assert_eq!(
            permission_key_decision(&Key::Character("y".into()), ModifiersState::empty()),
            Some(PermissionDecision::Allow)
        );
        assert_eq!(
            permission_key_decision(&Key::Character("Y".into()), ModifiersState::SHIFT),
            Some(PermissionDecision::Allow)
        );
    }

    #[test]
    fn permission_keys_ignore_unrelated_letters() {
        assert_eq!(
            permission_key_decision(&Key::Character("x".into()), ModifiersState::empty()),
            None
        );
    }

    #[test]
    fn permission_keys_reject_shortcut_modifiers() {
        for modifier in [
            ModifiersState::CONTROL,
            ModifiersState::ALT,
            ModifiersState::SUPER,
        ] {
            for letter in ["Y", "N"] {
                assert_eq!(
                    permission_key_decision(
                        &Key::Character(letter.into()),
                        modifier | ModifiersState::SHIFT
                    ),
                    None
                );
            }
        }
    }

    #[test]
    fn permission_keys_default_to_no_for_n_enter_and_escape() {
        assert_eq!(
            permission_key_decision(&Key::Character("n".into()), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
        assert_eq!(
            permission_key_decision(&Key::Named(NamedKey::Enter), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
        assert_eq!(
            permission_key_decision(&Key::Named(NamedKey::Escape), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
    }
}

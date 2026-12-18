use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use winit::window::Window;

use super::InputRuntime;
use super::ModalRuntime;
use super::RecordingPopupState;
use super::RecordingPopupView;
use super::RenderRuntime;
use super::StartupState;
use super::TabId;
use super::TabMessage;
use super::WindowHost;
use super::notify_interaction_changed;
#[cfg(any(target_os = "macos", test))]
use super::state::QuitRecordingReview;
use super::state::RecordingStart;
use super::state::TabRecordingClose;
use crate::output_recording::ClosingRecording;
use crate::output_recording::PreparedRecording;
use crate::output_recording::RecorderControl;
use crate::output_recording::RecordingEnd;
use crate::output_recording::RecordingResult;
use crate::renderer::RenderEvent;

pub(crate) fn update_recording_popup_view(
    host: &mut WindowHost,
    popup: Option<RecordingPopupView>,
) {
    if popup.is_some() {
        host.modals.invalidate_history_lookup();
        super::stop_selection_drag(&mut host.mouse);
    }
    {
        let mut state = host.render.input_state.lock();
        state.recording_close_priority = popup.is_some() && host.modals.recording_close_pending();
        state.recording_popup = popup;
    }
    host.notify_interaction_changed();
}

pub(crate) fn show_recording_start_popup(
    host: &mut WindowHost,
    tab_id: TabId,
    path: PathBuf,
) {
    if host.modals.blocks_recording_start() {
        return;
    }
    let lines = vec![
        "Record terminal output?".to_string(),
        format!("Recording to {}.", path.display()),
        "Press enter to start recording.".to_string(),
        "Escape to cancel.".to_string(),
    ];
    host.modals.recording_popup = Some(RecordingPopupState::PendingStart { tab_id, path });
    update_recording_popup_view(host, Some(RecordingPopupView::new(lines)));
}

pub(crate) fn prepare_recording_start(
    host: &mut WindowHost,
    id: TabId,
    path: PathBuf,
) {
    if host.modals.blocks_recording_start() {
        return;
    }
    dismiss_recording_popup(
        &mut host.modals,
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
    if host.input.active_tab != Some(id) {
        return;
    }
    let Some(target) = host.input.endpoints.get_mut(&id) else {
        super::show_toast(host, "The recording tab has closed");
        return;
    };
    if recording_output_has_ended(target) {
        super::show_toast(host, "Terminal output has closed");
        return;
    }
    if target.recording_start != RecordingStart::Idle {
        return;
    }
    target.recording_start = RecordingStart::Preparing;
    let preparation = crate::output_recording::RecordingActivity::new();
    let proxy = host.render.event_proxy.clone();
    let spawn = runtime41::spawn_blocking(move || {
        let prepared = RecorderControl::prepare(path);
        proxy.send_tab_event(id, TabMessage::RecordingReady(prepared));
        drop(preparation);
    });
    if let Err(error) = spawn {
        finish_recording_start(host, id, Err(error));
    }
}

pub(crate) fn finish_recording_start(
    host: &mut WindowHost,
    id: TabId,
    prepared: std::io::Result<PreparedRecording>,
) {
    let Some(target) = host.input.endpoints.get_mut(&id) else {
        return;
    };
    if std::mem::take(&mut target.recording_start) != RecordingStart::Preparing {
        return;
    }
    let proxy = host.render.event_proxy.clone();
    let failure = match prepared {
        Ok(_) if recording_output_has_ended(target) => "Terminal output has closed".to_owned(),
        Ok(prepared) => match target.recorder.start(prepared, move |result| {
            proxy.send_tab_event(id, TabMessage::RecordingFinished(result));
        }) {
            Ok(()) => {
                super::show_toast(host, "Starting output recording");
                return;
            }
            Err(error) => format!("Could not start output recording: {error}"),
        },
        Err(error) => format!("Could not start output recording: {error}"),
    };
    if let Some(RecordingPopupState::PendingClose { tabs }) = &host.modals.recording_popup
        && tabs.contains(&id)
    {
        show_pending_close_failure(host, failure.clone());
    }
    #[cfg(any(target_os = "macos", test))]
    if let Some(QuitRecordingReview::Approved { recorders, .. }) =
        &host.modals.quit_recording_review
        && recorders.iter().any(|(tab, _)| *tab == id)
    {
        host.modals.recording_close_failures.push(failure.clone());
    }
    super::show_toast(host, failure);
}

fn recording_output_has_ended(endpoint: &super::InputEndpoint) -> bool {
    endpoint.route.exited.load(Ordering::Acquire)
        || endpoint.route.output_drained.load(Ordering::Acquire)
}

pub(crate) fn finish_recording(
    host: &mut WindowHost,
    result: RecordingResult,
) {
    super::show_toast(host, recording_result_message(&result));
}

pub(crate) fn settle_close_recording(
    host: &mut WindowHost,
    result: &RecordingResult,
) {
    if let Some(RecordingPopupState::FinishingWindow {
        tabs,
        recordings,
        confirmed_failures,
    }) = &mut host.modals.recording_popup
    {
        let before = recordings.len();
        recordings.retain(|recording| !recording.owns_result(result));
        if recordings.len() == before {
            return;
        }
        let still_finishing = !recordings.is_empty();
        if !matches!(result.end, RecordingEnd::Complete) {
            host.modals
                .recording_close_failures
                .push(recording_result_message(result));
            show_failed_recording_close(host, still_finishing);
        } else if !still_finishing {
            if host.modals.recording_close_failures.len() == *confirmed_failures {
                let tabs = tabs.clone();
                close_after_recordings(host, tabs);
            } else {
                show_failed_recording_close(host, false);
            }
        }
    } else if matches!(
        host.modals.recording_popup,
        Some(RecordingPopupState::PendingClose { .. })
    ) && !matches!(result.end, RecordingEnd::Complete)
        && host
            .modals
            .recording_close_recorders
            .iter()
            .any(|(_, recorder)| recorder.owns_result(result))
    {
        show_pending_close_failure(host, recording_result_message(result));
    }
    #[cfg(any(target_os = "macos", test))]
    if let Some(QuitRecordingReview::Approved { recorders, .. }) =
        &host.modals.quit_recording_review
        && !matches!(result.end, RecordingEnd::Complete)
        && recorders
            .iter()
            .any(|(_, recorder)| recorder.owns_result(result))
    {
        host.modals
            .recording_close_failures
            .push(recording_result_message(result));
    }
}

fn show_pending_close_failure(
    host: &mut WindowHost,
    failure: String,
) {
    host.modals.recording_close_failures.push(failure);
    let confirm = "Enter: close anyway";
    #[cfg(any(target_os = "macos", test))]
    let confirm = if host.modals.quit_recording_review.is_some() {
        "Enter: approve Quit"
    } else {
        confirm
    };
    let lines = vec![
        recording_failure_title(host.modals.recording_close_failures.len(), false),
        confirm.into(),
        "Esc: cancel close".into(),
    ];
    show_recording_failures(host, lines);
}

fn recording_failure_title(
    count: usize,
    still_finishing: bool,
) -> String {
    match (count, still_finishing) {
        (1, true) => "Failed; still saving".into(),
        (1, false) => "Recording incomplete".into(),
        (_, true) => format!("{count} failed; saving"),
        (_, false) => format!("Recordings failed: {count}"),
    }
}

fn show_failed_recording_close(
    host: &mut WindowHost,
    still_finishing: bool,
) {
    let confirm = if still_finishing {
        "Enter: abort & close"
    } else {
        "Enter: close anyway"
    };
    let title =
        recording_failure_title(host.modals.recording_close_failures.len(), still_finishing);
    show_recording_failures(host, vec![title, confirm.into()]);
}

fn show_recording_failures(
    host: &mut WindowHost,
    lines: Vec<String>,
) {
    let detail = host.modals.recording_close_failures.join("\n");
    update_recording_popup_view(
        host,
        Some(RecordingPopupView::new(lines).with_detail(detail)),
    );
}

pub(crate) fn finalize_recordings_before_close(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    if let [id] = tabs.as_slice()
        && host.input.closing_tabs.contains(id)
    {
        finalize_tab_recordings(host, TabRecordingClose::Tab(*id));
    } else {
        request_recording_close(host, tabs);
    }
}

pub(crate) fn finalize_tab_recordings(
    host: &mut WindowHost,
    close: TabRecordingClose,
) {
    let tabs = close.tabs().to_vec();
    host.modals.recording_close_tabs = Some(close);
    request_recording_close(host, tabs);
}

fn request_recording_close(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    if !would_stop_recording(host, &tabs) {
        finalize_recordings(host, tabs, Vec::new(), 0);
        return;
    }
    let title = match &host.modals.recording_close_tabs {
        Some(TabRecordingClose::Tab(_)) => "Stop recording and close this tab?",
        Some(TabRecordingClose::OtherTabs { .. }) => "Stop recordings and close the other tabs?",
        None => "Stop recordings and close this window?",
    };
    show_recording_close(host, tabs, title, "Enter: stop and close");
}

fn would_stop_recording(
    host: &WindowHost,
    tabs: &[TabId],
) -> bool {
    tabs.iter().any(|id| {
        host.input.endpoints.get(id).is_some_and(|endpoint| {
            endpoint.recorder.can_keep_recording()
                || (endpoint.recording_start == RecordingStart::Preparing
                    && !recording_output_has_ended(endpoint))
        })
    })
}

fn show_recording_close(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
    title: &str,
    confirm: &str,
) {
    host.modals.recording_close_recorders = close_recorders(host, &tabs);
    host.modals.recording_close_failures.clear();
    host.modals.recording_popup = Some(RecordingPopupState::PendingClose { tabs });
    update_recording_popup_view(
        host,
        Some(RecordingPopupView::new(vec![
            title.into(),
            confirm.into(),
            "Esc: keep recording".into(),
        ])),
    );
}

fn close_recorders(
    host: &WindowHost,
    tabs: &[TabId],
) -> Vec<(TabId, RecorderControl)> {
    // Keep the recording state alive if a tab exits while close is under
    // review.
    tabs.iter()
        .filter_map(|id| {
            let endpoint = host.input.endpoints.get(id)?;
            Some((*id, endpoint.recorder.clone()))
        })
        .collect()
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn review_quit_recordings(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    host.modals.quit_recording_review = Some(QuitRecordingReview::Reviewing);
    if would_stop_recording(host, &tabs) {
        show_recording_close(
            host,
            tabs,
            "Stop recordings and close this window?",
            "Enter: approve for Quit",
        );
    } else {
        approve_quit_recordings(host, close_recorders(host, &tabs));
    }
}

#[cfg(any(target_os = "macos", test))]
fn approve_quit_recordings(
    host: &mut WindowHost,
    recorders: Vec<(TabId, RecorderControl)>,
) {
    host.modals.quit_recording_review = Some(QuitRecordingReview::Approved {
        recorders,
        confirmed_failures: host.modals.recording_close_failures.len(),
    });
    host.modals.recording_popup = None;
    update_recording_popup_view(host, None);
    super::send(&mut host.render, RenderEvent::QuitRecordingsApproved);
    super::permissions::show_next_permission(host);
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn finalize_quit_recordings(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    let Some(QuitRecordingReview::Approved {
        recorders,
        confirmed_failures,
    }) = host
        .modals
        .quit_recording_review
        .replace(QuitRecordingReview::Committed)
    else {
        return;
    };
    finalize_recordings(host, tabs, recorders, confirmed_failures);
}

pub(crate) fn confirm_recording_close(host: &mut WindowHost) {
    if let Some(RecordingPopupState::PendingClose { tabs }) = &host.modals.recording_popup {
        let recorders = std::mem::take(&mut host.modals.recording_close_recorders);
        #[cfg(any(target_os = "macos", test))]
        if matches!(
            host.modals.quit_recording_review,
            Some(QuitRecordingReview::Reviewing)
        ) {
            approve_quit_recordings(host, recorders);
            return;
        }
        finalize_recordings(
            host,
            tabs.clone(),
            recorders,
            host.modals.recording_close_failures.len(),
        );
    }
}

fn finalize_recordings(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
    reviewed_recorders: Vec<(TabId, RecorderControl)>,
    confirmed_failures: usize,
) {
    for id in &tabs {
        if let Some(endpoint) = host.input.endpoints.get_mut(id)
            && endpoint.recording_start == RecordingStart::Preparing
        {
            endpoint.recording_start = RecordingStart::Canceled;
        }
    }
    // Exited tabs have already drained PTY output. Their writers can still be
    // flushing or waiting for the completion event to be delivered.
    let mut recordings: Vec<ClosingRecording> = reviewed_recorders
        .into_iter()
        .filter(|(id, _)| !tabs.contains(id) || !host.input.endpoints.contains_key(id))
        .flat_map(|(_, recorder)| recorder.recordings_to_close())
        .collect();
    for endpoint in tabs.iter().filter_map(|id| host.input.endpoints.get(id)) {
        let closing = endpoint.recorder.recordings_to_close();
        let worker = endpoint.terminal_worker.upgrade();
        for recording in &closing {
            recording.drain(worker.as_deref());
        }
        recordings.extend(closing);
    }
    let still_finishing = !recordings.is_empty();
    let needs_acknowledgment = host.modals.recording_close_failures.len() > confirmed_failures;
    if !still_finishing && !needs_acknowledgment {
        close_after_recordings(host, tabs);
        return;
    }
    let close_message = match host.modals.recording_close_tabs {
        Some(TabRecordingClose::Tab(_)) => "This tab will close when the file is ready.",
        _ => "The requested tabs will close when the files are ready.",
    };
    host.modals.recording_popup = Some(RecordingPopupState::FinishingWindow {
        tabs,
        recordings,
        confirmed_failures,
    });
    if needs_acknowledgment {
        show_failed_recording_close(host, still_finishing);
        return;
    }
    update_recording_popup_view(
        host,
        Some(
            RecordingPopupView::new(vec![
                "Finishing recordings".into(),
                "Enter: close now with partial files".into(),
            ])
            .with_detail(close_message.into()),
        ),
    );
}

pub(crate) fn abandon_recordings_and_close(host: &mut WindowHost) {
    if let Some(RecordingPopupState::FinishingWindow {
        tabs, recordings, ..
    }) = &host.modals.recording_popup
    {
        for recording in recordings {
            recording.abandon();
        }
        close_after_recordings(host, tabs.clone());
    }
}

pub(crate) fn cancel_recording_close(host: &mut WindowHost) {
    if !matches!(
        host.modals.recording_popup,
        Some(RecordingPopupState::PendingClose { .. })
    ) {
        return;
    }
    if let Some(close) = host.modals.recording_close_tabs.take() {
        for tab in close.tabs() {
            host.input.closing_tabs.remove(tab);
        }
    }
    // The renderer reaffirms the active tab when it cancels the close.
    let event = RenderEvent::CancelWindowClose;
    #[cfg(any(target_os = "macos", test))]
    let event = if matches!(
        host.modals.quit_recording_review,
        Some(QuitRecordingReview::Reviewing)
    ) {
        RenderEvent::QuitRecordingsCanceled
    } else {
        event
    };
    super::send(&mut host.render, event);
    dismiss_recording_popup(
        &mut host.modals,
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
    super::permissions::show_next_permission(host);
}

fn close_after_recordings(
    host: &mut WindowHost,
    tabs: Vec<TabId>,
) {
    let active_tab_survives = host
        .input
        .active_tab
        .is_some_and(|id| !tabs.contains(&id) && host.input.endpoints.contains_key(&id));
    let close = match host.modals.recording_close_tabs.take() {
        Some(TabRecordingClose::Tab(tab)) => RenderEvent::CloseTabAfterRecordings(tab),
        Some(TabRecordingClose::OtherTabs { keep, tabs }) => {
            RenderEvent::CloseOtherTabsAfterRecordings {
                keep,
                closing: tabs,
            }
        }
        None => RenderEvent::CloseWindowAfterRecordings(tabs),
    };
    dismiss_recording_popup(
        &mut host.modals,
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
    super::send(&mut host.render, close);
    // Removing an endpoint advances the queue, but the renderer may have
    // already removed every requested tab before completing this close.
    if active_tab_survives {
        super::permissions::show_next_permission(host);
    }
}

pub(crate) fn recording_result_message(result: &RecordingResult) -> String {
    let path = result.path.display();
    match &result.end {
        RecordingEnd::Complete => format!("Recorded to {path}."),
        RecordingEnd::Abandoned => format!("Recording abandoned. Partial recording: {path}."),
        RecordingEnd::SizeLimit => format!("Recording reached its size limit. Saved to {path}."),
        RecordingEnd::WriterBehind => {
            format!("Storage could not keep up. Partial recording: {path}.")
        }
        RecordingEnd::DrainTimeout => {
            format!("PTY output did not close in time. Partial recording: {path}.")
        }
        RecordingEnd::PtyReadFailed => {
            format!("PTY output read failed. Partial recording: {path}.")
        }
        RecordingEnd::TerminalClosed => {
            format!("Terminal was closed. Partial recording: {path}.")
        }
        RecordingEnd::TerminalWorkerFailed => {
            format!("Terminal worker stopped unexpectedly. Partial recording: {path}.")
        }
        RecordingEnd::StartFailed(error) => format!("Could not start output recording: {error}"),
        RecordingEnd::Io(error) => {
            format!("Recording I/O failed: {error}. Partial recording: {path}.")
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn quit_recording_review_keeps_preparation_pending_until_commit() {
    use terminal41::test_support::TestTerm;

    let (mut host, _) = super::test_support::headless_host();
    let (send, actions) = std::sync::mpsc::channel();
    host.render.event_tx = send;
    let id = TabId(1);
    let (mut endpoint, _pty, _reader) =
        super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    endpoint.recording_start = RecordingStart::Preparing;
    host.input.endpoints.insert(id, endpoint);

    review_quit_recordings(&mut host, vec![id]);
    assert!(matches!(
        host.modals.recording_popup,
        Some(RecordingPopupState::PendingClose { .. })
    ));
    confirm_recording_close(&mut host);
    assert!(matches!(
        actions.try_recv(),
        Ok(RenderEvent::QuitRecordingsApproved)
    ));
    assert!(host.input.endpoints[&id].recording_start == RecordingStart::Preparing);
    assert!(host.modals.recording_popup.is_none());
    assert!(actions.try_recv().is_err());

    finalize_quit_recordings(&mut host, vec![id]);
    assert!(host.input.endpoints[&id].recording_start == RecordingStart::Canceled);
    assert!(
        matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id])
    );
}

#[cfg(all(test, unix))]
#[test]
fn quit_waits_for_a_recording_failure_after_window_approval() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    use crate::app::AppEvent;
    use crate::window_host::WindowMessage;

    for delivered_before_commit in [true, false] {
        let (mut host, events) = super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let [recording, remaining] = [TabId(1), TabId(2)];
        let (mut endpoint, _pty, _reader) =
            super::test_support::test_pty(recording, TestTerm::new_80x24().inner, "exec cat");
        endpoint.recording_start = RecordingStart::Preparing;
        let recorder = endpoint.recorder.clone();
        host.input.endpoints.insert(recording, endpoint);
        finish_recording_start(
            &mut host,
            recording,
            PreparedRecording::with_test_writer("quit.rec".into(), Vec::new()),
        );

        host.handle_message(WindowMessage::ReviewQuitRecordings(vec![
            recording, remaining,
        ]))
        .unwrap();
        let enter = Key::Named(NamedKey::Enter);
        acknowledge_recording_prompt(&host);
        assert!(super::input::handle_recording_popup_key(&mut host, &enter));
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::QuitRecordingsApproved)
        ));
        assert!(recorder.is_capturing());
        assert!(host.modals.recording_popup.is_none());

        // The recording tab exits while another window is being reviewed.
        recorder.finish_session(RecordingEnd::PtyReadFailed);
        let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
            events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected the recording to finish");
        };
        host.handle_message(WindowMessage::RemoveInputEndpoint(recording))
            .unwrap();
        let mut result = Some(result);
        if delivered_before_commit {
            settle_close_recording(&mut host, &result.take().unwrap());
            assert!(host.modals.recording_popup.is_none());
        }

        host.handle_message(WindowMessage::FinalizeQuitRecordings(vec![remaining]))
            .unwrap();
        if let Some(result) = result {
            settle_close_recording(&mut host, &result);
        }
        assert!(super::input::handle_recording_popup_key(&mut host, &enter));
        assert!(actions.try_recv().is_err());
        assert_eq!(
            host.render
                .input_state
                .lock()
                .recording_popup
                .as_ref()
                .unwrap()
                .lines[0],
            "Recording incomplete"
        );
        acknowledge_recording_prompt(&host);
        assert!(super::input::handle_recording_popup_key(&mut host, &enter));
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [remaining]
        ));
    }
}

#[cfg(all(test, unix))]
#[test]
fn recording_preparation_is_canceled_or_finalized_when_the_window_closes() {
    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    for ready_first in [false, true] {
        let (mut host, events) = super::test_support::headless_host();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.rec");
        let id = TabId(1);
        let (mut endpoint, _pty, _worker) =
            super::test_support::test_running_pty(id, TestTerm::new_80x24().inner, "exec cat");
        endpoint.recording_start = RecordingStart::Preparing;
        host.input.endpoints.insert(id, endpoint);
        let prepared = PreparedRecording::with_test_writer(path, Vec::new());
        if ready_first {
            finish_recording_start(&mut host, id, prepared);
            assert!(host.input.endpoints[&id].recorder.is_busy());
            finalize_recordings_before_close(&mut host, vec![id]);
            confirm_recording_close(&mut host);
            assert!(matches!(
                host.modals.recording_popup,
                Some(RecordingPopupState::FinishingWindow { .. })
            ));
            let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) = events
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
            else {
                panic!("expected the active recording to finish");
            };
            assert!(matches!(result.end, RecordingEnd::Complete));
            settle_close_recording(&mut host, &result);
        } else {
            finalize_recordings_before_close(&mut host, vec![id]);
            assert!(host.input.endpoints[&id].recording_start == RecordingStart::Preparing);
            confirm_recording_close(&mut host);
            assert!(host.input.endpoints[&id].recording_start == RecordingStart::Canceled);
            finish_recording_start(&mut host, id, prepared);
            assert!(!host.input.endpoints[&id].recorder.is_busy());
        }
        assert!(host.modals.recording_popup.is_none());
    }
}

#[cfg(all(test, unix))]
#[test]
fn close_waits_for_a_manual_stop_already_draining_output() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    let (mut host, events) = super::test_support::headless_host();
    let (send, actions) = std::sync::mpsc::channel();
    host.render.event_tx = send;
    let id = TabId(1);
    let (mut endpoint, _pty, _reader) =
        super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    // Leave the worker unstarted so the manual stop remains in its drain phase.
    let worker = Arc::new(terminal41::TerminalThread::new());
    endpoint.terminal_worker = Arc::downgrade(&worker);
    endpoint.recording_start = RecordingStart::Preparing;
    let recorder = endpoint.recorder.clone();
    host.input.endpoints.insert(id, endpoint);
    let dir = tempfile::tempdir().unwrap();
    let prepared = PreparedRecording::with_test_writer(dir.path().join("session.rec"), Vec::new());
    finish_recording_start(&mut host, id, prepared);
    recorder.begin_finish().unwrap().drain(Some(&worker));
    assert!(recorder.is_capturing());

    finalize_recordings_before_close(&mut host, vec![id]);
    assert!(matches!(
        host.modals.recording_popup,
        Some(RecordingPopupState::FinishingWindow { .. })
    ));
    assert!(actions.try_recv().is_err());

    recorder.stop();
    let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected the recording to finish");
    };
    assert!(matches!(result.end, RecordingEnd::Complete));
    settle_close_recording(&mut host, &result);
    assert!(
        matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id])
    );
}

#[cfg(all(test, unix))]
#[test]
fn close_waits_for_an_already_queued_flush_failure() {
    use std::io;
    use std::io::Write;
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    struct FailingFlush;

    impl Write for FailingFlush {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("test flush failure"))
        }
    }

    let (mut host, events) = super::test_support::headless_host();
    let (send, actions) = std::sync::mpsc::channel();
    host.render.event_tx = send;
    let id = TabId(1);
    let (mut endpoint, _pty, _reader) =
        super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    endpoint.recording_start = RecordingStart::Preparing;
    let recorder = endpoint.recorder.clone();
    host.input.endpoints.insert(id, endpoint);
    let dir = tempfile::tempdir().unwrap();
    let prepared =
        PreparedRecording::with_test_writer(dir.path().join("session.rec"), FailingFlush);
    finish_recording_start(&mut host, id, prepared);
    recorder.stop();

    let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected the recording to finish");
    };
    assert!(matches!(result.end, RecordingEnd::Io(_)));
    assert!(!recorder.is_busy());

    finalize_recordings_before_close(&mut host, vec![id]);
    assert!(actions.try_recv().is_err());
    settle_close_recording(&mut host, &result);
    assert!(matches!(
        host.modals.recording_popup,
        Some(RecordingPopupState::FinishingWindow {
            ref recordings,
            ..
        }) if recordings.is_empty()
    ));
    assert!(actions.try_recv().is_err());
    drop(result);
    assert!(recorder.recordings_to_close().is_empty());
}

#[cfg(all(test, unix))]
#[test]
fn close_waits_for_an_exited_tabs_pending_flush() {
    use std::io;
    use std::io::Write;
    use std::sync::mpsc;
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;
    use crate::window_host::WindowMessage;

    struct BlockedFlush(mpsc::Sender<()>, mpsc::Receiver<()>);

    impl Write for BlockedFlush {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.send(()).unwrap();
            self.1.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        }
    }

    let timeout = Duration::from_secs(5);
    let (mut host, events) = super::test_support::headless_host();
    let (send, actions) = mpsc::channel();
    host.render.event_tx = send;
    let id = TabId(1);
    let (mut endpoint, _pty, _reader) =
        super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    endpoint.recording_start = RecordingStart::Preparing;
    host.input.endpoints.insert(id, endpoint);
    let (flushing, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    finish_recording_start(
        &mut host,
        id,
        PreparedRecording::with_test_writer("exited.rec".into(), BlockedFlush(flushing, blocked)),
    );
    finalize_recordings_before_close(&mut host, vec![id]);
    host.input.endpoints[&id]
        .recorder
        .finish_session(RecordingEnd::Complete);
    started.recv_timeout(timeout).unwrap();
    host.handle_message(WindowMessage::RemoveInputEndpoint(id))
        .unwrap();

    confirm_recording_close(&mut host);
    assert!(matches!(
        host.modals.recording_popup,
        Some(RecordingPopupState::FinishingWindow { .. })
    ));
    assert!(actions.try_recv().is_err());
    release.send(()).unwrap();
    let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
        events.recv_timeout(timeout).unwrap()
    else {
        panic!("expected the recording to finish");
    };
    assert!(matches!(result.end, RecordingEnd::Complete));
    settle_close_recording(&mut host, &result);
    assert!(
        matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id])
    );
}

#[cfg(all(test, unix))]
#[test]
fn failure_during_close_confirmation_requires_the_updated_prompt() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    use crate::app::AppEvent;
    use crate::window_host::WindowMessage;

    let (mut host, events) = super::test_support::headless_host();
    let (send, actions) = std::sync::mpsc::channel();
    host.render.event_tx = send;
    {
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
    }
    let id = TabId(1);
    let (mut endpoint, _pty, _reader) =
        super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    endpoint.recording_start = RecordingStart::Preparing;
    let recorder = endpoint.recorder.clone();
    host.input.endpoints.insert(id, endpoint);
    finish_recording_start(
        &mut host,
        id,
        PreparedRecording::with_test_writer("session.rec".into(), Vec::new()),
    );
    finalize_recordings_before_close(&mut host, vec![id]);

    acknowledge_recording_prompt(&host);

    recorder.finish_session(RecordingEnd::PtyReadFailed);
    host.handle_message(WindowMessage::RemoveInputEndpoint(id))
        .unwrap();
    let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected the recording to finish");
    };
    settle_close_recording(&mut host, &result);
    drop(result);
    let enter = Key::Named(NamedKey::Enter);
    assert!(super::input::handle_recording_popup_key(&mut host, &enter));
    assert!(actions.try_recv().is_err());
    assert_eq!(
        host.render
            .input_state
            .lock()
            .recording_popup
            .as_ref()
            .unwrap()
            .lines[0],
        "Recording incomplete"
    );

    acknowledge_recording_prompt(&host);
    assert!(super::input::handle_recording_popup_key(&mut host, &enter));
    assert!(
        matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id])
    );
}

#[cfg(all(test, unix))]
#[test]
fn close_other_tabs_resumes_permissions_when_no_targets_remain() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;
    use crate::window_host::PermissionRequest;
    use crate::window_host::WindowMessage;

    let (mut host, events) = super::test_support::headless_host();
    let (send, actions) = std::sync::mpsc::channel();
    host.render.event_tx = send;
    let [keep, closing, survivor] = [TabId(1), TabId(2), TabId(3)];
    let mut sessions = Vec::new();
    for id in [keep, closing, survivor] {
        let (endpoint, pty, reader) =
            super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(id, endpoint);
        sessions.push((pty, reader));
    }
    host.input.active_tab = Some(keep);
    host.input.closing_tabs.insert(closing);
    host.input
        .endpoints
        .get_mut(&closing)
        .unwrap()
        .recording_start = RecordingStart::Preparing;
    finish_recording_start(
        &mut host,
        closing,
        PreparedRecording::with_test_writer("closing.rec".into(), Vec::new()),
    );
    finalize_tab_recordings(
        &mut host,
        TabRecordingClose::OtherTabs {
            keep,
            tabs: vec![closing],
        },
    );

    host.handle_message(WindowMessage::RemoveInputEndpoint(keep))
        .unwrap();
    host.handle_message(WindowMessage::SetActiveInputTab {
        tab_id: Some(survivor),
        focus_request: None,
    })
    .unwrap();
    super::permissions::request_permission(
        &mut host,
        survivor,
        PermissionRequest::OpenLink("https://example.com".into()),
    );
    assert!(host.modals.permission_modal.is_none());

    host.input.endpoints[&closing]
        .recorder
        .finish_session(RecordingEnd::Complete);
    host.handle_message(WindowMessage::RemoveInputEndpoint(closing))
        .unwrap();
    let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected the recording to finish");
    };
    settle_close_recording(&mut host, &result);
    drop(result);
    confirm_recording_close(&mut host);
    assert!(matches!(
        actions.try_recv(),
        Ok(RenderEvent::CloseOtherTabsAfterRecordings { keep: original, closing: targets })
            if original == keep && targets == [closing]
    ));
    assert!(host.modals.queued_permission_requests.is_empty());
    assert_eq!(
        host.modals.permission_modal.as_ref().unwrap().tab_id,
        survivor
    );
}

#[cfg(all(test, unix))]
fn acknowledge_recording_prompt(host: &WindowHost) {
    let state = host.render.input_state.lock();
    let view = state.recording_popup.as_ref().unwrap();
    let geometry = super::interaction::consent_geometry(&state, host.metrics.window_size);
    let gutter = state.gutter_width as f32;
    view.acknowledge_if_readable(geometry, gutter, std::time::Instant::now());
    assert!(view.was_presented_at(geometry, gutter));
}

#[cfg(all(test, unix))]
#[test]
fn failed_recording_preparation_replaces_the_stop_prompt() {
    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    for quitting in [false, true] {
        let (mut host, _) = super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let id = TabId(1);
        let (mut endpoint, _pty, _reader) =
            super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        endpoint.recording_start = RecordingStart::Preparing;
        host.input.endpoints.insert(id, endpoint);
        if quitting {
            review_quit_recordings(&mut host, vec![id]);
        } else {
            finalize_recordings_before_close(&mut host, vec![id]);
        }
        acknowledge_recording_prompt(&host);

        host.handle_tab_message(
            id,
            TabMessage::RecordingReady(Err(std::io::Error::other("test preparation failure"))),
        );
        let enter = Key::Named(NamedKey::Enter);
        assert!(super::input::handle_recording_popup_key(&mut host, &enter));
        assert!(actions.try_recv().is_err());
        assert_eq!(
            host.render
                .input_state
                .lock()
                .recording_popup
                .as_ref()
                .unwrap()
                .lines[0],
            "Recording incomplete"
        );

        acknowledge_recording_prompt(&host);
        assert!(super::input::handle_recording_popup_key(&mut host, &enter));
        if quitting {
            assert!(matches!(
                actions.try_recv(),
                Ok(RenderEvent::QuitRecordingsApproved)
            ));
            assert!(actions.try_recv().is_err());
            finalize_quit_recordings(&mut host, vec![id]);
        }
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id]
        ));
    }
}

#[cfg(all(test, unix))]
#[test]
fn close_counts_recording_failures_across_confirmation_and_finishing() {
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    let (mut host, events) = super::test_support::headless_host();
    let (send, actions) = std::sync::mpsc::channel();
    host.render.event_tx = send;
    let tabs = vec![TabId(1), TabId(2), TabId(3)];
    let sessions: Vec<_> = tabs
        .iter()
        .map(|&id| {
            let (mut endpoint, pty, reader) =
                super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
            endpoint.recording_start = RecordingStart::Preparing;
            host.input.endpoints.insert(id, endpoint);
            finish_recording_start(
                &mut host,
                id,
                PreparedRecording::with_test_writer(format!("tab-{}.rec", id.0).into(), Vec::new()),
            );
            (pty, reader)
        })
        .collect();
    let settle_next = |host: &mut WindowHost| {
        let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
            events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected a recording to finish");
        };
        settle_close_recording(host, &result);
    };

    finalize_recordings_before_close(&mut host, tabs.clone());
    for id in &tabs[..2] {
        host.input.endpoints[id]
            .recorder
            .finish_session(RecordingEnd::PtyReadFailed);
        settle_next(&mut host);
    }
    let title = |host: &WindowHost| {
        host.render
            .input_state
            .lock()
            .recording_popup
            .as_ref()
            .unwrap()
            .lines[0]
            .clone()
    };
    assert_eq!(title(&host), "Recordings failed: 2");

    confirm_recording_close(&mut host);
    settle_next(&mut host);
    assert_eq!(title(&host), "Recordings failed: 3");
    assert!(actions.try_recv().is_err());
    abandon_recordings_and_close(&mut host);
    assert!(
        matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(closed)) if closed == tabs)
    );
    drop(sessions);
}

#[cfg(all(test, unix))]
#[test]
fn canceling_window_close_preserves_pending_recording_preparation() {
    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    let (mut host, _) = super::test_support::headless_host();
    let dir = tempfile::tempdir().unwrap();
    let active = TabId(1);
    let pending = TabId(2);
    let spawn = |id| super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    let (active_endpoint, _active_pty, _active_reader) = spawn(active);
    let (pending_endpoint, _pending_pty, _pending_reader) = spawn(pending);
    host.input.endpoints.insert(active, active_endpoint);
    host.input.endpoints.insert(pending, pending_endpoint);
    for endpoint in host.input.endpoints.values_mut() {
        endpoint.recording_start = RecordingStart::Preparing;
    }
    let prepared = |name| PreparedRecording::with_test_writer(dir.path().join(name), Vec::new());
    finish_recording_start(&mut host, active, prepared("active.rec"));
    finalize_recordings_before_close(&mut host, vec![active, pending]);
    assert!(super::input::handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Escape)
    ));

    assert!(host.input.endpoints[&pending].recording_start == RecordingStart::Preparing);
    finish_recording_start(&mut host, pending, prepared("pending.rec"));
    assert!(host.input.endpoints[&pending].recording_start == RecordingStart::Idle);
    assert!(host.input.endpoints[&pending].recorder.is_capturing());
}

#[cfg(all(test, unix))]
#[test]
fn escape_preserves_the_same_recording_for_tab_and_window_close() {
    use std::sync::mpsc;
    use std::time::Duration;

    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    for close_tab in [false, true] {
        let (mut host, _) = super::test_support::headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let id = TabId(1);
        let (endpoint, _pty, _worker) =
            super::test_support::test_running_pty(id, TestTerm::new_80x24().inner, "exec cat");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.rec");
        let (finish, finished) = mpsc::channel();
        let file = std::fs::File::create(&path).unwrap();
        let recorder = endpoint.recorder.clone();
        recorder
            .start(
                PreparedRecording::with_test_writer(path.clone(), file).unwrap(),
                move |result| finish.send(result).unwrap(),
            )
            .unwrap();
        host.input.endpoints.insert(id, endpoint);
        let request_close = |host: &mut WindowHost| {
            if close_tab {
                host.input.closing_tabs.insert(id);
                finalize_tab_recordings(host, TabRecordingClose::Tab(id));
            } else {
                finalize_recordings_before_close(host, vec![id]);
            }
        };
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let enter = Key::Named(NamedKey::Enter);
        let escape = Key::Named(NamedKey::Escape);
        recorder.write_chunk(b"before ");
        request_close(&mut host);
        assert!(super::input::handle_recording_popup_key(&mut host, &enter));
        assert!(matches!(
            host.modals.recording_popup,
            Some(RecordingPopupState::PendingClose { .. })
        ));
        recorder.write_chunk(b"during ");
        assert!(super::input::handle_recording_popup_key(&mut host, &escape));
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::CancelWindowClose)
        ));
        assert!(!host.input.closing_tabs.contains(&id));
        assert!(host.modals.recording_popup.is_none());
        assert!(recorder.is_capturing());
        recorder.write_chunk(b"after");

        request_close(&mut host);
        {
            let state = host.render.input_state.lock();
            let geometry = super::interaction::consent_geometry(&state, host.metrics.window_size);
            state
                .recording_popup
                .as_ref()
                .unwrap()
                .acknowledge_if_readable(
                    geometry,
                    state.gutter_width as f32,
                    std::time::Instant::now(),
                );
        }
        assert!(super::input::handle_recording_popup_key(&mut host, &enter));
        assert!(matches!(
            host.modals.recording_popup,
            Some(RecordingPopupState::FinishingWindow { .. })
        ));
        assert!(super::input::handle_recording_popup_key(&mut host, &escape));
        assert!(actions.try_recv().is_err());
        let result = finished.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(result.end, RecordingEnd::Complete));
        assert_eq!(std::fs::read(path).unwrap(), b"before during after");
        settle_close_recording(&mut host, &result);
        let close = actions.try_recv().unwrap();
        if close_tab {
            assert!(matches!(close, RenderEvent::CloseTabAfterRecordings(tab) if tab == id));
        } else {
            assert!(matches!(close, RenderEvent::CloseWindowAfterRecordings(tabs) if tabs == [id]));
        }
    }
}

#[cfg(test)]
#[test]
fn failed_recording_close_warns_until_the_remaining_flush_finishes() {
    use std::io;
    use std::io::Write;
    use std::sync::mpsc;
    use std::time::Duration;
    use std::time::Instant;

    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    struct Flush(mpsc::Receiver<io::Result<()>>);

    impl Write for Flush {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.recv_timeout(Duration::from_secs(5)).unwrap()
        }
    }

    let timeout = Duration::from_secs(5);
    let enter = Key::Named(NamedKey::Enter);
    let close_key = |host: &mut WindowHost| {
        assert!(super::input::handle_recording_popup_key(host, &enter));
    };
    let acknowledge = |host: &WindowHost, view: &RecordingPopupView| {
        let state = host.render.input_state.lock();
        let geometry = super::interaction::consent_geometry(&state, host.metrics.window_size);
        view.acknowledge_if_readable(geometry, state.gutter_width as f32, Instant::now());
        assert!(view.was_presented_at(geometry, state.gutter_width as f32));
    };
    let view = |host: &WindowHost| {
        host.render
            .input_state
            .lock()
            .recording_popup
            .clone()
            .unwrap()
    };

    for abandon in [false, true] {
        let (mut host, _) = super::test_support::headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        host.metrics.window_size = (176, 48);
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let dir = tempfile::tempdir().unwrap();
        let start_flush = |name| {
            let (release, wait) = mpsc::channel();
            let (finish, finished) = mpsc::channel();
            let recorder = RecorderControl::new();
            recorder
                .start(
                    PreparedRecording::with_test_writer(dir.path().join(name), Flush(wait))
                        .unwrap(),
                    move |result| finish.send(result).unwrap(),
                )
                .unwrap();
            let closing = recorder.begin_finish().unwrap();
            recorder.stop();
            (closing, release, finished)
        };
        let (failed, fail, failure) = start_flush("failed.rec");
        let (remaining, release, finished) = start_flush("remaining.rec");
        let tabs = vec![TabId(1), TabId(2)];
        host.modals.recording_popup = Some(RecordingPopupState::FinishingWindow {
            tabs: tabs.clone(),
            recordings: vec![failed, remaining],
            confirmed_failures: 0,
        });
        fail.send(Err(io::Error::other("test flush failure")))
            .unwrap();
        let failure = failure.recv_timeout(timeout).unwrap();
        assert!(matches!(failure.end, RecordingEnd::Io(_)));
        settle_close_recording(&mut host, &failure);
        let warning = view(&host);
        assert_eq!(
            warning.lines,
            ["Failed; still saving", "Enter: abort & close"]
        );
        close_key(&mut host);
        assert!(actions.try_recv().is_err());
        acknowledge(&host, &warning);

        if abandon {
            close_key(&mut host);
            release.send(Ok(())).unwrap();
            assert!(matches!(
                finished.recv_timeout(timeout).unwrap().end,
                RecordingEnd::Abandoned
            ));
        } else {
            release.send(Ok(())).unwrap();
            let result = finished.recv_timeout(timeout).unwrap();
            assert!(matches!(result.end, RecordingEnd::Complete));
            settle_close_recording(&mut host, &result);
            let updated = view(&host);
            assert_eq!(
                updated.lines,
                ["Recording incomplete", "Enter: close anyway"]
            );
            acknowledge(&host, &warning);
            close_key(&mut host);
            assert!(actions.try_recv().is_err());
            acknowledge(&host, &updated);
            close_key(&mut host);
        }
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::CloseWindowAfterRecordings(closed)) if closed == tabs
        ));
        assert!(host.modals.recording_popup.is_none());
    }
}

pub(crate) fn dismiss_recording_popup(
    modals: &mut ModalRuntime,
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    modals.recording_popup = None;
    modals.recording_close_recorders.clear();
    modals.recording_close_failures.clear();
    {
        let mut state = render.input_state.lock();
        state.recording_popup = None;
        state.recording_close_priority = false;
    }
    notify_interaction_changed(input, render, startup, window);
}

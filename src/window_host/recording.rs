use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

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
use super::state::RecordingStart;
use super::state::TabRecordingClose;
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
    host.render.input_state.lock().recording_popup = popup;
    notify_interaction_changed(
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
}

pub(crate) fn show_recording_start_popup(
    host: &mut WindowHost,
    tab_id: TabId,
    path: PathBuf,
) {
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
    if target
        .route
        .exited
        .load(std::sync::atomic::Ordering::Acquire)
        || target
            .route
            .output_drained
            .load(std::sync::atomic::Ordering::Acquire)
    {
        super::show_toast(host, "Terminal output has closed");
        return;
    }
    if target.recording_start != RecordingStart::Idle {
        return;
    }
    target.recording_start = RecordingStart::Preparing;
    let preparation = crate::output_recording::RecordingActivity::new();
    let proxy = host.render.event_proxy.clone();
    let spawn = thread::Builder::new()
        .name("recording-start".to_owned())
        .spawn(move || {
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
    if target
        .route
        .exited
        .load(std::sync::atomic::Ordering::Acquire)
        || target
            .route
            .output_drained
            .load(std::sync::atomic::Ordering::Acquire)
    {
        super::show_toast(host, "Terminal output has closed");
        return;
    }
    let proxy = host.render.event_proxy.clone();
    let message = match prepared.and_then(|prepared| {
        target.recorder.start(prepared, move |result| {
            proxy.send_tab_event(id, TabMessage::RecordingFinished(result));
        })
    }) {
        Ok(()) => "Starting output recording".to_owned(),
        Err(error) => format!("Could not start output recording: {error}"),
    };
    super::show_toast(host, message);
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
        confirmed,
        recordings,
        failed,
        ..
    }) = &mut host.modals.recording_popup
    {
        let before = recordings.len();
        recordings.retain(|recording| !recording.owns_result(result));
        if recordings.len() == before {
            return;
        }
        if !matches!(result.end, RecordingEnd::Complete) {
            *failed = true;
            update_recording_popup_view(
                host,
                Some(RecordingPopupView::new(vec![
                    "Output recording did not finish".into(),
                    recording_result_message(result),
                    "Press Enter to close or Escape to cancel closing.".into(),
                ])),
            );
        } else if recordings.is_empty() && !*failed {
            let confirmed = confirmed.clone();
            close_after_recordings(host, confirmed);
        }
    }
}

pub(crate) fn finalize_recordings_before_close(
    host: &mut WindowHost,
    confirmed: Vec<TabId>,
    tabs: Vec<TabId>,
) {
    if let [id] = tabs.as_slice()
        && host.input.closing_tabs.contains(id)
    {
        finalize_tab_recordings(host, TabRecordingClose::Tab(*id));
    } else {
        finalize_recordings(host, confirmed, &tabs);
    }
}

pub(crate) fn finalize_tab_recordings(
    host: &mut WindowHost,
    close: TabRecordingClose,
) {
    let tabs = close.tabs().to_vec();
    host.modals.recording_close_tabs = Some(close);
    finalize_recordings(host, Vec::new(), &tabs);
}

fn finalize_recordings(
    host: &mut WindowHost,
    confirmed: Vec<TabId>,
    tabs: &[TabId],
) {
    for id in tabs {
        if let Some(endpoint) = host.input.endpoints.get_mut(id)
            && endpoint.recording_start == RecordingStart::Preparing
        {
            endpoint.recording_start = RecordingStart::Canceled;
        }
    }
    let recordings: Vec<_> = tabs
        .iter()
        .filter_map(|id| host.input.endpoints.get(id))
        .filter_map(|endpoint| {
            let recording = endpoint.recorder.begin_finish()?;
            recording.drain(endpoint.terminal_worker.upgrade().as_deref());
            Some(recording)
        })
        .collect();
    if recordings.is_empty() {
        close_after_recordings(host, confirmed);
        return;
    }
    let close_message = if host.modals.recording_close_tabs.is_some() {
        "The selected tabs will close when the files are ready."
    } else {
        "The window will close when the files are ready."
    };
    host.modals.recording_popup = Some(RecordingPopupState::FinishingWindow {
        confirmed,
        recordings,
        failed: false,
    });
    update_recording_popup_view(
        host,
        Some(RecordingPopupView::new(vec![
            "Finishing output recordings".into(),
            close_message.into(),
            "Press Enter to leave partial files and close.".into(),
            "Press Escape to cancel closing.".into(),
        ])),
    );
}

pub(crate) fn abandon_recordings_and_close(host: &mut WindowHost) {
    if let Some(RecordingPopupState::FinishingWindow {
        confirmed,
        recordings,
        ..
    }) = &host.modals.recording_popup
    {
        for recording in recordings {
            recording.abandon();
        }
        close_after_recordings(host, confirmed.clone());
    }
}

pub(crate) fn cancel_recording_close(host: &mut WindowHost) {
    if let Some(close) = host.modals.recording_close_tabs.take() {
        for tab in close.tabs() {
            host.input.closing_tabs.remove(tab);
        }
    }
    // The renderer reaffirms the active tab when it cancels the close.
    super::send(&mut host.render, RenderEvent::CancelWindowClose);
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
    confirmed: Vec<TabId>,
) {
    let close = match host.modals.recording_close_tabs.take() {
        Some(TabRecordingClose::Tab(tab)) => RenderEvent::CloseTabAfterRecordings(tab),
        Some(TabRecordingClose::OtherTabs { keep, tabs }) => {
            RenderEvent::CloseOtherTabsAfterRecordings {
                keep,
                closing: tabs,
            }
        }
        None => RenderEvent::CloseWindowAfterRecordings(confirmed),
    };
    dismiss_recording_popup(
        &mut host.modals,
        &host.input,
        &mut host.render,
        &host.startup,
        host.window.as_ref(),
    );
    super::send(&mut host.render, close);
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
fn recording_preparation_is_canceled_or_finalized_when_the_window_closes() {
    use terminal41::test_support::TestTerm;

    use crate::app::AppEvent;

    for ready_first in [false, true] {
        let (mut host, events) = super::tests::headless_host();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.rec");
        let id = TabId(1);
        let (mut endpoint, _pty, _worker) =
            super::tests::test_running_pty(id, TestTerm::new_80x24().inner, "exec cat");
        endpoint.recording_start = RecordingStart::Preparing;
        host.input.endpoints.insert(id, endpoint);
        let prepared = PreparedRecording::with_test_writer(path, Vec::new());
        if ready_first {
            finish_recording_start(&mut host, id, prepared);
            assert!(host.input.endpoints[&id].recorder.is_busy());
            finalize_recordings_before_close(&mut host, vec![id], vec![id]);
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
            finalize_recordings_before_close(&mut host, vec![id], vec![id]);
            assert!(host.input.endpoints[&id].recording_start == RecordingStart::Canceled);
            finish_recording_start(&mut host, id, prepared);
            assert!(!host.input.endpoints[&id].recorder.is_busy());
        }
        assert!(host.modals.recording_popup.is_none());
    }
}

#[cfg(all(test, unix))]
#[test]
fn canceling_window_close_allows_recording_again_after_late_preparation() {
    use terminal41::test_support::TestTerm;
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;

    let (mut host, _) = super::tests::headless_host();
    let dir = tempfile::tempdir().unwrap();
    let active = TabId(1);
    let pending = TabId(2);
    let spawn = |id| super::tests::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
    let (active_endpoint, _active_pty, _active_reader) = spawn(active);
    let (pending_endpoint, _pending_pty, _pending_reader) = spawn(pending);
    host.input.endpoints.insert(active, active_endpoint);
    host.input.endpoints.insert(pending, pending_endpoint);
    for endpoint in host.input.endpoints.values_mut() {
        endpoint.recording_start = RecordingStart::Preparing;
    }
    let prepared = |name| PreparedRecording::with_test_writer(dir.path().join(name), Vec::new());
    finish_recording_start(&mut host, active, prepared("active.rec"));
    finalize_recordings_before_close(&mut host, vec![active, pending], vec![active, pending]);
    assert!(super::input::handle_recording_popup_key(
        &mut host,
        &Key::Named(NamedKey::Escape)
    ));

    finish_recording_start(&mut host, pending, prepared("canceled.rec"));
    let endpoint = host.input.endpoints.get_mut(&pending).unwrap();
    assert!(endpoint.recording_start == RecordingStart::Idle);
    assert!(!endpoint.recorder.is_busy());
    endpoint.recording_start = RecordingStart::Preparing;
    finish_recording_start(&mut host, pending, prepared("new.rec"));
    assert!(host.input.endpoints[&pending].recorder.is_busy());
}

pub(crate) fn dismiss_recording_popup(
    modals: &mut ModalRuntime,
    input: &InputRuntime,
    render: &mut RenderRuntime,
    startup: &StartupState,
    window: Option<&Arc<Window>>,
) {
    modals.recording_popup = None;
    render.input_state.lock().recording_popup = None;
    notify_interaction_changed(input, render, startup, window);
}

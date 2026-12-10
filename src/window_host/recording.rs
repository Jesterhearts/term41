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
use crate::output_recording::PreparedRecording;
use crate::output_recording::RecorderControl;
use crate::output_recording::RecordingEnd;
use crate::output_recording::RecordingResult;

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
    update_recording_popup_view(host, Some(RecordingPopupView { lines }));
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
    if target.recording_start_pending {
        return;
    }
    target.recording_start_pending = true;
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
    target.recording_start_pending = false;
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

pub(crate) fn recording_result_message(result: &RecordingResult) -> String {
    let path = result.path.display();
    match &result.end {
        RecordingEnd::Complete => format!("Recorded to {path}."),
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

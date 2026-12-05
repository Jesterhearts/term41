use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use winit::window::Window;

use super::InputRuntime;
use super::ModalRuntime;
use super::RecordingPopupState;
use super::RecordingPopupView;
use super::RenderRuntime;
use super::StartupState;
use super::WindowHost;
use super::WindowMessage;
use super::notify_interaction_changed;

pub(crate) fn update_recording_popup_view(
    host: &mut WindowHost,
    popup: Option<RecordingPopupView>,
) {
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
    path: PathBuf,
) {
    let lines = vec![
        "Output recording started.".to_string(),
        format!("Recording to {}.", path.display()),
        "Press enter to start recording.".to_string(),
        "Escape to cancel.".to_string(),
    ];
    host.modals.recording_popup = Some(RecordingPopupState::PendingStart { path });
    update_recording_popup_view(host, Some(RecordingPopupView { lines }));
}

pub(crate) fn show_recording_completed_popup(
    host: &mut WindowHost,
    path: PathBuf,
) {
    let token = host.modals.next_recording_popup_token;
    host.modals.next_recording_popup_token += 1;
    host.modals.recording_popup = Some(RecordingPopupState::Completed { token });
    update_recording_popup_view(
        host,
        Some(RecordingPopupView {
            lines: vec![format!("Recorded to {}.", path.display())],
        }),
    );
    let proxy = host.render.event_proxy.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(3));
        proxy.send_event(WindowMessage::DismissRecordingPopup(token));
    });
}

pub(crate) fn show_recording_error_popup(
    host: &mut WindowHost,
    error: std::io::Error,
) {
    let token = host.modals.next_recording_popup_token;
    host.modals.next_recording_popup_token += 1;
    host.modals.recording_popup = Some(RecordingPopupState::Completed { token });
    update_recording_popup_view(
        host,
        Some(RecordingPopupView {
            lines: vec![
                "Failed to start output recording.".to_string(),
                error.to_string(),
            ],
        }),
    );
    let proxy = host.render.event_proxy.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(3));
        proxy.send_event(WindowMessage::DismissRecordingPopup(token));
    });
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

use std::path::PathBuf;
use std::sync::atomic::Ordering;

#[cfg(test)]
use pty_pipe41::PtyOutputEnd;
#[cfg(test)]
use terminal41::TerminalOutputEnd;
use winit::keyboard::Key;
use winit::keyboard::NamedKey;

use super::RecordingPopupView;
#[cfg(test)]
use super::TabId;
use super::TabMessage;
use super::ViewId;
use super::WindowHost;
use super::modals::advance_pending_modals;
use super::state::Confirmation;
use super::state::RecordingPopupKind;
use super::state::RecordingPopupSlot;
use super::state::RecordingStart;
use super::state::TabRecordingClose;
use crate::output_recording::ClosingRecording;
use crate::output_recording::PreparedRecording;
use crate::output_recording::RecorderControl;
#[cfg(test)]
use crate::output_recording::RecordingEnd;
use crate::output_recording::RecordingResult;
use crate::output_recording::next_recording_path;
use crate::renderer::RenderEvent;
#[cfg(test)]
use crate::window_host::CloseMessage;
#[cfg(test)]
use crate::window_host::TabLifecycleMessage;
use crate::window_host::interaction::show_toast;

#[derive(Default)]
pub(crate) enum RecordingModalState {
    #[default]
    Idle,
    PendingStart {
        tab_id: ViewId,
        path: PathBuf,
    },
    PendingClose(RecordingCloseSession),
    QuitApproved(RecordingCloseSession),
    Finishing(FinishingRecordings),
}

impl RecordingModalState {
    pub(super) fn popup_kind(&self) -> Option<RecordingPopupKind> {
        match self {
            Self::Idle | Self::QuitApproved(_) => None,
            Self::PendingStart { .. } => Some(RecordingPopupKind::Start),
            Self::PendingClose(_) | Self::Finishing(_) => Some(RecordingPopupKind::Close),
        }
    }

    pub(super) fn close_pending(&self) -> bool {
        matches!(self, Self::PendingClose(_) | Self::Finishing(_))
    }

    fn take_pending_close(&mut self) -> Option<RecordingCloseSession> {
        match std::mem::take(self) {
            Self::PendingClose(state) => Some(state),
            other => {
                *self = other;
                None
            }
        }
    }

    fn take_quit_approved(&mut self) -> Option<RecordingCloseSession> {
        match std::mem::take(self) {
            Self::QuitApproved(state) => Some(state),
            other => {
                *self = other;
                None
            }
        }
    }

    fn take_finishing(&mut self) -> Option<FinishingRecordings> {
        match std::mem::take(self) {
            Self::Finishing(state) => Some(state),
            other => {
                *self = other;
                None
            }
        }
    }
}

pub(crate) struct RecordingCloseSession {
    close: RecordingCloseTracker,
    recorders: Vec<(ViewId, RecorderControl)>,
}

pub(crate) struct FinishingRecordings {
    close: RecordingCloseTracker,
    recordings: Vec<ClosingRecording>,
}

struct RecordingCloseTracker {
    target: RecordingCloseTarget,
    failures: Vec<String>,
    confirmed_failures: usize,
}

enum RecordingFailureStage {
    PendingClose,
    Finishing { still_finishing: bool },
}

impl RecordingCloseTracker {
    fn new(target: RecordingCloseTarget) -> Self {
        Self {
            target,
            failures: Vec::new(),
            confirmed_failures: 0,
        }
    }

    fn push_failure(
        &mut self,
        failure: String,
    ) {
        self.failures.push(failure);
    }

    fn confirm_failures(&mut self) {
        self.confirmed_failures = self.failures.len();
    }

    fn has_unconfirmed_failures(&self) -> bool {
        self.failures.len() > self.confirmed_failures
    }

    fn failure_popup_view(
        &self,
        stage: RecordingFailureStage,
    ) -> RecordingPopupView {
        let still_finishing = matches!(
            stage,
            RecordingFailureStage::Finishing {
                still_finishing: true
            }
        );
        let title = recording_failure_title(self.failures.len(), still_finishing);
        let lines = match stage {
            RecordingFailureStage::PendingClose => {
                let confirm = if matches!(self.target, RecordingCloseTarget::Quit(_)) {
                    "Enter: approve Quit"
                } else {
                    "Enter: close anyway"
                };
                vec![title, confirm.into(), "Esc: cancel close".into()]
            }
            RecordingFailureStage::Finishing {
                still_finishing: true,
            } => {
                vec![
                    title,
                    ABANDON_RECORDING_WARNING.into(),
                    "Enter: close now".into(),
                ]
            }
            RecordingFailureStage::Finishing {
                still_finishing: false,
            } => {
                vec![title, "Enter: close anyway".into()]
            }
        };
        RecordingPopupView::new(lines).with_detail(self.failures.join("\n"))
    }
}

enum RecordingCloseTarget {
    Tabs(TabRecordingClose),
    Window(Vec<ViewId>),
    Quit(Vec<ViewId>),
}

impl RecordingCloseTarget {
    fn tabs(&self) -> &[ViewId] {
        match self {
            Self::Tabs(close) => close.tabs(),
            Self::Window(tabs) | Self::Quit(tabs) => tabs,
        }
    }
}

fn blocks_recording_start(host: &WindowHost) -> bool {
    host.modals.recording.close_pending()
        || matches!(host.modals.recording, RecordingModalState::QuitApproved(_))
        || matches!(host.modals.confirmation, Some(Confirmation::CloseWindow(_)))
        || host.modals.pending_close_confirmation.is_some()
}

pub(super) fn toggle_output_recording(
    host: &mut WindowHost,
    tab_id: ViewId,
) {
    let Some(endpoint) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if endpoint.recording_start == RecordingStart::Canceled {
        show_toast(host, "Waiting for canceled recording setup to finish");
    } else if endpoint.recording_start == RecordingStart::Preparing {
        show_toast(host, "Preparing output recording");
    } else if let Some(recording) = endpoint.recorder.begin_finish() {
        recording.drain(endpoint.terminal_worker.upgrade().as_deref());
        show_toast(host, "Finishing output recording");
    } else if recording_output_has_ended(endpoint) {
        show_toast(host, "Terminal output has closed");
    } else if let Some(path) = next_recording_path() {
        show_recording_start_popup(host, tab_id, path);
    } else {
        show_toast(host, "No cache directory is available for the recording");
    }
}

pub(super) fn dismiss_pending_start_for_tab(
    host: &mut WindowHost,
    tab: ViewId,
) -> bool {
    if pending_start_tab(&host.modals.recording) == Some(tab) {
        dismiss_recording_popup(host);
        true
    } else {
        false
    }
}

pub(super) fn dismiss_pending_start(host: &mut WindowHost) {
    if pending_start_tab(&host.modals.recording).is_some() {
        dismiss_recording_popup(host);
    }
}

fn pending_start_tab(state: &RecordingModalState) -> Option<ViewId> {
    match state {
        RecordingModalState::PendingStart { tab_id, .. } => Some(*tab_id),
        _ => None,
    }
}

pub(crate) fn show_recording_start_popup(
    host: &mut WindowHost,
    tab_id: ViewId,
    path: PathBuf,
) {
    if blocks_recording_start(host) {
        return;
    }
    let lines = vec![
        "Record terminal output?".to_string(),
        format!("Recording to {}.", path.display()),
        "Press enter to start recording.".to_string(),
        "Escape to cancel.".to_string(),
    ];
    host.modals.recording = RecordingModalState::PendingStart { tab_id, path };
    host.set_recording_popup_view(RecordingPopupSlot::Start(RecordingPopupView::new(lines)));
}

pub(crate) fn prepare_recording_start(
    host: &mut WindowHost,
    id: ViewId,
    path: PathBuf,
) {
    if blocks_recording_start(host) {
        return;
    }
    dismiss_recording_popup(host);
    if host.input.active_tab != Some(id) {
        return;
    }
    let Some(target) = host.input.endpoints.get_mut(&id) else {
        crate::window_host::interaction::show_toast(host, "The recording tab has closed");
        return;
    };
    if recording_output_has_ended(target) {
        crate::window_host::interaction::show_toast(host, "Terminal output has closed");
        return;
    }
    if target.recording_start != RecordingStart::Idle {
        return;
    }
    target.recording_start = RecordingStart::Preparing;
    if let Err(error) =
        crate::output_recording::spawn_prepare(path, host.render.event_proxy.clone(), id)
    {
        finish_recording_start(host, id, Err(error));
    }
}

pub(crate) fn finish_recording_start(
    host: &mut WindowHost,
    id: ViewId,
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
                crate::window_host::interaction::show_toast(host, "Starting output recording");
                return;
            }
            Err(error) => format!("Could not start output recording: {error}"),
        },
        Err(error) => format!("Could not start output recording: {error}"),
    };
    match &mut host.modals.recording {
        RecordingModalState::PendingClose(session) if session.close.target.tabs().contains(&id) => {
            session.close.push_failure(failure.clone());
            show_pending_close_failure(host);
        }
        RecordingModalState::QuitApproved(session)
            if session.recorders.iter().any(|(tab, _)| *tab == id) =>
        {
            session.close.push_failure(failure.clone());
        }
        _ => {}
    }
    crate::window_host::interaction::show_toast(host, failure);
}

fn recording_output_has_ended(endpoint: &super::InputEndpoint) -> bool {
    endpoint.route.exited.load(Ordering::Acquire) || endpoint.route.output_end.get().is_some()
}

pub(crate) fn finish_recording(
    host: &mut WindowHost,
    result: RecordingResult,
) {
    crate::window_host::interaction::show_toast(host, result.summary_message());
}

pub(crate) fn settle_close_recording(
    host: &mut WindowHost,
    result: &RecordingResult,
    summary: &str,
) {
    match &mut host.modals.recording {
        RecordingModalState::Finishing(finishing) => {
            let before = finishing.recordings.len();
            finishing
                .recordings
                .retain(|recording| !recording.owns_result(result));
            if finishing.recordings.len() == before {
                return;
            }
            if !result.end.is_complete() {
                finishing.close.push_failure(summary.to_owned());
                show_failed_recording_close(host);
            } else if finishing.recordings.is_empty() {
                if !finishing.close.has_unconfirmed_failures() {
                    complete_recording_close(host);
                } else {
                    show_failed_recording_close(host);
                }
            }
        }
        RecordingModalState::PendingClose(session) | RecordingModalState::QuitApproved(session)
            if !result.end.is_complete()
                && session
                    .recorders
                    .iter()
                    .any(|(_, recorder)| recorder.owns_result(result)) =>
        {
            session.close.push_failure(summary.to_owned());
            show_pending_close_failure(host);
        }
        _ => {}
    }
}

fn show_pending_close_failure(host: &mut WindowHost) {
    let RecordingModalState::PendingClose(session) = &host.modals.recording else {
        return;
    };
    let view = session
        .close
        .failure_popup_view(RecordingFailureStage::PendingClose);
    show_recording_close_view(host, view);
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

const ABANDON_RECORDING_WARNING: &str = "Unsaved recordings may be lost";

fn show_failed_recording_close(host: &mut WindowHost) {
    let RecordingModalState::Finishing(finishing) = &host.modals.recording else {
        return;
    };
    let view = finishing
        .close
        .failure_popup_view(RecordingFailureStage::Finishing {
            still_finishing: !finishing.recordings.is_empty(),
        });
    show_recording_close_view(host, view);
}

fn show_recording_close_view(
    host: &mut WindowHost,
    view: RecordingPopupView,
) {
    host.set_recording_popup_view(RecordingPopupSlot::Close(view));
}

pub(crate) fn finalize_recordings_before_close(
    host: &mut WindowHost,
    tabs: Vec<ViewId>,
) {
    let closing_tab = (!tabs.is_empty()
        && tabs.iter().all(|id| host.input.closing_tabs.contains(id)))
    .then(|| {
        let splits = &host.render.input_state.lock().splits;
        let tab_id = splits.tab_id_for_pane(tabs[0])?;
        tabs.iter()
            .all(|&id| splits.tab_id_for_pane(id) == Some(tab_id))
            .then_some(tab_id)
    })
    .flatten();
    if let Some(tab_id) = closing_tab {
        finalize_tab_recordings(
            host,
            TabRecordingClose::Tab {
                tab_id,
                views: tabs,
            },
        );
    } else {
        request_recording_close(host, RecordingCloseTarget::Window(tabs));
    }
}

pub(crate) fn finalize_tab_recordings(
    host: &mut WindowHost,
    close: TabRecordingClose,
) {
    request_recording_close(host, RecordingCloseTarget::Tabs(close));
}

fn request_recording_close(
    host: &mut WindowHost,
    target: RecordingCloseTarget,
) {
    let needs_review = would_stop_recording(host, target.tabs());
    let session = RecordingCloseSession {
        recorders: close_recorders(host, target.tabs()),
        close: RecordingCloseTracker::new(target),
    };
    if !needs_review {
        approve_recording_close(host, session);
        return;
    }
    let (title, confirm) = match session.close.target {
        RecordingCloseTarget::Tabs(TabRecordingClose::Tab { .. }) => (
            "Stop recording and close this tab?",
            "Enter: stop and close",
        ),
        RecordingCloseTarget::Tabs(TabRecordingClose::Pane(_)) => (
            "Stop recording and close this pane?",
            "Enter: stop and close",
        ),
        RecordingCloseTarget::Tabs(TabRecordingClose::OtherTabs { .. }) => (
            "Stop recordings and close the other tabs?",
            "Enter: stop and close",
        ),
        RecordingCloseTarget::Window(_) => (
            "Stop recordings and close this window?",
            "Enter: stop and close",
        ),
        RecordingCloseTarget::Quit(_) => (
            "Stop recordings and close this window?",
            "Enter: approve for Quit",
        ),
    };
    host.modals.recording = RecordingModalState::PendingClose(session);
    show_recording_close_view(
        host,
        RecordingPopupView::new(vec![
            title.into(),
            confirm.into(),
            "Esc: keep recording".into(),
        ]),
    );
}

fn would_stop_recording(
    host: &WindowHost,
    tabs: &[ViewId],
) -> bool {
    tabs.iter().any(|id| {
        host.input.endpoints.get(id).is_some_and(|endpoint| {
            endpoint.recorder.can_keep_recording()
                || (endpoint.recording_start == RecordingStart::Preparing
                    && !recording_output_has_ended(endpoint))
        })
    })
}

fn close_recorders(
    host: &WindowHost,
    tabs: &[ViewId],
) -> Vec<(ViewId, RecorderControl)> {
    // Keep the recording state alive if a tab exits while close is under
    // review.
    tabs.iter()
        .filter_map(|id| {
            let endpoint = host.input.endpoints.get(id)?;
            Some((*id, endpoint.recorder.clone()))
        })
        .collect()
}

pub(super) fn review_quit_recordings(
    host: &mut WindowHost,
    tabs: Vec<ViewId>,
) {
    request_recording_close(host, RecordingCloseTarget::Quit(tabs));
}

fn approve_recording_close(
    host: &mut WindowHost,
    mut session: RecordingCloseSession,
) {
    session.close.confirm_failures();
    if matches!(session.close.target, RecordingCloseTarget::Quit(_)) {
        host.modals.recording = RecordingModalState::QuitApproved(session);
        host.dismiss_recording_view();
        crate::window_host::interaction::send(&host.render, RenderEvent::QuitRecordingsApproved);
        advance_pending_modals(host);
    } else {
        finalize_recordings(host, session);
    }
}

pub(super) fn finalize_quit_recordings(
    host: &mut WindowHost,
    tabs: Vec<ViewId>,
) {
    let Some(mut session) = host.modals.recording.take_quit_approved() else {
        return;
    };
    session.close.target = RecordingCloseTarget::Quit(tabs);
    finalize_recordings(host, session);
}

pub(crate) fn reset_quit_recording_review(host: &mut WindowHost) {
    if matches!(&host.modals.recording, RecordingModalState::PendingClose(session) | RecordingModalState::QuitApproved(session)
        if matches!(session.close.target, RecordingCloseTarget::Quit(_)))
    {
        dismiss_recording_popup(host);
    }
}

pub(crate) fn confirm_recording_close(host: &mut WindowHost) {
    let Some(session) = host.modals.recording.take_pending_close() else {
        return;
    };
    approve_recording_close(host, session);
}

fn finalize_recordings(
    host: &mut WindowHost,
    session: RecordingCloseSession,
) {
    let RecordingCloseSession { close, recorders } = session;
    let tabs = close.target.tabs();
    for id in tabs {
        if let Some(endpoint) = host.input.endpoints.get_mut(id)
            && endpoint.recording_start == RecordingStart::Preparing
        {
            endpoint.recording_start = RecordingStart::Canceled;
        }
    }
    // Exited tabs have already drained PTY output. Their writers can still be
    // flushing or waiting for the completion event to be delivered.
    let mut recordings: Vec<ClosingRecording> = recorders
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
    let needs_acknowledgment = close.has_unconfirmed_failures();
    if !still_finishing && !needs_acknowledgment {
        close_after_recordings(host, close.target);
        return;
    }
    let close_message = match close.target {
        RecordingCloseTarget::Tabs(TabRecordingClose::Tab { .. }) => {
            "This tab will close when the file is ready."
        }
        RecordingCloseTarget::Tabs(TabRecordingClose::Pane(_)) => {
            "This pane will close when the file is ready."
        }
        _ => "The requested tabs will close when the files are ready.",
    };
    host.modals.recording =
        RecordingModalState::Finishing(FinishingRecordings { close, recordings });
    if needs_acknowledgment {
        show_failed_recording_close(host);
        return;
    }
    show_recording_close_view(
        host,
        RecordingPopupView::new(vec![
            "Finishing recordings".into(),
            ABANDON_RECORDING_WARNING.into(),
            "Enter: close now".into(),
        ])
        .with_detail(close_message.into()),
    );
}

fn complete_recording_close(host: &mut WindowHost) {
    if let Some(finishing) = host.modals.recording.take_finishing() {
        close_after_recordings(host, finishing.close.target);
    }
}

fn abandon_recordings_and_close(host: &mut WindowHost) {
    if let RecordingModalState::Finishing(finishing) = &host.modals.recording {
        for recording in &finishing.recordings {
            recording.abandon();
        }
        complete_recording_close(host);
    }
}

pub(crate) fn cancel_recording_close(host: &mut WindowHost) {
    let RecordingModalState::PendingClose(session) = &host.modals.recording else {
        return;
    };
    if let RecordingCloseTarget::Tabs(close) = &session.close.target {
        for tab in close.tabs() {
            host.input.closing_tabs.remove(tab);
        }
    }
    // The renderer reaffirms the active tab when it cancels the close.
    let event = if matches!(session.close.target, RecordingCloseTarget::Quit(_)) {
        RenderEvent::QuitRecordingsCanceled
    } else {
        RenderEvent::CancelWindowClose
    };
    crate::window_host::interaction::send(&host.render, event);
    dismiss_recording_popup(host);
}

fn close_after_recordings(
    host: &mut WindowHost,
    target: RecordingCloseTarget,
) {
    let active_tab_survives = host
        .input
        .active_tab
        .is_some_and(|id| !target.tabs().contains(&id) && host.input.endpoints.contains_key(&id));
    let close = match target {
        RecordingCloseTarget::Tabs(TabRecordingClose::Tab { tab_id, .. }) => {
            RenderEvent::CloseTabAfterRecordings(tab_id)
        }
        RecordingCloseTarget::Tabs(TabRecordingClose::Pane(view_id)) => {
            RenderEvent::ClosePaneAfterRecordings(view_id)
        }
        RecordingCloseTarget::Tabs(TabRecordingClose::OtherTabs { keep, tabs, .. }) => {
            RenderEvent::CloseOtherTabsAfterRecordings {
                keep,
                closing: tabs,
            }
        }
        RecordingCloseTarget::Window(tabs) | RecordingCloseTarget::Quit(tabs) => {
            RenderEvent::CloseWindowAfterRecordings(tabs)
        }
    };
    clear_recording_popup(host);
    crate::window_host::interaction::send(&host.render, close);
    // Endpoint removal discards permissions for closing tabs. A surviving
    // active tab can resume now, even if every target was already removed.
    if active_tab_survives {
        advance_pending_modals(host);
    }
}

pub(crate) fn dismiss_recording_popup(host: &mut WindowHost) {
    clear_recording_popup(host);
    advance_pending_modals(host);
}

fn clear_recording_popup(host: &mut WindowHost) {
    host.modals.recording = RecordingModalState::Idle;
    host.dismiss_recording_view();
}

pub(crate) fn handle_recording_popup_key(
    host: &mut WindowHost,
    key: &Key,
) -> bool {
    use RecordingModalState::*;

    if !matches!(
        host.modals.recording,
        PendingStart { .. } | PendingClose(_) | Finishing(_)
    ) {
        return false;
    }
    if *key == Key::Named(NamedKey::Enter) {
        let state = host.render.input_state.lock();
        let geometry = super::consent_geometry(&state, host.metrics.window_size);
        if !state.modals.recording.as_ref().is_some_and(|slot| {
            slot.view()
                .was_presented_at(geometry, state.gutter_width as f32)
        }) {
            return true;
        }
    }
    match (&host.modals.recording, key) {
        (PendingStart { tab_id, path }, Key::Named(NamedKey::Enter)) => {
            prepare_recording_start(host, *tab_id, path.clone())
        }
        (PendingStart { .. }, Key::Named(NamedKey::Escape)) => {
            dismiss_recording_popup(host);
        }
        (PendingClose(_), Key::Named(NamedKey::Enter)) => confirm_recording_close(host),
        (PendingClose(_), Key::Named(NamedKey::Escape)) => cancel_recording_close(host),
        (Finishing(_), Key::Named(NamedKey::Enter)) => abandon_recordings_and_close(host),
        (Finishing(_), Key::Named(NamedKey::Escape)) => {}
        _ => return false,
    }
    true
}

#[cfg(test)]
pub(crate) fn set_test_finishing_recordings(
    host: &mut WindowHost,
    tabs: Vec<ViewId>,
    recordings: Vec<ClosingRecording>,
) {
    host.modals.recording = RecordingModalState::Finishing(FinishingRecordings {
        close: RecordingCloseTracker::new(RecordingCloseTarget::Window(tabs)),
        recordings,
    });
}

#[cfg(test)]
pub(super) fn set_test_recording_close_prompt(
    host: &mut WindowHost,
    tabs: Vec<ViewId>,
) {
    host.modals.recording = RecordingModalState::PendingClose(RecordingCloseSession {
        close: RecordingCloseTracker::new(RecordingCloseTarget::Window(tabs)),
        recorders: Vec::new(),
    });
    show_recording_close_view(
        host,
        RecordingPopupView::new(vec!["Close recording?".into()]),
    );
}

#[cfg(test)]
impl RecordingCloseSession {
    pub(super) fn tabs(&self) -> &[ViewId] {
        self.close.target.tabs()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;

    use super::*;
    #[test]
    fn quit_recording_review_keeps_preparation_pending_until_commit() {
        use terminal41::test_support::TestTerm;

        let (mut host, _) = super::super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        let id = ViewId(1);
        let (mut endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        endpoint.recording_start = RecordingStart::Preparing;
        host.input.endpoints.insert(id, endpoint);

        review_quit_recordings(&mut host, vec![id]);
        assert!(matches!(
            host.modals.recording,
            RecordingModalState::PendingClose(_)
        ));
        confirm_recording_close(&mut host);
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::QuitRecordingsApproved)
        ));
        assert!(host.input.endpoints[&id].recording_start == RecordingStart::Preparing);
        assert!(host.render.input_state.lock().modals.recording.is_none());
        assert!(actions.try_recv().is_err());

        finalize_quit_recordings(&mut host, vec![id]);
        assert!(host.input.endpoints[&id].recording_start == RecordingStart::Canceled);
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id])
        );
    }

    #[test]
    fn quit_waits_for_a_recording_failure_after_window_approval() {
        use std::time::Duration;

        use terminal41::test_support::TestTerm;
        use winit::keyboard::Key;
        use winit::keyboard::NamedKey;

        use crate::app_events::AppEvent;
        use crate::window_host::WindowMessage;

        for delivered_before_commit in [true, false] {
            let (mut host, events) = super::super::test_support::headless_host();
            let (send, actions) = std::sync::mpsc::channel();
            host.render.event_tx = send;
            {
                let mut state = host.render.input_state.lock();
                state.cell_width = 8;
                state.cell_height = 16;
            }
            let [recording, remaining] = [ViewId(1), ViewId(2)];
            let (mut endpoint, _pty, _reader) = super::super::test_support::test_pty(
                recording,
                TestTerm::new_80x24().inner,
                "exec cat",
            );
            endpoint.recording_start = RecordingStart::Preparing;
            let recorder = endpoint.recorder.clone();
            host.input.endpoints.insert(recording, endpoint);
            finish_recording_start(
                &mut host,
                recording,
                PreparedRecording::with_test_writer("quit.rec".into(), Vec::new()),
            );

            host.handle_message(WindowMessage::Close(CloseMessage::ReviewQuitRecordings(
                vec![recording, remaining],
            )))
            .unwrap();
            let enter = Key::Named(NamedKey::Enter);
            acknowledge_recording_prompt(&host);
            assert!(handle_recording_popup_key(&mut host, &enter));
            assert!(matches!(
                actions.try_recv(),
                Ok(RenderEvent::QuitRecordingsApproved)
            ));
            assert!(recorder.is_capturing());
            assert!(host.render.input_state.lock().modals.recording.is_none());

            // The recording tab exits while another window is being reviewed.
            recorder.finish_session(TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed));
            let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
                events.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected the recording to finish");
            };
            host.handle_message(WindowMessage::Tab(TabLifecycleMessage::Remove {
                view_id: recording,
                closed_tab: None,
            }))
            .unwrap();
            let mut result = Some(result);
            if delivered_before_commit {
                let result = result.take().unwrap();
                settle_close_recording(&mut host, &result, &result.summary_message());
                assert!(host.render.input_state.lock().modals.recording.is_none());
            }

            host.handle_message(WindowMessage::Close(CloseMessage::FinalizeQuitRecordings(
                vec![remaining],
            )))
            .unwrap();
            if let Some(result) = result {
                settle_close_recording(&mut host, &result, &result.summary_message());
            }
            assert!(handle_recording_popup_key(&mut host, &enter));
            assert!(actions.try_recv().is_err());
            assert_eq!(
                host.render
                    .input_state
                    .lock()
                    .modals
                    .recording
                    .as_ref()
                    .unwrap()
                    .view()
                    .lines()[0],
                "Recording incomplete"
            );
            acknowledge_recording_prompt(&host);
            assert!(handle_recording_popup_key(&mut host, &enter));
            assert!(matches!(
                actions.try_recv(),
                Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [remaining]
            ));
        }
    }

    #[test]
    fn recording_preparation_is_canceled_or_finalized_when_the_window_closes() {
        use terminal41::test_support::TestTerm;

        use crate::app_events::AppEvent;

        for ready_first in [false, true] {
            let (mut host, events) = super::super::test_support::headless_host();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("session.rec");
            let id = ViewId(1);
            let (mut endpoint, _pty, _worker) = super::super::test_support::test_running_pty(
                id,
                TestTerm::new_80x24().inner,
                "exec cat",
            );
            endpoint.recording_start = RecordingStart::Preparing;
            host.input.endpoints.insert(id, endpoint);
            let prepared = PreparedRecording::with_test_writer(path, Vec::new());
            if ready_first {
                finish_recording_start(&mut host, id, prepared);
                assert!(host.input.endpoints[&id].recorder.is_busy());
                finalize_recordings_before_close(&mut host, vec![id]);
                confirm_recording_close(&mut host);
                assert!(matches!(
                    host.modals.recording,
                    RecordingModalState::Finishing(_)
                ));
                let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) = events
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
                else {
                    panic!("expected the active recording to finish");
                };
                assert!(matches!(result.end, RecordingEnd::Complete));
                settle_close_recording(&mut host, &result, &result.summary_message());
            } else {
                finalize_recordings_before_close(&mut host, vec![id]);
                assert!(host.input.endpoints[&id].recording_start == RecordingStart::Preparing);
                confirm_recording_close(&mut host);
                assert!(host.input.endpoints[&id].recording_start == RecordingStart::Canceled);
                finish_recording_start(&mut host, id, prepared);
                assert!(!host.input.endpoints[&id].recorder.is_busy());
            }
            assert!(host.render.input_state.lock().modals.recording.is_none());
        }
    }

    #[test]
    fn close_waits_for_a_manual_stop_already_draining_output() {
        use std::time::Duration;

        use terminal41::test_support::TestTerm;

        use crate::app_events::AppEvent;

        let (mut host, events) = super::super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        let id = ViewId(1);
        let (mut endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        // Leave the worker unstarted so the manual stop remains in its drain
        // phase.
        let worker = Arc::new(terminal41::TerminalThread::new());
        endpoint.terminal_worker = Arc::downgrade(&worker);
        endpoint.recording_start = RecordingStart::Preparing;
        let recorder = endpoint.recorder.clone();
        host.input.endpoints.insert(id, endpoint);
        let dir = tempfile::tempdir().unwrap();
        let prepared =
            PreparedRecording::with_test_writer(dir.path().join("session.rec"), Vec::new());
        finish_recording_start(&mut host, id, prepared);
        recorder.begin_finish().unwrap().drain(Some(&worker));
        assert!(recorder.is_capturing());

        finalize_recordings_before_close(&mut host, vec![id]);
        assert!(matches!(
            host.modals.recording,
            RecordingModalState::Finishing(_)
        ));
        assert_eq!(
            host.render
                .input_state
                .lock()
                .modals
                .recording
                .as_ref()
                .unwrap()
                .view()
                .lines(),
            [
                "Finishing recordings",
                "Unsaved recordings may be lost",
                "Enter: close now",
            ]
        );
        assert!(actions.try_recv().is_err());

        recorder.stop();
        let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
            events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected the recording to finish");
        };
        assert!(matches!(result.end, RecordingEnd::Complete));
        settle_close_recording(&mut host, &result, &result.summary_message());
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id])
        );
    }

    #[test]
    fn close_waits_for_an_already_queued_flush_failure() {
        use std::time::Duration;

        use terminal41::test_support::TestTerm;

        use crate::app_events::AppEvent;
        use crate::output_recording::test_support::failing_flush;

        let (mut host, events) = super::super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        let id = ViewId(1);
        let (mut endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        endpoint.recording_start = RecordingStart::Preparing;
        let recorder = endpoint.recorder.clone();
        host.input.endpoints.insert(id, endpoint);
        let dir = tempfile::tempdir().unwrap();
        let prepared = PreparedRecording::with_test_writer(
            dir.path().join("session.rec"),
            failing_flush("test flush failure".into()),
        );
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
        settle_close_recording(&mut host, &result, &result.summary_message());
        assert!(matches!(
            host.modals.recording,
            RecordingModalState::Finishing(ref finishing) if finishing.recordings.is_empty()
        ));
        assert!(actions.try_recv().is_err());
        drop(result);
        assert!(recorder.recordings_to_close().is_empty());
    }

    #[test]
    fn close_waits_for_an_exited_tabs_pending_flush() {
        use std::sync::mpsc;
        use std::time::Duration;

        use terminal41::test_support::TestTerm;

        use crate::app_events::AppEvent;
        use crate::output_recording::test_support::blocked_flush;
        use crate::window_host::WindowMessage;

        let timeout = Duration::from_secs(5);
        let (mut host, events) = super::super::test_support::headless_host();
        let (send, actions) = mpsc::channel();
        host.render.event_tx = send;
        let id = ViewId(1);
        let (mut endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        endpoint.recording_start = RecordingStart::Preparing;
        host.input.endpoints.insert(id, endpoint);
        let (writer, gate) = blocked_flush();
        finish_recording_start(
            &mut host,
            id,
            PreparedRecording::with_test_writer("exited.rec".into(), writer),
        );
        finalize_recordings_before_close(&mut host, vec![id]);
        host.input.endpoints[&id]
            .recorder
            .finish_session(TerminalOutputEnd::Pty(PtyOutputEnd::Eof));
        gate.started.recv_timeout(timeout).unwrap();
        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::Remove {
            view_id: id,
            closed_tab: None,
        }))
        .unwrap();

        confirm_recording_close(&mut host);
        assert!(matches!(
            host.modals.recording,
            RecordingModalState::Finishing(_)
        ));
        assert!(actions.try_recv().is_err());
        gate.release.send(Ok(())).unwrap();
        let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
            events.recv_timeout(timeout).unwrap()
        else {
            panic!("expected the recording to finish");
        };
        assert!(result.end.is_complete());
        settle_close_recording(&mut host, &result, &result.summary_message());
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id])
        );
    }

    #[test]
    fn failure_during_close_confirmation_requires_the_updated_prompt() {
        use std::time::Duration;

        use terminal41::test_support::TestTerm;
        use winit::keyboard::Key;
        use winit::keyboard::NamedKey;

        use crate::app_events::AppEvent;
        use crate::window_host::WindowMessage;

        let (mut host, events) = super::super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let id = ViewId(1);
        let (mut endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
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

        recorder.finish_session(TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed));
        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::Remove {
            view_id: id,
            closed_tab: None,
        }))
        .unwrap();
        let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
            events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected the recording to finish");
        };
        settle_close_recording(&mut host, &result, &result.summary_message());
        drop(result);
        let enter = Key::Named(NamedKey::Enter);
        assert!(handle_recording_popup_key(&mut host, &enter));
        assert!(actions.try_recv().is_err());
        assert_eq!(
            host.render
                .input_state
                .lock()
                .modals
                .recording
                .as_ref()
                .unwrap()
                .view()
                .lines()[0],
            "Recording incomplete"
        );

        acknowledge_recording_prompt(&host);
        assert!(handle_recording_popup_key(&mut host, &enter));
        assert!(
            matches!(actions.try_recv(), Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id])
        );
    }

    #[test]
    fn closing_window_discards_its_queued_permission_without_showing_it() {
        use terminal41::test_support::TestTerm;

        use crate::window_host::PermissionRequest;
        use crate::window_host::WindowMessage;

        let (mut host, _) = super::super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        {
            let mut state = host.render.input_state.lock();
            state.cell_width = 8;
            state.cell_height = 16;
        }
        let id = ViewId(1);
        let (endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(id, endpoint);
        host.input.active_tab = Some(id);
        set_test_recording_close_prompt(&mut host, vec![id]);
        super::super::permission_dispatch::request_permission(
            &mut host,
            id,
            PermissionRequest::OpenLink("https://example.com".into()),
        );
        assert_eq!(host.modals.permissions.queued().len(), 1);
        assert!(host.render.input_state.lock().modals.permission.is_none());

        acknowledge_recording_prompt(&host);
        assert!(handle_recording_popup_key(
            &mut host,
            &Key::Named(NamedKey::Enter)
        ));
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::CloseWindowAfterRecordings(tabs)) if tabs == [id]
        ));
        assert!(host.render.input_state.lock().modals.permission.is_none());
        assert!(host.modals.permissions.active().is_none());
        assert_eq!(host.modals.permissions.queued().len(), 1);

        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::Remove {
            view_id: id,
            closed_tab: None,
        }))
        .unwrap();
        assert!(host.render.input_state.lock().modals.permission.is_none());
        assert!(host.modals.permissions.queued().is_empty());
    }

    #[test]
    fn close_other_tabs_resumes_permissions_when_no_targets_remain() {
        use std::time::Duration;

        use terminal41::test_support::TestTerm;

        use crate::app_events::AppEvent;
        use crate::window_host::PermissionRequest;
        use crate::window_host::WindowMessage;

        let (mut host, events) = super::super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        let [keep_tab, closing_tab] = [TabId(10), TabId(20)];
        let [keep, closing, survivor] = [ViewId(1), ViewId(2), ViewId(3)];
        let mut sessions = Vec::new();
        for id in [keep, closing, survivor] {
            let (endpoint, pty, reader) =
                super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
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
                keep: keep_tab,
                tabs: vec![closing_tab],
                views: vec![closing],
            },
        );

        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::Remove {
            view_id: keep,
            closed_tab: Some(keep_tab),
        }))
        .unwrap();
        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::SetActive {
            tab_id: Some(survivor),
            focus_request: None,
        }))
        .unwrap();
        super::super::permission_dispatch::request_permission(
            &mut host,
            survivor,
            PermissionRequest::OpenLink("https://example.com".into()),
        );
        assert!(host.modals.permissions.active().is_none());

        host.input.endpoints[&closing]
            .recorder
            .finish_session(TerminalOutputEnd::Pty(PtyOutputEnd::Eof));
        host.handle_message(WindowMessage::Tab(TabLifecycleMessage::Remove {
            view_id: closing,
            closed_tab: Some(closing_tab),
        }))
        .unwrap();
        let AppEvent::Tab(_, TabMessage::RecordingFinished(result)) =
            events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected the recording to finish");
        };
        settle_close_recording(&mut host, &result, &result.summary_message());
        drop(result);
        confirm_recording_close(&mut host);
        assert!(matches!(
            actions.try_recv(),
            Ok(RenderEvent::CloseOtherTabsAfterRecordings { keep: original, closing: targets })
                if original == keep_tab && targets == [closing_tab]
        ));
        assert!(host.modals.permissions.queued().is_empty());
        assert_eq!(
            host.modals.permissions.active().as_ref().unwrap().tab_id,
            survivor
        );
    }

    fn acknowledge_recording_prompt(host: &WindowHost) {
        let state = host.render.input_state.lock();
        let view = state.modals.recording.as_ref().unwrap().view();
        let geometry = super::super::consent_geometry(&state, host.metrics.window_size);
        let gutter = state.gutter_width as f32;
        view.acknowledge_if_readable(geometry, gutter, std::time::Instant::now());
        assert!(view.was_presented_at(geometry, gutter));
    }

    #[test]
    fn failed_recording_preparation_replaces_the_stop_prompt() {
        use terminal41::test_support::TestTerm;
        use winit::keyboard::Key;
        use winit::keyboard::NamedKey;

        for quitting in [false, true] {
            let (mut host, _) = super::super::test_support::headless_host();
            let (send, actions) = std::sync::mpsc::channel();
            host.render.event_tx = send;
            {
                let mut state = host.render.input_state.lock();
                state.cell_width = 8;
                state.cell_height = 16;
            }
            let id = ViewId(1);
            let (mut endpoint, _pty, _reader) =
                super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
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
            assert!(handle_recording_popup_key(&mut host, &enter));
            assert!(actions.try_recv().is_err());
            assert_eq!(
                host.render
                    .input_state
                    .lock()
                    .modals
                    .recording
                    .as_ref()
                    .unwrap()
                    .view()
                    .lines()[0],
                "Recording incomplete"
            );

            acknowledge_recording_prompt(&host);
            assert!(handle_recording_popup_key(&mut host, &enter));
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

    #[test]
    fn close_counts_recording_failures_across_confirmation_and_finishing() {
        use std::time::Duration;

        use terminal41::test_support::TestTerm;

        use crate::app_events::AppEvent;

        let (mut host, events) = super::super::test_support::headless_host();
        let (send, actions) = std::sync::mpsc::channel();
        host.render.event_tx = send;
        let tabs = vec![ViewId(1), ViewId(2), ViewId(3)];
        let sessions: Vec<_> = tabs
            .iter()
            .map(|&id| {
                let (mut endpoint, pty, reader) = super::super::test_support::test_pty(
                    id,
                    TestTerm::new_80x24().inner,
                    "exec cat",
                );
                endpoint.recording_start = RecordingStart::Preparing;
                host.input.endpoints.insert(id, endpoint);
                finish_recording_start(
                    &mut host,
                    id,
                    PreparedRecording::with_test_writer(
                        format!("tab-{}.rec", id.0).into(),
                        Vec::new(),
                    ),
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
            settle_close_recording(host, &result, &result.summary_message());
        };

        finalize_recordings_before_close(&mut host, tabs.clone());
        for id in &tabs[..2] {
            host.input.endpoints[id]
                .recorder
                .finish_session(TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed));
            settle_next(&mut host);
        }
        let title = |host: &WindowHost| {
            host.render
                .input_state
                .lock()
                .modals
                .recording
                .as_ref()
                .unwrap()
                .view()
                .lines()[0]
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

    #[test]
    fn canceling_window_close_preserves_pending_recording_preparation() {
        use terminal41::test_support::TestTerm;
        use winit::keyboard::Key;
        use winit::keyboard::NamedKey;

        let (mut host, _) = super::super::test_support::headless_host();
        let dir = tempfile::tempdir().unwrap();
        let active = ViewId(1);
        let pending = ViewId(2);
        let spawn =
            |id| super::super::test_support::test_pty(id, TestTerm::new_80x24().inner, "exec cat");
        let (active_endpoint, _active_pty, _active_reader) = spawn(active);
        let (pending_endpoint, _pending_pty, _pending_reader) = spawn(pending);
        host.input.endpoints.insert(active, active_endpoint);
        host.input.endpoints.insert(pending, pending_endpoint);
        for endpoint in host.input.endpoints.values_mut() {
            endpoint.recording_start = RecordingStart::Preparing;
        }
        let prepared =
            |name| PreparedRecording::with_test_writer(dir.path().join(name), Vec::new());
        finish_recording_start(&mut host, active, prepared("active.rec"));
        finalize_recordings_before_close(&mut host, vec![active, pending]);
        assert!(handle_recording_popup_key(
            &mut host,
            &Key::Named(NamedKey::Escape)
        ));

        assert!(host.input.endpoints[&pending].recording_start == RecordingStart::Preparing);
        finish_recording_start(&mut host, pending, prepared("pending.rec"));
        assert!(host.input.endpoints[&pending].recording_start == RecordingStart::Idle);
        assert!(host.input.endpoints[&pending].recorder.is_capturing());
    }

    #[test]
    fn escape_preserves_the_same_recording_for_tab_and_window_close() {
        use std::sync::mpsc;
        use std::time::Duration;

        use terminal41::test_support::TestTerm;
        use winit::keyboard::Key;
        use winit::keyboard::NamedKey;

        for close_tab in [false, true] {
            let (mut host, _) = super::super::test_support::headless_host();
            let (send, actions) = mpsc::channel();
            host.render.event_tx = send;
            let tab_id = TabId(10);
            let id = ViewId(1);
            let (endpoint, _pty, _worker) = super::super::test_support::test_running_pty(
                id,
                TestTerm::new_80x24().inner,
                "exec cat",
            );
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
                    finalize_tab_recordings(
                        host,
                        TabRecordingClose::Tab {
                            tab_id,
                            views: vec![id],
                        },
                    );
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
            assert!(handle_recording_popup_key(&mut host, &enter));
            assert!(matches!(
                host.modals.recording,
                RecordingModalState::PendingClose(_)
            ));
            recorder.write_chunk(b"during ");
            assert!(handle_recording_popup_key(&mut host, &escape));
            assert!(matches!(
                actions.try_recv(),
                Ok(RenderEvent::CancelWindowClose)
            ));
            assert!(!host.input.closing_tabs.contains(&id));
            assert!(host.render.input_state.lock().modals.recording.is_none());
            assert!(recorder.is_capturing());
            recorder.write_chunk(b"after");

            request_close(&mut host);
            {
                let state = host.render.input_state.lock();
                let geometry = super::super::consent_geometry(&state, host.metrics.window_size);
                state
                    .modals
                    .recording
                    .as_ref()
                    .unwrap()
                    .view()
                    .acknowledge_if_readable(
                        geometry,
                        state.gutter_width as f32,
                        std::time::Instant::now(),
                    );
            }
            assert!(handle_recording_popup_key(&mut host, &enter));
            assert!(matches!(
                host.modals.recording,
                RecordingModalState::Finishing(_)
            ));
            assert!(handle_recording_popup_key(&mut host, &escape));
            assert!(actions.try_recv().is_err());
            let result = finished.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(result.end, RecordingEnd::Complete));
            assert_eq!(std::fs::read(path).unwrap(), b"before during after");
            settle_close_recording(&mut host, &result, &result.summary_message());
            let close = actions.try_recv().unwrap();
            if close_tab {
                assert!(
                    matches!(close, RenderEvent::CloseTabAfterRecordings(tab) if tab == tab_id)
                );
            } else {
                assert!(
                    matches!(close, RenderEvent::CloseWindowAfterRecordings(tabs) if tabs == [id])
                );
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn failed_recording_close_warns_until_the_remaining_flush_finishes() {
        use std::io;
        use std::sync::mpsc;
        use std::time::Duration;
        use std::time::Instant;

        use winit::keyboard::Key;
        use winit::keyboard::NamedKey;

        use crate::output_recording::test_support::blocked_flush;

        let timeout = Duration::from_secs(5);
        let enter = Key::Named(NamedKey::Enter);
        let close_key = |host: &mut WindowHost| {
            assert!(handle_recording_popup_key(host, &enter));
        };
        let acknowledge = |host: &WindowHost, view: &RecordingPopupView| {
            let state = host.render.input_state.lock();
            let geometry = super::super::consent_geometry(&state, host.metrics.window_size);
            view.acknowledge_if_readable(geometry, state.gutter_width as f32, Instant::now());
            assert!(view.was_presented_at(geometry, state.gutter_width as f32));
        };
        let view = |host: &WindowHost| {
            host.render
                .input_state
                .lock()
                .modals
                .recording
                .clone()
                .unwrap()
                .view()
                .clone()
        };

        for abandon in [false, true] {
            let (mut host, _) = super::super::test_support::headless_host();
            let (send, actions) = mpsc::channel();
            host.render.event_tx = send;
            host.metrics.window_size = (272, 64);
            {
                let mut state = host.render.input_state.lock();
                state.cell_width = 8;
                state.cell_height = 16;
            }
            let dir = tempfile::tempdir().unwrap();
            let start_flush = |name| {
                let (writer, gate) = blocked_flush();
                let (finish, finished) = mpsc::channel();
                let recorder = RecorderControl::new();
                recorder
                    .start(
                        PreparedRecording::with_test_writer(dir.path().join(name), writer).unwrap(),
                        move |result| finish.send(result).unwrap(),
                    )
                    .unwrap();
                let closing = recorder.begin_finish().unwrap();
                recorder.stop();
                gate.started.recv_timeout(timeout).unwrap();
                (closing, gate.release, finished)
            };
            let (failed, fail, failure) = start_flush("failed.rec");
            let (remaining, release, finished) = start_flush("remaining.rec");
            let tabs = vec![ViewId(1), ViewId(2)];
            set_test_finishing_recordings(&mut host, tabs.clone(), vec![failed, remaining]);
            fail.send(Err(io::Error::other("test flush failure")))
                .unwrap();
            let failure = failure.recv_timeout(timeout).unwrap();
            assert!(matches!(failure.end, RecordingEnd::Io(_)));
            settle_close_recording(&mut host, &failure, &failure.summary_message());
            let warning = view(&host);
            assert_eq!(
                warning.lines(),
                [
                    "Failed; still saving",
                    "Unsaved recordings may be lost",
                    "Enter: close now",
                ]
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
                settle_close_recording(&mut host, &result, &result.summary_message());
                let updated = view(&host);
                assert_eq!(
                    updated.lines(),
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
            assert!(host.render.input_state.lock().modals.recording.is_none());
        }
    }
}

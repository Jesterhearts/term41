use std::sync::atomic::Ordering;

use super::RenderHost;
use super::tab_ui::other_tab_ids;
use super::tab_ui::window_close_needs_confirmation;
#[cfg(any(target_os = "macos", test))]
use crate::app::WindowLifecycleEvent;
use crate::window_host::TabId;
use crate::window_host::TabRecordingClose;
use crate::window_host::WindowMessage;

#[derive(Default)]
pub(super) struct WindowClose {
    waiting_for_recordings: bool,
    #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
    waiting_for_confirmation: bool,
    #[cfg(any(target_os = "macos", test))]
    quit: Option<QuitReview>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum QuitReview {
    Waiting,
    Sessions,
    Recordings,
    Approved,
    Canceled,
    Committed,
}

impl WindowClose {
    pub(super) fn recordings_pending(&self) -> bool {
        self.waiting_for_recordings
    }

    pub(super) fn quit_pending(&self) -> bool {
        cfg_if::cfg_if! {
            if #[cfg(any(target_os = "macos", test))] {
                self.quit.is_some()
            } else {
                false
            }
        }
    }

    #[cfg(feature = "hardware-accelerated")]
    pub(super) fn blocks_gpu_startup(&self) -> bool {
        self.recordings_pending() || self.waiting_for_confirmation || self.quit_pending()
    }
}

impl RenderHost {
    pub(super) fn request_close_tab(
        &mut self,
        id: TabId,
    ) {
        if self.close.quit_pending() || !self.tabs.iter().any(|tab| tab.id == id) {
            self.cancel_tab_closures(vec![id]);
        } else if self.tabs.len() == 1 && !self.close.recordings_pending() {
            self.request_close_window(None);
        } else {
            self.request_tab_recording_close(TabRecordingClose::Tab(id));
        }
    }

    pub(super) fn request_close_other_tabs(
        &mut self,
        keep: TabId,
        closing: &[TabId],
    ) {
        if self.close.quit_pending() {
            self.cancel_tab_closures(closing.to_vec());
            return;
        }
        let Some(other_ids) = other_tab_ids(self.tabs.iter().map(|tab| tab.id), keep) else {
            self.cancel_tab_closures(closing.to_vec());
            return;
        };
        let (accepted, rejected): (Vec<_>, Vec<_>) = closing
            .iter()
            .copied()
            .partition(|id| other_ids.contains(id));
        if !rejected.is_empty() {
            self.cancel_tab_closures(rejected);
        }
        if !accepted.is_empty() {
            self.request_tab_recording_close(TabRecordingClose::OtherTabs {
                keep,
                tabs: accepted,
            });
        }
    }

    fn request_tab_recording_close(
        &mut self,
        close: TabRecordingClose,
    ) {
        if self.close.recordings_pending() {
            self.cancel_tab_closures(close.tabs().to_vec());
            return;
        }
        self.close.waiting_for_recordings = true;
        self.proxy
            .send_event(WindowMessage::FinalizeTabRecordings(close));
    }

    fn cancel_tab_closures(
        &self,
        tabs: Vec<TabId>,
    ) {
        self.proxy
            .send_event(WindowMessage::CancelTabClosures(tabs));
        self.sync_active_input_tab();
    }

    pub(super) fn request_close_window(
        &mut self,
        confirmed: Option<&[TabId]>,
    ) {
        if self.close.recordings_pending() {
            #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
            if confirmed.is_some() {
                self.close.waiting_for_confirmation = false;
            }
            return;
        }
        if self.confirm_close_sessions(confirmed) {
            self.close.waiting_for_recordings = true;
            self.proxy
                .send_event(WindowMessage::FinalizeRecordingsBeforeClose {
                    tabs: self.tabs.iter().map(|tab| tab.id).collect(),
                });
        }
    }

    fn confirm_close_sessions(
        &mut self,
        confirmed: Option<&[TabId]>,
    ) -> bool {
        let live_tabs: Vec<_> = self
            .tabs
            .iter()
            .filter(|tab| !tab.route.exited.load(Ordering::Acquire))
            .map(|tab| tab.id)
            .collect();
        let needs_confirmation = window_close_needs_confirmation(&live_tabs, confirmed);
        #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
        {
            self.close.waiting_for_confirmation = needs_confirmation;
        }
        if needs_confirmation {
            self.proxy
                .send_event(WindowMessage::ShowCloseWindowConfirmation(live_tabs));
        }
        !needs_confirmation
    }

    pub(super) fn confirm_window_close(
        &mut self,
        tabs: &[TabId],
    ) {
        #[cfg(any(target_os = "macos", test))]
        match self.close.quit {
            Some(QuitReview::Sessions) => {
                self.review_quit_sessions(Some(tabs));
                return;
            }
            None | Some(QuitReview::Waiting) => {}
            Some(_) => return,
        }
        self.request_close_window(Some(tabs));
    }

    pub(super) fn cancel_window_close_confirmation(&mut self) {
        #[cfg(any(feature = "hardware-accelerated", target_os = "macos", test))]
        {
            self.close.waiting_for_confirmation = false;
        }
        #[cfg(any(target_os = "macos", test))]
        self.cancel_quit_window();
    }

    pub(super) fn cancel_window_close(&mut self) {
        #[cfg(any(target_os = "macos", test))]
        self.cancel_quit_window();
        self.close.waiting_for_recordings = false;
        self.sync_active_input_tab();
    }

    pub(super) fn close_window_after_recordings(
        &mut self,
        tabs: &[TabId],
    ) {
        self.close.waiting_for_recordings = false;
        let has_later_tabs = self.tabs.iter().any(|tab| !tabs.contains(&tab.id));
        for idx in (0..self.tabs.len()).rev() {
            let id = self.tabs[idx].id;
            if tabs.contains(&id) && !self.has_uncommitted_attachment(id) {
                self.take_tab(idx, true);
            }
        }
        if has_later_tabs {
            self.sync_after_tabs_removed(0);
            #[cfg(any(target_os = "macos", test))]
            self.continue_quit_window();
        } else {
            self.should_exit = true;
        }
    }

    pub(super) fn close_tab_after_recordings(
        &mut self,
        id: TabId,
    ) {
        self.close.waiting_for_recordings = false;
        if let Some(idx) = self.tabs.iter().position(|tab| tab.id == id) {
            self.close_tab(idx);
        }
        #[cfg(any(target_os = "macos", test))]
        self.continue_quit_window();
    }

    pub(super) fn close_other_tabs_after_recordings(
        &mut self,
        keep: TabId,
        closing: &[TabId],
    ) {
        self.close.waiting_for_recordings = false;
        // The targets were fixed before draining. The preferred tab can exit
        // while we wait, and newly attached tabs are outside those targets.
        self.tabs.retain(|tab| {
            if closing.contains(&tab.id) {
                self.scripts.forget_tab(tab.id.0);
                self.proxy
                    .send_event(WindowMessage::RemoveInputEndpoint(tab.id));
                false
            } else {
                true
            }
        });
        if self.tabs.iter().any(|tab| tab.id == keep) {
            self.active_tab_id = keep;
        }
        self.sync_after_tabs_removed(0);
        #[cfg(any(target_os = "macos", test))]
        self.continue_quit_window();
    }
}

#[cfg(any(target_os = "macos", test))]
impl RenderHost {
    pub(super) fn request_quit_review(&mut self) {
        self.close.quit = Some(QuitReview::Waiting);
        self.continue_quit_window();
    }

    fn continue_quit_window(&mut self) {
        if self.close.quit == Some(QuitReview::Waiting)
            && !self.close.recordings_pending()
            && !self.should_exit
        {
            self.close.quit = Some(QuitReview::Sessions);
            if !self.close.waiting_for_confirmation {
                self.review_quit_sessions(None);
            }
        }
    }

    fn review_quit_sessions(
        &mut self,
        confirmed: Option<&[TabId]>,
    ) {
        if self.confirm_close_sessions(confirmed) {
            self.close.quit = Some(QuitReview::Recordings);
            self.proxy.send_event(WindowMessage::ReviewQuitRecordings(
                self.tabs.iter().map(|tab| tab.id).collect(),
            ));
        }
    }

    pub(super) fn approve_quit_recordings(&mut self) {
        if self.close.quit == Some(QuitReview::Recordings) {
            self.close.quit = Some(QuitReview::Approved);
            self.proxy
                .send_lifecycle_event(WindowLifecycleEvent::QuitWindowApproved);
        }
    }

    pub(super) fn cancel_quit_window(&mut self) {
        if matches!(
            self.close.quit,
            Some(QuitReview::Waiting | QuitReview::Sessions | QuitReview::Recordings)
        ) {
            self.close.quit = Some(QuitReview::Canceled);
            self.proxy
                .send_lifecycle_event(WindowLifecycleEvent::QuitWindowCanceled);
        }
    }

    pub(super) fn reset_quit_window(&mut self) {
        self.close.quit = None;
    }

    pub(super) fn commit_quit_window(&mut self) {
        if self.close.quit == Some(QuitReview::Approved) {
            self.close.quit = Some(QuitReview::Committed);
            self.close.waiting_for_recordings = true;
            self.proxy.send_event(WindowMessage::FinalizeQuitRecordings(
                self.tabs.iter().map(|tab| tab.id).collect(),
            ));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use super::*;
    use crate::app::AppEvent;
    use crate::output_recording::PreparedRecording;
    use crate::output_recording::RecordingEnd;
    use crate::renderer::RenderEvent;
    use crate::renderer::test_support::connect_renderer;
    use crate::renderer::test_support::tab_from_pty;
    use crate::window_host::RecordingPopupState;
    use crate::window_host::WindowHost;
    use crate::window_host::confirm_recording_close;
    use crate::window_host::headless_host;
    use crate::window_host::settle_close_recording;
    use crate::window_host::test_running_pty;

    fn window_with_tabs(ids: &[TabId]) -> (WindowHost, RenderHost, mpsc::Receiver<AppEvent>) {
        let (mut window, messages) = headless_host();
        let mut renderer = connect_renderer(&mut window, ids[0]);
        let tabs = ids
            .iter()
            .map(|&id| {
                let (endpoint, pty, worker) =
                    test_running_pty(id, TestTerm::new_80x24().inner, "exec cat");
                let tab = tab_from_pty(id, &endpoint, pty, worker);
                window.input.endpoints.insert(id, endpoint);
                tab
            })
            .collect();
        renderer.accept_startup_tabs(tabs);
        messages.try_iter().for_each(drop);
        (window, renderer, messages)
    }

    #[test]
    fn quit_reviews_remaining_tabs_after_tab_recording_finalization() {
        let [keep, closing] = [TabId(1), TabId(2)];
        let (mut window, mut renderer, messages) = window_with_tabs(&[keep, closing]);
        let dir = tempfile::tempdir().unwrap();
        let (finished, completed) = mpsc::channel();
        let recorder = &window.input.endpoints[&closing].recorder;
        recorder
            .start(
                PreparedRecording::with_test_writer(dir.path().join("tab.rec"), std::io::sink())
                    .unwrap(),
                move |result| finished.send(result).unwrap(),
            )
            .unwrap();
        recorder.write_chunk(b"before Quit");

        renderer.handle_render_event(&RenderEvent::CloseTab(closing));
        let Ok(AppEvent::Window(
            _,
            finalize @ WindowMessage::FinalizeTabRecordings(TabRecordingClose::Tab(id)),
        )) = messages.try_recv()
        else {
            panic!("expected the window to finalize the closing tab's recording");
        };
        assert_eq!(id, closing);
        window.handle_message(finalize).unwrap();
        confirm_recording_close(&mut window);
        assert!(matches!(
            window.modals.recording_popup,
            Some(RecordingPopupState::FinishingWindow { .. })
        ));

        // Deliver the recording result after Quit arrives at the renderer.
        renderer.handle_render_event(&RenderEvent::ReviewQuitWindow);
        assert_eq!(renderer.tabs.len(), 2);
        assert!(messages.try_recv().is_err());

        let result = completed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(result.end, RecordingEnd::Complete));
        settle_close_recording(&mut window, &result);
        renderer.drain_render_events();
        assert_eq!(renderer.tabs.len(), 1);
        assert_eq!(renderer.tabs[0].id, keep);
        assert!(!renderer.should_exit);
        assert!(matches!(
            messages.try_recv(),
            Ok(AppEvent::Window(_, WindowMessage::RemoveInputEndpoint(id))) if id == closing
        ));
        let review = messages
            .try_iter()
            .find_map(|event| match event {
                AppEvent::Window(_, review @ WindowMessage::ReviewQuitRecordings(_)) => {
                    Some(review)
                }
                AppEvent::Window(_, WindowMessage::ShowCloseWindowConfirmation(_)) => {
                    panic!("Quit reviewed the closing tab before it was removed");
                }
                _ => None,
            })
            .expect("expected a recording review for the remaining tab");
        assert!(matches!(&review, WindowMessage::ReviewQuitRecordings(tabs) if tabs == &[keep]));
        window.handle_message(review).unwrap();
        renderer.drain_render_events();
        assert!(matches!(
            messages.try_recv(),
            Ok(AppEvent::WindowLifecycle(
                _,
                WindowLifecycleEvent::QuitWindowApproved
            ))
        ));
        assert!(messages.try_recv().is_err());
        renderer.handle_render_event(&RenderEvent::CommitQuitWindow);
        assert!(matches!(
            messages.try_recv(),
            Ok(AppEvent::Window(_, WindowMessage::FinalizeQuitRecordings(tabs))) if tabs == [keep]
        ));
    }

    #[test]
    fn canceling_an_existing_close_review_cancels_quit_and_allows_a_fresh_review() {
        let ids = [TabId(1), TabId(2)];
        let (_window, mut renderer, messages) = window_with_tabs(&ids);
        renderer.request_close_window(None);
        assert!(matches!(
            messages.try_recv(),
            Ok(AppEvent::Window(_, WindowMessage::ShowCloseWindowConfirmation(tabs))) if tabs == ids
        ));
        renderer.handle_render_event(&RenderEvent::ReviewQuitWindow);
        assert!(messages.try_recv().is_err());

        renderer.handle_render_event(&RenderEvent::CloseWindowConfirmationCanceled);
        assert!(matches!(
            messages.try_recv(),
            Ok(AppEvent::WindowLifecycle(
                _,
                WindowLifecycleEvent::QuitWindowCanceled
            ))
        ));
        renderer.handle_render_event(&RenderEvent::CloseWindowConfirmed(ids.to_vec()));
        renderer.handle_render_event(&RenderEvent::CommitQuitWindow);
        assert!(messages.try_recv().is_err());
        assert!(!renderer.should_exit);
        assert_eq!(renderer.tabs.len(), 2);

        renderer.handle_render_event(&RenderEvent::CancelQuitWindow);
        renderer.handle_render_event(&RenderEvent::ReviewQuitWindow);
        assert!(matches!(
            messages.try_recv(),
            Ok(AppEvent::Window(_, WindowMessage::ShowCloseWindowConfirmation(tabs))) if tabs == ids
        ));
    }
}

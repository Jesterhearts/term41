use std::sync::atomic::Ordering;

use super::TabId;
use super::TabRecordingClose;
use super::ViewId;
use super::WindowHost;
use super::state::CloseConfirmationScope;
use crate::app_events::WindowLifecycleEvent;
use crate::renderer::tab_ui::other_tab_ids;
use crate::renderer::tab_ui::window_close_needs_confirmation;
use crate::split_state::PaneRemoval;

#[derive(Default)]
pub(crate) struct WindowClose {
    waiting_for_recordings: bool,
    waiting_for_confirmation: bool,
    closing_last_tab: Option<TabId>,
    quit: Option<QuitReview>,
}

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
    pub(crate) fn recordings_pending(&self) -> bool {
        self.waiting_for_recordings
    }

    #[cfg(test)]
    pub(crate) fn set_waiting_for_recordings_for_test(
        &mut self,
        waiting: bool,
    ) {
        self.waiting_for_recordings = waiting;
    }

    pub(crate) fn quit_pending(&self) -> bool {
        self.quit.is_some()
    }

    pub(crate) fn blocks_child_exit(&self) -> bool {
        self.recordings_pending() || self.waiting_for_confirmation || self.quit_pending()
    }

    #[cfg(feature = "hardware-accelerated")]
    pub(crate) fn blocks_gpu_startup(&self) -> bool {
        self.blocks_child_exit()
    }
}

impl WindowHost {
    pub(crate) fn request_close_tab_sync(
        &mut self,
        tab_id: TabId,
        marked_views: Vec<ViewId>,
    ) {
        // Intentional policy: unpresented windows reject per-tab/pane close
        // requests until their first frame presents (whole-window close via
        // CloseRequested still works and preserves moved tabs for recovery).
        let views = self.session.splits.panes_in_tab(tab_id);
        if !self.is_launch_presented() || self.session.close.quit_pending() || views.is_empty() {
            self.cancel_tab_closures(&marked_views);
        } else if views.len() == self.session.tabs.len() && !self.session.close.recordings_pending()
        {
            if self.confirm_close_views(&views, None, CloseConfirmationScope::Tab) {
                self.request_tab_recording_close(
                    TabRecordingClose::Tab { tab_id, views },
                    &marked_views,
                );
            } else {
                self.session.close.closing_last_tab = Some(tab_id);
            }
        } else {
            self.request_tab_recording_close(
                TabRecordingClose::Tab { tab_id, views },
                &marked_views,
            );
        }
    }

    pub(crate) fn request_close_pane_sync(
        &mut self,
        view_id: ViewId,
    ) {
        if !self.is_launch_presented()
            || self.session.close.quit_pending()
            || !self.session.tabs.iter().any(|tab| tab.id == view_id)
        {
            self.cancel_tab_closures(&[view_id]);
        } else if !self.session.splits.is_pane_split(view_id) {
            if let Some(tab_id) = self.session.splits.tab_id_for_pane(view_id) {
                self.request_tab_recording_close(
                    TabRecordingClose::Tab {
                        tab_id,
                        views: vec![view_id],
                    },
                    &[view_id],
                );
            } else {
                self.cancel_tab_closures(&[view_id]);
            }
        } else {
            self.request_tab_recording_close(TabRecordingClose::Pane(view_id), &[view_id]);
        }
    }

    pub(crate) fn request_close_other_tabs_sync(
        &mut self,
        keep: TabId,
        closing: Vec<(TabId, Vec<ViewId>)>,
    ) {
        let marked_views = |requests: &[(TabId, Vec<ViewId>)]| -> Vec<ViewId> {
            requests
                .iter()
                .flat_map(|(_, views)| views.iter().copied())
                .collect()
        };
        if !self.is_launch_presented() || self.session.close.quit_pending() {
            self.cancel_tab_closures(&marked_views(&closing));
            return;
        }
        let Some(other_ids) = other_tab_ids(self.session.splits.tab_ids().into_iter(), keep) else {
            self.cancel_tab_closures(&marked_views(&closing));
            return;
        };
        let (accepted, rejected): (Vec<_>, Vec<_>) = closing
            .into_iter()
            .partition(|(tab_id, _)| other_ids.contains(tab_id));
        if !rejected.is_empty() {
            self.cancel_tab_closures(&marked_views(&rejected));
        }
        if !accepted.is_empty() {
            let tabs: Vec<TabId> = accepted.iter().map(|(tab_id, _)| *tab_id).collect();
            let views = tabs
                .iter()
                .flat_map(|&tab_id| self.session.splits.panes_in_tab(tab_id))
                .collect();
            let cancel_views = marked_views(&accepted);
            self.request_tab_recording_close(
                TabRecordingClose::OtherTabs { keep, tabs, views },
                &cancel_views,
            );
        }
    }

    fn request_tab_recording_close(
        &mut self,
        close: TabRecordingClose,
        cancel_views: &[ViewId],
    ) {
        if self.session.close.recordings_pending() {
            self.cancel_tab_closures(cancel_views);
            return;
        }
        self.session.close.waiting_for_recordings = true;
        super::recording::finalize_tab_recordings(self, close);
    }

    fn cancel_tab_closures(
        &mut self,
        tabs: &[ViewId],
    ) {
        for &id in tabs {
            self.input.closing_tabs.remove(&id);
        }
        self.sync_active_input_tab();
    }

    pub(crate) fn request_close_window_sync(
        &mut self,
        confirmed: Option<&[ViewId]>,
    ) {
        if self.session.close.quit_pending() && confirmed.is_none() {
            return;
        }
        self.session.close.closing_last_tab = None;
        if self.session.close.recordings_pending() {
            if confirmed.is_some() {
                self.session.close.waiting_for_confirmation = false;
            }
            return;
        }
        if self.confirm_close_sessions(confirmed) {
            self.session.close.waiting_for_recordings = true;
            let tabs = self.session.tabs.iter().map(|tab| tab.id).collect();
            super::recording::finalize_recordings_before_close(self, tabs);
        }
    }

    fn confirm_close_sessions(
        &mut self,
        confirmed: Option<&[ViewId]>,
    ) -> bool {
        let all_views: Vec<_> = self.session.tabs.iter().map(|tab| tab.id).collect();
        self.confirm_close_views(&all_views, confirmed, CloseConfirmationScope::Window)
    }

    fn confirm_close_views(
        &mut self,
        views: &[ViewId],
        confirmed: Option<&[ViewId]>,
        scope: CloseConfirmationScope,
    ) -> bool {
        let live_tabs: Vec<_> = self
            .session
            .tabs
            .iter()
            .filter(|tab| views.contains(&tab.id) && !tab.route.exited.load(Ordering::Acquire))
            .map(|tab| tab.id)
            .collect();
        let needs_confirmation = window_close_needs_confirmation(&live_tabs, confirmed);
        self.session.close.waiting_for_confirmation = needs_confirmation;
        if needs_confirmation {
            super::modals::open_close_window_confirmation(self, live_tabs, scope);
        }
        !needs_confirmation
    }

    pub(crate) fn confirm_window_close(
        &mut self,
        tabs: &[ViewId],
    ) {
        match self.session.close.quit {
            Some(QuitReview::Sessions) => {
                self.review_quit_sessions(Some(tabs));
                return;
            }
            None | Some(QuitReview::Waiting) => {}
            Some(_) => return,
        }
        if let Some(tab_id) = self.session.close.closing_last_tab {
            let views = self.session.splits.panes_in_tab(tab_id);
            if views.is_empty() {
                self.session.close.waiting_for_confirmation = false;
                self.session.close.closing_last_tab = None;
                self.resume_after_close_review();
                self.exit_if_no_tabs_or_launches();
                return;
            }
            if self.confirm_close_views(&views, Some(tabs), CloseConfirmationScope::Tab) {
                self.session.close.closing_last_tab = None;
                self.request_tab_recording_close(
                    TabRecordingClose::Tab {
                        tab_id,
                        views: views.clone(),
                    },
                    &views,
                );
            }
            return;
        }
        self.request_close_window_sync(Some(tabs));
    }

    pub(crate) fn cancel_window_close_confirmation(&mut self) {
        self.session.close.waiting_for_confirmation = false;
        self.session.close.closing_last_tab = None;
        if !self.session.close.recordings_pending() && !self.input.closing_tabs.is_empty() {
            self.input.closing_tabs.clear();
            self.sync_active_input_tab();
        }
        self.cancel_quit_window();
        self.resume_after_close_review();
    }

    pub(crate) fn cancel_window_close(&mut self) {
        self.cancel_quit_window();
        self.session.close.waiting_for_recordings = false;
        self.session.close.closing_last_tab = None;
        self.input.closing_tabs.clear();
        self.sync_active_input_tab();
        self.resume_after_close_review();
    }

    pub(crate) fn close_window_after_recordings(
        &mut self,
        tabs: &[ViewId],
    ) {
        self.session.close.waiting_for_recordings = false;
        self.session.close.closing_last_tab = None;
        if self.session.awaiting_transfer_presentation {
            // Keep tabs attached on an unpresented transfer window so
            // AppHost::close_window can recover any unpresented moved tab back
            // to its source window.
            self.mark_should_exit();
            return;
        }
        let has_later_tabs = self.session.tabs.iter().any(|tab| !tabs.contains(&tab.id));
        for idx in (0..self.session.tabs.len()).rev() {
            let id = self.session.tabs[idx].id;
            if tabs.contains(&id) {
                self.take_tab(idx, true);
            }
        }
        if has_later_tabs {
            self.sync_after_tabs_removed(0, PaneRemoval::NotFound);
            self.continue_quit_window();
            self.resume_after_close_review();
        } else {
            self.mark_should_exit();
        }
    }

    pub(crate) fn close_tab_after_recordings(
        &mut self,
        id: TabId,
    ) {
        self.session.close.waiting_for_recordings = false;
        self.close_tab_group(id);
        self.continue_quit_window();
        self.resume_after_close_review();
    }

    pub(crate) fn close_pane_after_recordings(
        &mut self,
        id: ViewId,
    ) {
        self.session.close.waiting_for_recordings = false;
        if let Some(idx) = self.session.tabs.iter().position(|tab| tab.id == id) {
            self.close_tab_at(idx);
        }
        self.continue_quit_window();
        self.resume_after_close_review();
    }

    pub(crate) fn close_other_tabs_after_recordings(
        &mut self,
        keep: TabId,
        closing: &[TabId],
    ) {
        self.session.close.waiting_for_recordings = false;
        let closing_views: Vec<ViewId> = closing
            .iter()
            .flat_map(|&tab_id| self.session.splits.panes_in_tab(tab_id))
            .collect();
        // The targets were fixed before draining. The preferred tab can exit
        // while we wait, and newly attached tabs are outside those targets.
        for idx in (0..self.session.tabs.len()).rev() {
            let id = self.session.tabs[idx].id;
            if closing_views.contains(&id) {
                self.take_tab(idx, true);
            }
        }
        if let Some(keep_view) = self.session.splits.focused_pane_of_tab(keep)
            && self.session.tabs.iter().any(|tab| tab.id == keep_view)
        {
            self.session.active_tab_id = keep_view;
        }
        self.sync_after_tabs_removed(0, PaneRemoval::NotFound);
        self.continue_quit_window();
        self.resume_after_close_review();
    }

    pub(crate) fn review_quit_window(&mut self) {
        self.session.close.quit = Some(QuitReview::Waiting);
        self.continue_quit_window();
    }

    fn continue_quit_window(&mut self) {
        if self.session.close.quit == Some(QuitReview::Waiting)
            && !self.session.close.recordings_pending()
            && !self.session.should_exit
        {
            self.session.close.quit = Some(QuitReview::Sessions);
            if !self.session.close.waiting_for_confirmation
                || self.session.close.closing_last_tab.is_some()
            {
                self.review_quit_sessions(None);
            }
        }
    }

    fn review_quit_sessions(
        &mut self,
        confirmed: Option<&[ViewId]>,
    ) {
        self.session.close.closing_last_tab = None;
        if self.confirm_close_sessions(confirmed) {
            self.session.close.quit = Some(QuitReview::Recordings);
            let tabs = self.session.tabs.iter().map(|tab| tab.id).collect();
            super::recording::review_quit_recordings(self, tabs);
        }
    }

    pub(crate) fn approve_quit_recordings(&mut self) {
        if self.session.close.quit == Some(QuitReview::Recordings) {
            self.session.close.quit = Some(QuitReview::Approved);
            self.render
                .event_proxy
                .send_lifecycle_event(WindowLifecycleEvent::QuitWindowApproved);
        }
    }

    pub(crate) fn cancel_quit_window(&mut self) {
        if matches!(
            self.session.close.quit,
            Some(QuitReview::Waiting | QuitReview::Sessions | QuitReview::Recordings)
        ) {
            self.session.close.quit = Some(QuitReview::Canceled);
            self.render
                .event_proxy
                .send_lifecycle_event(WindowLifecycleEvent::QuitWindowCanceled);
        }
    }

    pub(crate) fn reset_quit_window(&mut self) {
        self.session.close.quit = None;
        self.session.close.closing_last_tab = None;
        if !self.session.close.recordings_pending() && !self.input.closing_tabs.is_empty() {
            self.input.closing_tabs.clear();
            self.sync_active_input_tab();
        }
        self.resume_after_close_review();
    }

    fn resume_after_close_review(&mut self) {
        self.advance_tab_launches();
        self.finish_unblocked_gpu_handoff();
        self.drain_child_exit_notifications();
    }

    pub(crate) fn commit_quit_window(&mut self) {
        if self.session.close.quit == Some(QuitReview::Approved) {
            self.session.close.quit = Some(QuitReview::Committed);
            self.session.close.waiting_for_recordings = true;
            let tabs = self.session.tabs.iter().map(|tab| tab.id).collect();
            super::recording::finalize_quit_recordings(self, tabs);
        }
    }

    pub(super) fn finish_unblocked_gpu_handoff(&mut self) {
        #[cfg(feature = "hardware-accelerated")]
        if let Err(error) = self.maybe_finish_pending_gpu_handoff() {
            self.render
                .event_proxy
                .send_lifecycle_event(WindowLifecycleEvent::CloseWindow(Err(error)));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use terminal41::test_support::TestTerm;

    use super::*;
    use crate::app_events::AppEvent;
    use crate::output_recording::PreparedRecording;
    use crate::output_recording::RecordingEnd;
    use crate::renderer::test_support::tab_from_pty;
    use crate::window_host::RecordingModalState;
    use crate::window_host::confirm_recording_close;
    use crate::window_host::headless_host;
    use crate::window_host::settle_close_recording;
    use crate::window_host::test_running_pty;

    fn window_with_tabs(ids: &[ViewId]) -> (WindowHost, mpsc::Receiver<AppEvent>) {
        let (mut window, messages) = headless_host();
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
        window.install_test_tabs(tabs);
        messages.try_iter().for_each(drop);
        (window, messages)
    }

    #[test]
    fn quit_reviews_remaining_tabs_after_tab_recording_finalization() {
        let [first, second, third] = [ViewId(1), ViewId(2), ViewId(3)];
        let (mut window, messages) = window_with_tabs(&[first, second, third]);
        let recording = tempfile::NamedTempFile::new().unwrap();
        let (done, finished) = mpsc::channel();
        window
            .input
            .endpoints
            .get_mut(&first)
            .unwrap()
            .recorder
            .start(
                PreparedRecording::with_test_writer(recording.path().to_path_buf(), Vec::new())
                    .unwrap(),
                move |result| {
                    let _ = done.send(result);
                },
            )
            .unwrap();

        let first_tab = window.session.splits.tab_id_for_pane(first).unwrap();
        crate::window_host::events::request_close_tab(&mut window, first_tab);
        assert!(matches!(
            window.modals.recording,
            RecordingModalState::PendingClose(_)
        ));
        confirm_recording_close(&mut window);

        window.review_quit_window();
        assert!(window.modals.confirmation.is_none());

        let result = finished.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(result.end, RecordingEnd::Complete));
        settle_close_recording(&mut window, &result, &result.summary_message());

        assert_eq!(window.session.tabs.len(), 2);
        assert!(matches!(
            window.modals.confirmation,
            Some(crate::window_host::state::Confirmation::CloseWindow(ref tabs))
                if tabs == &[second, third]
        ));
        assert!(messages.try_iter().all(|event| !matches!(
            event,
            AppEvent::WindowLifecycle(_, WindowLifecycleEvent::QuitWindowApproved)
        )));
    }

    #[test]
    fn canceling_an_existing_close_review_cancels_quit_and_allows_a_fresh_review() {
        let [first, second] = [ViewId(1), ViewId(2)];
        let (mut window, messages) = window_with_tabs(&[first, second]);

        window.request_close_window_sync(None);
        assert!(window.modals.confirmation.is_some());

        window.review_quit_window();
        crate::window_host::modals::cancel_confirmation(&mut window);
        assert!(messages.try_iter().any(|event| matches!(
            event,
            AppEvent::WindowLifecycle(_, WindowLifecycleEvent::QuitWindowCanceled)
        )));

        window.reset_quit_window();
        window.review_quit_window();
        assert!(matches!(
            window.modals.confirmation,
            Some(crate::window_host::state::Confirmation::CloseWindow(ref tabs))
                if tabs == &[first, second]
        ));
    }

    #[test]
    fn resetting_quit_review_resumes_paused_tab_launches() {
        let [first, second] = [ViewId(1), ViewId(2)];
        let (mut window, _messages) = window_with_tabs(&[first, second]);
        window.session.tab_launches.fail_spawns = true;

        window.review_quit_window();
        assert!(window.session.close.quit_pending());
        crate::window_host::events::queue_input_tab(
            &mut window,
            Default::default(),
            crate::window_host::NewTabPlacement::End,
        );
        // Queued launch is paused while quit review is active.
        assert!(window.session.tab_launches.has_pending());
        assert_eq!(window.session.tab_launches.failure_count, 0);

        crate::window_host::modals::cancel_confirmation(&mut window);
        window.reset_quit_window();
        // Resetting quit review immediately drains and advances the queued
        // launch (which triggers our deterministic test spawn failure).
        assert_eq!(window.session.tab_launches.failure_count, 1);
        assert!(!window.session.tab_launches.has_pending());
    }

    #[test]
    fn resetting_inherited_quit_review_restores_closing_tab_input() {
        let [pane_a, pane_b] = [ViewId(1), ViewId(2)];
        let (mut window, _messages) = headless_host();
        let tab_id = TabId(10);
        let (e1, p1, w1) = test_running_pty(pane_a, TestTerm::new_80x24().inner, "exec cat");
        let (e2, p2, w2) = test_running_pty(pane_b, TestTerm::new_80x24().inner, "exec cat");
        let t1 = tab_from_pty(pane_a, &e1, p1, w1);
        let mut t2 = tab_from_pty(pane_b, &e2, p2, w2);
        window.input.endpoints.insert(pane_a, e1);
        window.input.endpoints.insert(pane_b, e2);
        window.install_test_tabs_with_ids(vec![(tab_id, t1)]);
        assert!(window.session.splits.split_pane(
            pane_a,
            term41::split::SplitAxis::Horizontal,
            pane_b
        ));
        t2.bind_presentation_owner();
        window.session.tabs.push(t2);
        window.sync_input_state();
        window.sync_active_input_tab();

        // Start a last-split-tab close confirmation, then let Quit inherit it.
        // Quit must refresh the dialog wording from tab scope to window scope.
        crate::window_host::events::request_close_tab(&mut window, tab_id);
        assert!(!window.input.closing_tabs.is_empty());
        assert_eq!(
            window
                .render
                .input_state
                .lock()
                .modals
                .confirmation
                .as_ref()
                .unwrap()
                .message(),
            "Enter closes this tab and its sessions. Escape cancels."
        );
        window.review_quit_window();
        assert_eq!(
            window
                .render
                .input_state
                .lock()
                .modals
                .confirmation
                .as_ref()
                .unwrap()
                .message(),
            "Enter closes this window and its sessions. Escape cancels."
        );
        window.confirm_window_close(&[pane_a, pane_b]);
        window.reset_quit_window();

        assert!(window.input.closing_tabs.is_empty());
        assert!(window.input.active_tab.is_some());
        assert!(!window.session.close.blocks_child_exit());
    }

    #[test]
    fn canceling_replacement_window_close_restores_closing_tab_input() {
        let [pane_a, pane_b] = [ViewId(1), ViewId(2)];
        let (mut window, _messages) = headless_host();
        let tab_id = TabId(10);
        let (e1, p1, w1) = test_running_pty(pane_a, TestTerm::new_80x24().inner, "exec cat");
        let (e2, p2, w2) = test_running_pty(pane_b, TestTerm::new_80x24().inner, "exec cat");
        let t1 = tab_from_pty(pane_a, &e1, p1, w1);
        let mut t2 = tab_from_pty(pane_b, &e2, p2, w2);
        window.input.endpoints.insert(pane_a, e1);
        window.input.endpoints.insert(pane_b, e2);
        window.install_test_tabs_with_ids(vec![(tab_id, t1)]);
        assert!(window.session.splits.split_pane(
            pane_a,
            term41::split::SplitAxis::Horizontal,
            pane_b
        ));
        t2.bind_presentation_owner();
        window.session.tabs.push(t2);
        window.sync_input_state();
        window.sync_active_input_tab();

        let recording = tempfile::NamedTempFile::new().unwrap();
        window
            .input
            .endpoints
            .get_mut(&pane_a)
            .unwrap()
            .recorder
            .start(
                PreparedRecording::with_test_writer(recording.path().to_path_buf(), Vec::new())
                    .unwrap(),
                |_| {},
            )
            .unwrap();

        // Start a last-tab confirmation, replace it with a window close,
        // confirm sessions (opening the recording close prompt), then cancel
        // the recording prompt. Surviving panes must regain terminal input.
        crate::window_host::events::request_close_tab(&mut window, tab_id);
        window.request_close_window_sync(None);
        window.confirm_window_close(&[pane_a, pane_b]);
        assert!(matches!(
            window.modals.recording,
            RecordingModalState::PendingClose(_)
        ));
        crate::window_host::recording::cancel_recording_close(&mut window);
        assert!(window.input.closing_tabs.is_empty());
        assert!(window.input.active_tab.is_some());
    }

    #[test]
    fn window_close_replacing_last_tab_confirmation_exits_despite_pending_launch() {
        let [pane_a, pane_b] = [ViewId(1), ViewId(2)];
        let (mut window, _messages) = headless_host();
        window.session.tab_launches.pause_spawns = true;
        let tab_id = TabId(10);
        let (e1, p1, w1) = test_running_pty(pane_a, TestTerm::new_80x24().inner, "exec cat");
        let (e2, p2, w2) = test_running_pty(pane_b, TestTerm::new_80x24().inner, "exec cat");
        let t1 = tab_from_pty(pane_a, &e1, p1, w1);
        let mut t2 = tab_from_pty(pane_b, &e2, p2, w2);
        window.input.endpoints.insert(pane_a, e1);
        window.input.endpoints.insert(pane_b, e2);
        window.install_test_tabs_with_ids(vec![(tab_id, t1)]);
        assert!(window.session.splits.split_pane(
            pane_a,
            term41::split::SplitAxis::Horizontal,
            pane_b
        ));
        t2.bind_presentation_owner();
        window.session.tabs.push(t2);
        window.sync_input_state();
        window.sync_active_input_tab();

        crate::window_host::events::queue_input_tab(
            &mut window,
            Default::default(),
            crate::window_host::NewTabPlacement::End,
        );
        assert!(window.session.tab_launches.has_pending());

        // Start a last-tab confirmation, then replace it with an explicit
        // whole-window close request. Confirming must close the window rather
        // than inferring a tab close from input.closing_tabs.
        crate::window_host::events::request_close_tab(&mut window, tab_id);
        assert!(!window.input.closing_tabs.is_empty());
        window.request_close_window_sync(None);
        window.confirm_window_close(&[pane_a, pane_b]);
        assert!(window.session.should_exit);
    }
}

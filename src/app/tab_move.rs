use std::collections::HashMap;
use std::time::Instant;

use winit::window::WindowId;

use super::WindowAddress;
use super::WindowTable;
use super::launch::PreparationDeadline;
use crate::app_events::PreparedWindow;
use crate::app_events::WindowPosition;
use crate::session::LaunchFailure;
use crate::session::TabDestination;
use crate::session::TabGroup;
use crate::session::TabRestore;
use crate::window_host::DetachedTransfer;
use crate::window_host::TabId;
use crate::window_host::TabMessage;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::WindowMessage;
use crate::window_host::open_window_picker;

#[derive(Default)]
pub(super) struct TabMoveState {
    pub(super) pending_moves: HashMap<TabId, PendingMove>,
    #[cfg(target_os = "linux")]
    pub(super) move_focus_checks: HashMap<WindowAddress, (WindowAddress, Instant)>,
}

pub(super) enum MoveDestination {
    NewWindow(Option<WindowPosition>),
    Existing {
        window: WindowAddress,
        before: Option<TabId>,
    },
}

#[derive(Clone, Copy)]
pub(super) struct MoveOrigin {
    source: WindowAddress,
    restore: TabRestore,
    focus: Option<u64>,
}

struct MovePreparation {
    origin: MoveOrigin,
    // A late worker can finish after another attempt to move the same tab.
    request: u64,
    task: PreparationDeadline,
    group: Box<TabGroup>,
    pending_messages: Vec<(ViewId, TabMessage)>,
}

pub(super) struct PreparedMove {
    pub(super) origin: MoveOrigin,
    pub(super) group: TabGroup,
    pub(super) pending_messages: Vec<(ViewId, TabMessage)>,
    pub(super) prepared: Box<PreparedWindow>,
}

struct PendingPresentation {
    origin: MoveOrigin,
    target: WindowAddress,
    views: Vec<ViewId>,
    visible_views: Vec<ViewId>,
}

enum MovePhase {
    Preparing(MovePreparation),
    AwaitingPresentation(PendingPresentation),
}

pub(super) struct PendingMove(MovePhase);

impl PendingMove {
    fn source(&self) -> WindowAddress {
        match &self.0 {
            MovePhase::Preparing(preparation) => preparation.origin.source,
            MovePhase::AwaitingPresentation(pending) => pending.origin.source,
        }
    }

    fn preparation(&self) -> Option<&MovePreparation> {
        match &self.0 {
            MovePhase::Preparing(preparation) => Some(preparation),
            MovePhase::AwaitingPresentation(_) => None,
        }
    }

    fn awaiting_presentation(&self) -> Option<&PendingPresentation> {
        match &self.0 {
            MovePhase::AwaitingPresentation(pending) => Some(pending),
            MovePhase::Preparing(_) => None,
        }
    }
}

impl From<TabDestination> for MoveDestination {
    fn from(destination: TabDestination) -> Self {
        match destination {
            TabDestination::NewWindow(position) => {
                Self::NewWindow(position.map(WindowPosition::Physical))
            }
            TabDestination::Existing { window, before } => Self::Existing { window, before },
        }
    }
}

pub(super) struct NewWindowMove {
    pub(super) id: TabId,
    origin: MoveOrigin,
    group: TabGroup,
    pub(super) position: Option<WindowPosition>,
    pub(super) launch: crate::window_host::SessionLaunchData,
}

impl WindowTable {
    pub(super) fn pick_tab_destination(
        &mut self,
        source: WindowAddress,
        id: TabId,
    ) {
        let mut windows: Vec<_> = self
            .windows
            .values()
            .filter_map(|host| {
                let address = host.address();
                let window = host.window.as_ref()?;
                (address != source
                    && host.tab_count() != 0
                    && !host.session.should_exit
                    && host.is_launch_presented())
                .then(|| {
                    (
                        address,
                        format!("Window {}: {}", address.generation + 1, window.title()),
                    )
                })
            })
            .collect();
        windows.sort_by_key(|(address, _)| address.generation);
        if let Some(host) = self.get_mut(source) {
            open_window_picker(host, id, windows);
        }
    }
}

impl TabMoveState {
    /// Synchronously detach `id` from `source`. Moves to an existing window
    /// require the destination to have presented its first frame and complete
    /// immediately on the UI thread. Moves to a new window return
    /// `Some(NewWindowMove)` so `AppHost` can prepare a transfer window that
    /// enters `AwaitingPresentation` until its first frame paints.
    pub(super) fn begin_tab_move(
        &mut self,
        windows: &mut WindowTable,
        quit: &super::quit::Quit,
        source: WindowAddress,
        id: TabId,
        destination: MoveDestination,
    ) -> Option<NewWindowMove> {
        if !matches!(quit, super::quit::Quit::Idle) || self.pending_moves.contains_key(&id) {
            return None;
        }
        if let MoveDestination::Existing { window, .. } = destination {
            let reason = if window == source {
                Some("That window is no longer open")
            } else {
                match windows.get(window) {
                    None => Some("That window is no longer open"),
                    Some(host) if host.session.should_exit => Some("That window is no longer open"),
                    // Intentional policy: existing windows must present their
                    // first frame before accepting dropped tabs so only newly
                    // created transfer windows can hold unpresented moves.
                    Some(host) if !host.is_launch_presented() => {
                        Some("That window is not ready to accept a tab yet")
                    }
                    Some(_) => None,
                }
            };
            if let Some(message) = reason {
                if let Some(host) = windows.get_mut(source) {
                    let _ = host.handle_message(WindowMessage::ShowToast(message.into()));
                }
                return None;
            }
        }
        let target_focus = match destination {
            MoveDestination::Existing { window, .. } => windows
                .get(window)
                .and_then(WindowHost::tab_transfer_focus_generation),
            MoveDestination::NewWindow(_) => None,
        };
        let (source_focus, detached) = {
            let host = windows.get_mut(source)?;
            if host.session.should_exit || !host.has_tab(id) {
                return None;
            }
            let focus = host.tab_transfer_focus_generation();
            let detached = host.detach_tab_for_move(id)?;
            (focus, detached)
        };
        let launch = detached.launch();
        let DetachedTransfer { group, restore } = detached;
        let origin = MoveOrigin {
            source,
            restore,
            focus: source_focus,
        };
        if !can_present_moved_tab(&group) {
            self.restore_tab(windows, origin, group, Vec::new(), None);
            return None;
        }
        match destination {
            MoveDestination::Existing { window, before } => {
                self.attach_moved_tab(
                    windows,
                    id,
                    origin,
                    group,
                    Vec::new(),
                    window,
                    before,
                    target_focus,
                );
                None
            }
            MoveDestination::NewWindow(position) => Some(NewWindowMove {
                id,
                origin,
                group,
                position,
                launch,
            }),
        }
    }

    pub(super) fn track_new_window_move(
        &mut self,
        windows: &mut WindowTable,
        moved: NewWindowMove,
        preparation: std::io::Result<(u64, PreparationDeadline)>,
    ) {
        let NewWindowMove {
            id, origin, group, ..
        } = moved;
        match preparation {
            Ok((request, task)) => {
                self.pending_moves.insert(
                    id,
                    PendingMove(MovePhase::Preparing(MovePreparation {
                        origin,
                        request,
                        task,
                        group: Box::new(group),
                        pending_messages: Vec::new(),
                    })),
                );
            }
            Err(error) => {
                warn!("failed to prepare window for moved tab: {error}");
                self.restore_tab(windows, origin, group, Vec::new(), None);
            }
        }
    }

    pub(super) fn buffer_tab_message(
        &mut self,
        id: ViewId,
        message: TabMessage,
    ) -> bool {
        let Some(preparation) = self.pending_moves.values_mut().find_map(|pending| {
            let MovePhase::Preparing(preparation) = &mut pending.0 else {
                return None;
            };
            preparation
                .group
                .panes
                .iter()
                .any(|pane| pane.id == id)
                .then_some(preparation)
        }) else {
            return false;
        };
        if matches!(message, TabMessage::PermissionRequestsReady)
            && preparation
                .pending_messages
                .iter()
                .any(|(view_id, queued)| {
                    *view_id == id && matches!(queued, TabMessage::PermissionRequestsReady)
                })
        {
            return true;
        }
        preparation.pending_messages.push((id, message));
        true
    }

    pub(super) fn resolve_move_preparation(
        &mut self,
        windows: &mut WindowTable,
        id: TabId,
        request: u64,
        now: Instant,
        prepared: Result<Box<PreparedWindow>, LaunchFailure>,
    ) -> Option<PreparedMove> {
        let preparation = self.pending_moves.get(&id)?.preparation()?;
        if preparation.request != request {
            return None;
        }
        let MovePreparation {
            origin,
            task,
            group,
            pending_messages,
            ..
        } = self.take_move_preparation(id);
        if now >= task.deadline() {
            warn!("timed out preparing window for moved tab");
        } else {
            match prepared {
                Ok(prepared) if can_present_moved_tab(&group) => {
                    return Some(PreparedMove {
                        origin,
                        group: *group,
                        pending_messages,
                        prepared,
                    });
                }
                Ok(_) => {}
                Err(error) => {
                    warn!("failed to prepare window for moved tab: {error}");
                }
            }
        }
        self.restore_tab(windows, origin, *group, pending_messages, None);
        None
    }

    fn take_move_preparation(
        &mut self,
        id: TabId,
    ) -> MovePreparation {
        let MovePhase::Preparing(preparation) = self.pending_moves.remove(&id).unwrap().0 else {
            unreachable!("checked preparation phase");
        };
        preparation
    }

    pub(super) fn next_move_preparation_deadline(&self) -> Option<Instant> {
        self.pending_moves
            .values()
            .filter_map(|pending| Some(pending.preparation()?.task.deadline()))
            .min()
    }

    pub(super) fn expire_move_preparations(
        &mut self,
        windows: &mut WindowTable,
        now: Instant,
    ) {
        let expired: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| {
                (now >= pending.preparation()?.task.deadline()).then_some(id)
            })
            .collect();
        for id in expired {
            let MovePreparation {
                origin,
                group,
                pending_messages,
                ..
            } = self.take_move_preparation(id);
            warn!("timed out preparing window for moved tab");
            self.restore_tab(windows, origin, *group, pending_messages, None);
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn attach_moved_tab(
        &mut self,
        windows: &mut WindowTable,
        id: TabId,
        origin: MoveOrigin,
        group: TabGroup,
        pending_messages: Vec<(ViewId, TabMessage)>,
        target: WindowAddress,
        before: Option<TabId>,
        focus_generation: Option<u64>,
    ) {
        let views = group.pane_ids();
        let visible_views = group.visible_panes();
        let Some(host) = windows
            .get_mut(target)
            .filter(|host| !host.session.should_exit)
        else {
            self.restore_tab(windows, origin, group, pending_messages, None);
            return;
        };
        let waiting_for_presentation = !host.is_launch_presented();
        if !host.attach_moved_tab_sync(group, before, focus_generation) {
            if let Some(source) = windows.get_mut(origin.source) {
                source.finish_tab_departure();
            }
            return;
        }
        for (view_id, message) in pending_messages {
            host.handle_tab_message(view_id, message);
        }
        host.drain_child_exit_notifications();
        if let Some(window) = &host.window {
            window.request_redraw();
            window.focus_window();
        }
        if waiting_for_presentation {
            self.pending_moves.insert(
                id,
                PendingMove(MovePhase::AwaitingPresentation(PendingPresentation {
                    origin,
                    target,
                    views,
                    visible_views,
                })),
            );
        } else {
            self.complete_tab_move(windows, origin.source, target);
        }
    }

    pub(super) fn restore_tab(
        &mut self,
        windows: &mut WindowTable,
        origin: MoveOrigin,
        group: TabGroup,
        pending_messages: Vec<(ViewId, TabMessage)>,
        toast: Option<&str>,
    ) {
        if let Some(source) = windows.get_mut(origin.source) {
            let focus = origin.focus.filter(|_| origin.restore.was_active);
            let attached = source.attach_moved_tab_sync(group, origin.restore.before, focus);
            if attached {
                for (view_id, message) in pending_messages {
                    source.handle_tab_message(view_id, message);
                }
            }
            source.finish_tab_departure();
            if let Some(message) = toast {
                source.show_toast(message);
            }
        }
    }

    /// Synchronously recover any unpresented moved tabs owned by `closing` and
    /// restore them to their source windows before `closing` is dropped.
    pub(super) fn recover_from_closing_window(
        &mut self,
        windows: &mut WindowTable,
        target: WindowAddress,
        closing: &mut WindowHost,
    ) {
        let ids: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| {
                (pending.awaiting_presentation()?.target == target).then_some(id)
            })
            .collect();
        for id in ids {
            let MovePhase::AwaitingPresentation(pending) =
                self.pending_moves.remove(&id).unwrap().0
            else {
                unreachable!();
            };
            if !closing.is_launch_presented()
                && let Some(group) = closing.detach_unpresented_tab(id)
            {
                self.restore_tab(
                    windows,
                    pending.origin,
                    group,
                    Vec::new(),
                    Some("The new window closed before displaying the tab. The tab was restored."),
                );
            } else if let Some(source) = windows.get_mut(pending.origin.source) {
                source.finish_tab_departure();
            }
        }
    }

    pub(super) fn cancel_moves_from(
        &mut self,
        windows: &mut WindowTable,
        source: WindowAddress,
    ) -> Vec<String> {
        let mut close_targets = Vec::new();
        let mut recording_warnings = Vec::new();
        self.pending_moves.retain(|&id, pending| {
            if pending.source() != source {
                return true;
            }
            match &mut pending.0 {
                MovePhase::AwaitingPresentation(awaiting) => {
                    close_targets.push((id, awaiting.target));
                }
                MovePhase::Preparing(preparation) => {
                    for (_, message) in preparation.pending_messages.drain(..) {
                        if let TabMessage::RecordingFinished(result) = message {
                            let summary = result.summary_message();
                            if result.end.is_complete() {
                                info!("{summary}");
                            } else {
                                recording_warnings.push(summary);
                            }
                        }
                    }
                }
            }
            false
        });
        for (id, target) in close_targets {
            if let Some(host) = windows.get_mut(target)
                && !host.is_launch_presented()
            {
                host.close_tab_group(id);
            }
        }
        recording_warnings
    }

    fn complete_tab_move(
        &mut self,
        windows: &mut WindowTable,
        source: WindowAddress,
        target: WindowAddress,
    ) {
        if let Some(host) = windows.get_mut(source) {
            host.finish_tab_departure();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = target;
        #[cfg(target_os = "linux")]
        if source != target
            && let Some(host) = windows.get(target)
            && let Some(window) = &host.window
            && !host.is_focused()
            && !window.has_focus()
            && super::linux_window::wayland_surface_id(window).is_some()
        {
            self.move_focus_checks.insert(
                target,
                (
                    source,
                    Instant::now() + std::time::Duration::from_millis(200),
                ),
            );
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn check_move_focus(
        &mut self,
        windows: &mut WindowTable,
        now: Instant,
    ) -> Option<Instant> {
        self.move_focus_checks
            .retain(|&target, &mut (source, deadline)| {
                let Some(host) = windows.get_mut(target) else {
                    return false;
                };
                if host.is_focused()
                    || host
                        .window
                        .as_ref()
                        .is_some_and(|window| window.has_focus())
                {
                    return false;
                }
                if now < deadline {
                    return true;
                }
                let _ = host.handle_message(WindowMessage::ShowToast(
                    "Tab moved here. Focus this window to type in it.".into(),
                ));
                if let Some(source_host) = windows.get_mut(source) {
                    let _ = source_host.handle_message(WindowMessage::ShowToast(
                        "Tab moved. Focus the destination window to type in it.".into(),
                    ));
                }
                false
            });
        self.move_focus_checks.values().map(|entry| entry.1).min()
    }

    pub(super) fn finish_presented_moves(
        &mut self,
        windows: &mut WindowTable,
        target: WindowAddress,
    ) {
        let ready: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| {
                (pending.awaiting_presentation()?.target == target).then_some(id)
            })
            .collect();
        for id in ready {
            let pending = self.pending_moves.remove(&id).unwrap();
            let source = pending.source();
            self.complete_tab_move(windows, source, target);
        }
    }

    pub(super) fn return_unpresented_moves_for_quit(
        &mut self,
        windows: &mut WindowTable,
    ) {
        let ids: Vec<_> = self.pending_moves.keys().copied().collect();
        for id in ids {
            let Some(pending) = self.pending_moves.remove(&id) else {
                continue;
            };
            match pending.0 {
                MovePhase::Preparing(preparation) => {
                    self.restore_tab(
                        windows,
                        preparation.origin,
                        *preparation.group,
                        preparation.pending_messages,
                        None,
                    );
                }
                MovePhase::AwaitingPresentation(awaiting) => {
                    let returned = windows
                        .get_mut(awaiting.target)
                        .filter(|host| !host.is_launch_presented())
                        .and_then(|host| host.detach_unpresented_tab(id));
                    if let Some(group) = returned {
                        self.restore_tab(windows, awaiting.origin, group, Vec::new(), None);
                    } else if let Some(source) = windows.get_mut(awaiting.origin.source) {
                        source.finish_tab_departure();
                    }
                }
            }
        }
    }

    pub(super) fn recover_unpresented_moves(
        &self,
        windows: &WindowTable,
    ) -> HashMap<WindowId, Result<(), &'static str>> {
        self.pending_moves
            .iter()
            .filter_map(|(&tab_id, pending)| {
                let awaiting = pending.awaiting_presentation()?;
                let target = awaiting.target;
                let host = windows.get(target)?;
                if host.is_launch_presented() {
                    return None;
                }
                if let Some(error) = host.launch_presentation_failure() {
                    return Some((target.id, Err(error)));
                }
                // A transfer window can close to restore its only tab. Leave
                // other tabs in place so they can finish presenting.
                if !host.only_has_tab(tab_id, &awaiting.views) {
                    return None;
                }
                let visible = host
                    .session
                    .splits
                    .tab(tab_id)
                    .map(crate::split_state::SplitTab::visible_panes)
                    .filter(|panes| !panes.is_empty())
                    .unwrap_or_else(|| awaiting.visible_views.clone());
                // If any visible pane has no publisher to finish the resize and
                // no scene the presenter can fall back to, closing returns the
                // tab group to its source.
                let unpresentable = visible.into_iter().any(|view_id| {
                    host.view_endpoint(view_id).is_some_and(|pane| {
                        pane.terminal_worker.has_failed() && pane.route.presented_scene().is_none()
                    })
                });
                unpresentable.then_some((target.id, Ok(())))
            })
            .collect()
    }

    /// Snapshot tabs currently detached from their source window while a new
    /// transfer window is preparing, ordered in reverse detachment order so
    /// re-inserting adjacent tabs finds each earlier tab's `before` anchor.
    pub(super) fn capture_preparing_tabs(
        &self
    ) -> Vec<(
        WindowAddress,
        TabId,
        TabRestore,
        crate::workspace::CapturedTab,
    )> {
        let mut preparing: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&tab_id, pending)| {
                let preparation = pending.preparation()?;
                let tab = crate::window_host::capture_workspace_tab(
                    &preparation.group.split_tab,
                    |view_id| {
                        preparation
                            .group
                            .panes
                            .iter()
                            .find(|pane| pane.id == view_id)
                    },
                    None,
                );
                Some((
                    preparation.request,
                    preparation.origin.source,
                    tab_id,
                    preparation.origin.restore,
                    tab,
                ))
            })
            .collect();
        preparing.sort_by_key(|(request, _, _, _, _)| std::cmp::Reverse(*request));
        preparing
            .into_iter()
            .map(|(_, source, tab_id, restore, tab)| (source, tab_id, restore, tab))
            .collect()
    }
}

fn can_present_moved_tab(group: &TabGroup) -> bool {
    let visible = group.visible_panes();
    group
        .panes
        .iter()
        .filter(|pane| visible.contains(&pane.id))
        .all(|pane| !pane.terminal_worker.has_failed() || pane.route.presented_scene().is_some())
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::app::AppHost;
    use crate::app_events::WindowEventSender;
    use crate::renderer::test_support::fail_terminal_worker;
    use crate::renderer::test_support::test_tab_pty;
    use crate::window_host::headless_host;
    use crate::window_host::read_pty_until;

    const MOVED: TabId = TabId(1);
    const OTHER: TabId = TabId(2);
    const TARGET: TabId = TabId(3);

    fn view_for(tab: TabId) -> ViewId {
        ViewId(tab.0 + 100)
    }

    fn test_window(id: u64) -> (WindowAddress, WindowHost) {
        let (mut host, _events) = headless_host();
        let address = WindowAddress {
            id: id.into(),
            generation: id,
        };
        host.render.event_proxy.address = address;
        (address, host)
    }

    fn unpresented_test_window(id: u64) -> (WindowAddress, WindowHost) {
        let (address, mut host) = test_window(id);
        host.startup.launch_presented = false;
        (address, host)
    }

    fn move_to_unpresented_new_window(
        app: &mut AppHost,
        origin: WindowAddress,
        id: TabId,
        destination: WindowAddress,
    ) {
        let moved = app
            .moves
            .begin_tab_move(
                &mut app.window_table,
                &app.quit,
                origin,
                id,
                MoveDestination::NewWindow(None),
            )
            .expect("detached for new window");
        app.moves.attach_moved_tab(
            &mut app.window_table,
            id,
            moved.origin,
            moved.group,
            Vec::new(),
            destination,
            None,
            None,
        );
    }

    fn install_tabs(
        host: &mut WindowHost,
        tabs: &[TabId],
    ) -> HashMap<TabId, pty_pipe41::PtyReader> {
        let mut readers = HashMap::new();
        let mut pairs = Vec::new();
        for &tab_id in tabs {
            let view_id = view_for(tab_id);
            let (pane, reader) = test_tab_pty(view_id, "exec cat");
            pairs.push((tab_id, pane));
            readers.insert(tab_id, reader);
        }
        host.install_test_tabs_with_ids(pairs);
        readers
    }

    fn test_app() -> AppHost {
        let (send, _) = mpsc::channel();
        AppHost::new(
            WindowEventSender::Headless(send),
            None,
            None,
            Instant::now(),
        )
    }

    #[test]
    fn move_to_presented_existing_window_transfers_tab_and_endpoint_synchronously() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, mut target) = test_window(2);
        let mut readers = install_tabs(&mut source, &[MOVED, OTHER]);
        let _target_readers = install_tabs(&mut target, &[TARGET]);
        source
            .input
            .endpoints
            .get_mut(&view_for(MOVED))
            .unwrap()
            .launch
            .umask = Some(0o077);
        target.mark_launch_presented();

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        app.begin_tab_move(
            origin,
            MOVED,
            MoveDestination::Existing {
                window: destination,
                before: Some(TARGET),
            },
        );
        assert!(app.moves.pending_moves.is_empty());

        let source = app.window_table.get(origin).unwrap();
        assert_eq!(source.session.splits.tab_ids(), vec![OTHER]);
        assert!(!source.has_view(view_for(MOVED)));
        assert_eq!(source.session.pending_departures, 0);

        let target = app.window_table.get_mut(destination).unwrap();
        assert_eq!(target.session.splits.tab_ids(), vec![MOVED, TARGET]);
        assert_eq!(target.input.active_tab, Some(view_for(MOVED)));
        assert!(Arc::ptr_eq(
            &target.input.endpoints[&view_for(MOVED)]
                .route
                .view
                .lock()
                .host_wake,
            &target.session.host_wake
        ));
        let endpoint = target.input.endpoints.get_mut(&view_for(MOVED)).unwrap();
        assert_eq!(endpoint.launch.umask, Some(0o077));
        endpoint.writer.write(b"retained").unwrap();
        let reader = readers.get_mut(&MOVED).unwrap();
        assert_eq!(
            read_pty_until(reader, b"retained", Duration::from_secs(5)),
            b"retained"
        );
    }

    #[test]
    fn closing_an_unpresented_target_window_restores_the_moved_tab_synchronously() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = unpresented_test_window(2);
        let _readers = install_tabs(&mut source, &[MOVED]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);
        assert!(app.moves.pending_moves.contains_key(&MOVED));
        assert!(
            app.window_table
                .get(origin)
                .unwrap()
                .input
                .endpoints
                .is_empty()
        );
        assert!(!app.window_table.get(origin).unwrap().session.should_exit);
        assert_eq!(
            app.window_table
                .get(destination)
                .unwrap()
                .session
                .splits
                .tab_ids(),
            vec![MOVED]
        );

        app.close_window(destination.id, Ok(()));
        assert!(app.moves.pending_moves.is_empty());
        let source = app.window_table.get(origin).unwrap();
        assert_eq!(source.session.splits.tab_ids(), vec![MOVED]);
        assert!(source.has_view(view_for(MOVED)));
        assert_eq!(source.input.active_tab, Some(view_for(MOVED)));
        assert_eq!(source.session.pending_departures, 0);
    }

    #[test]
    fn quit_returns_unpresented_moved_tabs_synchronously() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = unpresented_test_window(2);
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);
        assert!(app.moves.pending_moves.contains_key(&MOVED));

        app.moves
            .return_unpresented_moves_for_quit(&mut app.window_table);
        assert!(app.moves.pending_moves.is_empty());
        assert_eq!(
            app.window_table
                .get(origin)
                .unwrap()
                .session
                .splits
                .tab_ids(),
            vec![MOVED, OTHER]
        );
        assert!(
            app.window_table
                .get(destination)
                .unwrap()
                .input
                .endpoints
                .is_empty()
        );
    }

    #[test]
    fn unpresentable_failed_worker_is_recovered_when_target_cannot_paint() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = unpresented_test_window(2);
        let mut readers = install_tabs(&mut source, &[MOVED]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);

        let reader = readers.remove(&MOVED).unwrap();
        {
            let target = app.window_table.get_mut(destination).unwrap();
            let pane = target.input.endpoints.get_mut(&view_for(MOVED)).unwrap();
            fail_terminal_worker(pane, reader);
        }

        let recovered = app.moves.recover_unpresented_moves(&app.window_table);
        assert!(recovered.contains_key(&destination.id));
        app.recover_unpresented_moves();
        assert!(app.window_table.get(destination).is_none());
        assert_eq!(
            app.window_table
                .get(origin)
                .unwrap()
                .session
                .splits
                .tab_ids(),
            vec![MOVED]
        );
    }

    #[test]
    fn presenting_the_target_window_commits_the_move_and_lets_empty_source_exit() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = unpresented_test_window(2);
        let _readers = install_tabs(&mut source, &[MOVED]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);
        assert!(!app.window_table.get(origin).unwrap().session.should_exit);

        app.window_table
            .get_mut(destination)
            .unwrap()
            .mark_launch_presented();
        app.window_presented(destination);

        assert!(app.moves.pending_moves.is_empty());
        assert!(app.window_table.get(origin).unwrap().session.should_exit);
    }

    #[test]
    fn closing_unpresented_target_via_close_request_preserves_and_restores_moved_tab() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = unpresented_test_window(2);
        let mut readers = install_tabs(&mut source, &[MOVED]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);
        assert!(app.moves.pending_moves.contains_key(&MOVED));

        // Drive the real window-close path before AppHost::close_window runs.
        let dest = app.window_table.get_mut(destination).unwrap();
        dest.request_close_window_sync(None);
        assert!(dest.session.should_exit);
        assert_eq!(dest.input.endpoints.len(), 1);

        app.close_window(destination.id, Ok(()));
        assert!(app.moves.pending_moves.is_empty());
        let source = app.window_table.get_mut(origin).unwrap();
        assert_eq!(source.session.splits.tab_ids(), vec![MOVED]);
        assert_eq!(source.input.active_tab, Some(view_for(MOVED)));
        let endpoint = source.input.endpoints.get_mut(&view_for(MOVED)).unwrap();
        endpoint.writer.write(b"survived").unwrap();
        let reader = readers.get_mut(&MOVED).unwrap();
        assert_eq!(
            read_pty_until(reader, b"survived", Duration::from_secs(5)),
            b"survived"
        );
    }

    #[test]
    fn move_into_unpresented_existing_window_is_rejected_and_preserves_tab() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, mut target) = unpresented_test_window(2);
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);
        let _target_readers = install_tabs(&mut target, &[TARGET]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        app.begin_tab_move(
            origin,
            MOVED,
            MoveDestination::Existing {
                window: destination,
                before: None,
            },
        );
        assert!(app.moves.pending_moves.is_empty());
        assert_eq!(
            app.window_table
                .get(origin)
                .unwrap()
                .session
                .splits
                .tab_ids(),
            vec![MOVED, OTHER]
        );
        assert_eq!(
            app.window_table
                .get(destination)
                .unwrap()
                .session
                .splits
                .tab_ids(),
            vec![TARGET]
        );
    }

    #[test]
    fn move_into_window_already_scheduled_to_exit_is_rejected_and_preserves_tab() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, mut target) = test_window(2);
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);
        let _target_readers = install_tabs(&mut target, &[TARGET]);
        target.mark_launch_presented();
        target.mark_should_exit();

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        app.begin_tab_move(
            origin,
            MOVED,
            MoveDestination::Existing {
                window: destination,
                before: None,
            },
        );
        assert!(app.moves.pending_moves.is_empty());
        assert_eq!(
            app.window_table
                .get(origin)
                .unwrap()
                .session
                .splits
                .tab_ids(),
            vec![MOVED, OTHER]
        );
        assert_eq!(
            app.window_table
                .get(destination)
                .unwrap()
                .session
                .splits
                .tab_ids(),
            vec![TARGET]
        );
    }

    #[test]
    fn tab_messages_arriving_during_new_window_preparation_replay_on_attach() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = test_window(2);
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);
        let view = view_for(MOVED);
        source
            .input
            .endpoints
            .get_mut(&view)
            .unwrap()
            .recording_start = crate::window_host::RecordingStart::Preparing;

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        let moved = app
            .moves
            .begin_tab_move(
                &mut app.window_table,
                &app.quit,
                origin,
                MOVED,
                MoveDestination::NewWindow(None),
            )
            .expect("detached for new window");
        let deadline = PreparationDeadline::new(Instant::now() + Duration::from_secs(5));
        app.moves
            .track_new_window_move(&mut app.window_table, moved, Ok((1, deadline)));

        assert!(app.moves.buffer_tab_message(
            view,
            TabMessage::RecordingReady(Err(std::io::Error::other("disk full"))),
        ));

        let preparation = app.moves.take_move_preparation(MOVED);
        app.moves.attach_moved_tab(
            &mut app.window_table,
            MOVED,
            preparation.origin,
            *preparation.group,
            preparation.pending_messages,
            destination,
            None,
            None,
        );

        let dest = app.window_table.get(destination).unwrap();
        assert_eq!(
            dest.input.endpoints[&view].recording_start,
            crate::window_host::RecordingStart::Idle
        );
    }

    #[test]
    fn tab_messages_arriving_during_new_window_preparation_replay_on_restore() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);
        let view = view_for(MOVED);
        source
            .input
            .endpoints
            .get_mut(&view)
            .unwrap()
            .recording_start = crate::window_host::RecordingStart::Preparing;

        app.window_table.windows.insert(origin.id, source);

        let moved = app
            .moves
            .begin_tab_move(
                &mut app.window_table,
                &app.quit,
                origin,
                MOVED,
                MoveDestination::NewWindow(None),
            )
            .expect("detached for new window");
        let start = Instant::now();
        let deadline = PreparationDeadline::new(start + Duration::from_secs(5));
        app.moves
            .track_new_window_move(&mut app.window_table, moved, Ok((1, deadline)));

        assert!(app.moves.buffer_tab_message(
            view,
            TabMessage::RecordingReady(Err(std::io::Error::other("disk full"))),
        ));

        app.moves
            .expire_move_preparations(&mut app.window_table, start + Duration::from_secs(10));

        let source = app.window_table.get(origin).unwrap();
        assert_eq!(source.session.splits.tab_ids(), vec![MOVED, OTHER]);
        assert_eq!(
            source.input.endpoints[&view].recording_start,
            crate::window_host::RecordingStart::Idle
        );
    }

    #[test]
    fn unpresented_moved_tab_rejects_break_pane_and_split_topology_changes() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = unpresented_test_window(2);
        let pane_a = view_for(MOVED);
        let pane_b = ViewId(MOVED.0 + 1_000);
        let (pane_a_session, _r_a) = test_tab_pty(pane_a, "exec cat");
        let (mut pane_b_session, _r_b) = test_tab_pty(pane_b, "exec cat");
        source.install_test_tabs_with_ids(vec![(MOVED, pane_a_session)]);
        assert!(source.session.splits.split_pane(
            pane_a,
            term41::split::SplitAxis::Horizontal,
            pane_b
        ));
        pane_b_session.bind_presentation_owner();
        source.input.endpoints.insert(pane_b, pane_b_session);
        source.sync_input_state();

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);
        assert!(app.moves.pending_moves.contains_key(&MOVED));

        {
            let dest = app.window_table.get_mut(destination).unwrap();
            dest.session.tab_launches.pause_spawns = true;
            // Breaking a pane out of an unpresented transfer is rejected.
            dest.break_pane_to_tab_sync(pane_b, TabId(999));
            assert_eq!(dest.session.splits.tab_ids(), vec![MOVED]);
            assert_eq!(
                dest.session.splits.panes_in_tab(MOVED),
                vec![pane_a, pane_b]
            );

            // Requesting a split on an unpresented transfer pane is rejected.
            crate::window_host::request_split_pane(
                dest,
                pane_a,
                term41::split::SplitAxis::Vertical,
            );
            assert!(dest.session.tab_launches.take_queued_launch().is_none());

            // Installing a split targeting an unpresented transfer pane opens
            // as a separate tab rather than mutating the transferred group.
            let extra = ViewId(MOVED.0 + 2_000);
            let (pane_c, _r_c) = test_tab_pty(extra, "exec cat");
            dest.install_new_tab(
                crate::session::Session {
                    pane: pane_c,
                    start_terminal: crate::session::PendingTerminalWorker::for_test(
                        crate::session::TestTerminalStart::Ready,
                    ),
                },
                999,
                crate::window_host::TabLaunchTarget::SplitPane(
                    pane_a,
                    term41::split::SplitAxis::Vertical,
                ),
            );
            assert_eq!(
                dest.session.splits.panes_in_tab(MOVED),
                vec![pane_a, pane_b]
            );
            assert_eq!(dest.session.splits.tab_ids().len(), 2);

            // Closing other tabs while unpresented is rejected so MOVED cannot
            // be destroyed before presentation.
            let extra_tab = dest.session.splits.tab_id_for_pane(extra).unwrap();
            dest.request_close_other_tabs_sync(extra_tab, vec![(MOVED, vec![pane_a, pane_b])]);
            assert_eq!(
                dest.session.splits.panes_in_tab(MOVED),
                vec![pane_a, pane_b]
            );
        }

        // Closing the unpresented destination restores both panes intact.
        app.close_window(destination.id, Ok(()));
        let source = app.window_table.get(origin).unwrap();
        assert_eq!(source.session.splits.tab_ids(), vec![MOVED]);
        assert_eq!(
            source.session.splits.panes_in_tab(MOVED),
            vec![pane_a, pane_b]
        );
    }

    #[test]
    fn quit_review_commits_already_presented_move_before_clearing_tracking() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = unpresented_test_window(2);
        let pane_a = view_for(MOVED);
        let pane_b = ViewId(MOVED.0 + 1_000);
        let (pane_a_session, _r_a) = test_tab_pty(pane_a, "exec cat");
        let (mut pane_b_session, _r_b) = test_tab_pty(pane_b, "exec cat");
        source.install_test_tabs_with_ids(vec![(MOVED, pane_a_session)]);
        assert!(source.session.splits.split_pane(
            pane_a,
            term41::split::SplitAxis::Horizontal,
            pane_b
        ));
        pane_b_session.bind_presentation_owner();
        source.input.endpoints.insert(pane_b, pane_b_session);
        source.sync_input_state();

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);
        // Simulate software presentation setting launch_presented before
        // LaunchPresented reaches AppHost, then starting a quit review.
        app.window_table
            .get_mut(destination)
            .unwrap()
            .mark_launch_presented();
        app.moves
            .return_unpresented_moves_for_quit(&mut app.window_table);
        assert!(app.moves.pending_moves.is_empty());

        // Canceling quit leaves the moved tab committed on the destination and
        // able to perform pane topology changes.
        let dest = app.window_table.get_mut(destination).unwrap();
        assert!(dest.is_launch_presented());
        dest.break_pane_to_tab_sync(pane_b, TabId(999));
        assert_eq!(dest.session.splits.tab_ids(), vec![MOVED, TabId(999)]);
    }

    #[test]
    fn unpresented_moved_tab_defers_child_exit_until_restored() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, target) = unpresented_test_window(2);
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);

        let dest = app.window_table.get_mut(destination).unwrap();
        let moved_view = view_for(MOVED);
        dest.input.endpoints[&moved_view]
            .route
            .exited
            .store(true, std::sync::atomic::Ordering::Release);
        dest.input.endpoints[&moved_view]
            .route
            .output_end
            .set(terminal41::TerminalOutputEnd::Pty(
                pty_pipe41::PtyOutputEnd::Eof,
            ))
            .unwrap();
        dest.drain_child_exit_notifications();
        assert_eq!(dest.input.endpoints.len(), 1);
        assert!(
            !dest.input.endpoints[&moved_view]
                .route
                .reported_exit
                .load(std::sync::atomic::Ordering::Acquire)
        );

        // Closing the unpresented destination restores the tab to source, which
        // then consumes its deferred exit and closes the exited tab cleanly.
        app.close_window(destination.id, Ok(()));
        let source = app.window_table.get(origin).unwrap();
        assert_eq!(source.session.splits.tab_ids(), vec![OTHER]);
    }

    #[test]
    fn restore_tab_replays_buffered_messages_before_closing_exited_tab() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);
        let view = view_for(MOVED);
        let route = source.input.endpoints[&view].route.clone();

        app.window_table.windows.insert(origin.id, source);

        let moved = app
            .moves
            .begin_tab_move(
                &mut app.window_table,
                &app.quit,
                origin,
                MOVED,
                MoveDestination::NewWindow(None),
            )
            .expect("detached for new window");
        let start = Instant::now();
        let deadline = PreparationDeadline::new(start + Duration::from_secs(5));
        app.moves
            .track_new_window_move(&mut app.window_table, moved, Ok((1, deadline)));

        // While preparing, the moved tab emits a PtyWriteFailed message AND
        // exits. On restore, the message must be replayed before child-exit
        // cleanup removes the restored tab.
        assert!(
            app.moves
                .buffer_tab_message(view, TabMessage::PtyWriteFailed("broken pipe".into()))
        );
        route
            .exited
            .store(true, std::sync::atomic::Ordering::Release);
        route
            .output_end
            .set(terminal41::TerminalOutputEnd::Pty(
                pty_pipe41::PtyOutputEnd::Eof,
            ))
            .unwrap();

        app.moves
            .expire_move_preparations(&mut app.window_table, start + Duration::from_secs(10));

        let source = app.window_table.get(origin).unwrap();
        // Exited tab was closed after replay.
        assert_eq!(source.session.splits.tab_ids(), vec![OTHER]);
        // Buffered PtyWriteFailed toast was delivered before closure.
        assert!(!source.is_toast_free());
    }

    #[test]
    fn closing_source_preserves_moved_tab_after_target_software_paint() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, mut target) = test_window(2);
        target.startup.launch_presented = false;
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);

        // Software paint marks the target presented before LaunchPresented
        // reaches AppHost.
        app.window_table
            .get_mut(destination)
            .unwrap()
            .mark_launch_presented();

        app.close_window(origin.id, Ok(()));
        let dest = app.window_table.get(destination).unwrap();
        assert_eq!(dest.session.splits.tab_ids(), vec![MOVED]);
        assert!(!dest.session.should_exit);
    }

    #[test]
    fn closing_target_after_software_paint_does_not_restore_moved_tab() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, mut target) = test_window(2);
        target.startup.launch_presented = false;
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);

        // Software paint marks the target presented before LaunchPresented
        // reaches AppHost; closing the target afterwards must not restore the
        // tab back to source.
        app.window_table
            .get_mut(destination)
            .unwrap()
            .mark_launch_presented();

        app.close_window(destination.id, Ok(()));
        let source = app.window_table.get(origin).unwrap();
        assert_eq!(source.session.splits.tab_ids(), vec![OTHER]);
        assert_eq!(source.session.pending_departures, 0);
        assert!(source.is_toast_free());
    }

    #[test]
    fn closing_unpresented_transfer_blocks_late_presentation_and_restores_tab() {
        let mut app = test_app();
        let (origin, mut source) = test_window(1);
        let (destination, mut target) = test_window(2);
        target.startup.launch_presented = false;
        let _readers = install_tabs(&mut source, &[MOVED, OTHER]);

        app.window_table.windows.insert(origin.id, source);
        app.window_table.windows.insert(destination.id, target);

        move_to_unpresented_new_window(&mut app, origin, MOVED, destination);

        // User requests close on the unpresented transfer window before its
        // first frame paints; a late LaunchPresented before CloseWindow runs
        // must not mark it presented or defeat recovery.
        app.window_table
            .get_mut(destination)
            .unwrap()
            .request_close_window_sync(None);
        assert!(
            app.window_table
                .get(destination)
                .unwrap()
                .session
                .should_exit
        );
        app.handle_window_lifecycle(
            destination,
            crate::app_events::WindowLifecycleEvent::LaunchPresented,
        );
        assert!(
            !app.window_table
                .get(destination)
                .unwrap()
                .is_launch_presented()
        );

        app.close_window(destination.id, Ok(()));
        let source = app.window_table.get(origin).unwrap();
        assert_eq!(source.session.splits.tab_ids(), vec![MOVED, OTHER]);
        assert_eq!(source.session.pending_departures, 0);
    }
}

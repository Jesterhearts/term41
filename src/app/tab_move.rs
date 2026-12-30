use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use winit::window::WindowId;

#[cfg(all(test, unix))]
use super::AppHost;
use super::WindowAddress;
use super::WindowTable;
use super::launch::PreparationDeadline;
use crate::app_events::PreparedWindow;
use crate::app_events::WindowPosition;
use crate::session::LaunchFailure;
use crate::tab_transfer::DetachedTab;
use crate::tab_transfer::TabAttachment;
use crate::tab_transfer::TabDestination;
use crate::tab_transfer::TabGroup;
use crate::tab_transfer::TabRestore;
use crate::tab_transfer::TabTransfer;
#[cfg(test)]
use crate::window_host::CloseMessage;
#[cfg(test)]
use crate::window_host::SoftwareRendererUpdate;
use crate::window_host::TabId;
#[cfg(test)]
use crate::window_host::TabLifecycleMessage;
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

struct MovePreparation {
    origin: MoveOrigin,
    // A late worker can finish after another attempt to move the same tab.
    request: u64,
    task: PreparationDeadline,
    group: Box<TabGroup>,
}

#[derive(Clone, Copy)]
pub(super) struct MoveOrigin {
    source: WindowAddress,
    restore: TabRestore,
    focus: Option<u64>,
}

#[derive(Clone)]
struct MoveAttachment {
    origin: MoveOrigin,
    target: WindowAddress,
    views: Vec<ViewId>,
    visible_views: Vec<ViewId>,
    // The destination renderer returns the tab here if it stops before commit.
    slot: Arc<TabAttachment>,
}

enum MovePhase {
    Detaching {
        source: WindowAddress,
        destination: MoveDestination,
        source_focus: Option<u64>,
        target_focus: Option<u64>,
    },
    Preparing(MovePreparation),
    Attaching(MoveAttachment),
    Presenting {
        attachment: MoveAttachment,
        presentation: MovePresentation,
    },
    Recovering(MoveAttachment),
    Restoring {
        source: WindowAddress,
        slot: Arc<TabAttachment>,
    },
}

#[derive(PartialEq, Eq)]
enum MovePresentation {
    AwaitingFrame,
    Returning,
}

pub(super) struct PendingMove(MovePhase);

impl PendingMove {
    fn source(&self) -> WindowAddress {
        match &self.0 {
            MovePhase::Detaching { source, .. } | MovePhase::Restoring { source, .. } => *source,
            MovePhase::Preparing(preparation) => preparation.origin.source,
            MovePhase::Attaching(attachment)
            | MovePhase::Presenting { attachment, .. }
            | MovePhase::Recovering(attachment) => attachment.origin.source,
        }
    }

    fn preparation(&self) -> Option<&MovePreparation> {
        match &self.0 {
            MovePhase::Preparing(preparation) => Some(preparation),
            _ => None,
        }
    }

    fn destination_attachment(&self) -> Option<&MoveAttachment> {
        match &self.0 {
            MovePhase::Attaching(attachment)
            | MovePhase::Presenting { attachment, .. }
            | MovePhase::Recovering(attachment) => Some(attachment),
            _ => None,
        }
    }

    fn destination_with_endpoint(&self) -> Option<&MoveAttachment> {
        match &self.0 {
            MovePhase::Presenting { attachment, .. } => Some(attachment),
            _ => None,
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
                (address != source && host.tab_count() != 0).then(|| {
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

    pub(super) fn send_transfer(
        &self,
        address: WindowAddress,
        transfer: TabTransfer,
    ) -> bool {
        let Some(host) = self.get(address) else {
            return false;
        };
        host.send_transfer(transfer)
    }

    pub(super) fn remove_moved_endpoints(
        &mut self,
        address: WindowAddress,
        tab_id: TabId,
        views: &[ViewId],
    ) -> Vec<(ViewId, crate::window_host::InputEndpoint)> {
        let Some(host) = self.get_mut(address) else {
            return Vec::new();
        };
        views
            .iter()
            .filter_map(|&view_id| {
                host.take_input_endpoint(view_id, Some(tab_id))
                    .map(|endpoint| (view_id, endpoint))
            })
            .collect()
    }
}

impl TabMoveState {
    pub(super) fn begin_tab_move(
        &mut self,
        windows: &mut WindowTable,
        quit: &super::quit::Quit,
        source: WindowAddress,
        id: TabId,
        destination: MoveDestination,
    ) {
        if !matches!(quit, super::quit::Quit::Idle) {
            return;
        }
        if let MoveDestination::Existing { window, .. } = destination
            && (window == source || windows.get(window).is_none())
        {
            if let Some(host) = windows.get_mut(source) {
                let _ = host.handle_message(WindowMessage::ShowToast(
                    "That window is no longer open".into(),
                ));
            }
            return;
        }
        let Some(host) = windows.get(source) else {
            return;
        };
        let source_focus = host.tab_transfer_focus_generation();
        let target_focus = match destination {
            MoveDestination::Existing { window, .. } => windows
                .get(window)
                .and_then(WindowHost::tab_transfer_focus_generation),
            MoveDestination::NewWindow(_) => None,
        };
        if !self.pending_moves.contains_key(&id)
            && host.has_tab(id)
            && windows.send_transfer(source, TabTransfer::Detach(id))
        {
            self.set_move_phase(
                id,
                MovePhase::Detaching {
                    source,
                    destination,
                    source_focus,
                    target_focus,
                },
            );
        }
    }

    pub(super) fn finish_tab_detach(
        &mut self,
        windows: &WindowTable,
        quit: &super::quit::Quit,
        source: WindowAddress,
        id: TabId,
        tab: Option<DetachedTab>,
    ) -> Option<NewWindowMove> {
        if !matches!(self.pending_moves.get(&id),
            Some(PendingMove(MovePhase::Detaching { source: expected, .. })) if *expected == source)
        {
            return None;
        }
        let MovePhase::Detaching {
            destination,
            source_focus,
            target_focus,
            ..
        } = self.pending_moves.remove(&id).unwrap().0
        else {
            unreachable!("checked detaching phase");
        };
        let DetachedTab { group, restore } = tab?;
        let origin = MoveOrigin {
            source,
            restore,
            focus: source_focus,
        };
        if !matches!(quit, super::quit::Quit::Idle) || !can_present_moved_tab(&group) {
            self.restore_tab(windows, id, origin, Arc::new(TabAttachment::new(group)));
            return None;
        }
        match destination {
            MoveDestination::Existing { window, before } => {
                self.attach_moved_tab(windows, id, origin, group, window, before, target_focus);
            }
            MoveDestination::NewWindow(position) => {
                let launch = windows
                    .get(source)
                    .and_then(|host| host.view_endpoint(group.focused_pane()))
                    .map(|endpoint| endpoint.launch.clone())
                    .unwrap_or_default();
                return Some(NewWindowMove {
                    id,
                    origin,
                    group,
                    position,
                    launch,
                });
            }
        }
        None
    }

    pub(super) fn track_new_window_move(
        &mut self,
        windows: &WindowTable,
        moved: NewWindowMove,
        preparation: std::io::Result<(u64, PreparationDeadline)>,
    ) {
        let NewWindowMove {
            id, origin, group, ..
        } = moved;
        match preparation {
            Ok((request, task)) => self.set_move_phase(
                id,
                MovePhase::Preparing(MovePreparation {
                    origin,
                    request,
                    task,
                    group: Box::new(group),
                }),
            ),
            Err(error) => {
                warn!("failed to prepare window for moved tab: {error}");
                self.restore_tab(windows, id, origin, Arc::new(TabAttachment::new(group)));
            }
        }
    }

    pub(super) fn resolve_move_preparation(
        &mut self,
        windows: &WindowTable,
        id: TabId,
        request: u64,
        now: Instant,
        prepared: Result<Box<PreparedWindow>, LaunchFailure>,
    ) -> Option<(MoveOrigin, TabGroup, Box<PreparedWindow>)> {
        let preparation = self.pending_moves.get(&id)?.preparation()?;
        if preparation.request != request {
            return None;
        }
        let MovePreparation {
            origin,
            task,
            group,
            ..
        } = self.take_move_preparation(id);
        if now >= task.deadline() {
            warn!("timed out preparing window for moved tab");
        } else {
            match prepared {
                Ok(prepared) if can_present_moved_tab(&group) => {
                    return Some((origin, *group, prepared));
                }
                Ok(_) => {}
                Err(error) => {
                    warn!("failed to prepare window for moved tab: {error}");
                }
            }
        }
        self.restore_tab(windows, id, origin, Arc::new(TabAttachment::new(*group)));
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
        windows: &WindowTable,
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
            let MovePreparation { origin, group, .. } = self.take_move_preparation(id);
            warn!("timed out preparing window for moved tab");
            self.restore_tab(windows, id, origin, Arc::new(TabAttachment::new(*group)));
        }
    }

    pub(super) fn attach_moved_tab(
        &mut self,
        windows: &WindowTable,
        id: TabId,
        origin: MoveOrigin,
        group: TabGroup,
        target: WindowAddress,
        before: Option<TabId>,
        focus_generation: Option<u64>,
    ) {
        let views = group.pane_ids();
        let visible_views = group.visible_panes();
        let tab = Arc::new(TabAttachment::new(group));
        if windows.send_transfer(
            target,
            TabTransfer::Attach {
                tab_id: id,
                tab: tab.clone(),
                before,
                focus_generation,
                recover_on_stop: true,
            },
        ) {
            self.set_move_phase(
                id,
                MovePhase::Attaching(MoveAttachment {
                    origin,
                    target,
                    views,
                    visible_views,
                    slot: tab,
                }),
            );
        } else {
            self.restore_tab(windows, id, origin, tab);
        }
    }

    pub(super) fn restore_tab(
        &mut self,
        windows: &WindowTable,
        id: TabId,
        origin: MoveOrigin,
        tab: Arc<TabAttachment>,
    ) {
        if windows.send_transfer(
            origin.source,
            TabTransfer::Attach {
                tab_id: id,
                tab: tab.clone(),
                before: origin.restore.before,
                focus_generation: origin.focus.filter(|_| origin.restore.was_active),
                recover_on_stop: false,
            },
        ) {
            self.set_move_phase(
                id,
                MovePhase::Restoring {
                    source: origin.source,
                    slot: tab,
                },
            );
        }
    }

    fn set_move_phase(
        &mut self,
        id: TabId,
        phase: MovePhase,
    ) {
        self.pending_moves.insert(id, PendingMove(phase));
    }

    pub(super) fn recover_transfers_to(
        &mut self,
        windows: &mut WindowTable,
        closed: WindowAddress,
    ) {
        let ids: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| {
                (pending.destination_attachment()?.target == closed).then_some(id)
            })
            .collect();
        for id in ids {
            let attachment = self.pending_moves[&id].destination_attachment().unwrap();
            let origin = attachment.origin;
            let views = attachment.views.clone();
            // Taking from the slot also prevents a closing renderer from
            // picking the tab up after we have decided to restore it.
            let group = attachment.slot.recover();
            if let Some(group) = group {
                let returned_views = group.pane_ids();
                if let Some(source) = windows.get_mut(origin.source) {
                    for view_id in views {
                        if !returned_views.contains(&view_id) {
                            source.take_input_endpoint(view_id, None);
                        }
                    }
                }
                self.pending_moves.remove(&id);
                self.restore_tab(windows, id, origin, Arc::new(TabAttachment::new(group)));
            } else if windows.running_renderers.contains(&closed) {
                // Only the source can still have the endpoint. The closing
                // renderer may hold the tab until it sends RenderStopped.
                self.set_move_phase(id, MovePhase::Recovering(attachment.clone()));
            } else {
                // RenderStopped is the last chance for the renderer to return
                // the tab.
                self.pending_moves.remove(&id);
                windows.remove_moved_endpoints(origin.source, id, &views);
                windows.send_transfer(origin.source, TabTransfer::FinishDetach);
            }
        }
    }

    pub(super) fn recover_transfer_endpoints(
        &mut self,
        windows: &mut WindowTable,
        target: WindowAddress,
        closing: &mut WindowHost,
    ) {
        for (&tab_id, pending) in &self.pending_moves {
            let Some(attachment) = pending.destination_with_endpoint() else {
                continue;
            };
            let source_address = attachment.origin.source;
            if attachment.target == target
                && let Some(source) = windows.get_mut(source_address)
            {
                let mut restored_any = false;
                for &view_id in &attachment.views {
                    if let Some(endpoint) = closing.take_input_endpoint(view_id, Some(tab_id)) {
                        source.install_moved_endpoint(view_id, endpoint);
                        restored_any = true;
                    }
                }
                if restored_any {
                    let _ = source.handle_message(WindowMessage::ShowToast(
                        "The new window closed before displaying the tab. The tab was restored."
                            .into(),
                    ));
                }
            }
        }
    }

    pub(super) fn cancel_moves_from(
        &mut self,
        windows: &WindowTable,
        source: WindowAddress,
    ) {
        let mut canceled = Vec::new();
        self.pending_moves.retain(|&id, pending| {
            if pending.source() != source {
                return true;
            }
            match &pending.0 {
                // The acknowledgment handlers dispose of the tab and its
                // endpoint if the source has gone away.
                MovePhase::Attaching(_)
                | MovePhase::Presenting {
                    presentation: MovePresentation::Returning,
                    ..
                } => true,
                MovePhase::Presenting {
                    attachment,
                    presentation: MovePresentation::AwaitingFrame,
                } => {
                    canceled.push((id, attachment.target));
                    false
                }
                MovePhase::Detaching { .. }
                | MovePhase::Preparing(_)
                | MovePhase::Recovering(_)
                | MovePhase::Restoring { .. } => false,
            }
        });
        for (id, target) in canceled {
            windows.send_transfer(target, TabTransfer::Close(id));
        }
    }

    pub(super) fn finish_tab_attach(
        &mut self,
        windows: &mut WindowTable,
        target: WindowAddress,
        id: TabId,
        views: Vec<ViewId>,
        focused_view: ViewId,
        activated_at: Option<u64>,
    ) {
        let Some(pending) = self.pending_moves.get(&id) else {
            return;
        };
        let source = pending.source();
        let slot = match &pending.0 {
            MovePhase::Attaching(attachment) if attachment.target == target => &attachment.slot,
            MovePhase::Restoring { slot, .. } if source == target => slot,
            _ => return,
        };
        let Some(host) = windows.get(target) else {
            return;
        };
        let waiting_for_presentation = source != target && !host.is_launch_presented();
        // If the renderer returned the tab, leave the move for RenderStopped
        // to recover. An already queued acknowledgment can outlive the
        // renderer.
        if !waiting_for_presentation && !slot.commit() {
            return;
        }
        let pending = self.pending_moves.remove(&id).unwrap();
        if source != target {
            let endpoints = windows.remove_moved_endpoints(source, id, &views);
            if endpoints.len() == views.len() {
                let host = windows.get_mut(target).unwrap();
                for (view_id, endpoint) in endpoints {
                    host.install_moved_endpoint(view_id, endpoint);
                }
            } else {
                // Explicitly closing the source during a move closes its tab.
                windows.send_transfer(target, TabTransfer::Close(id));
                return;
            }
        }
        let host = windows.get_mut(target).unwrap();
        host.finish_attached_tab(id, focused_view, activated_at);
        host.notify_renderer();
        if source != target
            && let Some(window) = &host.window
        {
            window.request_redraw();
            window.focus_window();
        }
        if waiting_for_presentation {
            let MovePhase::Attaching(attachment) = pending.0 else {
                unreachable!("only the destination waits for presentation");
            };
            self.set_move_phase(
                id,
                MovePhase::Presenting {
                    attachment,
                    presentation: MovePresentation::AwaitingFrame,
                },
            );
        } else {
            drop(pending);
            host.notify_renderer();
            self.complete_tab_move(windows, source, target);
        }
    }

    fn complete_tab_move(
        &mut self,
        windows: &WindowTable,
        source: WindowAddress,
        target: WindowAddress,
    ) {
        #[cfg(not(target_os = "linux"))]
        let _ = target;
        windows.send_transfer(source, TabTransfer::FinishDetach);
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
        windows: &WindowTable,
        target: WindowAddress,
    ) {
        let ready: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| {
                let MovePhase::Presenting {
                    attachment,
                    presentation: MovePresentation::AwaitingFrame,
                } = &pending.0
                else {
                    return None;
                };
                (attachment.target == target && attachment.slot.commit()).then_some(id)
            })
            .collect();
        for id in ready {
            // A slot that could not be committed stays pending so closing the
            // window can return its endpoint.
            let pending = self.pending_moves.remove(&id).unwrap();
            let source = pending.source();
            drop(pending);
            self.complete_tab_move(windows, source, target);
        }
        if let Some(host) = windows.get(target) {
            host.notify_renderer();
        }
    }

    pub(super) fn return_unpresented_moves_for_quit(
        &mut self,
        windows: &mut WindowTable,
    ) {
        let preparing: Vec<_> = self
            .pending_moves
            .iter()
            .filter_map(|(&id, pending)| pending.preparation().map(|_| id))
            .collect();
        for id in preparing {
            let MovePreparation { origin, group, .. } = self.take_move_preparation(id);
            self.restore_tab(windows, id, origin, Arc::new(TabAttachment::new(*group)));
        }
        for (&id, pending) in &mut self.pending_moves {
            let MovePhase::Presenting {
                attachment,
                presentation,
            } = &mut pending.0
            else {
                continue;
            };
            if *presentation != MovePresentation::AwaitingFrame {
                continue;
            }
            let target = attachment.target;
            if let Some(host) = windows.get_mut(target)
                && !host.is_launch_presented()
            {
                // A minimized window may never submit its first frame. Return
                // just the moving tab so quit can review every live session.
                *presentation = MovePresentation::Returning;
                host.send_to_renderer(crate::renderer::RenderEvent::ReturnUnpresentedTab(id));
            }
        }
    }

    pub(super) fn finish_tab_return(
        &mut self,
        windows: &mut WindowTable,
        target: WindowAddress,
        id: TabId,
    ) {
        let Some(pending) = self.pending_moves.get(&id) else {
            return;
        };
        let MovePhase::Presenting {
            attachment,
            presentation: MovePresentation::Returning,
        } = &pending.0
        else {
            return;
        };
        if attachment.target != target {
            return;
        }
        let origin = attachment.origin;
        let fallback_views = attachment.views.clone();
        let group = attachment.slot.recover();
        self.pending_moves.remove(&id);
        let returned_views = group.as_ref().map_or(fallback_views, TabGroup::pane_ids);
        let endpoints = windows.remove_moved_endpoints(target, id, &returned_views);
        if let Some(group) = group
            && endpoints.len() == returned_views.len()
            && let Some(source) = windows.get_mut(origin.source)
        {
            for (view_id, endpoint) in endpoints {
                source.install_moved_endpoint(view_id, endpoint);
            }
            self.restore_tab(windows, id, origin, Arc::new(TabAttachment::new(group)));
        } else {
            windows.send_transfer(origin.source, TabTransfer::FinishDetach);
        }
    }

    pub(super) fn recover_unpresented_moves(
        &self,
        windows: &WindowTable,
    ) -> std::collections::HashMap<WindowId, Result<(), &'static str>> {
        self.pending_moves
            .iter()
            .filter_map(|(&tab_id, pending)| {
                let attachment = pending.destination_with_endpoint()?;
                let target = attachment.target;
                let host = windows.get(target)?;
                if host.is_launch_presented() {
                    return None;
                }
                if let Some(error) = host.launch_presentation_failure() {
                    return Some((target.id, Err(error)));
                }
                // A transfer window can close to restore its only tab. Leave
                // other tabs in place so they can finish presenting.
                if !host.only_has_tab(tab_id, &attachment.views) {
                    return None;
                }
                let visible = host
                    .render
                    .input_state
                    .lock()
                    .splits
                    .tab(tab_id)
                    .map(crate::split_state::SplitTab::visible_panes)
                    .filter(|panes| !panes.is_empty())
                    .unwrap_or_else(|| attachment.visible_views.clone());
                // If any visible pane has no publisher to finish the resize and
                // no scene the presenter can fall back to, closing returns the
                // tab group to its source.
                let unpresentable = visible.into_iter().any(|view_id| {
                    host.view_endpoint(view_id).is_some_and(|endpoint| {
                        endpoint.terminal_worker.upgrade().is_some_and(|worker| {
                            worker.has_failed() && endpoint.route.presented_scene().is_none()
                        })
                    })
                });
                unpresentable.then_some((target.id, Ok(())))
            })
            .collect()
    }
}

fn can_present_moved_tab(group: &TabGroup) -> bool {
    let visible = group.visible_panes();
    group
        .panes
        .iter()
        .filter(|tab| visible.contains(&tab.id))
        .all(|tab| !tab.terminal_thread.has_failed() || tab.route.presented_scene().is_some())
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use config41::keybindings::Action;

    use super::*;
    use crate::app_events::AppEvent;
    use crate::app_events::WindowEventSender;
    use crate::app_events::WindowLifecycleEvent;
    use crate::app_events::WindowPreparation;
    use crate::renderer::RenderHost;
    use crate::renderer::test_support::connect_renderer;
    use crate::renderer::test_support::fail_terminal_worker;
    use crate::renderer::test_support::test_tab_pty;
    use crate::tab_transfer::Tab;
    use crate::window_host::TabMessage;
    use crate::window_host::TabRecordingClose;
    use crate::window_host::headless_host;
    use crate::window_host::read_pty_until;
    use crate::window_host::request_close_other_tabs;
    use crate::window_host::run_local_action;

    fn view_for(tab: TabId) -> ViewId {
        ViewId(tab.0 + 100)
    }

    fn test_window(
        id: u64,
        first_tab: ViewId,
    ) -> (WindowHost, RenderHost, mpsc::Receiver<AppEvent>) {
        let (mut host, events) = headless_host();
        host.render.event_proxy.address.id = WindowId::from(id);
        let renderer = connect_renderer(&mut host, first_tab);
        (host, renderer, events)
    }

    fn attachment_ack(
        events: &mpsc::Receiver<AppEvent>,
        id: TabId,
    ) -> (Vec<ViewId>, ViewId, Option<u64>) {
        events
            .try_iter()
            .find_map(|event| match event {
                AppEvent::WindowLifecycle(
                    _,
                    WindowLifecycleEvent::TabAttached {
                        id: tab_id,
                        views,
                        focused_view,
                        activated_at,
                    },
                ) if tab_id == id => Some((views, focused_view, activated_at)),
                _ => None,
            })
            .expect("attached tab acknowledgment")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn move_focus_toasts_only_appear_if_the_destination_stays_unfocused() {
        for focused in [true, false] {
            let (sender, _) = mpsc::channel();
            let now = Instant::now();
            let mut app = AppHost::new(WindowEventSender::Headless(sender), None, None, now);
            let (source, _) = headless_host();
            let (mut target, _) = headless_host();
            let source_address = source.render.event_proxy.address;
            target.render.event_proxy.address.id = WindowId::from(42);
            let target_address = target.render.event_proxy.address;
            app.window_table.windows.insert(source_address.id, source);
            app.window_table.windows.insert(target_address.id, target);
            let deadline = now + Duration::from_millis(200);
            app.moves
                .move_focus_checks
                .insert(target_address, (source_address, deadline));
            assert_eq!(
                app.moves.check_move_focus(&mut app.window_table, now),
                Some(deadline)
            );
            assert!(
                app.window_table
                    .windows
                    .values()
                    .all(|host| host.modals.toast_deadline.is_none())
            );
            app.window_table
                .get_mut(target_address)
                .unwrap()
                .set_focused_for_test(focused);
            assert_eq!(
                app.moves.check_move_focus(&mut app.window_table, deadline),
                None
            );
            for host in app.window_table.windows.values() {
                assert_eq!(host.modals.toast_deadline.is_some(), !focused);
            }
        }
    }

    #[test]
    fn transferring_a_tab_does_not_override_destination_selection() {
        use winit::event::Ime;
        use winit::event::WindowEvent;

        #[derive(Clone, Copy)]
        enum Select {
            NoSelection,
            BeforeMove,
            BeforeDetach,
            BeforeAttach,
            BeforeAttachPending,
            AfterAttach,
            ReselectAfterAttach,
            AfterAttachAcknowledged,
        }
        use Select::*;

        for select in [
            NoSelection,
            BeforeMove,
            BeforeDetach,
            BeforeAttach,
            BeforeAttachPending,
            AfterAttach,
            ReselectAfterAttach,
            AfterAttachAcknowledged,
        ] {
            let (tx, _) = mpsc::channel();
            let mut app = AppHost::new(WindowEventSender::Headless(tx), None, None, Instant::now());
            let moved = TabId(1);
            let original = TabId(2);
            let selected = TabId(3);
            let (mut source, mut source_renderer, source_events) = test_window(1, view_for(moved));
            let (mut target, mut target_renderer, target_events) =
                test_window(2, view_for(original));
            let timeout = Duration::from_secs(5);
            let tab = |host: &mut WindowHost, id| {
                let (tab, mut reader) = test_tab(
                    host,
                    view_for(id),
                    "stty raw -echo && printf ready && exec cat",
                );
                assert_eq!(read_pty_until(&mut reader, b"ready", timeout), b"ready");
                (tab, reader)
            };
            let (moving, mut moved_reader) = tab(&mut source, moved);
            source_renderer.accept_startup_tabs_with_ids(vec![(moved, moving)]);
            source.input.active_tab = Some(view_for(moved));
            let (first, mut original_reader) = tab(&mut target, original);
            let (second, mut selected_reader) = tab(&mut target, selected);
            target_renderer
                .accept_startup_tabs_with_ids(vec![(original, first), (selected, second)]);
            for event in target_events.try_iter() {
                if let AppEvent::Window(_, message) = event {
                    target.handle_message(message).unwrap();
                }
            }
            target.startup.launch_presented = true;
            let origin = source.render.event_proxy.address;
            let destination = target.render.event_proxy.address;
            app.window_table.windows.insert(origin.id, source);
            app.window_table.windows.insert(destination.id, target);

            let select_next = |app: &mut AppHost| {
                let target = app.window_table.get_mut(destination).unwrap();
                assert!(run_local_action(
                    target,
                    Action::NextTab,
                    view_for(original)
                ));
                assert_eq!(target.input.active_tab, Some(view_for(selected)));
            };
            let drain_selection = |app: &mut AppHost, renderer: &mut RenderHost| {
                renderer.drain_render_events();
                for event in target_events.try_iter() {
                    if let AppEvent::Window(_, message) = event {
                        app.window_table
                            .get_mut(destination)
                            .unwrap()
                            .handle_message(message)
                            .unwrap();
                    }
                }
            };
            if matches!(select, BeforeMove) {
                select_next(&mut app);
            }
            app.begin_tab_move(
                origin,
                moved,
                MoveDestination::Existing {
                    window: destination,
                    before: None,
                },
            );
            if matches!(select, BeforeDetach) {
                select_next(&mut app);
            }
            if matches!(select, BeforeMove | BeforeDetach) {
                drain_selection(&mut app, &mut target_renderer);
            }
            source_renderer.drain_transfers();
            let detached = source_events
                .try_iter()
                .find_map(|event| match event {
                    AppEvent::WindowLifecycle(
                        _,
                        WindowLifecycleEvent::TabDetached(id, Some(detached)),
                    ) if id == moved => Some(detached),
                    _ => None,
                })
                .unwrap();
            app.finish_tab_detach(origin, moved, Some(detached));
            if matches!(select, BeforeAttach | BeforeAttachPending) {
                select_next(&mut app);
                if matches!(select, BeforeAttach) {
                    drain_selection(&mut app, &mut target_renderer);
                }
            }
            target_renderer.drain_transfers();
            let (moved_views, moved_view, focus) = attachment_ack(&target_events, moved);
            assert_eq!(moved_views, vec![view_for(moved)]);
            assert_eq!(moved_view, view_for(moved));
            if matches!(select, BeforeAttachPending) {
                assert_eq!(
                    target_renderer.active_tab_for_test(),
                    Some(view_for(original))
                );
                assert!(focus.is_none());
            }
            let expected = match select {
                NoSelection => moved,
                AfterAttach | AfterAttachAcknowledged => {
                    select_next(&mut app);
                    if matches!(select, AfterAttachAcknowledged) {
                        drain_selection(&mut app, &mut target_renderer);
                    }
                    selected
                }
                ReselectAfterAttach => {
                    crate::window_host::select_input_tab(
                        app.window_table.get_mut(destination).unwrap(),
                        original,
                    );
                    original
                }
                _ => selected,
            };
            app.moves.finish_tab_attach(
                &mut app.window_table,
                destination,
                moved,
                moved_views,
                moved_view,
                focus,
            );
            assert_eq!(
                app.window_table.windows[&destination.id].input.active_tab,
                Some(view_for(expected))
            );
            drain_selection(&mut app, &mut target_renderer);
            assert_eq!(
                target_renderer.active_tab_for_test(),
                Some(view_for(expected))
            );
            assert!(
                !app.window_table.windows[&origin.id]
                    .input
                    .endpoints
                    .contains_key(&view_for(moved))
            );
            let target = app.window_table.get_mut(destination).unwrap();
            assert_eq!(target.input.active_tab, Some(view_for(expected)));
            assert!(target.input.pending_tab_focus.is_none());
            target.handle_window_event(WindowEvent::Ime(Ime::Commit("typed".into())), false);
            for (id, reader) in [
                (moved, &mut moved_reader),
                (original, &mut original_reader),
                (selected, &mut selected_reader),
            ] {
                target
                    .input
                    .endpoints
                    .get_mut(&view_for(id))
                    .unwrap()
                    .writer
                    .write(b"|")
                    .unwrap();
                let output = read_pty_until(reader, b"|", timeout);
                assert_eq!(
                    output.as_slice(),
                    if id == expected {
                        &b"typed|"[..]
                    } else {
                        &b"|"[..]
                    }
                );
            }
        }
    }

    const MOVED: TabId = TabId(1);
    const NEIGHBOR: TabId = TabId(2);
    const CLOSING: TabId = TabId(3);

    #[test]
    fn tab_moves_wait_until_quit_review_is_canceled() {
        let (mut fixture, _target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        fixture.app.window_table.last_focused = Some(fixture.destination.id);
        fixture.app.quit.request();
        fixture.app.advance_quit();

        fixture.begin_move_to_existing_window();
        assert!(fixture.app.moves.pending_moves.is_empty());

        assert!(fixture.app.cancel_quit(fixture.destination));
        fixture.begin_move_to_existing_window();
        assert!(fixture.app.moves.pending_moves.contains_key(&MOVED));
    }

    #[test]
    fn quit_recovers_a_move_without_waiting_for_the_destinations_first_frame() {
        for existing in [false, true] {
            let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
            if existing {
                let target = transfer
                    .app
                    .window_table
                    .get_mut(transfer.destination)
                    .unwrap();
                let (neighbor, _reader) = test_tab(target, view_for(NEIGHBOR), "exec cat");
                target_renderer.accept_startup_tabs_with_ids(vec![(NEIGHBOR, neighbor)]);
                transfer.begin_move_to_existing_window();
                transfer.queue_existing_window_attachment();
            } else {
                transfer.move_to_new_window();
            }
            transfer.acknowledge_target_attachment(&mut target_renderer);
            transfer.app.window_table.last_focused = Some(transfer.origin.id);
            transfer.app.quit.request();
            transfer.app.advance_quit();
            assert!(!transfer.app.cancel_quit(transfer.origin));

            target_renderer.drain_render_events();
            assert!(transfer.target_events.try_iter().any(|event| matches!(
                event,
                AppEvent::WindowLifecycle(_, WindowLifecycleEvent::TabReturned(MOVED))
            )));
            transfer.app.moves.finish_tab_return(
                &mut transfer.app.window_table,
                transfer.destination,
                MOVED,
            );
            // Once restoration starts, queued destination events cannot
            // move the endpoint back or finish the source's departure.
            transfer.app.moves.finish_tab_attach(
                &mut transfer.app.window_table,
                transfer.destination,
                MOVED,
                vec![view_for(MOVED)],
                view_for(MOVED),
                Some(0),
            );
            transfer.app.moves.finish_tab_return(
                &mut transfer.app.window_table,
                transfer.destination,
                MOVED,
            );
            assert!(matches!(
                transfer.app.moves.pending_moves[&MOVED].0,
                MovePhase::Restoring { .. }
            ));
            assert!(
                !transfer.app.window_table.windows[&transfer.destination.id]
                    .startup
                    .launch_presented
            );
            assert!(
                !transfer.app.window_table.windows[&transfer.destination.id]
                    .input
                    .endpoints
                    .contains_key(&view_for(MOVED))
            );
            if existing {
                assert_eq!(
                    target_renderer.active_tab_for_test(),
                    Some(view_for(NEIGHBOR))
                );
                assert!(!target_renderer.is_stopping_for_test());
            } else {
                assert!(target_renderer.is_stopping_for_test());
                drop(target_renderer);
                transfer.app.renderer_stopped(transfer.destination, Ok(()));
            }

            transfer.finish_restoration(MOVED);
            transfer.app.advance_quit();
            assert!(transfer.app.cancel_quit(transfer.origin));
        }
    }

    #[test]
    fn quit_before_detach_acknowledgment_restores_the_tab_without_opening_a_window() {
        let (mut transfer, _target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.app.begin_tab_move(
            transfer.origin,
            MOVED,
            TabDestination::NewWindow(None).into(),
        );
        transfer.app.quit.request();
        let detached = transfer.take_detached_tab();
        transfer
            .app
            .finish_tab_detach(transfer.origin, MOVED, Some(detached));
        assert_eq!(transfer.app.moves.next_move_preparation_deadline(), None);
        transfer.finish_restoration(MOVED);
    }

    #[test]
    fn timed_out_move_restores_the_tab_and_a_late_result_cannot_complete_its_retry() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer
            .app
            .begin_tab_move(transfer.origin, MOVED, MoveDestination::NewWindow(None));
        let detached = transfer.take_detached_tab();
        transfer
            .app
            .finish_tab_detach(transfer.origin, MOVED, Some(detached));
        let deadline = transfer.app.moves.next_move_preparation_deadline().unwrap();
        let (expired, late_result) = transfer.take_prepared_window();
        transfer.assert_departure_pending();

        transfer
            .app
            .moves
            .expire_move_preparations(&transfer.app.window_table, deadline);
        assert_eq!(transfer.app.moves.next_move_preparation_deadline(), None);
        transfer.finish_restoration(MOVED);
        assert!(target_renderer.active_tab_for_test().is_none());

        transfer
            .app
            .begin_tab_move(transfer.origin, MOVED, MoveDestination::NewWindow(None));
        let detached = transfer.take_detached_tab();
        transfer
            .app
            .finish_tab_detach(transfer.origin, MOVED, Some(detached));
        assert!(
            transfer
                .app
                .moves
                .resolve_move_preparation(
                    &transfer.app.window_table,
                    MOVED,
                    expired,
                    Instant::now(),
                    late_result
                )
                .is_none()
        );
        let (request, prepared) = transfer.take_prepared_window();
        let (origin, tab, _) = transfer
            .app
            .moves
            .resolve_move_preparation(
                &transfer.app.window_table,
                MOVED,
                request,
                Instant::now(),
                prepared,
            )
            .expect("retry preparation");
        transfer.app.moves.attach_moved_tab(
            &transfer.app.window_table,
            MOVED,
            origin,
            tab,
            transfer.destination,
            None,
            None,
        );
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.present_target();
        transfer.assert_completed(transfer.destination, MOVED);
    }

    #[test]
    fn quit_restores_the_tab_before_processing_a_prepared_destination() {
        let (mut transfer, _target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer
            .app
            .begin_tab_move(transfer.origin, MOVED, MoveDestination::NewWindow(None));
        let detached = transfer.take_detached_tab();
        transfer
            .app
            .finish_tab_detach(transfer.origin, MOVED, Some(detached));
        let (request, prepared) = transfer.take_prepared_window();
        transfer.app.window_table.last_focused = Some(transfer.origin.id);

        transfer.app.quit.request();
        transfer.app.advance_quit();
        assert_eq!(transfer.app.moves.next_move_preparation_deadline(), None);
        assert!(
            transfer
                .app
                .moves
                .resolve_move_preparation(
                    &transfer.app.window_table,
                    MOVED,
                    request,
                    Instant::now(),
                    prepared
                )
                .is_none()
        );
        transfer.finish_restoration(MOVED);
        transfer.app.advance_quit();
        assert!(transfer.app.cancel_quit(transfer.origin));
    }

    struct TransferFixture {
        app: AppHost,
        origin: WindowAddress,
        destination: WindowAddress,
        source_renderer: RenderHost,
        source_events: mpsc::Receiver<AppEvent>,
        target_events: mpsc::Receiver<AppEvent>,
        app_events: mpsc::Receiver<AppEvent>,
        route: Arc<crate::session::SessionRoute>,
        reader: Option<pty_pipe41::PtyReader>,
    }

    impl TransferFixture {
        fn new(
            source_order: &[TabId],
            source_active: TabId,
        ) -> (Self, RenderHost) {
            let (tx, app_events) = mpsc::channel();
            let mut app = AppHost::new(WindowEventSender::Headless(tx), None, None, Instant::now());
            let (mut source, mut source_renderer, source_events) =
                test_window(1, view_for(source_active));
            let (target, target_renderer, target_events) = test_window(2, view_for(MOVED));
            let origin = source.render.event_proxy.address;
            let destination = target.render.event_proxy.address;
            let (moved, mut reader) = test_tab(
                &mut source,
                view_for(MOVED),
                "stty raw -echo && printf ready && exec cat",
            );
            assert_eq!(
                read_pty_until(&mut reader, b"ready", Duration::from_secs(5)),
                b"ready"
            );
            source
                .input
                .endpoints
                .get_mut(&view_for(MOVED))
                .unwrap()
                .launch
                .umask = Some(0o077);
            let route = moved.route.clone();
            route.view.lock().host_wake = source.render.thread_handle.clone();
            let moved_index = source_order.iter().position(|&id| id == MOVED).unwrap();
            let mut source_tabs: Vec<_> = source_order
                .iter()
                .copied()
                .filter(|&id| id != MOVED)
                .map(|id| (id, test_tab(&mut source, view_for(id), "exec cat").0))
                .collect();
            source_tabs.insert(moved_index, (MOVED, moved));
            source_renderer.accept_startup_tabs_with_ids(source_tabs);
            source.input.active_tab = Some(view_for(source_active));
            app.window_table.windows.insert(origin.id, source);
            app.window_table.windows.insert(destination.id, target);
            app.window_table.running_renderers.insert(destination);
            (
                Self {
                    app,
                    origin,
                    destination,
                    source_renderer,
                    source_events,
                    target_events,
                    app_events,
                    route,
                    reader: Some(reader),
                },
                target_renderer,
            )
        }

        fn present_target(&mut self) {
            self.app
                .window_table
                .get_mut(self.destination)
                .unwrap()
                .startup
                .launch_presented = true;
            self.app.window_presented(self.destination);
        }

        fn begin_move_to_existing_window(&mut self) {
            self.app.begin_tab_move(
                self.origin,
                MOVED,
                MoveDestination::Existing {
                    window: self.destination,
                    before: None,
                },
            );
        }

        fn queue_existing_window_attachment(&mut self) {
            let detached = self.take_detached_tab();
            self.app
                .finish_tab_detach(self.origin, MOVED, Some(detached));
            assert_eq!(self.app.moves.next_move_preparation_deadline(), None);
        }

        fn move_to_new_window(&mut self) {
            self.app
                .begin_tab_move(self.origin, MOVED, TabDestination::NewWindow(None).into());
            self.queue_new_window_attachment(None);
        }

        fn queue_new_window_attachment(
            &mut self,
            position: Option<WindowPosition>,
        ) {
            let detached = self.take_detached_tab();
            self.prepare_new_window_attachment(detached, position);
        }

        fn prepare_new_window_attachment(
            &mut self,
            detached: DetachedTab,
            position: Option<WindowPosition>,
        ) {
            self.app
                .finish_tab_detach(self.origin, MOVED, Some(detached));
            let (request, prepared) = self.take_prepared_window();
            let (origin, tab, prepared) = self
                .app
                .moves
                .resolve_move_preparation(
                    &self.app.window_table,
                    MOVED,
                    request,
                    Instant::now(),
                    prepared,
                )
                .expect("prepared window");
            assert_eq!(prepared.position(), position);
            self.app.moves.attach_moved_tab(
                &self.app.window_table,
                MOVED,
                origin,
                tab,
                self.destination,
                None,
                None,
            );
        }

        fn take_prepared_window(&self) -> (u64, Result<Box<PreparedWindow>, LaunchFailure>) {
            loop {
                let event = self
                    .app_events
                    .recv_timeout(Duration::from_secs(5))
                    .expect("window preparation result");
                if let AppEvent::LaunchPrepared(
                    WindowPreparation::Transfer {
                        tab: MOVED,
                        request,
                    },
                    _,
                    prepared,
                ) = event
                {
                    return (request, prepared);
                }
            }
        }

        fn take_detached_tab(&mut self) -> DetachedTab {
            self.source_renderer.drain_transfers();
            let detached = self
                .source_events
                .try_iter()
                .find_map(|event| match event {
                    AppEvent::WindowLifecycle(
                        _,
                        WindowLifecycleEvent::TabDetached(MOVED, Some(detached)),
                    ) => Some(detached),
                    _ => None,
                })
                .expect("detached tab");
            assert_eq!(self.source_renderer.pending_departures_for_test(), 1);
            assert!(
                self.app.window_table.windows[&self.origin.id]
                    .input
                    .endpoints
                    .contains_key(&view_for(MOVED))
            );
            detached
        }

        fn acknowledge_target_attachment(
            &mut self,
            target_renderer: &mut RenderHost,
        ) {
            target_renderer.drain_transfers();
            let (views, focused_view, focus) = attachment_ack(&self.target_events, MOVED);
            self.app.moves.finish_tab_attach(
                &mut self.app.window_table,
                self.destination,
                MOVED,
                views,
                focused_view,
                focus,
            );
        }

        fn assert_departure_pending(&mut self) {
            self.source_renderer.drain_transfers();
            assert_eq!(self.source_renderer.pending_departures_for_test(), 1);
        }

        fn fail_worker_at(
            &mut self,
            owner: WindowAddress,
            worker: &Arc<terminal41::TerminalThread>,
        ) {
            let endpoint = self
                .app
                .window_table
                .get_mut(owner)
                .unwrap()
                .input
                .endpoints
                .get_mut(&view_for(MOVED))
                .unwrap();
            fail_terminal_worker(worker, endpoint, self.reader.take().unwrap());
        }

        fn stop_target_renderer(
            &mut self,
            target_renderer: RenderHost,
        ) {
            drop(target_renderer);
            self.app
                .renderer_stopped(self.destination, Err("test renderer stopped"));
            assert!(
                !self
                    .app
                    .window_table
                    .windows
                    .contains_key(&self.destination.id)
            );
        }

        fn finish_restoration(
            &mut self,
            expected_active: TabId,
        ) {
            self.source_renderer.drain_transfers();
            let (views, focused_view, focus) = attachment_ack(&self.source_events, MOVED);
            self.app.moves.finish_tab_attach(
                &mut self.app.window_table,
                self.origin,
                MOVED,
                views,
                focused_view,
                focus,
            );
            self.assert_completed(self.origin, expected_active);
            assert_eq!(
                self.source_renderer.active_tab_for_test(),
                Some(view_for(expected_active))
            );
        }

        fn assert_completed(
            &mut self,
            owner: WindowAddress,
            expected_active: TabId,
        ) {
            self.source_renderer.drain_transfers();
            assert!(self.app.moves.pending_moves.is_empty());
            assert_eq!(self.source_renderer.pending_departures_for_test(), 0);
            assert_eq!(
                self.app.window_table.windows[&self.origin.id]
                    .input
                    .endpoints
                    .contains_key(&view_for(MOVED)),
                owner == self.origin
            );
            let owner = self.app.window_table.get_mut(owner).unwrap();
            assert_eq!(owner.input.active_tab, Some(view_for(expected_active)));
            assert!(Arc::ptr_eq(
                &self.route.view.lock().host_wake,
                &owner.render.thread_handle
            ));
            let endpoint = owner.input.endpoints.get_mut(&view_for(MOVED)).unwrap();
            let launch = crate::window_host::launch_from_endpoint(endpoint, None);
            assert_eq!(launch.prepare().unwrap().umask, Some(0o077));
            if let Some(reader) = &mut self.reader {
                endpoint.writer.write(b"retained").unwrap();
                assert_eq!(
                    read_pty_until(reader, b"retained", Duration::from_secs(5)),
                    b"retained"
                );
            }
        }
    }

    fn test_tab(
        host: &mut WindowHost,
        id: ViewId,
        script: &str,
    ) -> (Tab, pty_pipe41::PtyReader) {
        let (tab, endpoint, reader) = test_tab_pty(id, script);
        host.input.endpoints.insert(id, endpoint);
        (tab, reader)
    }

    #[test]
    fn transfer_to_a_presented_window_moves_the_live_endpoint() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.present_target();
        transfer.begin_move_to_existing_window();
        transfer.queue_existing_window_attachment();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_completed(transfer.destination, MOVED);

        let source = &transfer.app.window_table.windows[&transfer.origin.id]
            .render
            .thread_handle;
        let target = &transfer.app.window_table.windows[&transfer.destination.id]
            .render
            .thread_handle;
        source.take_request();
        target.take_request();
        crate::session::notify_snapshot_ready(&transfer.route.view.lock());
        assert_eq!(source.take_request(), term41::Redraw::None);
        assert_eq!(target.take_request(), term41::Redraw::Snapshot);
        assert!(!transfer.target_events.try_iter().any(|event| matches!(
            event,
            AppEvent::Window(
                _,
                WindowMessage::Software(SoftwareRendererUpdate::RequestRedraw)
            )
        )));
    }

    #[test]
    fn a_new_window_keeps_the_moved_tabs_unavailable_launch_directory() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        let root = tempfile::tempdir().unwrap();
        let unavailable = root.path().join("removed");
        let environment: crate::session::LaunchEnvironment =
            Arc::new([("HOME".into(), root.path().as_os_str().to_owned())]);
        let endpoint = transfer
            .app
            .window_table
            .get_mut(transfer.origin)
            .unwrap()
            .input
            .endpoints
            .get_mut(&view_for(MOVED))
            .unwrap();
        endpoint.launch.directory = Some(unavailable.clone());
        endpoint.launch.environment = Some(environment.clone());

        transfer
            .app
            .begin_tab_move(transfer.origin, MOVED, MoveDestination::NewWindow(None));
        let detached = transfer.take_detached_tab();
        transfer
            .app
            .finish_tab_detach(transfer.origin, MOVED, Some(detached));
        let (request, prepared) = transfer.take_prepared_window();
        let (origin, tab, prepared) = transfer
            .app
            .moves
            .resolve_move_preparation(
                &transfer.app.window_table,
                MOVED,
                request,
                Instant::now(),
                prepared,
            )
            .expect("prepared window");
        let launch = prepared.launch_data();
        assert_eq!(launch.directory.as_ref(), Some(&unavailable));
        assert!(Arc::ptr_eq(
            launch.environment.as_ref().unwrap(),
            &environment
        ));
        assert_eq!(launch.umask, Some(0o077));

        transfer.app.moves.attach_moved_tab(
            &transfer.app.window_table,
            MOVED,
            origin,
            tab,
            transfer.destination,
            None,
            None,
        );
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.present_target();
        transfer.assert_completed(transfer.destination, MOVED);
        let endpoint = &transfer.app.window_table.windows[&transfer.destination.id]
            .input
            .endpoints[&view_for(MOVED)];
        assert_eq!(endpoint.launch.directory.as_ref(), Some(&unavailable));
        assert!(Arc::ptr_eq(
            endpoint.launch.environment.as_ref().unwrap(),
            &environment
        ));
    }

    #[test]
    fn renderer_stop_before_commit_restores_the_live_tab() {
        for already_presented in [true, false] {
            let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
            if already_presented {
                transfer.present_target();
            }
            transfer.begin_move_to_existing_window();
            transfer.queue_existing_window_attachment();
            target_renderer.drain_transfers();
            let (views, view_id, activated_at) = attachment_ack(&transfer.target_events, MOVED);
            if !already_presented {
                transfer.app.moves.finish_tab_attach(
                    &mut transfer.app.window_table,
                    transfer.destination,
                    MOVED,
                    views.clone(),
                    view_id,
                    activated_at,
                );
                transfer.assert_departure_pending();
            }

            // The renderer returns the tab before the app handles the queued
            // attachment or presentation event, and before RenderStopped.
            drop(target_renderer);
            if already_presented {
                transfer.app.moves.finish_tab_attach(
                    &mut transfer.app.window_table,
                    transfer.destination,
                    MOVED,
                    views,
                    view_id,
                    activated_at,
                );
            } else {
                transfer.present_target();
            }
            transfer.assert_departure_pending();
            transfer
                .app
                .renderer_stopped(transfer.destination, Err("test renderer stopped"));
            transfer.finish_restoration(MOVED);
        }
    }

    #[test]
    fn renderer_stop_after_commit_does_not_return_the_tab() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.present_target();
        transfer.begin_move_to_existing_window();
        transfer.queue_existing_window_attachment();
        let slot = transfer.app.moves.pending_moves[&MOVED]
            .destination_attachment()
            .unwrap()
            .slot
            .clone();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        assert!(transfer.app.moves.pending_moves.is_empty());

        // Keep the slot reachable through the renderer's weak reference to
        // check that a committed tab cannot be returned even in that case.
        drop(target_renderer);
        assert!(slot.recover().is_none());
    }

    #[test]
    fn destination_closure_during_quit_returns_the_tab_before_a_late_attachment_ack() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.begin_move_to_existing_window();
        transfer.queue_existing_window_attachment();
        target_renderer.drain_transfers();
        let (views, view_id, late_ack) = attachment_ack(&transfer.target_events, MOVED);

        transfer.app.window_table.last_focused = Some(transfer.origin.id);
        transfer.app.quit.request();
        transfer.app.advance_quit();
        transfer.app.close_window(transfer.destination.id, Ok(()));
        transfer.assert_departure_pending();
        assert!(matches!(
            transfer.app.moves.pending_moves[&MOVED].0,
            MovePhase::Recovering(_)
        ));
        transfer.app.moves.finish_tab_attach(
            &mut transfer.app.window_table,
            transfer.destination,
            MOVED,
            views.clone(),
            view_id,
            late_ack,
        );
        transfer.stop_target_renderer(target_renderer);
        transfer.app.moves.finish_tab_attach(
            &mut transfer.app.window_table,
            transfer.destination,
            MOVED,
            views,
            view_id,
            late_ack,
        );
        transfer.finish_restoration(MOVED);
        transfer.app.advance_quit();
        assert!(transfer.app.cancel_quit(transfer.origin));
    }

    #[test]
    fn closing_the_source_during_quit_discards_the_returned_tabs_endpoint() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        let (neighbor, _reader) = test_tab(target, view_for(NEIGHBOR), "exec cat");
        target_renderer.accept_startup_tabs_with_ids(vec![(NEIGHBOR, neighbor)]);
        transfer.begin_move_to_existing_window();
        transfer.queue_existing_window_attachment();
        transfer.acknowledge_target_attachment(&mut target_renderer);

        transfer.app.quit.request();
        transfer.app.advance_quit();
        target_renderer.drain_render_events();
        transfer.app.close_window(transfer.origin.id, Ok(()));
        for event in transfer.target_events.try_iter() {
            if let AppEvent::WindowLifecycle(address, WindowLifecycleEvent::TabReturned(id)) = event
            {
                transfer
                    .app
                    .handle_window_lifecycle(address, WindowLifecycleEvent::TabReturned(id));
            }
        }
        assert!(transfer.app.moves.pending_moves.is_empty());
        assert!(
            !transfer.app.window_table.windows[&transfer.destination.id]
                .input
                .endpoints
                .contains_key(&view_for(MOVED))
        );
        assert_eq!(
            target_renderer.active_tab_for_test(),
            Some(view_for(NEIGHBOR))
        );
    }

    #[test]
    fn closing_the_source_before_commit_closes_the_moving_tab() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.present_target();
        transfer.begin_move_to_existing_window();
        transfer.queue_existing_window_attachment();
        target_renderer.drain_transfers();
        transfer.app.close_window(transfer.origin.id, Ok(()));

        let (views, view_id, activated_at) = attachment_ack(&transfer.target_events, MOVED);
        transfer.app.moves.finish_tab_attach(
            &mut transfer.app.window_table,
            transfer.destination,
            MOVED,
            views,
            view_id,
            activated_at,
        );
        target_renderer.drain_transfers();

        assert!(transfer.app.moves.pending_moves.is_empty());
        assert!(target_renderer.active_tab_for_test().is_none());
        assert!(
            transfer.app.window_table.windows[&transfer.destination.id]
                .input
                .endpoints
                .is_empty()
        );
    }

    #[test]
    fn closing_the_source_after_attachment_cancels_the_unpresented_move() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        transfer.app.close_window(transfer.origin.id, Ok(()));
        transfer.present_target();
        target_renderer.drain_transfers();

        assert!(transfer.app.moves.pending_moves.is_empty());
        assert!(target_renderer.active_tab_for_test().is_none());
        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        for event in transfer.target_events.try_iter() {
            if let AppEvent::Window(_, message) = event {
                target.handle_message(message).unwrap();
            }
        }
        assert!(target.input.endpoints.is_empty());
    }

    #[test]
    fn closing_the_target_before_attachment_restores_the_tab_around_pending_closes() {
        let (mut transfer, mut target_renderer) =
            TransferFixture::new(&[NEIGHBOR, MOVED, CLOSING], NEIGHBOR);
        transfer.present_target();
        transfer.begin_move_to_existing_window();

        // The window thread still sees the moving tab in its order snapshot.
        // The renderer detaches it before processing these close requests.
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        assert!(run_local_action(
            source,
            Action::CloseActiveTab,
            view_for(CLOSING)
        ));
        request_close_other_tabs(source, NEIGHBOR);
        assert!(source.input.closing_tabs.contains(&view_for(MOVED)));
        transfer.queue_existing_window_attachment();

        let mut pending_close = None;
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        transfer.source_renderer.drain_render_events();
        for event in transfer.source_events.try_iter() {
            if let AppEvent::Window(_, message) = event {
                match message {
                    WindowMessage::Close(CloseMessage::FinalizeTabRecordings(
                        TabRecordingClose::Tab { tab_id, ref views },
                    )) => {
                        assert_eq!(tab_id, CLOSING);
                        assert_eq!(views, &[view_for(CLOSING)]);
                        assert!(pending_close.replace(message).is_none());
                    }
                    WindowMessage::Close(CloseMessage::FinalizeTabRecordings(_)) => {
                        panic!("the rejected tab must not start recording finalization");
                    }
                    WindowMessage::Close(CloseMessage::CancelTabClosures(ref rejected)) => {
                        assert_eq!(rejected, &[view_for(MOVED)]);
                        source.handle_message(message).unwrap();
                    }
                    _ => {}
                }
            }
        }
        let close = pending_close.expect("the other tab still needs recording finalization");

        transfer.app.close_window(transfer.destination.id, Ok(()));
        target_renderer.drain_transfers();
        assert!(transfer.target_events.try_recv().is_err());
        transfer.finish_restoration(NEIGHBOR);

        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        assert_eq!(
            source.render.input_state.lock().tab_order,
            [NEIGHBOR, MOVED, CLOSING]
        );
        assert!(source.input.closing_tabs.contains(&view_for(CLOSING)));
        assert!(run_local_action(
            source,
            Action::NextTab,
            view_for(NEIGHBOR)
        ));
        assert_eq!(source.input.active_tab, Some(view_for(MOVED)));
        source.handle_message(close).unwrap();
        transfer.source_renderer.drain_render_events();
        for event in transfer.source_events.try_iter() {
            if let AppEvent::Window(_, message) = event {
                source.handle_message(message).unwrap();
            }
        }
        assert!(!source.input.endpoints.contains_key(&view_for(CLOSING)));
        assert_eq!(
            source.render.input_state.lock().tab_order,
            [NEIGHBOR, MOVED]
        );
    }

    #[test]
    fn closing_the_last_source_neighbor_keeps_the_detached_endpoint_until_attachment() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[NEIGHBOR, MOVED], MOVED);
        transfer.present_target();
        transfer.begin_move_to_existing_window();
        transfer.queue_existing_window_attachment();

        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        source.input.closing_tabs.insert(view_for(NEIGHBOR));
        source
            .render
            .event_tx
            .send(crate::renderer::RenderEvent::CloseTab(
                crate::renderer::TabCloseRequest {
                    tab_id: NEIGHBOR,
                    views: vec![view_for(NEIGHBOR)],
                },
            ))
            .unwrap();
        transfer.source_renderer.drain_render_events();
        for event in transfer.source_events.try_iter() {
            if let AppEvent::Window(
                _,
                message @ (WindowMessage::Close(CloseMessage::FinalizeTabRecordings(_))
                | WindowMessage::Close(CloseMessage::FinalizeWindowRecordings { .. })),
            ) = event
            {
                source.handle_message(message).unwrap();
            }
        }
        transfer.source_renderer.drain_render_events();
        for event in transfer.source_events.try_iter() {
            if let AppEvent::Window(
                _,
                WindowMessage::Tab(TabLifecycleMessage::Remove {
                    view_id: tab,
                    closed_tab,
                }),
            ) = event
            {
                source.take_input_endpoint(tab, closed_tab);
            }
        }
        assert!(!source.input.endpoints.contains_key(&view_for(NEIGHBOR)));
        assert!(source.input.endpoints.contains_key(&view_for(MOVED)));

        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_completed(transfer.destination, MOVED);
    }

    #[test]
    fn dropping_a_tab_into_a_new_window_waits_for_its_first_frame() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        #[cfg(target_os = "macos")]
        let position = WindowPosition::AppKit(objc2_foundation::NSPoint::new(-1280.5, 982.25));
        #[cfg(not(target_os = "macos"))]
        let position = WindowPosition::Physical(winit::dpi::PhysicalPosition::new(-1280, 982));
        transfer
            .app
            .complete_tab_drop(transfer.origin, MOVED, None, Some(position));
        transfer.queue_new_window_attachment(Some(position));
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        transfer.present_target();
        transfer.assert_completed(transfer.destination, MOVED);
    }

    #[test]
    fn moving_a_failed_worker_to_a_different_grid_completes_or_restores_the_tab() {
        for source_presented in [true, false] {
            let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
            transfer.app.begin_tab_move(
                transfer.origin,
                MOVED,
                TabDestination::NewWindow(None).into(),
            );
            let detached = transfer.take_detached_tab();
            let old_snapshot = {
                let mut terminal = detached.group.panes[0].terminal.lock();
                terminal41::TerminalProcessor::new().process_bytes(&mut terminal, b"saved");
                let (_, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
                output.read().clone()
            };
            if source_presented {
                crate::renderer::frame_prep::prepare_terminal_frame(
                    &old_snapshot,
                    &transfer.route,
                    &detached.group.panes[0].terminal,
                    false,
                    crate::renderer::frame_prep::FrameRowPitch::Fixed(16.0),
                    None,
                )
                .commit_if_presented(&transfer.route, true);
            }
            let terminal = detached.group.panes[0].terminal.clone();
            let worker = detached.group.panes[0].terminal_thread.clone();
            if source_presented {
                transfer.fail_worker_at(transfer.origin, &worker);
            }

            let destination = transfer.destination;
            transfer.app.window_table.windows[&destination.id]
                .render
                .event_tx
                .send(crate::renderer::RenderEvent::Resized {
                    width: 480,
                    height: 240,
                })
                .unwrap();
            target_renderer.drain_render_events();
            transfer.prepare_new_window_attachment(detached, None);
            transfer.acknowledge_target_attachment(&mut target_renderer);
            transfer.assert_departure_pending();
            assert_ne!(terminal.lock().viewport().cols, old_snapshot.viewport_cols);
            if !source_presented {
                transfer.fail_worker_at(destination, &worker);
            }

            let frame = crate::renderer::frame_prep::prepare_terminal_frame(
                &old_snapshot,
                &transfer.route,
                &terminal,
                worker.has_failed(),
                crate::renderer::frame_prep::FrameRowPitch::Unavailable,
                None,
            );
            let mut launch_presented = false;
            assert_eq!(
                frame.acknowledge_launch(&mut launch_presented),
                source_presented
            );
            transfer.app.recover_unpresented_moves();
            if source_presented {
                assert!(Arc::ptr_eq(&frame.scene.snapshot, &old_snapshot));
                transfer.present_target();
                transfer.assert_completed(destination, MOVED);
            } else {
                assert!(
                    !transfer
                        .app
                        .window_table
                        .windows
                        .contains_key(&destination.id)
                );
                transfer.stop_target_renderer(target_renderer);
                transfer.finish_restoration(MOVED);
            }
        }
    }

    #[test]
    fn moving_a_failed_worker_without_a_saved_scene_restores_the_tab_before_opening_a_window() {
        let (mut transfer, _target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.app.begin_tab_move(
            transfer.origin,
            MOVED,
            TabDestination::NewWindow(None).into(),
        );
        let detached = transfer.take_detached_tab();
        transfer.fail_worker_at(transfer.origin, &detached.group.panes[0].terminal_thread);
        transfer
            .app
            .finish_tab_detach(transfer.origin, MOVED, Some(detached));
        assert_eq!(transfer.app.moves.next_move_preparation_deadline(), None);
        transfer.finish_restoration(MOVED);
    }

    #[test]
    fn exhausting_first_frame_retries_restores_the_tab() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        target.startup.present_failures = crate::window_host::MAX_PRESENT_FAILURES;
        transfer.app.recover_unpresented_moves();
        assert!(
            !transfer
                .app
                .window_table
                .windows
                .contains_key(&transfer.destination.id)
        );
        transfer.stop_target_renderer(target_renderer);
        transfer.finish_restoration(MOVED);
    }

    #[test]
    fn losing_the_target_surface_before_presentation_restores_the_tab() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        let result = target.handle_message(WindowMessage::Software(SoftwareRendererUpdate::Use));
        assert!(result.is_err());
        transfer.app.close_window(transfer.destination.id, result);
        transfer.stop_target_renderer(target_renderer);
        transfer.finish_restoration(MOVED);
    }

    #[test]
    fn stopping_a_new_window_renderer_before_presentation_restores_the_tab() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        transfer.stop_target_renderer(target_renderer);
        transfer.finish_restoration(MOVED);
    }

    #[test]
    fn restoring_an_unpresented_tab_denies_the_targets_kitty_file_prompts() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);

        let mut term = terminal41::test_support::TestTerm::new_80x24();
        term.process(b"\x1b_Ga=q,t=f,f=32,s=1,v=1,i=7;L3RtcC9pbWFnZS5yZ2Jh\x1b\\");
        term.process(b"\x1b_Ga=q,t=f,f=32,s=1,v=1,i=8;L3RtcC9pbWFnZS5yZ2Jh\x1b\\");
        assert_eq!(term.effects.kitty_file_requests.len(), 2);
        transfer.route.pending_permissions.lock().files = term.effects;
        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        target.handle_tab_message(view_for(MOVED), TabMessage::PermissionRequestsReady);
        assert!(target.modals.permissions.active().is_some());
        assert_eq!(target.modals.permissions.queued().len(), 1);

        let mut reader = transfer.reader.take().unwrap();
        transfer.stop_target_renderer(target_renderer);
        transfer.finish_restoration(MOVED);
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        let effects = terminal41::TerminalProcessor::new().process_bytes(
            &mut source.input.endpoints[&view_for(MOVED)].terminal.lock(),
            b"",
        );
        crate::window_host::apply_terminal_effects(source, view_for(MOVED), effects);
        source
            .input
            .endpoints
            .get_mut(&view_for(MOVED))
            .unwrap()
            .writer
            .write_reply(b"|")
            .unwrap();
        assert_eq!(
            read_pty_until(&mut reader, b"|", Duration::from_secs(5)),
            b"\x1b_Gi=7;EPERM\x1b\\\x1b_Gi=8;EPERM\x1b\\|",
        );
    }

    #[test]
    fn stopping_a_new_window_renderer_before_the_app_handles_attachment_restores_the_tab() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.move_to_new_window();
        target_renderer.drain_transfers();
        let _focus = attachment_ack(&transfer.target_events, MOVED);
        transfer.assert_departure_pending();

        transfer.stop_target_renderer(target_renderer);
        transfer.finish_restoration(MOVED);
    }

    #[test]
    fn stopping_an_existing_unpresented_window_renderer_restores_the_tab() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        transfer.begin_move_to_existing_window();
        transfer.queue_existing_window_attachment();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        transfer.stop_target_renderer(target_renderer);
        transfer.finish_restoration(MOVED);
    }

    #[test]
    fn restoring_a_tab_after_target_renderer_stop_respects_new_source_selection() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[NEIGHBOR, MOVED], MOVED);
        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        crate::window_host::select_input_tab(source, NEIGHBOR);
        transfer.source_renderer.drain_render_events();
        for event in transfer.source_events.try_iter() {
            if let AppEvent::Window(
                _,
                message @ WindowMessage::Tab(TabLifecycleMessage::SetActive { .. }),
            ) = event
            {
                source.handle_message(message).unwrap();
            }
        }
        assert!(source.input.pending_tab_focus.is_none());

        transfer.stop_target_renderer(target_renderer);
        transfer.finish_restoration(NEIGHBOR);
    }

    #[test]
    fn moving_a_split_tab_to_an_existing_window_preserves_panes_ratios_and_focus() {
        use term41::split::ResizeDirection;
        use term41::split::SplitAxis;

        let (mut transfer, mut target_renderer) = TransferFixture::new(&[NEIGHBOR, MOVED], MOVED);
        transfer.present_target();
        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        let dest_tab = TabId(30);
        let (dest_pane, _dest_reader) = test_tab(target, view_for(dest_tab), "exec cat");
        target_renderer.accept_startup_tabs_with_ids(vec![(dest_tab, dest_pane)]);

        let right_pane = ViewId(902);
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        let (right_tab, _right_reader) = test_tab(source, right_pane, "exec cat");
        transfer.source_renderer.install_split_pane_for_test(
            view_for(MOVED),
            SplitAxis::Horizontal,
            right_tab,
            Some((ResizeDirection::Left, 0.2)),
            false,
        );
        let expected_tree = transfer.source_renderer.split_tree_for_test(MOVED).unwrap();

        transfer.begin_move_to_existing_window();
        transfer.queue_existing_window_attachment();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.source_renderer.drain_transfers();

        assert!(transfer.app.moves.pending_moves.is_empty());
        assert_eq!(transfer.source_renderer.pending_departures_for_test(), 0);
        assert_eq!(
            transfer.source_renderer.active_tab_for_test(),
            Some(view_for(NEIGHBOR))
        );
        let source = &transfer.app.window_table.windows[&transfer.origin.id];
        assert!(!source.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(!source.input.endpoints.contains_key(&right_pane));

        let target = &transfer.app.window_table.windows[&transfer.destination.id];
        assert!(target.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(target.input.endpoints.contains_key(&right_pane));
        assert_eq!(target.input.active_tab, Some(right_pane));
        assert_eq!(target_renderer.active_tab_for_test(), Some(right_pane));
        assert_eq!(
            target_renderer.split_tree_for_test(MOVED),
            Some(expected_tree)
        );
    }

    #[test]
    fn moving_a_zoomed_split_tab_to_a_new_window_and_restoring_on_stop_preserves_state() {
        use term41::split::ResizeDirection;
        use term41::split::SplitAxis;

        for complete_presentation in [true, false] {
            let (mut transfer, mut target_renderer) =
                TransferFixture::new(&[NEIGHBOR, MOVED], MOVED);
            let right_pane = ViewId(903);
            let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
            let (right_tab, _right_reader) = test_tab(source, right_pane, "exec cat");
            transfer.source_renderer.install_split_pane_for_test(
                view_for(MOVED),
                SplitAxis::Vertical,
                right_tab,
                Some((ResizeDirection::Up, 0.15)),
                true,
            );
            let expected_tree = transfer.source_renderer.split_tree_for_test(MOVED).unwrap();

            transfer.move_to_new_window();
            transfer.acknowledge_target_attachment(&mut target_renderer);
            transfer.assert_departure_pending();

            let target = &transfer.app.window_table.windows[&transfer.destination.id];
            assert!(target.input.endpoints.contains_key(&view_for(MOVED)));
            assert!(target.input.endpoints.contains_key(&right_pane));
            assert_eq!(target.input.active_tab, Some(right_pane));
            assert_eq!(target_renderer.active_tab_for_test(), Some(right_pane));
            assert_eq!(
                target_renderer.split_tree_for_test(MOVED).as_ref(),
                Some(&expected_tree)
            );

            if complete_presentation {
                transfer.present_target();
                transfer.source_renderer.drain_transfers();
                assert!(transfer.app.moves.pending_moves.is_empty());
                assert_eq!(transfer.source_renderer.pending_departures_for_test(), 0);
                let target = &transfer.app.window_table.windows[&transfer.destination.id];
                assert!(target.input.endpoints.contains_key(&view_for(MOVED)));
                assert!(target.input.endpoints.contains_key(&right_pane));
                assert_eq!(
                    target_renderer.split_tree_for_test(MOVED),
                    Some(expected_tree)
                );
            } else {
                transfer.stop_target_renderer(target_renderer);
                transfer.source_renderer.drain_transfers();
                let (views, focused_view, focus) = attachment_ack(&transfer.source_events, MOVED);
                assert_eq!(views, vec![view_for(MOVED), right_pane]);
                assert_eq!(focused_view, right_pane);
                transfer.app.moves.finish_tab_attach(
                    &mut transfer.app.window_table,
                    transfer.origin,
                    MOVED,
                    views,
                    focused_view,
                    focus,
                );
                transfer.source_renderer.drain_transfers();
                assert!(transfer.app.moves.pending_moves.is_empty());
                assert_eq!(transfer.source_renderer.pending_departures_for_test(), 0);
                let source = &transfer.app.window_table.windows[&transfer.origin.id];
                assert!(source.input.endpoints.contains_key(&view_for(MOVED)));
                assert!(source.input.endpoints.contains_key(&right_pane));
                assert_eq!(source.input.active_tab, Some(right_pane));
                assert_eq!(
                    transfer.source_renderer.active_tab_for_test(),
                    Some(right_pane)
                );
                assert_eq!(
                    transfer.source_renderer.split_tree_for_test(MOVED),
                    Some(expected_tree)
                );
            }
        }
    }

    #[test]
    fn failing_a_visible_sibling_pane_in_an_unpresented_split_transfer_restores_the_group() {
        use term41::split::SplitAxis;

        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        let right_pane = ViewId(904);
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        let (right_tab, right_reader) = test_tab(source, right_pane, "exec cat");
        let right_worker = right_tab.terminal_thread.clone();
        transfer.source_renderer.install_split_pane_for_test(
            view_for(MOVED),
            SplitAxis::Horizontal,
            right_tab,
            None,
            false,
        );
        let expected_tree = transfer.source_renderer.split_tree_for_test(MOVED).unwrap();

        transfer.app.begin_tab_move(
            transfer.origin,
            MOVED,
            TabDestination::NewWindow(None).into(),
        );
        let detached = transfer.take_detached_tab();
        let left_worker = detached.group.panes[0].terminal_thread.clone();
        transfer.prepare_new_window_attachment(detached, None);
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        // Fail the unfocused visible sibling (`view_for(MOVED)`) while the
        // focused pane (`right_pane`) stays healthy.
        transfer.fail_worker_at(transfer.destination, &left_worker);
        drop((right_worker, right_reader));

        transfer.app.recover_unpresented_moves();
        assert!(
            !transfer
                .app
                .window_table
                .windows
                .contains_key(&transfer.destination.id)
        );
        transfer.stop_target_renderer(target_renderer);
        transfer.source_renderer.drain_transfers();
        let (views, focused_view, focus) = attachment_ack(&transfer.source_events, MOVED);
        transfer.app.moves.finish_tab_attach(
            &mut transfer.app.window_table,
            transfer.origin,
            MOVED,
            views,
            focused_view,
            focus,
        );
        transfer.source_renderer.drain_transfers();
        let source = &transfer.app.window_table.windows[&transfer.origin.id];
        assert!(source.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(source.input.endpoints.contains_key(&right_pane));
        assert_eq!(
            transfer.source_renderer.split_tree_for_test(MOVED),
            Some(expected_tree)
        );
    }

    #[test]
    fn quit_returns_an_unpresented_split_tab_with_all_endpoints_and_tree_intact() {
        use term41::split::ResizeDirection;
        use term41::split::SplitAxis;

        let (mut transfer, mut target_renderer) = TransferFixture::new(&[NEIGHBOR, MOVED], MOVED);
        let right_pane = ViewId(905);
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        let (right_tab, _right_reader) = test_tab(source, right_pane, "exec cat");
        transfer.source_renderer.install_split_pane_for_test(
            view_for(MOVED),
            SplitAxis::Horizontal,
            right_tab,
            Some((ResizeDirection::Right, 0.2)),
            false,
        );
        let expected_tree = transfer.source_renderer.split_tree_for_test(MOVED).unwrap();

        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        transfer.app.window_table.last_focused = Some(transfer.origin.id);
        transfer.app.quit.request();
        transfer.app.advance_quit();
        target_renderer.drain_render_events();
        assert!(transfer.target_events.try_iter().any(|event| matches!(
            event,
            AppEvent::WindowLifecycle(_, WindowLifecycleEvent::TabReturned(MOVED))
        )));
        transfer.app.moves.finish_tab_return(
            &mut transfer.app.window_table,
            transfer.destination,
            MOVED,
        );

        transfer.source_renderer.drain_transfers();
        let (views, focused_view, focus) = attachment_ack(&transfer.source_events, MOVED);
        assert_eq!(views, vec![view_for(MOVED), right_pane]);
        assert_eq!(focused_view, right_pane);
        transfer.app.moves.finish_tab_attach(
            &mut transfer.app.window_table,
            transfer.origin,
            MOVED,
            views,
            focused_view,
            focus,
        );
        transfer.source_renderer.drain_transfers();

        assert!(transfer.app.moves.pending_moves.is_empty());
        assert_eq!(transfer.source_renderer.pending_departures_for_test(), 0);
        let source = &transfer.app.window_table.windows[&transfer.origin.id];
        assert!(source.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(source.input.endpoints.contains_key(&right_pane));
        let target = &transfer.app.window_table.windows[&transfer.destination.id];
        assert!(!target.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(!target.input.endpoints.contains_key(&right_pane));
        assert_eq!(
            transfer.source_renderer.split_tree_for_test(MOVED),
            Some(expected_tree)
        );
    }

    #[test]
    fn recovery_keeps_a_new_tab_awaiting_its_input_endpoint() {
        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        target_renderer.accept_startup_tabs_with_ids(Vec::new());
        transfer.app.begin_tab_move(
            transfer.origin,
            MOVED,
            TabDestination::NewWindow(None).into(),
        );
        let detached = transfer.take_detached_tab();
        let moved_worker = detached.group.panes[0].terminal_thread.clone();
        transfer.prepare_new_window_attachment(detached, None);
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        // Install a second tab on the destination renderer without yet
        // delivering its `Open` message to the window host's endpoint map.
        let extra_view = ViewId(906);
        let (extra_tab, extra_endpoint, _extra_reader) = test_tab_pty(extra_view, "exec cat");
        let (started_tx, _started_rx) = mpsc::channel();
        target_renderer.install_new_tab_for_test(
            crate::session::Session {
                tab: extra_tab,
                endpoint: extra_endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Notify(started_tx),
                ),
            },
            0,
            crate::renderer::TabLaunchTarget::NewTab(crate::renderer::NewTabPlacement::End),
        );
        assert!(
            !transfer.app.window_table.windows[&transfer.destination.id]
                .input
                .endpoints
                .contains_key(&extra_view)
        );

        transfer.fail_worker_at(transfer.destination, &moved_worker);
        transfer.app.recover_unpresented_moves();
        assert!(
            transfer
                .app
                .window_table
                .get(transfer.destination)
                .is_some(),
            "recovery must not close a window that owns an unrelated new tab"
        );
    }

    #[test]
    fn split_and_break_do_not_mutate_uncommitted_attachment_before_quit_return() {
        use term41::split::SplitAxis;

        let (mut transfer, mut target_renderer) = TransferFixture::new(&[NEIGHBOR, MOVED], MOVED);
        target_renderer.accept_startup_tabs_with_ids(Vec::new());
        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        // A queued split finishing before the destination's first frame must
        // not mutate the uncommitted attachment's pane membership; it opens as
        // a separate tab in the destination instead.
        let extra_view = ViewId(907);
        let (extra_tab, extra_endpoint, _extra_reader) = test_tab_pty(extra_view, "exec cat");
        let (started_tx, _started_rx) = mpsc::channel();
        target_renderer.install_new_tab_for_test(
            crate::session::Session {
                tab: extra_tab,
                endpoint: extra_endpoint,
                start_terminal: crate::session::PendingTerminalWorker::for_test(
                    crate::session::TestTerminalStart::Notify(started_tx),
                ),
            },
            0,
            crate::renderer::TabLaunchTarget::SplitPane(view_for(MOVED), SplitAxis::Horizontal),
        );
        for event in transfer.target_events.try_iter() {
            if let AppEvent::Window(_, message) = event {
                transfer
                    .app
                    .window_table
                    .get_mut(transfer.destination)
                    .unwrap()
                    .handle_message(message)
                    .unwrap();
            }
        }
        assert_eq!(
            target_renderer.split_tree_for_test(MOVED).unwrap().views(),
            vec![view_for(MOVED)]
        );

        // Requesting quit returns `MOVED` cleanly with all of its endpoints
        // intact while leaving the newly opened sibling tab in `destination`.
        transfer.app.window_table.last_focused = Some(transfer.origin.id);
        transfer.app.quit.request();
        transfer.app.advance_quit();
        target_renderer.drain_render_events();
        assert!(transfer.target_events.try_iter().any(|event| matches!(
            event,
            AppEvent::WindowLifecycle(_, WindowLifecycleEvent::TabReturned(MOVED))
        )));
        transfer.app.moves.finish_tab_return(
            &mut transfer.app.window_table,
            transfer.destination,
            MOVED,
        );
        transfer.finish_restoration(MOVED);
        let source = &transfer.app.window_table.windows[&transfer.origin.id];
        assert!(source.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(!source.input.endpoints.contains_key(&extra_view));
        let target = &transfer.app.window_table.windows[&transfer.destination.id];
        assert!(target.input.endpoints.contains_key(&extra_view));
    }

    #[test]
    fn stopping_target_after_optimistic_break_pane_still_restores_all_endpoints() {
        use term41::split::SplitAxis;

        let (mut transfer, mut target_renderer) = TransferFixture::new(&[NEIGHBOR, MOVED], MOVED);
        target_renderer.accept_startup_tabs_with_ids(Vec::new());
        let right_pane = ViewId(908);
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        let (right_tab, _right_reader) = test_tab(source, right_pane, "exec cat");
        transfer.source_renderer.install_split_pane_for_test(
            view_for(MOVED),
            SplitAxis::Horizontal,
            right_tab,
            None,
            false,
        );
        let expected_tree = transfer.source_renderer.split_tree_for_test(MOVED).unwrap();

        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        // Optimistically run BreakPaneToTab on the unpresented destination
        // window thread (which mutates `input_state.splits`), then stop the
        // destination renderer before it drains that event.
        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        assert!(run_local_action(target, Action::BreakPaneToTab, right_pane));

        transfer.stop_target_renderer(target_renderer);
        transfer.source_renderer.drain_transfers();
        let (views, focused_view, focus) = attachment_ack(&transfer.source_events, MOVED);
        assert_eq!(views, vec![view_for(MOVED), right_pane]);
        assert_eq!(focused_view, right_pane);
        transfer.app.moves.finish_tab_attach(
            &mut transfer.app.window_table,
            transfer.origin,
            MOVED,
            views,
            focused_view,
            focus,
        );
        transfer.source_renderer.drain_transfers();

        let source = &transfer.app.window_table.windows[&transfer.origin.id];
        assert!(source.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(source.input.endpoints.contains_key(&right_pane));
        assert_eq!(
            transfer.source_renderer.split_tree_for_test(MOVED),
            Some(expected_tree)
        );
    }

    #[test]
    fn recovering_zoomed_split_transfer_checks_newly_focused_pane_worker() {
        use term41::split::SplitAxis;

        let (mut transfer, mut target_renderer) = TransferFixture::new(&[MOVED], MOVED);
        target_renderer.accept_startup_tabs_with_ids(Vec::new());
        let right_pane = ViewId(909);
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        let (right_tab, _right_reader) = test_tab(source, right_pane, "exec cat");
        // Zoom on `right_pane` so `view_for(MOVED)` is initially hidden.
        transfer.source_renderer.install_split_pane_for_test(
            view_for(MOVED),
            SplitAxis::Horizontal,
            right_tab,
            None,
            true,
        );

        transfer.app.begin_tab_move(
            transfer.origin,
            MOVED,
            TabDestination::NewWindow(None).into(),
        );
        let detached = transfer.take_detached_tab();
        let left_worker = detached.group.panes[0].terminal_thread.clone();
        transfer.prepare_new_window_attachment(detached, None);
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        // Switch focus in the unpresented destination so `view_for(MOVED)`
        // becomes visible, then fail its worker without a saved scene.
        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        assert!(run_local_action(target, Action::FocusPaneLeft, right_pane));
        target_renderer.drain_render_events();
        transfer.fail_worker_at(transfer.destination, &left_worker);

        transfer.app.recover_unpresented_moves();
        assert!(
            !transfer
                .app
                .window_table
                .windows
                .contains_key(&transfer.destination.id),
            "recovery must inspect the destination's current visible panes"
        );
        transfer.stop_target_renderer(target_renderer);
        transfer.source_renderer.drain_transfers();
        let (views, focused_view, focus) = attachment_ack(&transfer.source_events, MOVED);
        transfer.app.moves.finish_tab_attach(
            &mut transfer.app.window_table,
            transfer.origin,
            MOVED,
            views,
            focused_view,
            focus,
        );
        transfer.source_renderer.drain_transfers();
        let source = &transfer.app.window_table.windows[&transfer.origin.id];
        assert!(source.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(source.input.endpoints.contains_key(&right_pane));
    }

    #[test]
    fn recovering_transfer_drops_endpoint_for_pane_closed_before_window_stop() {
        use term41::split::SplitAxis;

        let (mut transfer, mut target_renderer) = TransferFixture::new(&[NEIGHBOR, MOVED], MOVED);
        target_renderer.accept_startup_tabs_with_ids(Vec::new());
        let right_pane = ViewId(910);
        let source = transfer.app.window_table.get_mut(transfer.origin).unwrap();
        let (right_tab, _right_reader) = test_tab(source, right_pane, "exec cat");
        transfer.source_renderer.install_split_pane_for_test(
            view_for(MOVED),
            SplitAxis::Horizontal,
            right_tab,
            None,
            false,
        );

        transfer.move_to_new_window();
        transfer.acknowledge_target_attachment(&mut target_renderer);
        transfer.assert_departure_pending();

        // Close `right_pane` on the unpresented destination renderer, then
        // close the destination window BEFORE its queued `Remove(right_pane)`
        // message is handled on the window thread.
        let target = transfer
            .app
            .window_table
            .get_mut(transfer.destination)
            .unwrap();
        assert!(run_local_action(target, Action::ClosePane, right_pane));
        target_renderer.drain_render_events();
        for event in transfer.target_events.try_iter() {
            if let AppEvent::Window(_, message @ WindowMessage::Close(_)) = event {
                transfer
                    .app
                    .window_table
                    .get_mut(transfer.destination)
                    .unwrap()
                    .handle_message(message)
                    .unwrap();
            }
        }
        target_renderer.drain_render_events();
        assert!(
            transfer.app.window_table.windows[&transfer.destination.id]
                .input
                .endpoints
                .contains_key(&right_pane)
        );

        transfer.app.close_window(transfer.destination.id, Ok(()));
        transfer.stop_target_renderer(target_renderer);
        transfer.source_renderer.drain_transfers();
        let (views, focused_view, focus) = attachment_ack(&transfer.source_events, MOVED);
        assert_eq!(views, vec![view_for(MOVED)]);
        assert_eq!(focused_view, view_for(MOVED));
        transfer.app.moves.finish_tab_attach(
            &mut transfer.app.window_table,
            transfer.origin,
            MOVED,
            views,
            focused_view,
            focus,
        );
        transfer.source_renderer.drain_transfers();

        let source = &transfer.app.window_table.windows[&transfer.origin.id];
        assert!(source.input.endpoints.contains_key(&view_for(MOVED)));
        assert!(
            !source.input.endpoints.contains_key(&right_pane),
            "closed pane endpoint must not leak in the source window"
        );
    }
}

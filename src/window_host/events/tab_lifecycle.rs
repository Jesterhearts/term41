use std::time::Instant;

use winit::event::ElementState;
use winit::event::WindowEvent;
use winit::keyboard::PhysicalKey;

use super::sizing::request_window_size_for_tab;
use crate::renderer::TabReorderDestination;
use crate::window_host::ImeOwner;
use crate::window_host::NewTabEvent;
use crate::window_host::NewTabPlacement;
use crate::window_host::TabId;
use crate::window_host::TabLaunchTarget;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::actions::launch_from_endpoint;
use crate::window_host::command_runtime::refresh_command_editor_view;
use crate::window_host::input::report_terminal_focus;
use crate::window_host::input::resolve_input_target;
use crate::window_host::interaction::InteractionResetScope;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::interaction::show_toast;
use crate::window_host::permission_dispatch::discard_tab_permissions;

impl WindowHost {
    pub(crate) fn begin_tab_focus(&mut self) -> u64 {
        let mut state = self.render.input_state.lock();
        state.tab_focus_generation += 1;
        self.input.pending_tab_focus = Some(state.tab_focus_generation);
        state.tab_focus_generation
    }

    pub(crate) fn finish_tab_focus(
        &mut self,
        focus_request: u64,
        tab_id: Option<ViewId>,
    ) -> Option<crate::window_host::NewTabInput> {
        if self.input.pending_tab_focus != Some(focus_request) {
            return None;
        }
        self.input.pending_tab_focus = None;
        let input = self.input.new_tab_input.take();
        activate_input_tab(self, tab_id);
        input
    }

    pub(crate) fn tab_transfer_focus_generation(&self) -> Option<u64> {
        self.input
            .pending_tab_focus
            .is_none()
            .then(|| self.render.input_state.lock().tab_focus_generation)
    }

    pub(crate) fn finish_attached_tab(
        &mut self,
        tab_id: TabId,
        view_id: ViewId,
        activated_at: Option<u64>,
    ) {
        self.update_monitor_size(true);
        if activated_at.is_some() && activated_at == self.tab_transfer_focus_generation() {
            activate_input_tab(self, Some(view_id));
            self.finish_input_transfer(tab_id, view_id);
        } else {
            sync_all_tab_visibilities(self);
        }
    }

    pub(crate) fn finish_input_transfer(
        &mut self,
        tab_id: TabId,
        view_id: ViewId,
    ) {
        if self
            .input
            .new_tab_input
            .as_ref()
            .and_then(|input| input.transferring_tab)
            != Some(tab_id)
        {
            return;
        }
        let input = self.input.new_tab_input.take();
        activate_input_tab(self, Some(view_id));
        self.replay_pending_tab_input(view_id, input);
    }

    pub(crate) fn handle_tab_launch_failure(
        &mut self,
        message: &str,
        error: crate::session::LaunchFailure,
        mut input: Option<crate::window_host::NewTabInput>,
    ) {
        let mut message = format!("{message}: {}", error.user_message());
        if let Some(input) = &mut input {
            if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                self.keyboard.ime_owner = Some(ImeOwner::Canceled);
            }
            let before = input.events.len();
            input.events.retain(NewTabEvent::opens_tab);
            if input.overflowed || input.events.len() < before {
                message.push_str(". Queued actions canceled.");
            }
        }
        show_toast(self, message);
        if let Some(input) = input {
            self.replay_pending_tab_events(input.events, false, None);
        }
    }

    pub(crate) fn replay_pending_tab_input(
        &mut self,
        tab_id: ViewId,
        input: Option<crate::window_host::NewTabInput>,
    ) {
        let Some(input) = input else { return };
        if input.overflowed {
            // The discarded input could have changed the composition target.
            if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                self.cancel_stale_ime_owner(ImeOwner::Canceled);
            }
            show_toast(self, "Input canceled: too many keys while opening the tab");
        }
        // This menu opened after the input was queued. It owns live keys,
        // but must not consume keys or composition already meant for the tab.
        if input.has_queued_events() || input.preedit.is_some() {
            let dismissed = self.render.input_state.lock().tab_context_menu.take();
            if dismissed.is_some() {
                self.notify_interaction_changed();
            }
        }
        let replay_ime = self.input.active_tab == Some(tab_id);
        self.replay_pending_tab_events(input.events, replay_ime, Some(tab_id));
        // Queued actions can open Find or start another tab before the
        // composition reaches its destination.
        if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
            self.keyboard.ime_owner = Some(crate::window_host::input::active_ime_owner(self));
            self.update_ime_preedit(input.preedit);
        }
    }

    fn replay_target_closed(
        &self,
        active_before: Option<ViewId>,
        intended_tab: Option<ViewId>,
    ) -> bool {
        let closed = |id: ViewId| {
            !self.input.endpoints.contains_key(&id) || self.input.closing_tabs.contains(&id)
        };
        active_before.is_some_and(closed) || intended_tab.is_some_and(closed)
    }

    pub(super) fn replay_pending_tab_events(
        &mut self,
        events: Vec<NewTabEvent>,
        replay_ime: bool,
        intended_tab: Option<ViewId>,
    ) {
        let modifiers = self.keyboard.modifiers;
        let lock_keys = self.keyboard.lock_keys;
        let physical_modifiers = self.keyboard.physical_modifiers;
        let had_tabs_before = !self.session.tabs.is_empty();
        let exiting_before = self.session.should_exit;
        let mut remaining_opens = events.iter().filter(|event| event.opens_tab()).count();
        self.session.pending_replay_opens += remaining_opens;
        self.session.replay_depth += 1;
        let mut destination_closed = self.replay_target_closed(None, intended_tab);
        if destination_closed && self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
            self.cancel_stale_ime_owner(ImeOwner::Canceled);
        }
        for event in events {
            let failures_before = self.session.tab_launches.failure_count;
            match event {
                NewTabEvent::Input { .. } | NewTabEvent::ImeCommit(_) | NewTabEvent::Split(_)
                    if destination_closed => {}
                #[cfg(test)]
                NewTabEvent::TestKey { .. } if destination_closed => {}
                NewTabEvent::Input {
                    event,
                    modifiers,
                    lock_keys,
                    physical_modifiers,
                    ime_preedit_active,
                } => {
                    let active_before = self.input.active_tab;
                    self.keyboard.modifiers = modifiers;
                    self.keyboard.lock_keys = lock_keys;
                    self.keyboard.physical_modifiers = physical_modifiers;
                    self.handle_window_event_with_preedit(event, false, Some(ime_preedit_active));
                    if !exiting_before && self.session.should_exit {
                        break;
                    }
                    // Synchronous tab/pane close or immediate launch failure
                    // changes or restores the destination; stop delivering
                    // remaining queued input so it cannot reach another shell.
                    if self.replay_target_closed(active_before, intended_tab)
                        || self.session.tab_launches.failure_count != failures_before
                    {
                        destination_closed = true;
                        if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                            self.cancel_stale_ime_owner(ImeOwner::Canceled);
                        }
                    }
                }
                #[cfg(test)]
                NewTabEvent::TestKey {
                    key,
                    code,
                    modifiers,
                } => {
                    let active_before = self.input.active_tab;
                    self.keyboard.modifiers = modifiers;
                    crate::window_host::test_support::press_test_key(self, key, code, false);
                    if !exiting_before && self.session.should_exit {
                        break;
                    }
                    if self.replay_target_closed(active_before, intended_tab)
                        || self.session.tab_launches.failure_count != failures_before
                    {
                        destination_closed = true;
                        if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                            self.cancel_stale_ime_owner(ImeOwner::Canceled);
                        }
                    }
                }
                NewTabEvent::ImeCommit(text) if replay_ime => {
                    // Earlier actions may have changed the input destination.
                    // This commit is complete and must not clear a newer
                    // preedit.
                    let target = resolve_input_target(self);
                    if target.ime_owner(&self.input) != ImeOwner::Canceled {
                        self.deliver_ime_commit(target, None, text);
                    }
                }
                NewTabEvent::ImeCommit(_) => {}
                NewTabEvent::Open { launch, placement } => {
                    remaining_opens -= 1;
                    self.session.pending_replay_opens -= 1;
                    queue_input_tab(self, launch, placement);
                    if self.session.tab_launches.failure_count != failures_before {
                        destination_closed = true;
                        if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                            self.cancel_stale_ime_owner(ImeOwner::Canceled);
                        }
                    }
                }
                NewTabEvent::OpenFromActiveTab => {
                    remaining_opens -= 1;
                    self.session.pending_replay_opens -= 1;
                    open_input_tab(self);
                    if self.session.tab_launches.failure_count != failures_before {
                        destination_closed = true;
                        if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                            self.cancel_stale_ime_owner(ImeOwner::Canceled);
                        }
                    }
                }
                NewTabEvent::OpenFromShortcut => {
                    remaining_opens -= 1;
                    self.session.pending_replay_opens -= 1;
                    if crate::window_host::input_overlay(self).is_none() {
                        open_or_queue_input_tab(self, NewTabEvent::OpenFromShortcut);
                        if self.session.tab_launches.failure_count != failures_before {
                            destination_closed = true;
                            if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                                self.cancel_stale_ime_owner(ImeOwner::Canceled);
                            }
                        }
                    }
                }
                NewTabEvent::Split(axis) => {
                    if let Some(active) = self.input.active_tab {
                        request_split_pane(self, active, axis);
                        if self.session.tab_launches.failure_count != failures_before {
                            destination_closed = true;
                            if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                                self.cancel_stale_ime_owner(ImeOwner::Canceled);
                            }
                        }
                    }
                }
            }
        }
        self.session.pending_replay_opens -= remaining_opens;
        self.session.replay_depth -= 1;
        self.keyboard.modifiers = modifiers;
        self.keyboard.lock_keys = lock_keys;
        self.keyboard.physical_modifiers = physical_modifiers;
        if self.session.replay_depth == 0 {
            self.advance_tab_launches();
        }
        if had_tabs_before {
            self.exit_if_no_tabs_or_launches();
        }
    }

    pub(crate) fn take_input_endpoint(
        &mut self,
        tab_id: ViewId,
        closed_tab: Option<TabId>,
    ) -> Option<crate::window_host::InputEndpoint> {
        crate::window_host::input::release_tab_keys(self, tab_id);
        crate::window_host::mouse::release_tab_mouse_buttons(self, tab_id);
        crate::window_host::paste::cancel_raw_paste_on_detach(self, tab_id);
        // Denial can send a Kitty reply to the child before the endpoint moves.
        discard_tab_permissions(self, tab_id);
        let mut endpoint = self.input.endpoints.remove(&tab_id);
        if self.input.reset_job_watches
            && let Some(watch) = endpoint
                .as_mut()
                .and_then(|endpoint| endpoint.job_watch.as_mut())
        {
            *watch = Default::default();
        }
        self.input.closing_tabs.remove(&tab_id);
        if self.mouse.hovered_pane == Some(tab_id) {
            self.mouse.hovered_pane = None;
        }
        if self.input.active_tab == Some(tab_id) {
            crate::window_host::mouse::cancel_overlay_mouse_press(&mut self.mouse);
        }
        self.keyboard
            .local_keys
            .retain(|_, owner| owner.tab_id() != Some(tab_id));
        let cancel_preedit =
            matches!(self.keyboard.ime_owner, Some(ImeOwner::Tab { tab, .. }) if tab == tab_id);
        if cancel_preedit {
            self.keyboard.ime_owner = Some(ImeOwner::Canceled);
        }
        let owner_tab = closed_tab.or_else(|| {
            let state = self.render.input_state.lock();
            state.splits.tab_id_for_pane(tab_id).filter(|&owner| {
                !state.splits.is_pane_split(tab_id) || state.splits.tab(owner).is_none()
            })
        });
        let picker_closed = owner_tab.is_some_and(|owner| self.modals.remove_tab_picker(owner));
        if self.input.window_focused
            && self.input.active_tab == Some(tab_id)
            && let Some(endpoint) = endpoint.as_mut()
            && let Err(error) = report_terminal_focus(endpoint, false, Instant::now())
        {
            self.show_pty_write_error(error, PtyWriteKind::Reply);
        }
        let (dismissed_overlay, dismissed_gutter) = {
            let mut state = self.render.input_state.lock();
            state.command_editor_views.remove(&tab_id);
            let menu = owner_tab
                .and_then(|owner| state.tab_context_menu.take_if(|menu| menu.tab_id == owner));
            let gutter = state.gutter_popup.take_if(|popup| popup.view_id == tab_id);
            if cancel_preedit {
                state.preedit = None;
            }
            (
                menu.is_some() || gutter.is_some() || cancel_preedit,
                gutter.is_some(),
            )
        };
        if dismissed_gutter && let Some(endpoint) = endpoint.as_ref() {
            crate::window_host::selection::clear_endpoint_selection(endpoint);
        }
        if !crate::window_host::recording::dismiss_pending_start_for_tab(self, tab_id)
            && dismissed_overlay
        {
            crate::window_host::mouse::cancel_overlay_mouse_press(&mut self.mouse);
            self.notify_interaction_changed();
        }
        if picker_closed {
            self.dismiss_palette();
        }
        endpoint
    }

    pub(super) fn should_buffer_tab_key(
        &self,
        physical_key: PhysicalKey,
        state: ElementState,
        repeat: bool,
        is_synthetic: bool,
    ) -> bool {
        let Some(pending) = &self.input.new_tab_input else {
            return false;
        };
        if is_synthetic {
            return false;
        }
        if state == ElementState::Pressed {
            if crate::window_host::input_overlay(self).is_some() {
                return false;
            }
            if !repeat {
                return true;
            }
        }
        let local_owner = self.keyboard.local_keys.get(&physical_key);
        if matches!(
            local_owner,
            Some(crate::window_host::LocalKeyOwner::Modal(_))
        ) {
            return false;
        }
        if self.keyboard.forwarded_keys.contains_key(&physical_key) {
            return state == ElementState::Pressed;
        }
        if local_owner.is_some() {
            return true;
        }
        // Keep queued presses paired with their releases. A press handled
        // by an overlay cannot start repeating into the queue after dismissal.
        pending.events.iter().rev().find_map(|queued| match queued {
            NewTabEvent::Input {
                event: WindowEvent::KeyboardInput { event, .. },
                ..
            } if event.physical_key == physical_key => Some(event.state == ElementState::Pressed),
            _ => None,
        }) == Some(true)
    }

    pub(in crate::window_host) fn cancel_pending_tab_input(
        &mut self,
        notice: &str,
    ) {
        if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
            self.cancel_stale_ime_owner(ImeOwner::Canceled);
        }
        let Some(input) = &mut self.input.new_tab_input else {
            return;
        };
        let before = input.events.len();
        input.events.retain(NewTabEvent::opens_tab);
        if input.events.len() < before {
            show_toast(self, notice);
        }
    }

    pub(crate) fn reorder_dropped_tab(
        &mut self,
        id: TabId,
        before: Option<TabId>,
    ) {
        let destination = before.map_or(TabReorderDestination::End, TabReorderDestination::Before);
        self.reorder_tab_sync(id, destination);
    }
}

pub(crate) fn activate_input_tab(
    host: &mut WindowHost,
    tab_id: Option<ViewId>,
) {
    let previous = host.input.active_tab;
    set_input_tab(host, tab_id);
    // The renderer reaffirms the active tab at startup. Fitting its grid
    // again would drop any pixels left over after fitting whole cells.
    if let Some(tab_id) = host.input.active_tab
        && previous != Some(tab_id)
    {
        request_window_size_for_tab(host, tab_id);
    }
}

pub(super) fn set_input_tab(
    host: &mut WindowHost,
    tab_id: Option<ViewId>,
) {
    let previous = host.input.active_tab;
    let tab_id = tab_id.filter(|id| {
        host.input.endpoints.contains_key(id) && !host.input.closing_tabs.contains(id)
    });
    if previous != tab_id {
        crate::window_host::paste::note_input_after_paste(host);
        host.reset_transient_interaction(InteractionResetScope::TabSwitch);
        crate::window_host::recording::dismiss_pending_start(host);
    }
    host.input.active_tab = tab_id;
    if previous != tab_id {
        crate::window_host::mouse::update_pointer(host);
        if matches!(host.keyboard.ime_owner, Some(ImeOwner::Tab { tab, .. }) if Some(tab) != tab_id)
        {
            host.keyboard.ime_owner = Some(ImeOwner::Canceled);
        }
        if host.input.window_focused {
            report_tab_focus(host, previous, false);
            report_tab_focus(host, tab_id, true);
        }
        if let Some(previous) = previous {
            discard_tab_permissions(host, previous);
        }
    }
    sync_all_tab_visibilities(host);
    refresh_command_editor_view(host);
}

pub(crate) fn select_input_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let Some(target_pane) = host
        .render
        .input_state
        .lock()
        .splits
        .focused_pane_of_tab(tab_id)
    else {
        return;
    };
    if !host.input.can_select_tab(target_pane) {
        return;
    }
    let focus_request = host.begin_tab_focus();
    let abandoned_input = host.input.new_tab_input.take();
    if abandoned_input
        .as_ref()
        .is_some_and(crate::window_host::NewTabInput::has_queued_events)
    {
        show_toast(host, "Queued actions canceled when switching tabs");
    }
    if abandoned_input.is_some() && host.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
        host.keyboard.ime_owner = Some(ImeOwner::Canceled);
    }
    set_input_tab(host, Some(target_pane));
    host.activate_pane_sync(target_pane);
    let active = host.active_session_tab().map(|tab| tab.id);
    host.finish_tab_focus(focus_request, active);
    if let Some(id) = active {
        request_window_size_for_tab(host, id);
    }
}

pub(crate) fn select_input_pane(
    host: &mut WindowHost,
    pane_id: ViewId,
) {
    if !host.input.can_select_tab(pane_id) {
        return;
    }
    let focus_request = host.begin_tab_focus();
    let abandoned_input = host.input.new_tab_input.take();
    if abandoned_input
        .as_ref()
        .is_some_and(crate::window_host::NewTabInput::has_queued_events)
    {
        show_toast(host, "Queued actions canceled when switching panes");
    }
    if abandoned_input.is_some() && host.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
        host.keyboard.ime_owner = Some(ImeOwner::Canceled);
    }
    host.render.input_state.lock().splits.focus_pane(pane_id);
    set_input_tab(host, Some(pane_id));
    host.activate_pane_sync(pane_id);
    let active = host.active_session_tab().map(|tab| tab.id);
    host.finish_tab_focus(focus_request, active);
    if let Some(id) = active {
        request_window_size_for_tab(host, id);
    }
}

pub(crate) fn request_split_pane(
    host: &mut WindowHost,
    target: ViewId,
    axis: term41::split::SplitAxis,
) {
    if !host.is_launch_presented() {
        return;
    }
    if let Some(input) = &mut host.input.new_tab_input {
        input.push(NewTabEvent::Split(axis));
        return;
    }
    let Some(endpoint) = host.input.endpoints.get(&target) else {
        return;
    };
    let launch = launch_from_endpoint(endpoint, None);
    host.input.new_tab_input = Some(Default::default());
    let focus_request = host.begin_tab_focus();
    activate_input_tab(host, None);
    host.enqueue_tab_launch(
        launch,
        focus_request,
        TabLaunchTarget::SplitPane(target, axis),
    );
}

pub(crate) fn request_close_pane(
    host: &mut WindowHost,
    view_id: ViewId,
) {
    let (is_split, owner_tab) = {
        let state = host.render.input_state.lock();
        (
            state.splits.is_pane_split(view_id),
            state.splits.tab_id_for_pane(view_id),
        )
    };
    if !is_split {
        if let Some(owner_tab) = owner_tab {
            request_close_tab(host, owner_tab);
        }
        return;
    }
    if !host.input.closing_tabs.insert(view_id) {
        return;
    }
    if host.input.active_tab == Some(view_id) {
        set_input_tab(host, None);
    }
    host.request_close_pane_sync(view_id);
}

pub(crate) fn request_close_tab(
    host: &mut WindowHost,
    tab_id: TabId,
) {
    let panes = host.render.input_state.lock().splits.panes_in_tab(tab_id);
    if panes.is_empty() {
        return;
    }
    let marked: Vec<ViewId> = panes
        .iter()
        .copied()
        .filter(|&pane| host.input.closing_tabs.insert(pane))
        .collect();
    if marked.is_empty() {
        return;
    }
    if host.input.active_tab.is_some_and(|id| panes.contains(&id)) {
        set_input_tab(host, None);
    }
    host.request_close_tab_sync(tab_id, marked);
}

pub(crate) fn request_close_other_tabs(
    host: &mut WindowHost,
    keep: TabId,
) {
    let (keep_panes, other_tabs) = {
        let state = host.render.input_state.lock();
        let keep_panes = state.splits.panes_in_tab(keep);
        let others: Vec<(TabId, Vec<ViewId>)> = state
            .tab_order
            .iter()
            .copied()
            .filter(|&id| id != keep)
            .map(|id| (id, state.splits.panes_in_tab(id)))
            .collect();
        (keep_panes, others)
    };
    if keep_panes.is_empty()
        || keep_panes
            .iter()
            .any(|pane| host.input.closing_tabs.contains(pane))
    {
        return;
    }
    let mut closing = Vec::new();
    let mut closing_panes = Vec::new();
    for (tab_id, panes) in other_tabs {
        let marked: Vec<ViewId> = panes
            .into_iter()
            .filter(|&pane| host.input.closing_tabs.insert(pane))
            .collect();
        if !marked.is_empty() {
            closing_panes.extend_from_slice(&marked);
            closing.push((tab_id, marked));
        }
    }
    if host
        .input
        .active_tab
        .is_some_and(|id| closing_panes.contains(&id))
    {
        set_input_tab(host, None);
    }
    host.request_close_other_tabs_sync(keep, closing);
}

pub(crate) fn open_input_tab(host: &mut WindowHost) {
    open_or_queue_input_tab(host, NewTabEvent::OpenFromActiveTab);
}

fn open_or_queue_input_tab(
    host: &mut WindowHost,
    deferred: NewTabEvent,
) {
    if let Some(input) = &mut host.input.new_tab_input {
        input.push(deferred);
        return;
    }
    let launch = host
        .input
        .active_tab
        .and_then(|id| host.input.endpoints.get(&id))
        .map(|endpoint| launch_from_endpoint(endpoint, None))
        .unwrap_or_else(|| crate::session::SessionLaunch {
            environment: host.input.launch_environment.clone(),
            umask: host.input.launch_umask,
            ..Default::default()
        });
    queue_input_tab(host, launch, NewTabPlacement::End);
}

pub(crate) fn open_input_tab_after(
    host: &mut WindowHost,
    tab: TabId,
) {
    let Some(view_id) = host
        .render
        .input_state
        .lock()
        .splits
        .focused_pane_of_tab(tab)
    else {
        return;
    };
    let Some(endpoint) = host.input.endpoints.get(&view_id) else {
        return;
    };
    let launch = launch_from_endpoint(endpoint, None);
    queue_input_tab(host, launch, NewTabPlacement::After(tab));
}

pub(crate) fn queue_input_tab(
    host: &mut WindowHost,
    launch: crate::session::SessionLaunch,
    placement: NewTabPlacement,
) {
    if let Some(input) = &mut host.input.new_tab_input {
        input.push(NewTabEvent::Open { launch, placement });
    } else {
        host.input.new_tab_input = Some(Default::default());
        let focus_request = host.begin_tab_focus();
        activate_input_tab(host, None);
        host.enqueue_tab_launch(launch, focus_request, TabLaunchTarget::NewTab(placement));
    }
}

pub(super) fn set_window_focus(
    host: &mut WindowHost,
    focused: bool,
) {
    if host.input.window_focused != focused {
        host.input.window_focused = focused;
        host.input.reset_job_watches |= focused;
        let active_tab = host.input.active_tab;
        report_tab_focus(host, active_tab, focused);
    }
}

pub(super) fn report_tab_focus(
    host: &mut WindowHost,
    tab_id: Option<ViewId>,
    focused: bool,
) {
    if let Some(endpoint) = tab_id.and_then(|id| host.input.endpoints.get_mut(&id))
        && let Err(error) = report_terminal_focus(endpoint, focused, Instant::now())
    {
        host.show_pty_write_error(error, PtyWriteKind::Reply);
    }
}

pub(super) fn sync_window_visibility(host: &mut WindowHost) {
    // Windows does not emit Occluded when minimized. Also, on X11 winit
    // updates is_visible after delivering Occluded, so rely on the event.
    let hidden = host.window_occluded
        || host
            .window
            .as_ref()
            .is_some_and(|window| window.is_minimized() == Some(true));
    if host.input.window_hidden != hidden {
        host.input.window_hidden = hidden;
        sync_all_tab_visibilities(host);
    }
}

pub(in crate::window_host) fn sync_all_tab_visibilities(host: &mut WindowHost) {
    let visible = if host.input.window_hidden {
        Vec::new()
    } else if let Some(active) = host.input.active_tab {
        host.render
            .input_state
            .lock()
            .splits
            .visible_panes_for_pane(active)
    } else {
        Vec::new()
    };
    if let Some(hovered) = host.mouse.hovered_pane
        && !visible.contains(&hovered)
    {
        host.mouse.hovered_pane = None;
        super::notify_pointer_left(host, hovered);
    }
    for (&pane_id, endpoint) in &host.input.endpoints {
        let hidden = !visible.contains(&pane_id);
        if endpoint.terminal.lock().set_view_hidden(hidden) {
            endpoint.terminal_thread.notify();
        }
    }
}

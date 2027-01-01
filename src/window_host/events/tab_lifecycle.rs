use std::time::Instant;

use super::sizing::request_window_size_for_tab;
use crate::renderer::TabReorderDestination;
use crate::window_host::ImeOwner;
use crate::window_host::NewTabPlacement;
use crate::window_host::TabId;
use crate::window_host::TabLaunchTarget;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::actions::launch_from_endpoint;
use crate::window_host::command_runtime::refresh_command_editor_view;
use crate::window_host::input::report_terminal_focus;
use crate::window_host::interaction::InteractionResetScope;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::permission_dispatch::discard_tab_permissions;

impl WindowHost {
    pub(crate) fn begin_tab_focus(&mut self) -> u64 {
        self.input.tab_focus_generation += 1;
        self.input.pending_tab_focus = Some(self.input.tab_focus_generation);
        self.input.tab_focus_generation
    }

    pub(crate) fn finish_tab_focus(
        &mut self,
        focus_request: u64,
        tab_id: Option<ViewId>,
    ) {
        if self.input.pending_tab_focus != Some(focus_request) {
            return;
        }
        self.input.pending_tab_focus = None;
        activate_input_tab(self, tab_id);
    }

    pub(crate) fn tab_transfer_focus_generation(&self) -> Option<u64> {
        self.input
            .pending_tab_focus
            .is_none()
            .then_some(self.input.tab_focus_generation)
    }

    pub(crate) fn finish_attached_tab(
        &mut self,
        view_id: ViewId,
        activated_at: Option<u64>,
    ) {
        self.update_monitor_size(true);
        if activated_at.is_some() && activated_at == self.tab_transfer_focus_generation() {
            activate_input_tab(self, Some(view_id));
        } else {
            sync_all_tab_visibilities(self);
        }
    }

    pub(crate) fn take_input_endpoint(
        &mut self,
        tab_id: ViewId,
        closed_tab: Option<TabId>,
    ) -> Option<crate::window_host::PaneSession> {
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
            self.session
                .splits
                .tab_id_for_pane(tab_id)
                .filter(|&owner| {
                    !self.session.splits.is_pane_split(tab_id)
                        || self.session.splits.tab(owner).is_none()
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
    let Some(target_pane) = host.session.splits.focused_pane_of_tab(tab_id) else {
        return;
    };
    select_input_pane(host, target_pane);
}

pub(crate) fn select_input_pane(
    host: &mut WindowHost,
    pane_id: ViewId,
) {
    if !host.input.can_select_tab(pane_id) {
        return;
    }
    let focus_request = host.begin_tab_focus();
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
    let Some(endpoint) = host.input.endpoints.get(&target) else {
        return;
    };
    let launch = launch_from_endpoint(endpoint, None);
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
    let is_split = host.session.splits.is_pane_split(view_id);
    let owner_tab = host.session.splits.tab_id_for_pane(view_id);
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
    let panes = host.session.splits.panes_in_tab(tab_id);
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
    let keep_panes = host.session.splits.panes_in_tab(keep);
    let other_tabs: Vec<(TabId, Vec<ViewId>)> = host
        .session
        .splits
        .tabs()
        .iter()
        .filter(|tab| tab.tab_id != keep)
        .map(|tab| (tab.tab_id, tab.panes()))
        .collect();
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
    let launch = host
        .input
        .active_tab
        .and_then(|id| host.input.endpoints.get(&id))
        .or_else(|| {
            host.active_session_tab()
                .filter(|pane| !host.input.closing_tabs.contains(&pane.id))
        })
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
    let Some(view_id) = host.session.splits.focused_pane_of_tab(tab) else {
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
    let focus_request = host.begin_tab_focus();
    activate_input_tab(host, None);
    host.enqueue_tab_launch(launch, focus_request, TabLaunchTarget::NewTab(placement));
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

pub(crate) fn sync_all_tab_visibilities(host: &mut WindowHost) {
    let visible = if host.input.window_hidden {
        Vec::new()
    } else if let Some(active) = host.input.active_tab {
        host.session.splits.visible_panes_for_pane(active)
    } else {
        Vec::new()
    };
    if let Some(hovered) = host.mouse.hovered_pane
        && !visible.contains(&hovered)
    {
        host.mouse.hovered_pane = None;
        super::notify_pointer_left(host, hovered);
    }
    for (&pane_id, endpoint) in &mut host.input.endpoints {
        let hidden = !visible.contains(&pane_id);
        if endpoint.view_hidden != hidden {
            endpoint.view_hidden = hidden;
            endpoint.run_host_command(terminal41::HostCommand::SetViewHidden(hidden));
        }
    }
}

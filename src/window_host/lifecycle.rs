use std::time::Instant;

use terminal41::KittyKeys;

use super::ImeOwner;
use super::PaneSession;
use super::TabDrag;
use super::TabId;
use super::ViewId;
use super::WindowHost;
use crate::app_events::WindowAddress;
use crate::app_events::WindowProxy;

impl WindowHost {
    pub(crate) fn address(&self) -> WindowAddress {
        self.render.event_proxy.address()
    }

    pub(crate) fn event_proxy(&self) -> &WindowProxy {
        &self.render.event_proxy
    }

    pub(crate) fn has_view(
        &self,
        id: ViewId,
    ) -> bool {
        self.input.endpoints.contains_key(&id)
    }

    /// Whether this window owns only `tab_id` (checking both renderer split
    /// state and installed input endpoints so an in-flight second tab awaiting
    /// its `Open` message is not discarded).
    pub(crate) fn only_has_tab(
        &self,
        tab_id: TabId,
        views: &[ViewId],
    ) -> bool {
        let splits = &self.session.splits;
        if splits.tab_count() > 0 && (splits.tab_count() != 1 || splits.tab(tab_id).is_none()) {
            return false;
        }
        !self.input.endpoints.is_empty() && self.input.endpoints.keys().all(|id| views.contains(id))
    }

    pub(crate) fn has_tab(
        &self,
        id: TabId,
    ) -> bool {
        let panes = self.session.splits.panes_in_tab(id);
        !panes.is_empty()
            && panes.iter().all(|view| {
                self.input.endpoints.contains_key(view) && !self.input.closing_tabs.contains(view)
            })
    }

    pub(crate) fn tab_count(&self) -> usize {
        let count = self.session.splits.tab_count();
        if count > 0 {
            count
        } else {
            self.input.endpoints.len()
        }
    }

    pub(crate) fn view_endpoint(
        &self,
        id: ViewId,
    ) -> Option<&PaneSession> {
        self.input.endpoints.get(&id)
    }

    pub(crate) fn tab_endpoint(
        &self,
        id: TabId,
    ) -> Option<&PaneSession> {
        let view = self.session.splits.focused_pane_of_tab(id)?;
        self.input.endpoints.get(&view)
    }

    pub(crate) fn active_tab_drag(&self) -> Option<TabDrag> {
        self.render.input_state.lock().tab_drag
    }

    pub(crate) fn mouse_pos(&self) -> (f64, f64) {
        self.mouse.pos
    }

    pub(crate) fn is_launch_presented(&self) -> bool {
        self.startup.launch_presented
    }

    pub(crate) fn mark_launch_presented(&mut self) {
        if self.session.should_exit {
            return;
        }
        let was_presented = self.startup.launch_presented;
        self.startup.launch_presented = true;
        self.session.awaiting_transfer_presentation = false;
        if !was_presented {
            super::input::sync_url_hover_modifiers(self);
            if self.mouse.position_known {
                super::mouse::refresh_pointer_hover(self);
            }
        }
        self.drain_child_exit_notifications();
    }

    pub(crate) fn launch_presentation_failure(&self) -> Option<&'static str> {
        (!self.is_launch_presented()
            && self.startup.software_only
            && self.startup.present_failures >= super::MAX_PRESENT_FAILURES)
            .then_some("software: could not present the first frame")
    }

    pub(crate) fn is_toast_free(&self) -> bool {
        self.toast_deadline().is_none()
    }

    pub(crate) fn toast_deadline(&self) -> Option<Instant> {
        self.modals.toast_deadline
    }

    pub(crate) fn show_toast(
        &mut self,
        message: impl Into<String>,
    ) {
        crate::window_host::interaction::show_toast(self, message);
    }

    pub(crate) fn set_lock_keys(
        &mut self,
        keys: KittyKeys,
    ) {
        self.keyboard.lock_keys = keys;
    }

    #[cfg(test)]
    pub(crate) fn lock_keys(&self) -> KittyKeys {
        self.keyboard.lock_keys
    }

    #[cfg(test)]
    pub(crate) fn keyboard_modifiers(&self) -> winit::keyboard::ModifiersState {
        self.keyboard.modifiers
    }

    pub(crate) fn cancel_startup_preedit(
        &mut self,
        active: bool,
    ) {
        self.keyboard.ime_owner = Some(ImeOwner::Canceled);
        self.keyboard.ime_preedit_active = active;
    }

    pub(crate) fn is_focused(&self) -> bool {
        self.input.window_focused
    }

    pub(crate) fn history_ui_active(&self) -> bool {
        self.modals.history_deletion.state().is_some()
            || super::command_editor_view_open_for_input_tab(
                &self.render.input_state.lock(),
                self.input.active_tab,
            )
    }

    /// Snapshot this window's layout and deferred working-directory probes for
    /// saving off the UI thread. Any `extra_tabs` (such as tabs detached from
    /// this window while preparing a tab move, supplied in reverse detachment
    /// order) are re-inserted into this window's tab list using their anchors.
    pub(crate) fn capture_workspace_window(
        &self,
        extra_tabs: &[(
            super::TabId,
            crate::session::TabRestore,
            crate::workspace::CapturedTab,
        )],
    ) -> Option<crate::workspace::CapturedWindow> {
        if self.session.should_exit {
            return None;
        }
        let active_tab_id = self
            .session
            .splits
            .tab_id_for_pane(self.session.active_tab_id);
        let mut active_tab = 0;
        let mut has_active_tab = false;
        let mut tab_ids = Vec::with_capacity(self.session.splits.tab_count() + extra_tabs.len());
        let mut tabs = Vec::with_capacity(self.session.splits.tab_count() + extra_tabs.len());
        for tab in self.session.splits.tabs() {
            if Some(tab.tab_id) == active_tab_id {
                active_tab = tabs.len();
                has_active_tab = true;
            }
            tab_ids.push(tab.tab_id);
            tabs.push(capture_workspace_tab(
                tab,
                |view_id| self.input.endpoints.get(&view_id),
                self.session.launch_directory.as_deref(),
            ));
        }
        for (tab_id, restore, extra) in extra_tabs {
            let insert_at = restore
                .before
                .and_then(|anchor| tab_ids.iter().position(|id| *id == anchor))
                .unwrap_or(tabs.len());
            if has_active_tab && insert_at <= active_tab {
                active_tab += 1;
            } else if !has_active_tab && restore.was_active {
                active_tab = insert_at;
                has_active_tab = true;
            }
            tab_ids.insert(insert_at, *tab_id);
            tabs.insert(insert_at, extra.clone());
        }
        if tabs.is_empty() {
            return None;
        }
        let dimensions = self
            .current_window_grid_size()
            .or_else(|| Some(self.metrics.initial_grid.grid()));
        let fullscreen = self
            .window
            .as_ref()
            .is_some_and(|window| window.is_maximized() || window.fullscreen().is_some());
        Some(crate::workspace::CapturedWindow {
            dimensions,
            fullscreen,
            tabs,
            active_tab,
        })
    }
}

pub(crate) fn capture_workspace_tab<'a>(
    tab: &crate::split_state::SplitTab,
    lookup_pane: impl Fn(ViewId) -> Option<&'a PaneSession>,
    fallback_dir: Option<&std::path::Path>,
) -> crate::workspace::CapturedTab {
    let mut focused_pane = 0;
    let mut leaf_index = 0;
    let focused_view = tab.focused_pane();
    let tree = tab.tree.map_nodes(|view_id| {
        if view_id == focused_view {
            focused_pane = leaf_index;
        }
        leaf_index += 1;
        if let Some(pane) = lookup_pane(view_id) {
            crate::workspace::PaneDirectoryProbe {
                foreground: Some(pane.foreground.clone()),
                reported: pane
                    .input_mirror()
                    .prompt
                    .shell_filesystem_directory()
                    .map(std::path::Path::to_owned),
                initial: pane.launch.directory.clone(),
            }
        } else {
            crate::workspace::PaneDirectoryProbe {
                foreground: None,
                reported: None,
                initial: fallback_dir.map(std::path::Path::to_owned),
            }
        }
    });
    crate::workspace::CapturedTab {
        tree,
        focused_pane,
        zoomed: tab.tree.is_zoomed(),
    }
}

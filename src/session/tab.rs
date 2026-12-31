use std::sync::Arc;

use parking_lot::Mutex;
use pty_pipe41::Pty;
use renderer41::TabId;
use terminal41::TermSnapshotOutput;
use terminal41::Terminal;
use terminal41::TerminalThread;
use view41::ViewId;

use crate::app_events::WindowAddress;
use crate::session::SessionRoute;
use crate::split_state::SplitTab;

#[derive(Clone, Copy)]
pub(crate) enum TabDestination {
    NewWindow(Option<winit::dpi::PhysicalPosition<i32>>),
    Existing {
        window: WindowAddress,
        before: Option<TabId>,
    },
}

/// One tab-bar entry and all of its split-pane terminal views moving together.
pub(crate) struct TabGroup {
    pub(crate) split_tab: SplitTab,
    pub(crate) panes: Vec<Tab>,
}

impl TabGroup {
    #[cfg(test)]
    pub(crate) fn single(
        tab_id: TabId,
        tab: Tab,
    ) -> Self {
        Self {
            split_tab: SplitTab::single(tab_id, tab.id),
            panes: vec![tab],
        }
    }

    pub(crate) fn focused_pane(&self) -> ViewId {
        self.split_tab.focused_pane()
    }

    pub(crate) fn pane_ids(&self) -> Vec<ViewId> {
        self.panes.iter().map(|tab| tab.id).collect()
    }

    pub(crate) fn visible_panes(&self) -> Vec<ViewId> {
        self.split_tab.visible_panes()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TabRestore {
    pub(crate) before: Option<TabId>,
    pub(crate) was_active: bool,
}

pub(crate) struct Tab {
    pub(crate) id: ViewId,
    pub(crate) terminal: Arc<Mutex<Terminal>>,
    pub(crate) snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
    /// Signal the terminal task to stop before dropping the PTY.
    pub(crate) terminal_thread: Arc<TerminalThread>,
    pub(crate) pty: Pty,
    /// The window grid this tab matches, if it has been fitted in this window.
    pub(crate) window_sync_epoch: Option<u64>,
    /// Last pane grid dimensions `(cols, rows)` fitted to this tab.
    pub(crate) synced_grid: Option<(u32, u32)>,
    pub(crate) route: Arc<SessionRoute>,
    /// Unique ownership token for this tab's current window/presenter
    /// attachment. Minted fresh on every attach or presenter handoff so a
    /// frame prepared before detachment cannot commit after reattachment to
    /// the same window.
    pub(crate) presentation_owner: crate::session::PresenterId,
}

impl Tab {
    pub(crate) fn new(
        id: ViewId,
        terminal: Arc<Mutex<Terminal>>,
        snapshot_output: Arc<Mutex<TermSnapshotOutput>>,
        terminal_thread: Arc<TerminalThread>,
        pty: Pty,
        window_sync_epoch: Option<u64>,
        route: Arc<SessionRoute>,
    ) -> Self {
        let presentation_owner = crate::session::PresenterId::next();
        route.set_presenter_owner(Some(presentation_owner));
        Self {
            id,
            terminal,
            snapshot_output,
            terminal_thread,
            pty,
            window_sync_epoch,
            synced_grid: None,
            route,
            presentation_owner,
        }
    }

    pub(crate) fn bind_presentation_owner(&mut self) -> crate::session::PresenterId {
        let owner = crate::session::PresenterId::next();
        self.presentation_owner = owner;
        self.route.set_presenter_owner(Some(owner));
        owner
    }

    pub(crate) fn clear_presentation_owner(&self) {
        self.route.set_presenter_owner(None);
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        crate::perf_ctrl_c::forget_tab(self.id);
    }
}

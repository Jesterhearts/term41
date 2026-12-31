use renderer41::TabId;
use view41::ViewId;

use crate::app_events::WindowAddress;
use crate::split_state::SplitTab;
use crate::window_host::PaneSession;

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
    pub(crate) panes: Vec<PaneSession>,
}

impl TabGroup {
    #[cfg(test)]
    pub(crate) fn single(
        tab_id: TabId,
        pane: PaneSession,
    ) -> Self {
        Self {
            split_tab: SplitTab::single(tab_id, pane.id),
            panes: vec![pane],
        }
    }

    pub(crate) fn focused_pane(&self) -> ViewId {
        self.split_tab.focused_pane()
    }

    pub(crate) fn pane_ids(&self) -> Vec<ViewId> {
        self.panes.iter().map(|pane| pane.id).collect()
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

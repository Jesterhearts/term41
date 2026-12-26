//! Tab-level split-tree state connecting tab-bar items to their pane views.

use renderer41::TabId;
use term41::split::CloseViewOutcome;
use term41::split::LayoutConstraints;
#[cfg(test)]
use term41::split::SplitAxis;
use term41::split::SplitLayout;
use term41::split::SplitTree;
use term41::split::layout_split_tree;
use view41::ViewId;
use view41::ViewRect;

use crate::renderer::TabReorderDestination;
use crate::renderer::reorder_tab;

/// One tab-bar entry and the binary split tree of terminal views inside it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SplitTab {
    pub(crate) tab_id: TabId,
    pub(crate) tree: SplitTree,
}

impl SplitTab {
    pub(crate) fn single(
        tab_id: TabId,
        view_id: ViewId,
    ) -> Self {
        Self {
            tab_id,
            tree: SplitTree::single(view_id),
        }
    }

    pub(crate) fn focused_pane(&self) -> ViewId {
        self.tree.focused()
    }

    pub(crate) fn panes(&self) -> Vec<ViewId> {
        self.tree.views()
    }

    pub(crate) fn visible_panes(&self) -> Vec<ViewId> {
        if self.tree.is_zoomed() {
            vec![self.focused_pane()]
        } else {
            self.panes()
        }
    }
}

/// Outcome of removing a single pane from [`TabSplits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneRemoval {
    NotFound,
    RemovedFromSplit { tab_id: TabId, new_focus: ViewId },
    RemovedTab { tab_id: TabId, tab_index: usize },
}

/// Ordered collection of tab-bar tabs and their split trees inside one window.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TabSplits {
    tabs: Vec<SplitTab>,
}

impl TabSplits {
    pub(crate) fn tabs(&self) -> &[SplitTab] {
        &self.tabs
    }

    pub(crate) fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub(crate) fn tab_ids(&self) -> Vec<TabId> {
        self.tabs.iter().map(|tab| tab.tab_id).collect()
    }

    pub(crate) fn contains_pane(
        &self,
        pane_id: ViewId,
    ) -> bool {
        self.tabs.iter().any(|tab| tab.tree.contains(pane_id))
    }

    pub(crate) fn tab(
        &self,
        tab_id: TabId,
    ) -> Option<&SplitTab> {
        self.tabs.iter().find(|tab| tab.tab_id == tab_id)
    }

    pub(crate) fn tab_for_pane(
        &self,
        pane_id: ViewId,
    ) -> Option<&SplitTab> {
        self.tabs.iter().find(|tab| tab.tree.contains(pane_id))
    }

    fn tab_for_pane_mut(
        &mut self,
        pane_id: ViewId,
    ) -> Option<&mut SplitTab> {
        self.tabs.iter_mut().find(|tab| tab.tree.contains(pane_id))
    }

    pub(crate) fn tab_id_for_pane(
        &self,
        pane_id: ViewId,
    ) -> Option<TabId> {
        self.tab_for_pane(pane_id).map(|tab| tab.tab_id)
    }

    pub(crate) fn focused_pane_of_tab(
        &self,
        tab_id: TabId,
    ) -> Option<ViewId> {
        self.tab(tab_id).map(SplitTab::focused_pane)
    }

    pub(crate) fn panes_in_tab(
        &self,
        tab_id: TabId,
    ) -> Vec<ViewId> {
        self.tab(tab_id).map_or_else(Vec::new, SplitTab::panes)
    }

    pub(crate) fn visible_panes_for_pane(
        &self,
        active_pane: ViewId,
    ) -> Vec<ViewId> {
        self.tab_for_pane(active_pane)
            .map_or_else(|| vec![active_pane], SplitTab::visible_panes)
    }

    pub(crate) fn is_pane_split(
        &self,
        pane_id: ViewId,
    ) -> bool {
        self.tab_for_pane(pane_id)
            .is_some_and(|tab| tab.tree.is_split())
    }

    /// Insert a new single-pane tab at the end or before `before` if found.
    pub(crate) fn add_single_tab(
        &mut self,
        tab_id: TabId,
        view_id: ViewId,
        before: Option<TabId>,
    ) {
        if self.tab(tab_id).is_some() || self.contains_pane(view_id) {
            return;
        }
        self.insert_split_tab(SplitTab::single(tab_id, view_id), before);
    }

    pub(crate) fn insert_split_tab(
        &mut self,
        split_tab: SplitTab,
        before: Option<TabId>,
    ) {
        if let Some(anchor) = before
            && let Some(index) = self.tabs.iter().position(|tab| tab.tab_id == anchor)
        {
            self.tabs.insert(index, split_tab);
        } else {
            self.tabs.push(split_tab);
        }
    }

    pub(crate) fn reorder(
        &mut self,
        source_tab: TabId,
        destination: TabReorderDestination,
    ) -> bool {
        reorder_tab(&mut self.tabs, |tab| tab.tab_id, source_tab, destination)
    }

    /// Split `target_pane` along `axis`, adding `new_pane` and focusing it.
    #[cfg(test)]
    pub(crate) fn split_pane(
        &mut self,
        target_pane: ViewId,
        axis: SplitAxis,
        new_pane: ViewId,
    ) -> bool {
        if self.contains_pane(new_pane) {
            return false;
        }
        let Some(tab) = self.tab_for_pane_mut(target_pane) else {
            return false;
        };
        tab.tree.split_view(target_pane, axis, new_pane)
    }

    /// Update the owning tab's focused pane to `pane_id`.
    pub(crate) fn focus_pane(
        &mut self,
        pane_id: ViewId,
    ) -> bool {
        let Some(tab) = self.tab_for_pane_mut(pane_id) else {
            return false;
        };
        tab.tree.focus(pane_id)
    }

    #[cfg(test)]
    pub(crate) fn toggle_zoom(
        &mut self,
        active_pane: ViewId,
    ) -> Option<bool> {
        let tab = self.tab_for_pane_mut(active_pane)?;
        if !tab.tree.is_split() {
            return None;
        }
        Some(tab.tree.toggle_zoom())
    }

    /// Remove `pane_id` from its split tree, or remove the whole tab if it was
    /// the last pane.
    pub(crate) fn remove_pane(
        &mut self,
        pane_id: ViewId,
    ) -> PaneRemoval {
        let Some(tab_index) = self.tabs.iter().position(|tab| tab.tree.contains(pane_id)) else {
            return PaneRemoval::NotFound;
        };
        let tab_id = self.tabs[tab_index].tab_id;
        match self.tabs[tab_index].tree.close_view(pane_id) {
            CloseViewOutcome::NotFound => PaneRemoval::NotFound,
            CloseViewOutcome::ClosedLast => {
                self.tabs.remove(tab_index);
                PaneRemoval::RemovedTab { tab_id, tab_index }
            }
            CloseViewOutcome::Closed { new_focus } => {
                PaneRemoval::RemovedFromSplit { tab_id, new_focus }
            }
        }
    }

    /// Resolve the active tab's split layout inside `content_rect`.
    pub(crate) fn layout_for_pane(
        &self,
        active_pane: ViewId,
        content_rect: ViewRect,
        constraints: LayoutConstraints,
    ) -> SplitLayout {
        if let Some(tab) = self.tab_for_pane(active_pane) {
            layout_split_tree(&tab.tree, content_rect, constraints)
        } else {
            SplitLayout {
                panes: vec![term41::split::PaneSlot {
                    view_id: active_pane,
                    rect: content_rect,
                }],
                dividers: Vec::new(),
            }
        }
    }
}

/// Compute layout constraints from window font metrics and configured divider
/// width.
pub(crate) fn layout_constraints(
    cell_width: u32,
    cell_height: u32,
    gutter_width: u32,
    divider_width: u32,
) -> LayoutConstraints {
    LayoutConstraints {
        divider_px: divider_width,
        min_pane_width: gutter_width
            .saturating_add(cell_width.saturating_mul(4))
            .max(1),
        min_pane_height: cell_height.saturating_mul(2).max(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_focus_and_close_preserve_stable_tab_ids() {
        let mut splits = TabSplits::default();
        splits.add_single_tab(TabId(10), ViewId(1), None);
        splits.add_single_tab(TabId(20), ViewId(2), None);
        assert_eq!(splits.tab_ids(), vec![TabId(10), TabId(20)]);

        assert!(splits.split_pane(ViewId(1), SplitAxis::Horizontal, ViewId(3)));
        assert_eq!(splits.tab_ids(), vec![TabId(10), TabId(20)]);
        assert_eq!(splits.focused_pane_of_tab(TabId(10)), Some(ViewId(3)));
        assert_eq!(splits.tab_id_for_pane(ViewId(3)), Some(TabId(10)));
        assert!(splits.is_pane_split(ViewId(1)));
        assert!(splits.is_pane_split(ViewId(3)));
        assert!(!splits.is_pane_split(ViewId(2)));

        // Removing the original pane keeps the tab's own TabId stable.
        assert_eq!(
            splits.remove_pane(ViewId(1)),
            PaneRemoval::RemovedFromSplit {
                tab_id: TabId(10),
                new_focus: ViewId(3),
            }
        );
        assert_eq!(splits.tab_ids(), vec![TabId(10), TabId(20)]);
        assert!(!splits.is_pane_split(ViewId(3)));

        // Removing the last pane removes the tab itself.
        assert_eq!(
            splits.remove_pane(ViewId(3)),
            PaneRemoval::RemovedTab {
                tab_id: TabId(10),
                tab_index: 0,
            }
        );
        assert_eq!(splits.tab_ids(), vec![TabId(20)]);
    }

    #[test]
    fn zoom_reduces_visible_panes_to_focused_pane_only() {
        let mut splits = TabSplits::default();
        splits.add_single_tab(TabId(10), ViewId(1), None);
        assert!(splits.split_pane(ViewId(1), SplitAxis::Vertical, ViewId(2)));
        assert_eq!(
            splits.visible_panes_for_pane(ViewId(2)),
            vec![ViewId(1), ViewId(2)]
        );
        assert_eq!(splits.toggle_zoom(ViewId(2)), Some(true));
        assert_eq!(splits.visible_panes_for_pane(ViewId(2)), vec![ViewId(2)]);
        assert_eq!(splits.toggle_zoom(ViewId(2)), Some(false));
        assert_eq!(
            splits.visible_panes_for_pane(ViewId(2)),
            vec![ViewId(1), ViewId(2)]
        );
    }
}

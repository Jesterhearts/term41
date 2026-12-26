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
    pub(crate) fn single(tab_id: TabId) -> Self {
        Self {
            tab_id,
            tree: SplitTree::single(ViewId(tab_id.0)),
        }
    }

    pub(crate) fn focused_pane(&self) -> TabId {
        TabId(self.tree.focused().0)
    }

    pub(crate) fn panes(&self) -> Vec<TabId> {
        self.tree
            .views()
            .into_iter()
            .map(|view| TabId(view.0))
            .collect()
    }

    pub(crate) fn visible_panes(&self) -> Vec<TabId> {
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
    RemovedFromSplit { tab_id: TabId, new_focus: TabId },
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
        pane_id: TabId,
    ) -> bool {
        let view = ViewId(pane_id.0);
        self.tabs.iter().any(|tab| tab.tree.contains(view))
    }

    pub(crate) fn tab(
        &self,
        tab_id: TabId,
    ) -> Option<&SplitTab> {
        self.tabs.iter().find(|tab| tab.tab_id == tab_id)
    }

    pub(crate) fn tab_for_pane(
        &self,
        pane_id: TabId,
    ) -> Option<&SplitTab> {
        let view = ViewId(pane_id.0);
        self.tabs.iter().find(|tab| tab.tree.contains(view))
    }

    fn tab_for_pane_mut(
        &mut self,
        pane_id: TabId,
    ) -> Option<&mut SplitTab> {
        let view = ViewId(pane_id.0);
        self.tabs.iter_mut().find(|tab| tab.tree.contains(view))
    }

    pub(crate) fn tab_id_for_pane(
        &self,
        pane_id: TabId,
    ) -> Option<TabId> {
        self.tab_for_pane(pane_id).map(|tab| tab.tab_id)
    }

    pub(crate) fn focused_pane_of_tab(
        &self,
        tab_id: TabId,
    ) -> Option<TabId> {
        self.tab(tab_id).map(SplitTab::focused_pane)
    }

    pub(crate) fn visible_panes_for_pane(
        &self,
        active_pane: TabId,
    ) -> Vec<TabId> {
        self.tab_for_pane(active_pane)
            .map_or_else(|| vec![active_pane], SplitTab::visible_panes)
    }

    pub(crate) fn is_pane_split(
        &self,
        pane_id: TabId,
    ) -> bool {
        self.tab_for_pane(pane_id)
            .is_some_and(|tab| tab.tree.is_split())
    }

    /// Insert a new single-pane tab at the end or before `before` if found.
    pub(crate) fn add_single_tab(
        &mut self,
        tab_id: TabId,
        before: Option<TabId>,
    ) {
        if self.tab(tab_id).is_some() || self.contains_pane(tab_id) {
            return;
        }
        self.insert_split_tab(SplitTab::single(tab_id), before);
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
        target_pane: TabId,
        axis: SplitAxis,
        new_pane: TabId,
    ) -> bool {
        if self.contains_pane(new_pane) {
            return false;
        }
        let Some(tab) = self.tab_for_pane_mut(target_pane) else {
            return false;
        };
        tab.tree
            .split_view(ViewId(target_pane.0), axis, ViewId(new_pane.0))
    }

    /// Update the owning tab's focused pane to `pane_id`.
    pub(crate) fn focus_pane(
        &mut self,
        pane_id: TabId,
    ) -> bool {
        let Some(tab) = self.tab_for_pane_mut(pane_id) else {
            return false;
        };
        tab.tree.focus(ViewId(pane_id.0))
    }

    #[cfg(test)]
    pub(crate) fn toggle_zoom(
        &mut self,
        active_pane: TabId,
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
        pane_id: TabId,
    ) -> PaneRemoval {
        let view = ViewId(pane_id.0);
        let Some(tab_index) = self.tabs.iter().position(|tab| tab.tree.contains(view)) else {
            return PaneRemoval::NotFound;
        };
        let tab_id = self.tabs[tab_index].tab_id;
        match self.tabs[tab_index].tree.close_view(view) {
            CloseViewOutcome::NotFound => PaneRemoval::NotFound,
            CloseViewOutcome::ClosedLast => {
                self.tabs.remove(tab_index);
                PaneRemoval::RemovedTab { tab_id, tab_index }
            }
            CloseViewOutcome::Closed { new_focus } => {
                let new_focus = TabId(new_focus.0);
                // Keep each tab-bar entry's ID tied to a live pane inside that
                // tab.
                if self.tabs[tab_index].tab_id == pane_id {
                    self.tabs[tab_index].tab_id = new_focus;
                }
                PaneRemoval::RemovedFromSplit {
                    tab_id: self.tabs[tab_index].tab_id,
                    new_focus,
                }
            }
        }
    }

    /// Resolve the active tab's split layout inside `content_rect`.
    pub(crate) fn layout_for_pane(
        &self,
        active_pane: TabId,
        content_rect: ViewRect,
        constraints: LayoutConstraints,
    ) -> SplitLayout {
        if let Some(tab) = self.tab_for_pane(active_pane) {
            layout_split_tree(&tab.tree, content_rect, constraints)
        } else {
            SplitLayout {
                panes: vec![term41::split::PaneSlot {
                    view_id: ViewId(active_pane.0),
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
    fn split_focus_and_close_preserve_tab_bar_invariants() {
        let mut splits = TabSplits::default();
        splits.add_single_tab(TabId(1), None);
        splits.add_single_tab(TabId(2), None);
        assert_eq!(splits.tab_ids(), vec![TabId(1), TabId(2)]);

        assert!(splits.split_pane(TabId(1), SplitAxis::Horizontal, TabId(3)));
        // Tab bar still has two tabs; tab 1 now owns panes 1 and 3.
        assert_eq!(splits.tab_ids(), vec![TabId(1), TabId(2)]);
        assert_eq!(splits.focused_pane_of_tab(TabId(1)), Some(TabId(3)));
        assert_eq!(splits.tab_id_for_pane(TabId(3)), Some(TabId(1)));
        assert!(splits.is_pane_split(TabId(1)));
        assert!(splits.is_pane_split(TabId(3)));
        assert!(!splits.is_pane_split(TabId(2)));

        // Removing the original pane promotes the surviving pane as the tab's
        // ID.
        assert_eq!(
            splits.remove_pane(TabId(1)),
            PaneRemoval::RemovedFromSplit {
                tab_id: TabId(3),
                new_focus: TabId(3),
            }
        );
        assert_eq!(splits.tab_ids(), vec![TabId(3), TabId(2)]);
        assert!(!splits.is_pane_split(TabId(3)));

        // Removing the only pane in a tab removes the tab itself.
        assert_eq!(
            splits.remove_pane(TabId(3)),
            PaneRemoval::RemovedTab {
                tab_id: TabId(3),
                tab_index: 0,
            }
        );
        assert_eq!(splits.tab_ids(), vec![TabId(2)]);
    }

    #[test]
    fn zoom_reduces_visible_panes_to_focused_pane_only() {
        let mut splits = TabSplits::default();
        splits.add_single_tab(TabId(1), None);
        assert!(splits.split_pane(TabId(1), SplitAxis::Vertical, TabId(2)));
        assert_eq!(
            splits.visible_panes_for_pane(TabId(2)),
            vec![TabId(1), TabId(2)]
        );
        assert_eq!(splits.toggle_zoom(TabId(2)), Some(true));
        assert_eq!(splits.visible_panes_for_pane(TabId(2)), vec![TabId(2)]);
        assert_eq!(splits.toggle_zoom(TabId(2)), Some(false));
        assert_eq!(
            splits.visible_panes_for_pane(TabId(2)),
            vec![TabId(1), TabId(2)]
        );
    }
}

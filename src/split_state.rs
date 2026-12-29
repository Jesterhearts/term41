//! Tab-level split-tree state connecting tab-bar items to their pane views.

use renderer41::TabId;
use term41::split::CloseViewOutcome;
use term41::split::FocusDirection;
use term41::split::LayoutConstraints;
use term41::split::ResizeDirection;
use term41::split::SplitAxis;
use term41::split::SplitLayout;
use term41::split::SplitNodeId;
use term41::split::SplitTree;
use term41::split::find_neighbor_pane;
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

/// Where to insert a tab in [`TabSplits`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabInsertPosition {
    End,
    Before(TabId),
    After(TabId),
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
        self.add_single_tab_at(
            tab_id,
            view_id,
            before.map_or(TabInsertPosition::End, TabInsertPosition::Before),
        );
    }

    /// Insert a new single-pane tab at `position`, falling back to the end if
    /// an anchor tab is not present.
    pub(crate) fn add_single_tab_at(
        &mut self,
        tab_id: TabId,
        view_id: ViewId,
        position: TabInsertPosition,
    ) {
        self.insert_split_tab_at(SplitTab::single(tab_id, view_id), position);
    }

    pub(crate) fn insert_split_tab(
        &mut self,
        split_tab: SplitTab,
        before: Option<TabId>,
    ) -> bool {
        self.insert_split_tab_at(
            split_tab,
            before.map_or(TabInsertPosition::End, TabInsertPosition::Before),
        )
    }

    pub(crate) fn insert_split_tab_at(
        &mut self,
        split_tab: SplitTab,
        position: TabInsertPosition,
    ) -> bool {
        if self.tab(split_tab.tab_id).is_some()
            || split_tab
                .panes()
                .into_iter()
                .any(|pane_id| self.contains_pane(pane_id))
        {
            return false;
        }
        match position {
            TabInsertPosition::Before(anchor) => {
                if let Some(index) = self.tabs.iter().position(|tab| tab.tab_id == anchor) {
                    self.tabs.insert(index, split_tab);
                } else {
                    self.tabs.push(split_tab);
                }
            }
            TabInsertPosition::After(anchor) => {
                if let Some(index) = self.tabs.iter().position(|tab| tab.tab_id == anchor) {
                    self.tabs.insert(index + 1, split_tab);
                } else {
                    self.tabs.push(split_tab);
                }
            }
            TabInsertPosition::End => {
                self.tabs.push(split_tab);
            }
        }
        true
    }

    /// Remove an entire tab and its split tree, returning its former index.
    pub(crate) fn remove_tab(
        &mut self,
        tab_id: TabId,
    ) -> Option<(usize, SplitTab)> {
        let index = self.tabs.iter().position(|tab| tab.tab_id == tab_id)?;
        Some((index, self.tabs.remove(index)))
    }

    pub(crate) fn reorder(
        &mut self,
        source_tab: TabId,
        destination: TabReorderDestination,
    ) -> bool {
        reorder_tab(&mut self.tabs, |tab| tab.tab_id, source_tab, destination)
    }

    /// Split `target_pane` along `axis`, adding `new_pane` and focusing it.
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

    /// Find the neighboring pane in `direction` from `active_pane` using the
    /// unzoomed layout so spatial navigation still works while zoomed.
    pub(crate) fn neighbor_pane(
        &self,
        active_pane: ViewId,
        direction: FocusDirection,
        content_rect: ViewRect,
        constraints: LayoutConstraints,
    ) -> Option<ViewId> {
        let tab = self.tab_for_pane(active_pane)?;
        if !tab.tree.is_split() {
            return None;
        }
        let layout = if tab.tree.is_zoomed() {
            let mut unzoomed = tab.tree.clone();
            unzoomed.clear_zoom();
            layout_split_tree(&unzoomed, content_rect, constraints)
        } else {
            layout_split_tree(&tab.tree, content_rect, constraints)
        };
        find_neighbor_pane(&layout, active_pane, direction)
    }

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

    pub(crate) fn resize_pane(
        &mut self,
        active_pane: ViewId,
        direction: ResizeDirection,
        delta: f32,
    ) -> bool {
        let Some(tab) = self.tab_for_pane_mut(active_pane) else {
            return false;
        };
        if !tab.tree.is_split() || tab.tree.is_zoomed() {
            return false;
        }
        tab.tree.resize_pane(active_pane, direction, delta)
    }

    pub(crate) fn set_divider_ratio(
        &mut self,
        tab_id: TabId,
        node_id: SplitNodeId,
        ratio: f32,
    ) -> bool {
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.tab_id == tab_id) else {
            return false;
        };
        if !tab.tree.is_split() || tab.tree.is_zoomed() {
            return false;
        }
        tab.tree.set_branch_ratio(node_id, ratio)
    }

    pub(crate) fn equalize(
        &mut self,
        active_pane: ViewId,
    ) -> bool {
        let Some(tab) = self.tab_for_pane_mut(active_pane) else {
            return false;
        };
        if !tab.tree.is_split() {
            return false;
        }
        tab.tree.equalize();
        true
    }

    /// Detach `pane_id` from a split tab into a new single-pane tab placed
    /// immediately after its original tab.
    pub(crate) fn break_pane_to_tab(
        &mut self,
        pane_id: ViewId,
        new_tab_id: TabId,
    ) -> bool {
        if self.tab(new_tab_id).is_some() {
            return false;
        }
        let Some(tab_index) = self.tabs.iter().position(|tab| tab.tree.contains(pane_id)) else {
            return false;
        };
        if !self.tabs[tab_index].tree.is_split() {
            return false;
        }
        if !matches!(
            self.tabs[tab_index].tree.close_view(pane_id),
            CloseViewOutcome::Closed { .. }
        ) {
            return false;
        }
        self.tabs
            .insert(tab_index + 1, SplitTab::single(new_tab_id, pane_id));
        true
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

    #[test]
    fn neighbor_resize_equalize_and_break_pane_work() {
        let mut splits = TabSplits::default();
        splits.add_single_tab(TabId(10), ViewId(1), None);
        assert!(!splits.break_pane_to_tab(ViewId(1), TabId(20)));
        assert!(splits.split_pane(ViewId(1), SplitAxis::Horizontal, ViewId(2)));
        assert!(splits.split_pane(ViewId(2), SplitAxis::Vertical, ViewId(3)));

        let area = ViewRect::new(0, 0, 1000, 600);
        let constraints = layout_constraints(8, 16, 12, 2);
        assert_eq!(
            splits.neighbor_pane(ViewId(3), FocusDirection::Left, area, constraints),
            Some(ViewId(1))
        );
        assert_eq!(
            splits.neighbor_pane(ViewId(3), FocusDirection::Up, area, constraints),
            Some(ViewId(2))
        );

        // Zoomed navigation still resolves neighbors from the unzoomed layout.
        assert_eq!(splits.toggle_zoom(ViewId(3)), Some(true));
        assert_eq!(
            splits.neighbor_pane(ViewId(3), FocusDirection::Left, area, constraints),
            Some(ViewId(1))
        );
        assert!(!splits.resize_pane(ViewId(3), ResizeDirection::Left, 0.05));
        assert_eq!(splits.toggle_zoom(ViewId(3)), Some(false));

        assert!(splits.resize_pane(ViewId(3), ResizeDirection::Left, 0.05));
        let layout = splits.layout_for_pane(ViewId(3), area, constraints);
        assert!(
            layout.pane_rect(ViewId(1)).unwrap().width < layout.pane_rect(ViewId(3)).unwrap().width
        );
        assert!(splits.equalize(ViewId(3)));

        assert!(splits.break_pane_to_tab(ViewId(3), TabId(20)));
        assert_eq!(splits.tab_ids(), vec![TabId(10), TabId(20)]);
        assert_eq!(splits.panes_in_tab(TabId(10)), vec![ViewId(1), ViewId(2)]);
        assert_eq!(splits.panes_in_tab(TabId(20)), vec![ViewId(3)]);
    }

    #[test]
    fn insert_after_places_tabs_to_the_right_of_their_anchor() {
        let mut splits = TabSplits::default();
        splits.add_single_tab(TabId(10), ViewId(1), None);
        splits.add_single_tab(TabId(20), ViewId(2), None);
        splits.add_single_tab(TabId(30), ViewId(3), None);

        // Insert after the first tab.
        splits.add_single_tab_at(TabId(11), ViewId(11), TabInsertPosition::After(TabId(10)));
        assert_eq!(
            splits.tab_ids(),
            vec![TabId(10), TabId(11), TabId(20), TabId(30)]
        );

        // Insert after a middle tab.
        splits.add_single_tab_at(TabId(21), ViewId(21), TabInsertPosition::After(TabId(20)));
        assert_eq!(
            splits.tab_ids(),
            vec![TabId(10), TabId(11), TabId(20), TabId(21), TabId(30)]
        );

        // Insert after the last tab.
        splits.add_single_tab_at(TabId(31), ViewId(31), TabInsertPosition::After(TabId(30)));
        assert_eq!(
            splits.tab_ids(),
            vec![
                TabId(10),
                TabId(11),
                TabId(20),
                TabId(21),
                TabId(30),
                TabId(31),
            ]
        );

        // Missing anchor falls back to the end.
        splits.add_single_tab_at(TabId(40), ViewId(40), TabInsertPosition::After(TabId(999)));
        assert_eq!(
            splits.tab_ids(),
            vec![
                TabId(10),
                TabId(11),
                TabId(20),
                TabId(21),
                TabId(30),
                TabId(31),
                TabId(40),
            ]
        );

        // Duplicate tab or pane IDs are rejected without mutating tab order.
        assert!(!splits.insert_split_tab_at(
            SplitTab::single(TabId(10), ViewId(50)),
            TabInsertPosition::After(TabId(10)),
        ));
        assert!(!splits.insert_split_tab_at(
            SplitTab::single(TabId(50), ViewId(1)),
            TabInsertPosition::After(TabId(10)),
        ));
        assert_eq!(splits.tab_count(), 7);
    }
}

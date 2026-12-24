use renderer41::TabBarEntry;
use renderer41::TabInfo;

use super::TabId;
use super::WindowHost;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TabDropSlot {
    pub(crate) dragged: TabId,
    pub(crate) before: Option<TabId>,
}

pub(crate) fn tab_bar_entries<'a>(
    tabs: impl Iterator<Item = (TabId, TabInfo<'a>)>,
    mut slot: Option<TabDropSlot>,
) -> (Vec<Option<TabId>>, Vec<TabBarEntry<'a>>) {
    let capacity = tabs.size_hint().0 + usize::from(slot.is_some());
    let mut ids = Vec::with_capacity(capacity);
    let mut entries = Vec::with_capacity(capacity);
    let dragged = slot.map(|preview| preview.dragged);
    for (id, tab) in tabs {
        if dragged == Some(id) {
            continue;
        }
        if slot.is_some_and(|preview| preview.before == Some(id)) {
            ids.push(None);
            entries.push(TabBarEntry::DropSlot);
            slot = None;
        }
        ids.push(Some(id));
        entries.push(TabBarEntry::Tab(tab));
    }
    if slot.is_some() {
        ids.push(None);
        entries.push(TabBarEntry::DropSlot);
    }
    (ids, entries)
}

impl WindowHost {
    pub(crate) fn set_tab_drop_slot(
        &mut self,
        slot: Option<TabDropSlot>,
    ) {
        let mut state = self.render.input_state.lock();
        if state.tab_drop_slot == slot {
            return;
        }
        state.tab_drop_slot = slot;
        drop(state);
        self.render.thread_handle.notify();
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserving_a_position_in_the_source_replaces_the_dragged_tab() {
        let tabs = [TabId(1), TabId(2), TabId(3)].map(|id| {
            (
                id,
                TabInfo {
                    label: "Terminal",
                    active: true,
                    activity: None,
                    drag_left: None,
                },
            )
        });
        let (ids, entries) = tab_bar_entries(
            tabs.into_iter(),
            Some(TabDropSlot {
                dragged: TabId(3),
                before: Some(TabId(2)),
            }),
        );
        assert_eq!(ids, [Some(TabId(1)), None, Some(TabId(2))]);
        assert!(matches!(
            entries.as_slice(),
            [
                TabBarEntry::Tab(_),
                TabBarEntry::DropSlot,
                TabBarEntry::Tab(_),
            ]
        ));
    }

    #[test]
    fn a_drop_slot_without_a_matching_target_tab_is_appended() {
        let (ids, entries) = tab_bar_entries(
            [(
                TabId(1),
                TabInfo {
                    label: "Terminal",
                    active: true,
                    activity: None,
                    drag_left: None,
                },
            )]
            .into_iter(),
            Some(TabDropSlot {
                dragged: TabId(3),
                before: Some(TabId(2)),
            }),
        );
        assert_eq!(ids, [Some(TabId(1)), None]);
        assert!(matches!(
            entries.as_slice(),
            [TabBarEntry::Tab(_), TabBarEntry::DropSlot]
        ));
    }
}
